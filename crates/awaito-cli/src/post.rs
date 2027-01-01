//! Posting an approved card so that no failure can leave a second one on the pull request.
//!
//! A post first checks that gh is there, that the pull request is open and which card is already on it. A
//! check that fails stops the post: "could not look" is never read as "no card yet". When GitHub may have
//! taken a write but its answer was lost, the comments are read again before anything else, and a new
//! comment is only ever sent twice when the person asks for it ([`PostIntent::Repost`]).
//!
//! The [`PostBook`] remembers, per pull request and login, the comment last written and any write whose
//! result is not known. It holds hashes and no card text. The app and the command line share it.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use awaito_card::types::PostResult;
use awaito_card::{CARD_MARKER, CmdOutput, CommandRunner, GhClient, parse_card_marker};
use awaito_sessions::paths::awaito_data_dir;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{ApiError, ApiResult};
use crate::repos::fresh_token;

/// Pauses before each look for a card whose post got no clear answer.
const LOOKS: [Duration; 3] = if cfg!(test) {
    [Duration::ZERO; 3]
} else {
    [
        Duration::ZERO,
        Duration::from_millis(800),
        Duration::from_secs(2),
    ]
};

// ---------------------------------------------------------------- request and result

/// What the person asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostIntent {
    /// Post the card, or update it when it is still as it was last written.
    #[default]
    Approve,
    /// Overwrite the card on the pull request even when it was edited elsewhere.
    Replace,
    /// Post a new comment after being told that the old one is gone or never arrived.
    Repost,
}

/// The card the person was shown on the pull request. An empty snapshot means
/// they saw no card. A client with no snapshot passes None instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeenCard {
    pub comment_id: Option<u64>,
    pub body: String,
}

/// The specific comment revision for which replacement was offered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub id: u64,
    hash: String,
    pub url: String,
}

/// One approved card and where it goes.
#[derive(Debug, Clone, Copy)]
pub struct PostRequest<'a> {
    /// `owner/repo`.
    pub repo: &'a str,
    pub pr: u64,
    pub body: &'a str,
    /// The account the runner acts as. None asks gh.
    pub login: Option<&'a str>,
    pub seen: Option<&'a SeenCard>,
    pub intent: PostIntent,
    pub conflict: Option<&'a Conflict>,
}

/// A card that is on the pull request, with its text there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub result: PostResult,
    pub body: String,
}

// ---------------------------------------------------------------- memory of past writes

/// A write that was sent and has no known result yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pending {
    hash: String,
    marker: String,
    /// The comment being edited. None for a new comment.
    comment_id: Option<u64>,
}

/// The card last written to one pull request as one login.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostRecord {
    comment_id: Option<u64>,
    hash: String,
    pending: Option<Pending>,
}

/// Every [`PostRecord`], saved so that quitting the app does not forget an unknown result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostBook {
    records: BTreeMap<String, PostRecord>,
}

impl PostBook {
    /// Read the book. A missing file is an empty book. One that cannot be read is an error, because an
    /// unknown write could be in it.
    pub fn load(path: &Path) -> std::io::Result<PostBook> {
        match std::fs::read_to_string(path) {
            Ok(t) => serde_json::from_str(&t).map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PostBook::default()),
            Err(e) => Err(e),
        }
    }

    /// Write the book through a temp file, so a crash never leaves half of it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)
    }

    fn prefix(repo: &str, pr: u64) -> String {
        format!("{}#{pr}\n", repo.to_lowercase())
    }

    fn key(repo: &str, pr: u64, login: &str) -> String {
        Self::prefix(repo, pr) + &login.to_lowercase()
    }

    fn put(&mut self, key: &str, record: Option<PostRecord>) {
        match record {
            Some(r) => self.records.insert(key.to_string(), r),
            None => self.records.remove(key),
        };
    }

    /// A write to this pull request has no known result. Any login counts when `login` is None.
    fn has_pending(&self, repo: &str, pr: u64, login: Option<&str>) -> bool {
        let start = login.map_or_else(|| Self::prefix(repo, pr), |l| Self::key(repo, pr, l));
        self.records.iter().any(|(k, r)| {
            r.pending.is_some() && (*k == start || (login.is_none() && k.starts_with(&start)))
        })
    }
}

/// The text between `start` and `end` removed, first pair only.
fn blank_between(body: &str, start: &str, end: &str) -> String {
    let Some(a) = body.find(start).map(|i| i + start.len()) else {
        return body.to_string();
    };
    let Some(b) = body[a..].find(end).map(|i| i + a) else {
        return body.to_string();
    };
    format!("{}{}", &body[..a], &body[b..])
}

/// Content outside the two regions maintained by the stale workflow.
fn comparable(body: &str) -> String {
    let b = body.replace("\r\n", "\n");
    let b = blank_between(
        &b,
        "<!-- awaito:banner:start -->",
        "<!-- awaito:banner:end -->",
    );
    let b = blank_between(&b, "<!-- awaito:age:start -->", "<!-- awaito:age:end -->");
    b.trim().to_string()
}

/// FNV-1a of the comparable text. It is written to disk, so it must not change between Rust versions.
fn fingerprint(text: &str) -> String {
    let h = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{h:016x}-{}", text.len())
}

/// Keep both fingerprints. Only a genuine workflow rewrite can use the second one.
fn text_hash(body: &str) -> String {
    let text = body.replace("\r\n", "\n");
    format!("{}:{}", fingerprint(&text), fingerprint(&comparable(&text)))
}

fn matches_text(saved: &str, body: &str) -> bool {
    let hash = text_hash(body);
    if saved == hash {
        return true;
    }
    if saved.split_once(':').map(|(_, h)| h) != hash.split_once(':').map(|(_, h)| h) {
        return false;
    }
    // Extract only the inputs to the workflow and reproduce its output exactly.
    static STALE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"Stale: (?:([0-9]+) new commits? since posted .*?HEAD is now |HEAD moved from `[a-f0-9]{7}` to )`([a-f0-9]{7})`\)?\.\*\* Run `awaito card` again to refresh the proof\.(?: Checked ([0-9A-Za-z :+-]+)\.)?").unwrap()
    });
    let text = body.replace("\r\n", "\n");
    let Some(m) = STALE.captures(&text) else {
        return false;
    };
    let count = m.get(1).and_then(|v| v.as_str().parse().ok());
    let checked = m.get(3).map(|v| v.as_str());
    let (expected, changed) = awaito_card::mark_card_stale(&text, &m[2], count, checked);
    !changed
        && expected == text
        && parse_card_marker(&text).is_some_and(|c| !c.sha.starts_with(&m[2]))
        && text.contains("<!-- awaito:banner:start -->")
        && text.contains("<!-- awaito:age:start -->")
}

/// The commit and time in the card's marker, which name one draft.
fn draft_id(body: &str) -> String {
    parse_card_marker(body)
        .map(|m| format!("{} {}", m.sha, m.posted_at))
        .unwrap_or_default()
}

// ---------------------------------------------------------------- failures

/// Why a post stopped. `untouched` adds that nothing was posted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fail {
    code: &'static str,
    message: String,
    untouched: bool,
}

impl Fail {
    fn untouched(code: &'static str, message: impl Into<String>) -> Fail {
        Fail {
            code,
            message: message.into(),
            untouched: true,
        }
    }

    fn whole(code: &'static str, message: impl Into<String>) -> Fail {
        Fail {
            code,
            message: message.into(),
            untouched: false,
        }
    }

    /// GitHub gave no usable answer, so this says nothing about what is on the pull request.
    fn is_silence(&self) -> bool {
        matches!(self.code, "offline" | "rate_limited" | "gh_failed")
    }

    /// The error for a stopped post. With an older unknown write, "nothing" would claim too much.
    fn stopped(self, pending: bool) -> ApiError {
        let tail = match (self.untouched, pending) {
            (false, _) => "",
            (true, false) => " Nothing was posted.",
            (true, true) => " Nothing new was posted.",
        };
        ApiError::new(self.code, self.message + tail)
    }

    fn plain(self) -> ApiError {
        ApiError::new(self.code, self.message)
    }
}

fn no_gh() -> Fail {
    Fail::untouched(
        "no_gh",
        "Install the GitHub CLI (gh) from cli.github.com, then try again.",
    )
}

fn book_failed() -> Fail {
    Fail::untouched(
        "io",
        format!(
            "Awaito could not read or save its record of posts in {}.",
            book_path().display()
        ),
    )
}

fn unknown(req: &PostRequest) -> Fail {
    Fail::whole(
        "post_unknown",
        format!(
            "The card may have been posted, but GitHub did not confirm it. Check PR #{} before you post again.",
            req.pr
        ),
    )
}

fn deleted(req: &PostRequest) -> Fail {
    Fail::whole(
        "card_deleted",
        format!(
            "The card on PR #{} was deleted on GitHub. It was not posted again.",
            req.pr
        ),
    )
}

/// The status in gh's `(HTTP 403)`.
fn http_status(text: &str) -> Option<u16> {
    text.match_indices("HTTP ")
        .find_map(|(i, m)| text.get(i + m.len()..i + m.len() + 3)?.parse().ok())
}

/// gh's failed command in words a person can act on. Never holds gh's own text.
fn explain(req: &PostRequest, who: &str, out: &CmdOutput) -> Fail {
    let low = out.stderr.to_lowercase();
    let status = http_status(&out.stderr);
    if out.code == 127 {
        return no_gh();
    }
    if low.contains("rate limit") || status == Some(429) {
        return Fail::untouched(
            "rate_limited",
            "GitHub is limiting requests right now. Try again in a few minutes.",
        );
    }
    if out.code == 4 || status == Some(401) || low.contains("gh auth login") {
        return signed_out(who);
    }
    if status == Some(403) && low.contains("locked") {
        return Fail::untouched(
            "no_permission",
            format!(
                "PR #{} is locked, so {} can't comment on it.",
                req.pr,
                at(who)
            ),
        );
    }
    if low.contains("could not resolve to a") {
        return Fail::untouched(
            "no_permission",
            format!("{} can't see PR #{} in {}.", at(who), req.pr, req.repo),
        );
    }
    match status {
        Some(403 | 404) => Fail::untouched(
            "no_permission",
            format!(
                "{} can't comment on {}. Ask for access, or pick another GitHub login.",
                at(who),
                req.repo
            ),
        ),
        Some(s) if (400..500).contains(&s) => {
            Fail::untouched("gh_failed", "GitHub did not accept the request.")
        }
        Some(_) => Fail::untouched("gh_failed", "GitHub had a problem. Try again in a moment."),
        None => Fail::untouched(
            "offline",
            "Could not reach GitHub. Check the connection and try again.",
        ),
    }
}

fn at(who: &str) -> String {
    if who.is_empty() {
        "This login".into()
    } else {
        format!("@{who}")
    }
}

fn signed_out(who: &str) -> Fail {
    let name = if who.is_empty() {
        String::new()
    } else {
        format!(" as @{who}")
    };
    Fail::untouched(
        "no_login",
        format!("gh is not signed in{name}. Run gh auth login in a terminal, then try again."),
    )
}

// ---------------------------------------------------------------- reading GitHub

/// One Awaito card on the pull request, written by the login that posts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OnPr {
    id: u64,
    url: String,
    body: String,
}

struct Gh<'a, R: CommandRunner> {
    run: &'a R,
    req: PostRequest<'a>,
    who: String,
}

impl<'a, R: CommandRunner> Gh<'a, R> {
    /// Check that gh is there and find out which account it acts as.
    fn open(run: &'a R, req: PostRequest<'a>) -> Result<Self, Fail> {
        if run.which("gh").is_none() {
            return Err(no_gh());
        }
        let mut gh = Gh {
            run,
            req,
            who: req.login.unwrap_or_default().to_string(),
        };
        let out = gh.read(&["api", "user", "--jq", ".login"])?;
        let actor = out.trim();
        if actor.is_empty() {
            return Err(signed_out(&gh.who));
        }
        if !gh.who.is_empty() && !actor.eq_ignore_ascii_case(&gh.who) {
            return Err(Fail::untouched(
                "wrong_login",
                format!(
                    "GitHub is using a different account. Check the login for @{} before posting.",
                    gh.who
                ),
            ));
        }
        gh.who = actor.to_owned();
        Ok(gh)
    }

    fn call(&self, args: &[&str], input: Option<&str>) -> CmdOutput {
        let args: Vec<String> = std::iter::once("gh")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect();
        self.run.run(&args, None, input)
    }

    fn read(&self, args: &[&str]) -> Result<String, Fail> {
        let out = self.call(args, None);
        if out.code == 0 {
            Ok(out.stdout)
        } else {
            Err(explain(&self.req, &self.who, &out))
        }
    }

    fn check_open(&self) -> Result<(), Fail> {
        let pr = self.req.pr;
        let out = self.read(&[
            "pr",
            "view",
            &pr.to_string(),
            "-R",
            self.req.repo,
            "--json",
            "state",
        ])?;
        let data: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        match data.get("state").and_then(Value::as_str) {
            Some("OPEN") => Ok(()),
            Some("MERGED") => Err(Fail::untouched(
                "pr_merged",
                format!("PR #{pr} was merged."),
            )),
            Some("CLOSED") => Err(Fail::untouched(
                "pr_closed",
                format!("PR #{pr} was closed."),
            )),
            _ => Err(Fail::untouched(
                "gh_failed",
                "GitHub gave an answer Awaito could not read.",
            )),
        }
    }

    /// This login's cards on the pull request, oldest first. An answer that is not a list is a failure.
    fn cards(&self, known: Option<u64>) -> Result<Vec<OnPr>, Fail> {
        let path = format!(
            "repos/{}/issues/{}/comments?per_page=100",
            self.req.repo, self.req.pr
        );
        // Strict: a list cut short must not read as "no card".
        let out = self.read(&["api", "--paginate", &path])?;
        let pages: Vec<Vec<Value>> = serde_json::Deserializer::from_str(&out)
            .into_iter::<Vec<Value>>()
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        if pages.is_empty() {
            return Err(Fail::untouched(
                "gh_failed",
                "GitHub gave an answer Awaito could not read.",
            ));
        }
        let invalid = || Fail::untouched("gh_failed", "GitHub returned an incomplete comment.");
        let mut cards = Vec::new();
        for c in pages.into_iter().flatten() {
            let id = c["id"].as_u64().ok_or_else(invalid)?;
            let body = c["body"].as_str().ok_or_else(invalid)?;
            // Removing the marker edits the comment. It does not delete it.
            if !body.contains(CARD_MARKER)
                && Some(id) != known
                && Some(id) != self.req.seen.and_then(|s| s.comment_id)
                && Some(id) != self.req.conflict.map(|c| c.id)
            {
                continue;
            }
            let author = c["user"]["login"].as_str().ok_or_else(invalid)?;
            if author.eq_ignore_ascii_case(&self.who) {
                cards.push(OnPr {
                    id,
                    url: c["html_url"].as_str().unwrap_or_default().into(),
                    body: body.into(),
                });
            }
        }
        Ok(cards)
    }

    /// Send the card. A refusal is certain. Anything else without a comment in the answer is not.
    fn write(&self, edit: Option<u64>) -> Write {
        let repo = self.req.repo;
        let (method, path) = match edit {
            Some(id) => ("PATCH", format!("repos/{repo}/issues/comments/{id}")),
            None => (
                "POST",
                format!("repos/{repo}/issues/{}/comments", self.req.pr),
            ),
        };
        let payload = serde_json::json!({ "body": self.req.body }).to_string();
        let out = self.call(
            &["api", "-X", method, &path, "--input", "-"],
            Some(&payload),
        );
        if out.code == 0 {
            let data: Value = serde_json::from_str(&out.stdout).unwrap_or(Value::Null);
            return match data.get("id").and_then(Value::as_u64) {
                Some(id) => Write::Done(OnPr {
                    id,
                    url: data
                        .get("html_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    body: self.req.body.to_string(),
                }),
                None => Write::Unclear,
            };
        }
        let status = http_status(&out.stderr);
        if edit.is_some() && matches!(status, Some(404 | 410)) {
            return Write::Refused(deleted(&self.req));
        }
        let refused = status.is_some_and(|s| (400..500).contains(&s) && s != 408);
        if refused || matches!(out.code, 4 | 126 | 127) {
            Write::Refused(explain(&self.req, &self.who, &out))
        } else {
            Write::Unclear
        }
    }
}

enum Write {
    Done(OnPr),
    Refused(Fail),
    Unclear,
}

// ---------------------------------------------------------------- deciding

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Create,
    Update(OnPr),
}

/// What to do with the newest card on the pull request, given what was last written and last shown.
fn next_step(
    req: &PostRequest,
    record: Option<&PostRecord>,
    newest: Option<&OnPr>,
) -> Result<Step, Fail> {
    let pending = record.and_then(|r| r.pending.as_ref());
    let Some(card) = newest else {
        if req.intent == PostIntent::Repost {
            return Ok(Step::Create);
        }
        if req.intent == PostIntent::Replace {
            return Err(deleted(req));
        }
        if pending.is_some_and(|p| p.comment_id.is_none()) {
            return Err(absent(req));
        }
        if req
            .seen
            .is_some_and(|s| s.comment_id.is_some() || !s.body.is_empty())
            || record.is_some_and(|r| r.comment_id.is_some())
        {
            return Err(deleted(req));
        }
        return Ok(Step::Create);
    };
    let hash = text_hash(&card.body);
    if req.intent == PostIntent::Replace {
        if req
            .conflict
            .is_some_and(|c| c.id == card.id && c.hash == hash)
        {
            return Ok(Step::Update(card.clone()));
        }
        return Err(Fail::whole(
            "card_edited",
            "The card changed again on GitHub. Review it before replacing it.",
        ));
    }
    let lost_here = pending.is_some_and(|p| {
        p.comment_id.is_none_or(|id| id == card.id) && matches_text(&p.hash, &card.body)
    });
    let written = record.is_some_and(|r| r.comment_id == Some(card.id));
    let shown = req.seen.filter(|s| s.comment_id == Some(card.id));
    // A client that still shows A must not overwrite B just because another process wrote B.
    let shown_matches =
        req.seen.is_none() || shown.is_some_and(|s| matches_text(&text_hash(&s.body), &card.body));
    // An unanswered creation has no id yet. Only its exact text proves it arrived unchanged.
    let recorded_matches = record.is_none_or(|r| written && matches_text(&r.hash, &card.body));
    if shown_matches && (lost_here || ((written || shown.is_some()) && recorded_matches)) {
        return Ok(Step::Update(card.clone()));
    }
    let lost_draft =
        pending.is_some_and(|p| !p.marker.is_empty() && p.marker == draft_id(&card.body));
    if written || shown.is_some() || lost_draft {
        return Err(Fail::whole(
            "card_edited",
            format!(
                "The card on PR #{} was edited on GitHub. Nothing was changed there.",
                req.pr
            ),
        ));
    }
    Err(Fail::whole(
        "card_exists",
        format!(
            "PR #{} already has a card from this login that was not shown here. Nothing was posted.",
            req.pr
        ),
    ))
}

fn absent(req: &PostRequest) -> Fail {
    Fail::whole(
        "post_absent",
        format!(
            "GitHub shows no card on PR #{}. An earlier post may not have arrived.",
            req.pr
        ),
    )
}

/// Where a write without an answer ended up.
enum Found {
    Card(OnPr),
    /// The comment still shows the exact revision seen before the write.
    OldText,
    Edited(OnPr),
    Gone,
    NotThere,
}

fn find_lost(p: &Pending, cards: &[OnPr], previous: Option<&str>) -> Found {
    if let Some(id) = p.comment_id {
        return match cards.iter().find(|c| c.id == id) {
            Some(c) if matches_text(&p.hash, &c.body) => Found::Card(c.clone()),
            Some(c) if previous.is_some_and(|hash| matches_text(hash, &c.body)) => Found::OldText,
            Some(c) => Found::Edited(c.clone()),
            None => Found::Gone,
        };
    }
    for card in cards.iter().rev() {
        if matches_text(&p.hash, &card.body) {
            return Found::Card(card.clone());
        }
        if !p.marker.is_empty() && p.marker == draft_id(&card.body) {
            return Found::Edited(card.clone());
        }
    }
    Found::NotThere
}

fn edited_after_post(card: OnPr) -> ApiError {
    let mut error = ApiError::new(
        "card_edited",
        "The card was edited on GitHub. Review it before replacing it.",
    );
    error.conflict = Some(Conflict {
        id: card.id,
        hash: text_hash(&card.body),
        url: card.url,
    });
    error
}

// ---------------------------------------------------------------- posting and checking

fn sent(card: OnPr, edit: bool) -> Sent {
    Sent {
        result: PostResult {
            action: if edit { "updated" } else { "created" }.into(),
            id: card.id,
            url: card.url,
        },
        body: card.body,
    }
}

/// Post the approved card or update the one already there. `save` is called before the write and after its
/// result, so a write in flight is on disk if the app stops. When it cannot be saved, nothing is sent.
pub fn post_card<R: CommandRunner>(
    run: &R,
    req: &PostRequest,
    book: &mut PostBook,
    save: &mut dyn FnMut(&PostBook) -> std::io::Result<()>,
) -> ApiResult<Sent> {
    let mut waiting = book.has_pending(req.repo, req.pr, req.login.filter(|l| !l.is_empty()));
    // With an unknown write open, a failed look cannot say that nothing was posted.
    let stop = |f: Fail, waiting: bool| {
        if waiting && f.is_silence() {
            unknown(req).plain()
        } else {
            f.stopped(waiting)
        }
    };
    let gh = Gh::open(run, *req).map_err(|f| stop(f, waiting))?;
    let key = PostBook::key(req.repo, req.pr, &gh.who);
    let before = book.records.get(&key).cloned();
    waiting = before.as_ref().is_some_and(|r| r.pending.is_some());
    gh.check_open().map_err(|f| stop(f, waiting))?;
    let cards = gh
        .cards(before.as_ref().and_then(|r| r.comment_id))
        .map_err(|f| stop(f, waiting))?;
    let step = next_step(req, before.as_ref(), cards.last()).map_err(|f| {
        let mut error = stop(f, waiting);
        if matches!(error.code.as_str(), "card_exists" | "card_edited") {
            error.conflict = cards.last().map(|c| Conflict {
                id: c.id,
                hash: text_hash(&c.body),
                url: c.url.clone(),
            });
        }
        error
    })?;
    // Switching logins must not bypass an earlier post or a write still in flight.
    if step == Step::Create
        && req.intent != PostIntent::Repost
        && book
            .records
            .keys()
            .any(|k| k.starts_with(&PostBook::prefix(req.repo, req.pr)))
    {
        return Err(Fail::whole("post_absent",
            format!("Another login may already have a card on PR #{}. Check the pull request before adding one.", req.pr)).plain());
    }

    let (edit, old_hash) = match &step {
        Step::Create => (None, String::new()),
        Step::Update(c) => (Some(c.id), text_hash(&c.body)),
    };
    let pending = Pending {
        hash: text_hash(req.body),
        marker: draft_id(req.body),
        comment_id: edit,
    };
    let done = |id: u64| PostRecord {
        comment_id: Some(id),
        hash: pending.hash.clone(),
        pending: None,
    };
    book.put(
        &key,
        Some(PostRecord {
            comment_id: edit,
            hash: old_hash,
            pending: Some(pending.clone()),
        }),
    );
    if save(book).is_err() {
        book.put(&key, before);
        return Err(book_failed().stopped(waiting));
    }

    match gh.write(edit) {
        Write::Done(card) => {
            book.put(&key, Some(done(card.id)));
            let _ = save(book); // the note on disk then stays, which only asks again
            Ok(sent(card, edit.is_some()))
        }
        Write::Refused(f) => {
            book.put(&key, before);
            let _ = save(book); // the note on disk then stays, which only asks again
            Err(stop(f, waiting))
        }
        Write::Unclear => {
            let mut last = None;
            for wait in LOOKS {
                std::thread::sleep(wait);
                let Ok(cards) = gh.cards(edit) else { continue };
                match find_lost(
                    &pending,
                    &cards,
                    book.records.get(&key).map(|r| r.hash.as_str()),
                ) {
                    Found::Card(card) => {
                        book.put(&key, Some(done(card.id)));
                        let _ = save(book); // the note on disk then stays, which only asks again
                        return Ok(sent(card, edit.is_some()));
                    }
                    Found::Edited(c) => return Err(edited_after_post(c)),
                    other => last = Some(other),
                }
            }
            // The pending record stays. A repeated edit does no harm, but a new comment may still arrive.
            Err(match last {
                Some(Found::OldText) => not_updated(req).plain(),
                Some(Found::Gone) => deleted(req).plain(),
                _ => unknown(req).plain(),
            })
        }
    }
}

fn not_updated(req: &PostRequest) -> Fail {
    Fail::whole(
        "not_updated",
        format!(
            "The card on PR #{} still shows its previous text. Check the pull request before retrying.",
            req.pr
        ),
    )
}

/// Look for a card whose post had no clear result. Only reads, whatever it finds.
pub fn check_card<R: CommandRunner>(
    run: &R,
    req: &PostRequest,
    book: &mut PostBook,
    save: &mut dyn FnMut(&PostBook) -> std::io::Result<()>,
) -> ApiResult<Sent> {
    let look = |f: Fail| {
        if f.is_silence() {
            unknown(req).plain()
        } else {
            f.plain()
        }
    };
    let gh = Gh::open(run, *req).map_err(look)?;
    let key = PostBook::key(req.repo, req.pr, &gh.who);
    let record = book.records.get(&key);
    let pending = record
        .and_then(|r| r.pending.clone())
        .unwrap_or_else(|| Pending {
            hash: text_hash(req.body),
            marker: draft_id(req.body),
            comment_id: None,
        });
    let cards = gh.cards(pending.comment_id).map_err(look)?;
    match find_lost(&pending, &cards, record.map(|r| r.hash.as_str())) {
        Found::Card(card) => {
            book.put(
                &key,
                Some(PostRecord {
                    comment_id: Some(card.id),
                    hash: pending.hash.clone(),
                    pending: None,
                }),
            );
            let _ = save(book); // the note on disk then stays, which only asks again
            if pending.hash != text_hash(req.body) {
                return Err(ApiError::new(
                    "not_updated",
                    "An earlier card was posted. Approve again to send your current draft.",
                ));
            }
            Ok(sent(card, pending.comment_id.is_some()))
        }
        Found::Edited(c) => Err(edited_after_post(c)),
        Found::OldText => Err(not_updated(req).plain()),
        Found::Gone => Err(deleted(req).plain()),
        Found::NotThere => Err(absent(req).plain()),
    }
}

/// Where the [`PostBook`] is kept.
fn book_path() -> PathBuf {
    awaito_data_dir().join("posts.json")
}

/// The CLI and desktop share one lock. Lock a stable sibling because saving replaces the book itself.
fn lock_book(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = File::options()
        .create(true)
        .append(true)
        .read(true)
        .open(path.with_extension("lock"))?;
    file.lock()?;
    Ok(file)
}

/// Pin the terminal review to the same login and card revision through approval.
/// The book is replaced atomically. Never hold its write lock while waiting for input.
pub fn terminal_review(req: &PostRequest) -> ApiResult<(String, SeenCard)> {
    let book = PostBook::load(&book_path()).map_err(|_| book_failed().plain())?;
    let client = client_for(req).map_err(Fail::plain)?;
    review_revision(client.runner(), req, &book)
}

fn review_revision<R: CommandRunner>(
    run: &R,
    req: &PostRequest,
    book: &PostBook,
) -> ApiResult<(String, SeenCard)> {
    let gh = Gh::open(run, *req).map_err(Fail::plain)?;
    let key = PostBook::key(req.repo, req.pr, &gh.who);
    // No locally known comment means no consent to replace an existing one.
    let mut seen = SeenCard::default();
    if let Some(record) = book.records.get(&key) {
        let cards = gh.cards(record.comment_id).map_err(Fail::plain)?;
        if let Some(card) = cards.last() {
            seen.comment_id = Some(card.id);
            seen.body.clone_from(&card.body);
        }
    }
    Ok((gh.who, seen))
}

/// [`post_card`] as `req.login`, with its token read from gh now and not from the short memory cache.
pub fn post_card_as_login(req: &PostRequest) -> ApiResult<Sent> {
    let path = book_path();
    let _lock = lock_book(&path).map_err(|_| book_failed().plain())?;
    let mut book = PostBook::load(&path).map_err(|_| book_failed().stopped(false))?;
    let gh =
        client_for(req).map_err(|f| f.stopped(book.has_pending(req.repo, req.pr, req.login)))?;
    post_card(gh.runner(), req, &mut book, &mut |b| b.save(&path))
}

/// [`check_card`] as `req.login`.
pub fn check_card_as_login(req: &PostRequest) -> ApiResult<Sent> {
    let path = book_path();
    let _lock = lock_book(&path).map_err(|_| book_failed().plain())?;
    let mut book = PostBook::load(&path).map_err(|_| book_failed().plain())?;
    let gh = client_for(req).map_err(Fail::plain)?;
    check_card(gh.runner(), req, &mut book, &mut |b| b.save(&path))
}

fn client_for(req: &PostRequest) -> Result<GhClient, Fail> {
    let system = GhClient::system();
    if !system.gh_available() {
        return Err(no_gh());
    }
    // Pin one account across all reads and the write, even if gh's active login changes.
    let login = req.login.filter(|l| !l.is_empty());
    fresh_token(login)
        .map(|t| t.client())
        .map_err(|_| signed_out(login.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    const REPO: &str = "acme/storefront";
    const LOST: &str = "error connecting to api.github.com";

    /// A small GitHub: comments, a pull request state, and ways to break.
    #[derive(Default)]
    struct Hub {
        actor: Option<String>,
        cards: Vec<(u64, String, String)>,
        next_id: u64,
        state: String,
        /// Every write that was tried, in order.
        tries: Vec<String>,
        no_gh: bool,
        /// The comment list fails.
        blind: bool,
        /// The comment list exits 0 with something that is no list.
        garbled: bool,
        /// The comment list ends in its second page.
        cut: bool,
        /// Every call fails with this code and text.
        all_fail: Option<(i32, String)>,
        /// The next write fails with this text and is not taken.
        refuse: Option<String>,
        /// The next write is taken and then the answer is lost. True also breaks the list.
        lose: Option<bool>,
        /// The next write is lost on the way.
        drop_write: bool,
    }

    struct Fake(RefCell<Hub>);

    impl CommandRunner for Fake {
        fn run(&self, args: &[String], _cwd: Option<&Path>, input: Option<&str>) -> CmdOutput {
            let mut h = self.0.borrow_mut();
            let fail = |code: i32, t: &str| CmdOutput::new(code, "", t);
            if let Some((code, t)) = &h.all_fail {
                return fail(*code, t);
            }
            if args[1] == "pr" {
                return CmdOutput::new(0, format!("{{\"state\":\"{}\"}}", h.state), "");
            }
            if args[2] == "user" {
                return CmdOutput::new(0, h.actor.as_deref().unwrap_or("octodev"), "");
            }
            if args[2] != "-X" {
                if h.blind {
                    return fail(1, LOST);
                }
                if h.garbled {
                    return CmdOutput::new(0, "<html>", "");
                }
                if h.cut {
                    return CmdOutput::new(0, "[][{\"id\":1,", "");
                }
                let list: Vec<Value> = h.cards.iter().map(|(id, who, body)| {
                    serde_json::json!({ "id": id, "body": body, "user": { "login": who }, "html_url": format!("u{id}") })
                }).collect();
                return CmdOutput::new(0, Value::from(list).to_string(), "");
            }
            h.tries.push(args[3].clone());
            if let Some(t) = h.refuse.take() {
                return fail(1, &t);
            }
            if std::mem::take(&mut h.drop_write) {
                return fail(124, "gh: timed out after 30s");
            }
            let body = serde_json::from_str::<Value>(input.unwrap()).unwrap()["body"]
                .as_str()
                .unwrap()
                .to_string();
            let id = if args[3] == "POST" {
                h.next_id += 1;
                let id = h.next_id;
                let actor = h.actor.clone().unwrap_or_else(|| "octodev".into());
                h.cards.push((id, actor, body));
                id
            } else {
                let id: u64 = args[4].rsplit('/').next().unwrap().parse().unwrap();
                match h.cards.iter_mut().find(|c| c.0 == id) {
                    Some(c) => c.2 = body,
                    None => return fail(1, "gh: Not Found (HTTP 404)"),
                }
                id
            };
            if let Some(blind) = h.lose.take() {
                h.blind = blind;
                return fail(1, "unexpected EOF");
            }
            CmdOutput::new(0, format!("{{\"id\":{id},\"html_url\":\"u{id}\"}}"), "")
        }

        fn which(&self, _program: &str) -> Option<PathBuf> {
            (!self.0.borrow().no_gh).then(|| PathBuf::from("/bin/gh"))
        }
    }

    fn hub() -> Fake {
        Fake(RefCell::new(Hub {
            state: "OPEN".into(),
            next_id: 8999,
            ..Hub::default()
        }))
    }

    fn card(text: &str) -> String {
        format!(
            "<!-- awaito:handoff-card v=1 sha=a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0 posted_at=2026-12-04T15:00:00Z -->\n\
             <!-- awaito:banner:start -->\n> Proof is fresh\n<!-- awaito:banner:end -->\n\n{text}\n\n\
             **Evidence age:** <!-- awaito:age:start -->Fresh<!-- awaito:age:end -->\n"
        )
    }

    fn req<'a>(body: &'a str, intent: PostIntent) -> PostRequest<'a> {
        PostRequest {
            repo: REPO,
            pr: 42,
            body,
            login: Some("octodev"),
            seen: None,
            intent,
            conflict: None,
        }
    }

    fn send(gh: &Fake, book: &mut PostBook, body: &str, intent: PostIntent) -> ApiResult<Sent> {
        post_card(gh, &req(body, intent), book, &mut |_| Ok(()))
    }

    fn approve(gh: &Fake, book: &mut PostBook, body: &str) -> ApiResult<Sent> {
        send(gh, book, body, PostIntent::Approve)
    }

    fn check(gh: &Fake, book: &mut PostBook, body: &str) -> ApiResult<Sent> {
        check_card(gh, &req(body, PostIntent::Approve), book, &mut |_| Ok(()))
    }

    fn code(r: ApiResult<Sent>) -> String {
        r.unwrap_err().code
    }

    fn tries(gh: &Fake) -> String {
        gh.0.borrow().tries.join(" ")
    }

    #[test]
    fn posts_once_then_updates_in_place() {
        let (gh, mut book) = (hub(), PostBook::default());
        let first = approve(&gh, &mut book, &card("one")).unwrap();
        assert_eq!(first.result.action, "created");
        let second = approve(&gh, &mut book, &card("two")).unwrap();
        assert_eq!(
            (second.result.action.as_str(), second.result.id),
            ("updated", first.result.id)
        );
        assert_eq!(tries(&gh), "POST PATCH");
    }

    #[test]
    fn a_failed_lookup_never_posts() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        gh.0.borrow_mut().blind = true;
        let e = approve(&gh, &mut book, &card("two")).unwrap_err();
        assert_eq!(e.code, "offline");
        assert!(e.message.contains("Nothing was posted"));
        assert_eq!(tries(&gh), "POST");
        // The same with nothing known about the pull request, and with an answer that is no list.
        assert_eq!(
            code(approve(&gh, &mut PostBook::default(), &card("two"))),
            "offline"
        );
        gh.0.borrow_mut().blind = false;
        gh.0.borrow_mut().garbled = true;
        assert_eq!(
            code(approve(&gh, &mut PostBook::default(), &card("two"))),
            "gh_failed"
        );
        assert_eq!(tries(&gh), "POST");
    }

    #[test]
    fn a_lost_answer_is_found_by_reading_the_comments() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().lose = Some(false);
        let s = approve(&gh, &mut book, &card("one")).unwrap();
        assert_eq!((s.result.action.as_str(), s.result.id), ("created", 9000));
        gh.0.borrow_mut().lose = Some(false);
        let s = approve(&gh, &mut book, &card("two")).unwrap();
        assert_eq!(s.result.action, "updated");
        assert_eq!(tries(&gh), "POST PATCH");
        assert_eq!(gh.0.borrow().cards.len(), 1);
    }

    #[test]
    fn an_unknown_post_is_never_repeated_even_after_a_restart() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().lose = Some(true);
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        let text = serde_json::to_string(&book).unwrap();
        assert!(
            !text.contains("Proof is fresh"),
            "the book holds no card text"
        );
        let mut book: PostBook = serde_json::from_str(&text).unwrap();
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        assert_eq!(code(check(&gh, &mut book, &card("one"))), "post_unknown");
        gh.0.borrow_mut().blind = false;
        assert_eq!(check(&gh, &mut book, &card("one")).unwrap().result.id, 9000);
        assert_eq!(tries(&gh), "POST");
        approve(&gh, &mut book, &card("two")).unwrap();
        assert_eq!(tries(&gh), "POST PATCH");
    }

    #[test]
    fn the_write_is_on_record_before_it_is_sent() {
        let (gh, mut book) = (hub(), PostBook::default());
        let mut pending = Vec::new();
        post_card(
            &gh,
            &req(&card("one"), PostIntent::Approve),
            &mut book,
            &mut |b| {
                pending.push((
                    b.has_pending(REPO, 42, Some("octodev")),
                    gh.0.borrow().tries.len(),
                ));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(pending, [(true, 0), (false, 1)]);
    }

    #[test]
    fn nothing_is_sent_when_the_write_cannot_be_recorded() {
        let (gh, mut book) = (hub(), PostBook::default());
        let one = card("one");
        let r = req(&one, PostIntent::Approve);
        let e = post_card(&gh, &r, &mut book, &mut |_| {
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert_eq!(e.code, "io");
        assert!(e.message.ends_with("Nothing was posted."));
        assert_eq!(tries(&gh), "");
        assert_eq!(book, PostBook::default());
    }

    #[test]
    fn mismatched_actor_cannot_create_or_replace_a_comment() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().actor = Some("different".into());
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "wrong_login");
        assert_eq!(tries(&gh), "");
        gh.0.borrow_mut().actor = Some("OctoDev".into());
        approve(&gh, &mut book, &card("one")).unwrap();
        gh.0.borrow_mut().actor = Some("different".into());
        assert_eq!(code(approve(&gh, &mut book, &card("two"))), "wrong_login");
        assert_eq!(code(check(&gh, &mut book, &card("two"))), "wrong_login");
        assert_eq!(tries(&gh), "POST");
    }

    #[test]
    fn another_login_does_not_post_over_an_unknown_post() {
        let (gh, mut book) = (hub(), PostBook::default());
        let one = card("one");
        let hubot = PostRequest {
            login: Some("hubot"),
            ..req(&one, PostIntent::Approve)
        };
        gh.0.borrow_mut().drop_write = true;
        assert_eq!(code(approve(&gh, &mut book, &one)), "post_unknown");
        gh.0.borrow_mut().actor = Some("hubot".into());
        assert_eq!(
            code(post_card(&gh, &hubot, &mut book, &mut |_| Ok(()))),
            "post_absent"
        );
        assert_eq!(tries(&gh), "POST");
    }

    #[test]
    fn changed_login_or_draft_cannot_claim_a_previous_post() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().lose = Some(true);
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        gh.0.borrow_mut().blind = false;
        assert_eq!(code(check(&gh, &mut book, &card("two"))), "not_updated");
        let two = card("two");
        let other = PostRequest {
            login: Some("other"),
            ..req(&two, PostIntent::Approve)
        };
        gh.0.borrow_mut().actor = Some("other".into());
        assert_eq!(
            code(post_card(&gh, &other, &mut book, &mut |_| Ok(()))),
            "post_absent"
        );
        assert_eq!(tries(&gh), "POST");
    }

    #[test]
    fn a_list_cut_short_is_not_read_as_no_card() {
        let gh = hub();
        gh.0.borrow_mut().cut = true;
        assert_eq!(
            code(approve(&gh, &mut PostBook::default(), &card("one"))),
            "gh_failed"
        );
        assert_eq!(tries(&gh), "");
    }

    #[test]
    fn a_post_that_never_arrived_needs_an_explicit_new_comment() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().drop_write = true;
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        assert_eq!(code(check(&gh, &mut book, &card("one"))), "post_absent");
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_absent");
        assert_eq!(tries(&gh), "POST");
        send(&gh, &mut book, &card("one"), PostIntent::Repost).unwrap();
        assert_eq!(tries(&gh), "POST POST");
    }

    #[test]
    fn a_late_card_is_updated_instead_of_posted_again() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().drop_write = true;
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        gh.0.borrow_mut()
            .cards
            .push((9100, "octodev".into(), card("one")));
        let s = send(&gh, &mut book, &card("one"), PostIntent::Repost).unwrap();
        assert_eq!(s.result.id, 9100);
        assert_eq!(tries(&gh), "POST PATCH");
    }

    #[test]
    fn an_update_that_never_arrived_can_be_approved_again() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        gh.0.borrow_mut().drop_write = true;
        assert_eq!(code(approve(&gh, &mut book, &card("two"))), "not_updated");
        assert_eq!(code(check(&gh, &mut book, &card("two"))), "not_updated");
        approve(&gh, &mut book, &card("two")).unwrap();
        assert_eq!(tries(&gh), "POST PATCH PATCH");
    }

    #[test]
    fn an_edit_on_github_is_kept_until_replaced() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        gh.0.borrow_mut().cards[0].2 += "\nA note added on GitHub";
        assert_eq!(code(approve(&gh, &mut book, &card("two"))), "card_edited");
        assert!(gh.0.borrow().cards[0].2.contains("A note added"));
        // What the window last read already holds the edit, but the app did not write it.
        let seen = SeenCard {
            comment_id: Some(9000),
            body: gh.0.borrow().cards[0].2.clone(),
        };
        let two = card("two");
        let r = PostRequest {
            seen: Some(&seen),
            ..req(&two, PostIntent::Approve)
        };
        assert_eq!(
            code(post_card(&gh, &r, &mut book, &mut |_| Ok(()))),
            "card_edited"
        );
        let error = approve(&gh, &mut book, &two).unwrap_err();
        let replace = PostRequest {
            conflict: Some(error.conflict.as_ref().unwrap()),
            ..req(&two, PostIntent::Replace)
        };
        post_card(&gh, &replace, &mut book, &mut |_| Ok(())).unwrap();
        assert_eq!(tries(&gh), "POST PATCH");
    }

    #[test]
    fn removing_the_marker_and_replacing_a_different_revision_both_require_review() {
        let (gh, mut book) = (hub(), PostBook::default());
        let one = card("one");
        approve(&gh, &mut book, &one).unwrap();
        gh.0.borrow_mut().cards[0].2 = "a note with no marker".into();
        let e = approve(&gh, &mut book, &one).unwrap_err();
        assert_eq!(e.code, "card_edited");
        let r = PostRequest {
            conflict: Some(e.conflict.as_ref().unwrap()),
            ..req(&one, PostIntent::Replace)
        };
        gh.0.borrow_mut().cards[0].2 += " edited again";
        assert_eq!(
            code(post_card(&gh, &r, &mut book, &mut |_| Ok(()))),
            "card_edited"
        );
        gh.0.borrow_mut()
            .cards
            .push((9100, "octodev".into(), card("new")));
        let e = post_card(&gh, &r, &mut book, &mut |_| Ok(())).unwrap_err();
        assert_eq!(e.conflict.unwrap().id, 9100);
        gh.0.borrow_mut().cards.clear();
        assert_eq!(
            code(post_card(&gh, &r, &mut book, &mut |_| Ok(()))),
            "card_deleted"
        );
        assert_eq!(tries(&gh), "POST");
    }

    #[test]
    fn another_writer_cannot_enter_while_the_book_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("posts.json");
        let lock = lock_book(&path).unwrap();
        PostBook::default().save(&path).unwrap();
        let second = File::options()
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        assert!(matches!(
            second.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        second.try_lock().unwrap();
    }

    #[test]
    fn terminal_review_rejects_a_new_comment_or_edit_during_approval() {
        let (gh, mut book) = (hub(), PostBook::default());
        let draft = card("terminal");
        let req = req(&draft, PostIntent::Approve);
        for revision in ["first", "second"] {
            let (actor, seen) = review_revision(&gh, &req, &book).unwrap();
            assert_eq!(actor, "octodev");
            assert_eq!(seen.comment_id.is_some(), revision == "second");
            let newer = approve(&gh, &mut book, &card(revision)).unwrap();
            let stale = PostRequest {
                login: Some(&actor),
                seen: Some(&seen),
                ..req
            };
            let e = post_card(&gh, &stale, &mut book, &mut |_| Ok(())).unwrap_err();
            assert_eq!(e.conflict.unwrap().id, newer.result.id);
            assert_eq!(gh.0.borrow().cards[0].2, newer.body);
        }
        assert_eq!(tries(&gh), "POST PATCH");
        gh.0.borrow_mut().blind = true;
        assert!(review_revision(&gh, &req, &book).is_err());
    }

    #[test]
    fn an_empty_desktop_snapshot_cannot_approve_a_newer_cli_comment() {
        let (gh, mut book) = (hub(), PostBook::default());
        let empty = SeenCard::default();
        let old = card("old draft");
        let desktop = PostRequest {
            seen: Some(&empty),
            ..req(&old, PostIntent::Approve)
        };
        let first = approve(&gh, &mut book, &card("newer CLI comment")).unwrap();
        let e = post_card(&gh, &desktop, &mut book, &mut |_| Ok(())).unwrap_err();
        assert_eq!(e.conflict.unwrap().id, first.result.id);
        assert_eq!(tries(&gh), "POST");
        assert_eq!(gh.0.borrow().cards[0].2, first.body);
        let (other, mut fresh) = (hub(), PostBook::default());
        post_card(&other, &desktop, &mut fresh, &mut |_| Ok(())).unwrap();
        assert_eq!(tries(&other), "POST");
    }

    #[test]
    fn reloading_an_edited_uncertain_creation_is_not_replacement_consent() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().lose = Some(true);
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        gh.0.borrow_mut().blind = false;
        gh.0.borrow_mut().cards[0].2 += "manual edit";
        let mut reopened: PostBook =
            serde_json::from_value(serde_json::to_value(book).unwrap()).unwrap();
        let seen = SeenCard {
            comment_id: Some(9000),
            body: gh.0.borrow().cards[0].2.clone(),
        };
        let new = card("new draft");
        let r = PostRequest {
            seen: Some(&seen),
            ..req(&new, PostIntent::Approve)
        };
        let e = post_card(&gh, &r, &mut reopened, &mut |_| Ok(())).unwrap_err();
        assert_eq!(e.code, "card_edited");
        assert_eq!(tries(&gh), "POST");
        assert_eq!(gh.0.borrow().cards[0].2, seen.body);
    }

    #[test]
    fn an_edit_after_an_uncertain_update_is_not_a_rejected_update() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        let two = card("two");
        gh.0.borrow_mut().lose = Some(true);
        assert_eq!(code(approve(&gh, &mut book, &two)), "post_unknown");
        gh.0.borrow_mut().blind = false;
        gh.0.borrow_mut().cards[0].2 += "manual edit";
        let e = check(&gh, &mut book, &two).unwrap_err();
        assert_eq!(e.code, "card_edited");
        assert_eq!(e.conflict.unwrap().id, 9000);
        assert_eq!(tries(&gh), "POST PATCH");
    }

    #[test]
    fn a_newer_cli_post_does_not_release_a_stale_desktop_approval() {
        let (gh, mut book) = (hub(), PostBook::default());
        let first = approve(&gh, &mut book, &card("one")).unwrap();
        let seen = SeenCard {
            comment_id: Some(first.result.id),
            body: first.body,
        };
        approve(&gh, &mut book, &card("two")).unwrap();
        let three = card("three");
        let request = PostRequest {
            seen: Some(&seen),
            ..req(&three, PostIntent::Approve)
        };
        assert_eq!(
            code(post_card(&gh, &request, &mut book, &mut |_| Ok(()))),
            "card_edited"
        );
        assert_eq!(tries(&gh), "POST PATCH");
    }

    #[test]
    fn a_note_inside_workflow_markers_is_an_edit() {
        let original = card("one");
        let hash = text_hash(&original);
        let stale = awaito_card::mark_card_stale(&original, "b123456", None, None).0;
        assert!(matches_text(&hash, &stale));
        for body in [original, stale] {
            for part in ["banner", "age"] {
                let end = format!("<!-- awaito:{part}:end -->");
                assert!(!matches_text(
                    &hash,
                    &body.replace(&end, &format!("note{end}"))
                ));
            }
        }
    }

    #[test]
    fn a_lost_post_edited_before_recovery_is_a_conflict() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().lose = Some(true);
        let one = card("one");
        assert_eq!(code(approve(&gh, &mut book, &one)), "post_unknown");
        gh.0.borrow_mut().blind = false;
        gh.0.borrow_mut().cards[0].2 += "manual edit";
        let e = check(&gh, &mut book, &one).unwrap_err();
        assert_eq!(e.code, "card_edited");
        assert_eq!(e.conflict.unwrap().id, 9000);
        assert_eq!(tries(&gh), "POST");
    }

    #[test]
    fn the_stale_workflow_is_not_an_edit() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        let head = "f0e1d2c3b4a5968778695a4b3c2d1e0f9e8d7c6b";
        let posted = gh.0.borrow().cards[0].2.clone();
        let (stale, changed) =
            awaito_card::mark_card_stale(&posted, head, Some(2), Some("2026-12-05"));
        assert!(changed && stale != posted);
        gh.0.borrow_mut().cards[0].2 = stale.replace('\n', "\r\n");
        assert_eq!(
            approve(&gh, &mut book, &card("two")).unwrap().result.action,
            "updated"
        );
        gh.0.borrow_mut().cards[0].2 = card("two").replace("two", "2");
        assert_eq!(code(approve(&gh, &mut book, &card("three"))), "card_edited");
    }

    #[test]
    fn a_deleted_card_comes_back_only_on_request() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        gh.0.borrow_mut().cards.clear();
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "card_deleted");
        assert_eq!(
            code(send(&gh, &mut book, &card("one"), PostIntent::Replace)),
            "card_deleted"
        );
        assert_eq!(tries(&gh), "POST");
        let s = send(&gh, &mut book, &card("one"), PostIntent::Repost).unwrap();
        assert_eq!(s.result.action, "created");
        assert_eq!(tries(&gh), "POST POST");
    }

    #[test]
    fn a_card_deleted_during_the_update_is_reported() {
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        gh.0.borrow_mut().refuse = Some("gh: Not Found (HTTP 404)".into());
        assert_eq!(code(approve(&gh, &mut book, &card("two"))), "card_deleted");
    }

    #[test]
    fn a_card_from_elsewhere_is_shown_before_it_is_replaced() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().cards = vec![
            (1, "octodev".into(), card("mine")),
            (2, "stranger".into(), card("theirs")),
        ];
        assert_eq!(code(approve(&gh, &mut book, &card("new"))), "card_exists");
        let seen = SeenCard {
            comment_id: Some(1),
            body: card("mine"),
        };
        let new = card("new");
        let r = PostRequest {
            seen: Some(&seen),
            ..req(&new, PostIntent::Approve)
        };
        assert_eq!(
            post_card(&gh, &r, &mut book, &mut |_| Ok(()))
                .unwrap()
                .result
                .id,
            1
        );
        assert_eq!(tries(&gh), "PATCH");
    }

    #[test]
    fn closed_and_merged_pull_requests_get_no_card() {
        for (state, want) in [("CLOSED", "pr_closed"), ("MERGED", "pr_merged")] {
            let (gh, mut book) = (hub(), PostBook::default());
            gh.0.borrow_mut().state = state.into();
            assert_eq!(code(approve(&gh, &mut book, &card("one"))), want);
            assert_eq!(tries(&gh), "");
            assert_eq!(
                code(send(&gh, &mut book, &card("one"), PostIntent::Repost)),
                want
            );
            assert_eq!(tries(&gh), "");
        }
    }

    #[test]
    fn each_failure_has_its_code_and_no_raw_text() {
        let every = [
            (4, "please run:  gh auth login", "no_login"),
            (1, "gh: Bad credentials (HTTP 401)", "no_login"),
            (1, "gh: API rate limit exceeded (HTTP 403)", "rate_limited"),
            (1, "gh: Server Error (HTTP 502)", "gh_failed"),
            (127, "gh: not found", "no_gh"),
            (1, LOST, "offline"),
            (124, "gh: timed out after 30s", "offline"),
        ];
        for (exit, text, want) in every {
            let gh = hub();
            gh.0.borrow_mut().all_fail = Some((exit, text.into()));
            let e = approve(&gh, &mut PostBook::default(), &card("one")).unwrap_err();
            assert_eq!(e.code, want, "{text}");
            assert!(!e.message.contains("HTTP") && !e.message.contains("timed out"));
            assert!(e.message.ends_with("Nothing was posted."), "{}", e.message);
        }
        let gh = hub();
        gh.0.borrow_mut().no_gh = true;
        assert_eq!(
            code(approve(&gh, &mut PostBook::default(), &card("one"))),
            "no_gh"
        );
    }

    #[test]
    fn a_refused_write_names_the_login_and_leaves_no_record() {
        for (text, want, part) in [
            (
                "gh: Resource not accessible (HTTP 403)",
                "no_permission",
                "@octodev can't comment on acme/storefront",
            ),
            ("gh: issue is locked (HTTP 403)", "no_permission", "locked"),
            (
                "gh: Validation Failed (HTTP 422)",
                "gh_failed",
                "did not accept",
            ),
        ] {
            let (gh, mut book) = (hub(), PostBook::default());
            gh.0.borrow_mut().refuse = Some(text.into());
            let e = approve(&gh, &mut book, &card("one")).unwrap_err();
            assert_eq!(e.code, want);
            assert!(e.message.contains(part), "{}", e.message);
            assert_eq!(book, PostBook::default());
            approve(&gh, &mut book, &card("one")).unwrap();
            assert_eq!(gh.0.borrow().cards.len(), 1);
        }
    }

    #[test]
    fn a_refused_repost_keeps_the_older_unknown_write() {
        let (gh, mut book) = (hub(), PostBook::default());
        gh.0.borrow_mut().drop_write = true;
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_unknown");
        gh.0.borrow_mut().refuse = Some("gh: Forbidden (HTTP 403)".into());
        let e = send(&gh, &mut book, &card("one"), PostIntent::Repost).unwrap_err();
        assert!(e.message.ends_with("Nothing new was posted."));
        assert_eq!(code(approve(&gh, &mut book, &card("one"))), "post_absent");
    }

    #[test]
    fn the_book_survives_a_save_and_a_broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/posts.json");
        let (gh, mut book) = (hub(), PostBook::default());
        approve(&gh, &mut book, &card("one")).unwrap();
        book.save(&path).unwrap();
        assert_eq!(PostBook::load(&path).unwrap(), book);
        std::fs::write(&path, "{").unwrap();
        assert!(PostBook::load(&path).is_err());
        assert_eq!(
            PostBook::load(&dir.path().join("none.json")).unwrap(),
            PostBook::default()
        );
    }
}
