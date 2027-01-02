//! Evidence collector and the four evidence states (product Rules 1, 2, 10 and 11).
//!
//! Rust port of `cli/awaito_cli/evidence.py`, with every diff-review fix: the quote-aware shell splitter,
//! heredoc and inline-code stripping, masked exit codes, overlapping runs, HEAD drift through
//! `git diff --quiet <sha>..HEAD --`, and CI passes on a dirty tree counted as unverified.
//!
//! Inputs: the local agent session (`awaito_sessions`), git, and the PR as `gh` sees it (`awaito_card`).
//! Output: [`HandoffEvidence`], where every check sits in exactly one bucket:
//!
//! - ran:        seen in the session with a known exit code, after the last code change
//! - unverified: ran before the last code change, has no exit code, or its exit code was hidden
//! - not_run:    expected for this repo with no run seen locally or in CI
//! - agent_says: the agent's own claims, never counted as proof
//!
//! Nothing is inferred: a check that did not run is never reported as run.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use awaito_card::types::{
    CiCheck, DeployLink, ExpectedCheck as CardExpectedCheck, HandoffCardData, PrInfo, RanCheck, UnverifiedCheck,
};
use awaito_card::util::{one_line, py_splitlines};
use awaito_sessions::{CommandRun, CommandStatus, SessionRecord, redact_text, sessions::ts_value};
use regex::Regex;
use serde::{Deserialize, Serialize};

pub const GIT_TIMEOUT: Duration = Duration::from_secs(20);
pub const DIRTY_MTIME_SCAN_MAX: usize = 3000;
pub const CLAIMS_ON_CARD: usize = 6;

/// Display label per check kind.
pub fn kind_label(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "test" => "Tests",
        "lint" => "Lint",
        "typecheck" => "Typecheck",
        "build" => "Build",
        "e2e" => "E2E tests",
        "format" => "Format check",
        "check" => "Checks",
        "verify" => "Verify",
        "preview" => "Preview deploy",
        _ => return None,
    })
}

// ---------------------------------------------------------------- data

/// What git says about the working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitInfo {
    pub is_repo: bool,
    pub repo_root: Option<String>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub short_sha: Option<String>,
    pub base_branch: Option<String>,
    pub base_ref: Option<String>,
    pub upstream: Option<String>,
    /// None when there is no upstream.
    pub ahead_of_upstream: Option<i64>,
    pub changed_files: Vec<String>,
    pub dirty_files: Vec<String>,
    pub commit_subjects: Vec<String>,
    pub commits_since_base: i64,
    pub latest_dirty_mtime_iso: Option<String>,
    pub latest_dirty_file: Option<String>,
}

/// A check this repo expects (package script, CI job, Python/Rust/Go/Make tooling, preview deploy).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExpectedCheck {
    pub name: String,
    pub kind: String,
    pub source: String,
    /// Python-syntax regexes matched against one command segment (lookaheads are emulated).
    pub patterns: Vec<String>,
    /// CI job names that run this check.
    pub ci_names: Vec<String>,
    /// The command a developer would type, e.g. "npm run lint".
    pub hint: Option<String>,
}

impl ExpectedCheck {
    pub fn new(name: impl Into<String>, kind: impl Into<String>, source: impl Into<String>) -> Self {
        ExpectedCheck { name: name.into(), kind: kind.into(), source: source.into(), ..Default::default() }
    }

    pub fn matches(&self, segment: &str) -> bool {
        self.patterns.iter().any(|p| py_search(p, segment))
    }
}

/// One line of the card, in one of the buckets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckEntry {
    pub name: String,
    pub kind: Option<String>,
    /// Redacted, one line.
    pub command: Option<String>,
    pub exit_code: Option<i64>,
    /// passed | failed | unknown | ci-pass | ci-fail | ci-pending
    pub status: Option<String>,
    pub at: Option<String>,
    /// "CI: pass" | "CI: fail" | "CI: pending" | "local only"
    pub ci: Option<String>,
    pub reason: Option<String>,
    /// local | ci | expected | git
    pub origin: String,
    pub runs: u32,
    pub source: Option<String>,
    /// A command that runs this check again on its own (the `cd` and variables before it, the check, no
    /// pipes), redacted. None when it cannot run alone, e.g. a loop body.
    pub rerun: Option<String>,
}

impl Default for CheckEntry {
    fn default() -> Self {
        CheckEntry {
            name: String::new(),
            kind: None,
            command: None,
            exit_code: None,
            status: None,
            at: None,
            ci: None,
            reason: None,
            origin: "local".into(),
            runs: 1,
            source: None,
            rerun: None,
        }
    }
}

/// Everything the card is drafted from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffEvidence {
    pub generated_at: String,
    pub state: String,
    pub state_detail: Option<String>,
    pub what_changed: Vec<String>,
    pub git: GitInfo,
    pub pr: Option<PrInfo>,
    pub deploys: Vec<DeployLink>,
    pub ran: Vec<CheckEntry>,
    pub unverified: Vec<CheckEntry>,
    pub not_run: Vec<CheckEntry>,
    pub agent_says: Vec<String>,
    pub still_open: Vec<String>,
    pub waiting_on: String,
    pub expected_result_date: String,
    pub next_person: String,
    pub evidence_age: String,
    pub effective_last_edit_at: Option<String>,
    pub last_edit_source: Option<String>,
    pub session_agent: Option<String>,
    pub session_id: Option<String>,
    pub session_path: Option<String>,
    pub expected: Vec<ExpectedCheck>,
    /// The session only read: no edits, no changed files since it started, no command that writes, no
    /// check run and no PR. Its repo's checks are not listed as Not run, since nothing changed for them
    /// to check.
    pub read_only: bool,
}

impl HandoffEvidence {
    /// The card renderer's input, built straight from the evidence.
    pub fn to_card_data(&self) -> HandoffCardData {
        let s = |o: &Option<String>| o.clone().unwrap_or_default();
        HandoffCardData {
            state: self.state.clone(),
            state_detail: s(&self.state_detail),
            what_changed: self.what_changed.clone(),
            files_changed: self.git.changed_files.clone(),
            commit_sha: s(&self.git.head_sha),
            short_sha: s(&self.git.short_sha),
            branch: s(&self.git.branch),
            pr: self.pr.clone(),
            deploys: self.deploys.clone(),
            ran: self
                .ran
                .iter()
                .map(|e| RanCheck {
                    label: e.name.clone(),
                    command: s(&e.command),
                    exit_code: e.exit_code,
                    status: s(&e.status),
                    timestamp: s(&e.at),
                    ci_status: s(&e.ci),
                    run_count: e.runs,
                    rerun: s(&e.rerun),
                    origin: e.origin.clone(),
                })
                .collect(),
            not_run: self
                .not_run
                .iter()
                .map(|e| CardExpectedCheck {
                    label: e.name.clone(),
                    source: s(&e.source),
                    kind: s(&e.kind),
                    command: s(&e.command),
                    reason: s(&e.reason),
                })
                .collect(),
            unverified: self
                .unverified
                .iter()
                .map(|e| UnverifiedCheck {
                    label: e.name.clone(),
                    command: s(&e.command),
                    exit_code: e.exit_code,
                    status: s(&e.status),
                    reason: s(&e.reason),
                    timestamp: s(&e.at),
                    origin: e.origin.clone(),
                    ci_status: s(&e.ci),
                    run_count: e.runs,
                    rerun: s(&e.rerun),
                })
                .collect(),
            agent_says: self.agent_says.clone(),
            still_open: self.still_open.clone(),
            waiting_on: self.waiting_on.clone(),
            expected_result_date: self.expected_result_date.clone(),
            next_person: self.next_person.clone(),
            evidence_age: self.evidence_age.clone(),
            agent_name: s(&self.session_agent),
            drafted_at: self.generated_at.clone(),
        }
    }
}

// ---------------------------------------------------------------- small helpers

fn nonempty(o: &Option<String>) -> Option<&str> {
    o.as_deref().filter(|s| !s.is_empty())
}

/// Epoch seconds of an ISO time; unknown sorts first (Python `float("-inf")`).
pub fn tsv(ts: Option<&str>) -> f64 {
    ts.and_then(ts_value).unwrap_or(f64::NEG_INFINITY)
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn plural(n: usize) -> &'static str {
    if n != 1 { "s" } else { "" }
}

/// Python `re.search` with the two lookaheads this module uses, rewritten for the `regex` crate. Only a
/// yes/no answer is needed, so a consuming class stands in for the lookahead. Compiled patterns are cached
/// per thread; a pattern that does not compile never matches.
pub fn py_search(pattern: &str, text: &str) -> bool {
    thread_local! {
        static CACHE: RefCell<HashMap<String, Option<Regex>>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let re = c.entry(pattern.to_string()).or_insert_with(|| Regex::new(&rust_pattern(pattern)).ok());
        re.as_ref().is_some_and(|r| r.is_match(text))
    })
}

/// `(?![\w:-])` and `(?!\s+format)` rewritten without lookahead (boolean search only).
pub fn rust_pattern(p: &str) -> String {
    p.replace(r"(?![\w:-])", r"(?:[^\w:\-]|$)").replace(
        r"(?!\s+format)",
        r"(?:$|\S|\s+(?:$|[^\sf]|f(?:$|[^o]|o(?:$|[^r]|r(?:$|[^m]|m(?:$|[^a]|a(?:$|[^t])))))))",
    )
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).expect("valid regex"));
    };
}

// ---------------------------------------------------------------- time helpers

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn now_iso() -> String {
    awaito_card::util::now_iso()
}

/// Epoch seconds as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn iso_from_epoch(t: f64) -> String {
    let us = (t * 1e6).round() as i64;
    let secs = us.div_euclid(1_000_000);
    let ms = us.rem_euclid(1_000_000) / 1000;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// `4 Dec 14:02 UTC` (or `14:02`) for a card; `?` when unknown.
pub fn fmt_time(ts: Option<&str>, with_date: bool) -> String {
    let v = tsv(ts);
    if v == f64::NEG_INFINITY {
        return "?".into();
    }
    let secs = v.floor() as i64;
    let rem = secs.rem_euclid(86_400);
    let hm = format!("{:02}:{:02}", rem / 3600, (rem % 3600) / 60);
    if !with_date {
        return hm;
    }
    let (_, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{d} {} {hm} UTC", MONTHS[(m - 1) as usize])
}

// ---------------------------------------------------------------- git

/// Run git; (exit code, stdout). Spawn failure or timeout gives 127.
pub fn git(args: &[&str], cwd: &str) -> (i32, String) {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash inside the desktop app
    }
    let Ok(mut child) = cmd.spawn() else { return (127, String::new()) };
    let mut stdout = child.stdout.take();
    // EOF normally arrives at process exit. Wake immediately rather than rounding every
    // successful git invocation up to the next exponential polling interval.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let deadline = Instant::now() + GIT_TIMEOUT;
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    let Ok(out) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
        let _ = child.kill();
        let _ = child.wait();
        return (127, String::new());
    };
    let mut wait = Duration::from_micros(100);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    match status {
        Some(st) => (st.code().unwrap_or(127), String::from_utf8_lossy(&out).into_owned()),
        None => (127, String::new()),
    }
}

fn git_out(args: &[&str], cwd: &str) -> Option<String> {
    let (code, out) = git(args, cwd);
    (code == 0).then(|| out.trim().to_string())
}

fn git_out_nonempty(args: &[&str], cwd: &str) -> Option<String> {
    git_out(args, cwd).filter(|s| !s.is_empty())
}

/// Paths from `git status --porcelain=v1 -z` (renames give the new path).
pub fn parse_porcelain_z(out: &str) -> Vec<String> {
    let parts: Vec<&str> = out.split('\0').collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let entry = parts[i];
        i += 1;
        let chars: Vec<char> = entry.chars().collect();
        if chars.len() < 4 {
            continue;
        }
        let xy: String = chars[..2].iter().collect();
        let path: String = chars[3..].iter().collect();
        if xy.contains('R') || xy.contains('C') {
            i += 1; // the original path follows; skip it
        }
        if xy == "!!" {
            continue;
        }
        files.push(path);
    }
    files
}

#[derive(Default)]
struct GitRefs {
    // When available, ahead-behind compares the candidate to HEAD (in that order).
    branches: HashMap<String, Option<(u64, i64)>>,
    tags: HashSet<String>,
    default: Option<String>,
}

const BASES: [&str; 4] = ["main", "master", "trunk", "develop"];

impl GitRefs {
    fn read(cwd: &str, pr_base: Option<&str>) -> Self {
        // Restrict the graph walk to plausible bases even in a repo with thousands of refs.
        let mut patterns = vec!["refs/remotes/origin/HEAD".to_string()];
        for name in pr_base.into_iter().chain(BASES) {
            if name.is_empty() || name.contains(['*', '?', '[']) {
                continue;
            }
            for prefix in ["heads", "remotes/origin", "tags", "heads/origin", "tags/origin", "remotes"] {
                patterns.push(format!("refs/{prefix}/{name}"));
            }
        }
        let query = |format: &str| {
            let mut args = vec!["for-each-ref", format];
            args.extend(patterns.iter().map(String::as_str));
            git(&args, cwd)
        };
        let (code, mut out) = query("--format=%(refname)%00%(symref)%00%(ahead-behind:HEAD)");
        if code != 0 {
            // Older Git versions lack ahead-behind. Unborn HEAD also has no commit to compare.
            out = query("--format=%(refname)%00%(symref)%00").1;
        }
        let mut refs = Self::default();
        for line in out.lines() {
            let mut fields = line.split('\0');
            let (Some(name), Some(target), Some(counts)) = (fields.next(), fields.next(), fields.next()) else {
                continue;
            };
            let counts = counts.split_once(' ').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
            if name == "refs/remotes/origin/HEAD" {
                refs.default = target.strip_prefix("refs/remotes/origin/").map(str::to_owned);
                if !target.is_empty() {
                    refs.branches.insert(target.into(), counts);
                }
            } else if let Some(tag) = name.strip_prefix("refs/tags/") {
                refs.tags.insert(tag.into());
            } else {
                refs.branches.insert(name.into(), counts);
            }
        }
        refs
    }

    fn branch(&self, r: &str) -> Option<&Option<(u64, i64)>> {
        self.branches.get(&format!("refs/heads/{r}")).or_else(|| self.branches.get(&format!("refs/remotes/{r}")))
    }

    fn base(&self, root: &str, pr_base: Option<&str>) -> (Option<String>, Option<String>) {
        let pr = pr_base.filter(|b| !b.is_empty());
        for name in pr.into_iter().chain(self.default.as_deref()).chain(BASES) {
            for r in [format!("origin/{name}"), name.to_string()] {
                let branch = self.branch(&r).is_some();
                // Keep Git's commit peeling for tags and explicit revision expressions.
                let special = self.tags.contains(&r) || (Some(name) == pr && r == name && !branch);
                if (branch && !special)
                    || (special
                        && git_out_nonempty(
                            &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{r}^{{commit}}")],
                            root,
                        )
                        .is_some())
                {
                    return (Some(name.into()), Some(r));
                }
            }
        }
        (None, None)
    }
}

/// (base branch name, ref to diff against). Prefers the PR base, then origin's default branch.
pub fn detect_base(root: &str, pr_base: Option<&str>) -> (Option<String>, Option<String>) {
    GitRefs::read(root, pr_base).base(root, pr_base)
}

// In -z mode the destination is first and a rename/copy's source is a separate
// NUL record. Split only the fixed metadata so whitespace in a path survives.
fn read_status(out: &str) -> GitInfo {
    let mut info = GitInfo::default();
    let mut records = out.split('\0');
    while let Some(entry) = records.next() {
        if let Some(sha) = entry.strip_prefix("# branch.oid ") {
            if sha != "(initial)" {
                info.head_sha = Some(sha.into());
                info.short_sha = Some(first_chars(sha, 7));
            }
        } else if let Some(name) = entry.strip_prefix("# branch.head ") {
            if name != "(detached)" && name != "HEAD" {
                info.branch = Some(name.into());
            }
        } else if let Some(upstream) = entry.strip_prefix("# branch.upstream ") {
            info.upstream = Some(upstream.into());
        } else if let Some(counts) = entry.strip_prefix("# branch.ab +") {
            info.ahead_of_upstream = counts.split_whitespace().next().and_then(|n| n.parse().ok());
        } else {
            let path = match entry.as_bytes().first() {
                Some(b'1') => entry.splitn(9, ' ').nth(8),
                Some(b'2') => {
                    records.next();
                    entry.splitn(10, ' ').nth(9)
                }
                Some(b'u') => entry.splitn(11, ' ').nth(10),
                _ => entry.strip_prefix("? "),
            };
            if let Some(path) = path {
                info.dirty_files.push(path.into());
            }
        }
    }
    if info.head_sha.is_none() {
        info.branch = None;
    }
    // A configured but deleted upstream still has a branch.upstream header.
    if info.ahead_of_upstream.is_none() {
        info.upstream = None;
    }
    info
}

/// Branch, HEAD, upstream, base, commits since base, dirty files and the newest dirty-file mtime.
pub fn collect_git_info(cwd: &str, pr_base: Option<&str>) -> GitInfo {
    let (root, (code, out), refs) = std::thread::scope(|s| {
        let refs = s.spawn(|| GitRefs::read(cwd, pr_base));
        let root = s.spawn(|| git_out_nonempty(&["rev-parse", "--show-toplevel"], cwd));
        let status =
            git(&["status", "--porcelain=v2", "--branch", "--ahead-behind", "-z", "--untracked-files=all"], cwd);
        (root.join().unwrap(), status, refs.join().unwrap())
    });
    let mut info = if code == 0 { read_status(&out) } else { GitInfo::default() };
    let Some(root) = root else { return GitInfo::default() };
    info.is_repo = true;
    info.repo_root = Some(root.clone());
    if code != 0 {
        // A status failure (e.g. an unreadable index) does not make HEAD disappear.
        info.branch = git_out(&["rev-parse", "--abbrev-ref", "HEAD"], &root).filter(|b| b != "HEAD");
        info.head_sha = git_out_nonempty(&["rev-parse", "HEAD"], &root);
        info.short_sha = info.head_sha.as_deref().map(|h| first_chars(h, 7));
        info.upstream = git_out_nonempty(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"], &root);
        if info.upstream.is_some() {
            info.ahead_of_upstream =
                git_out(&["rev-list", "--count", "@{u}..HEAD"], &root).and_then(|n| n.parse().ok());
        }
    }
    (info.base_branch, info.base_ref) = refs.base(&root, pr_base);

    // On the base branch itself, "since base" means commits not pushed yet.
    let since = if info.branch.is_some() && info.branch == info.base_branch {
        info.upstream.as_deref()
    } else {
        info.base_ref.as_deref()
    };
    let mut committed = Vec::new();
    if let (Some(since), Some(head)) = (since, info.head_sha.as_deref()) {
        let counts = refs.branch(since).copied().flatten().filter(|_| !refs.tags.contains(since));
        let (mb, known_count) = match counts {
            // HEAD is already an ancestor, or the base is a direct ancestor. Neither
            // case needs a separate merge-base query.
            Some((_, 0)) => (None, None),
            Some((0, n)) if !since.starts_with('-') => (Some(since.to_owned()), Some(n)),
            _ if Some(since) == info.upstream.as_deref() && info.ahead_of_upstream == Some(0) => (None, None),
            _ => (git_out_nonempty(&["merge-base", "--", since, head], &root), None),
        };
        if let Some(mb) = mb
            && mb != head
        {
            let range = format!("{mb}..{head}");
            let (files, subjects, count) = std::thread::scope(|s| {
                let files = s.spawn(|| git_out(&["diff", "--name-only", &range, "--"], &root).unwrap_or_default());
                let subjects =
                    s.spawn(|| git_out(&["log", "--format=%s", "-n", "10", &range, "--"], &root).unwrap_or_default());
                let count = known_count
                    .or_else(|| git_out(&["rev-list", "--count", &range, "--"], &root).and_then(|n| n.parse().ok()));
                (files.join().unwrap(), subjects.join().unwrap(), count)
            });
            committed = py_splitlines(&files).into_iter().filter(|l| !l.trim().is_empty()).map(String::from).collect();
            info.commit_subjects =
                py_splitlines(&subjects).into_iter().filter(|s| !s.trim().is_empty()).map(String::from).collect();
            info.commits_since_base = count.unwrap_or(info.commit_subjects.len() as i64);
        }
    }
    let mut seen = HashSet::new();
    for f in committed.iter().chain(info.dirty_files.iter()) {
        if seen.insert(f.clone()) {
            info.changed_files.push(f.clone());
        }
    }

    let mut newest: Option<(f64, &String)> = None;
    for rel in info.dirty_files.iter().filter(|f| !is_doc_file(f)).take(DIRTY_MTIME_SCAN_MAX) {
        let Ok(meta) = std::fs::metadata(Path::new(&root).join(rel)) else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        let m = match mtime.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64(),
            Err(e) => -e.duration().as_secs_f64(),
        };
        if newest.is_none_or(|(n, _)| m > n) {
            newest = Some((m, rel));
        }
    }
    if let Some((m, f)) = newest {
        let f = f.clone();
        info.latest_dirty_mtime_iso = Some(iso_from_epoch(m));
        info.latest_dirty_file = Some(f);
    }
    info
}

// ---------------------------------------------------------------- command shape

re!(ENV_ASSIGN, r"^[A-Za-z_][A-Za-z0-9_]*=\S*$");

pub const READ_ONLY: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "egrep", "fgrep", "rg", "ag", "find", "fd", "echo", "printf", "pwd", "wc",
    "which", "where", "whereis", "type", "file", "stat", "tree", "less", "more", "cd", "pushd", "popd", "git", "gh",
    "awk", "sort", "uniq", "cut", "tr", "jq", "yq", "diff", "du", "df", "date", "env", "printenv", "sleep", "true",
    "false", "test", "[", "open", "start", "explorer", "code", "nl", "column", "xargs", "Get-Content",
    "Get-ChildItem", "Select-String", "dir", "cls", "clear", "history", "ps", "kill", "pkill", "mkdir", "rm", "cp",
    "mv", "touch", "chmod", "ln", "curl", "wget", "tee", "basename", "dirname", "realpath", "readlink", "sed",
    "export", "set", "source", ".",
];

fn read_only(tok: &str) -> bool {
    READ_ONLY.contains(&tok)
}

/// Generic shapes per kind (used to keep a command as a check, and to name it when no expected check matches).
pub const KIND_PATTERNS: &[(&str, &str)] = &[
    ("e2e", r"\bplaywright\s+test\b|\bcypress\s+run\b|\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test:)?e2e\b"),
    (
        "format",
        concat!(
            r"\bprettier\b.*--check\b|\bblack\b.*--check\b|\bruff\s+format\b.*--check\b|\bcargo\s+fmt\b.*--check|\brustfmt\b.*--check",
            r"|\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?format:check\b|\bgofmt\s+-l\b|\bbiome\s+format\b"
        ),
    ),
    (
        "typecheck",
        concat!(
            r"\btsc\b|\bvue-tsc\b|\bmypy\b|\bpyright\b|\bbasedpyright\b|\bflow\s+check\b",
            r"|\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:typecheck|type-check|types|check-types)\b",
            r"|\bsvelte-check\b"
        ),
    ),
    (
        "lint",
        concat!(
            r"\beslint\b|\bruff\s+check\b|\bruff\b(?!\s+format)|\bflake8\b|\bpylint\b|\bclippy\b",
            r"|\bgolangci-lint\b|\bbiome\s+(?:lint|check|ci)\b|\bstylelint\b|\bshellcheck\b|\brubocop\b",
            r"|\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?lint\b|\bmake\s+lint\b|\bnext\s+lint\b|\bgo\s+vet\b"
        ),
    ),
    (
        "test",
        concat!(
            r"\bpytest\b|\bunittest\b|\bjest\b|\bvitest\b|\bmocha\b|\brspec\b|\bphpunit\b",
            r"|\bcargo\s+(?:test|nextest)\b|\bgo\s+test\b|\bdeno\s+test\b|\bbun\s+test\b|\bmix\s+test\b",
            r"|\b(?:npm|pnpm|yarn)\s+(?:run\s+)?test\b|\bnpm\s+t\b|\bmake\s+test\b|\bctest\b|\bdotnet\s+test\b",
            r"|\bgradlew?\s+test\b|\bmvn\s+test\b|\btox\b|\bnox\b|\bswift\s+test\b",
            // a test file run directly: `node app/tests/x.js`, `bun foo.test.ts`, `python tests/test_x.py`
            r"|\b(?:node|bun|tsx|ts-node|deno\s+run)\s+(?:-\S+\s+)*",
            r"(?:\S*(?:\btests?/|__tests__/)\S*|\S*[._-](?:test|spec))\.[cm]?[jt]sx?\b",
            r"|\bpython3?\s+(?:-\S+\s+)*\S*(?:\btests?/|\btest_)\S*\.py\b"
        ),
    ),
    (
        "build",
        concat!(
            r"\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?build\b|\bcargo\s+(?:build|check)\b|\bgo\s+build\b",
            r"|\bvite\s+build\b|\bnext\s+build\b|\bmake\s+build\b|\bpython3?\s+-m\s+build\b|\bdotnet\s+build\b",
            r"|\btsup\b|\bwebpack\b|\brollup\s+-c\b|\bgradlew?\s+build\b|\bmvn\s+(?:package|verify)\b",
            r"|\bswift\s+build\b|\bastro\s+build\b"
        ),
    ),
    ("check", r"\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?check\b|\bmake\s+check\b"),
    ("verify", r"\bverify\b|\bsmoke\b|\bselftest\b|\bself-test\b"),
];

// Only `set -o pipefail` (or `set -euo pipefail` and the like) earlier in the command makes a pipeline report
// the check's failure. `$?` and `PIPESTATUS` read afterwards do not change the exit code the agent saw.
re!(PIPEFAIL, r"^\s*set\s+(?:[-+][A-Za-z]+\s+)*-[A-Za-z]*o\s+pipefail\b");
re!(MASK_WORDS, r"^(?:true|:|exit\s+0)\b");
re!(EXIT_ZERO, r"^exit\s+0\b");
const SHELL_KEYWORDS: &[&str] = &["if", "then", "elif", "else", "do", "while", "until", "!", "{", "("];
const CONDITION_WORDS: &[&str] = &["if", "elif", "while", "until"];
const PREFIX_WORDS: &[&str] = &["sudo", "time", "command", "exec", "nohup", "env"];
/// Segments that only open or close a shell construct (`for x in a b`, `done`, `fi`): never a check.
const CONSTRUCT_WORDS: &[&str] = &["for", "select", "case", "in", "done", "esac", "fi", "}", ")"];
/// Words that close a construct whose exit code is its last command's, so `check; fi` keeps the check's.
const CLOSE_PASS: &[&str] = &["fi", "esac", "}"];
/// Leading keywords dropped from the text shown on the card (`do node t.js` shows `node t.js`).
const BODY_WORDS: &[&str] = &["do", "then", "else", "{"];

re!(
    SHELL_C,
    r#"(?s)\b(?:sh|bash|zsh|dash)\s+(?:-[A-Za-z]+\s+)*-[A-Za-z]*c[A-Za-z]*\s+(?:'([^']*)'|"((?:[^"\\]|\\.)*)")"#
);

/// The script inside `sh -c '...'` (also behind a launcher such as `agent-browser-mcp --script -- sh -c ...`).
fn shell_c_inner(segment: &str) -> Option<String> {
    let c = SHELL_C.captures(segment)?;
    if let Some(m) = c.get(1) {
        return Some(m.as_str().to_string());
    }
    c.get(2).map(|m| m.as_str().replace("\\\"", "\"").replace("\\$", "$"))
}

fn strip_body_words(seg: &str) -> String {
    let toks: Vec<&str> = seg.split_whitespace().collect();
    let start = toks.iter().position(|t| !BODY_WORDS.contains(t)).unwrap_or(toks.len());
    toks[start..].join(" ")
}

/// The program a segment runs: env assignments, `sudo`/`time`/... and shell keywords skipped, path stripped.
pub fn first_token(segment: &str) -> String {
    let toks: Vec<&str> = segment.split_whitespace().collect();
    let Some(t) = toks
        .iter()
        .find(|t| !(ENV_ASSIGN.is_match(t) || PREFIX_WORDS.contains(t) || SHELL_KEYWORDS.contains(t)))
    else {
        return String::new();
    };
    let t = t.trim_matches(|c| c == '\'' || c == '"' || c == '(');
    let t = t.rsplit('/').next().unwrap_or(t);
    t.rsplit('\\').next().unwrap_or(t).to_string()
}

re!(
    INLINE_CODE,
    r#"(?s)\b((?:python3?|py|node|ruby|perl|php|deno\s+eval|bun\s+-e)\s+(?:-\S+\s+)*?-[ce])\s+("(?:[^"\\]|\\.)*"|'[^']*')"#
);

/// End (char index) of a heredoc starting with `<<` at `start`, matching Python's
/// `<<-?\s*['"]?(\w+)['"]?.*?\n\s*\1\b` (re.S), or None.
fn heredoc_end(t: &[char], start: usize) -> Option<usize> {
    let n = t.len();
    let mut j = start + 2;
    if j < n && t[j] == '-' {
        j += 1;
    }
    while j < n && t[j].is_whitespace() {
        j += 1;
    }
    if j < n && (t[j] == '\'' || t[j] == '"') {
        j += 1;
    }
    let ws = j;
    while j < n && is_word(t[j]) {
        j += 1;
    }
    // The delimiter group is greedy; a shorter delimiter is tried only when the longer one never closes.
    for len in (1..=j - ws).rev() {
        let delim = &t[ws..ws + len];
        for k in ws + len..n {
            if t[k] != '\n' {
                continue;
            }
            let mut m = k + 1;
            while m < n && t[m].is_whitespace() {
                m += 1;
            }
            if m + len <= n && &t[m..m + len] == delim && (m + len == n || !is_word(t[m + len])) {
                return Some(m + len);
            }
        }
    }
    None
}

fn strip_heredocs(command: &str) -> String {
    let t: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut i = 0;
    while i < t.len() {
        if t[i] == '<'
            && t.get(i + 1) == Some(&'<')
            && let Some(end) = heredoc_end(&t, i)
        {
            out.push_str(" <<HEREDOC");
            i = end;
            continue;
        }
        out.push(t[i]);
        i += 1;
    }
    out
}

/// The command without heredoc bodies and inline interpreter code (`python -c "..."`): those are data, and
/// words like `pytest` inside them are not a check that ran.
pub fn clean_command(command: &str) -> String {
    let cmd = strip_heredocs(command);
    INLINE_CODE.replace_all(&cmd, "${1} CODE").into_owned()
}

/// (segments, operator after each segment) for a shell command line. Operators are `&&`, `||`, `;`, `|` and
/// `&` (background); the last segment's operator is "". Quote-aware; redirections such as `2>&1`, `&>` and
/// `>|` stay inside their segment; `( ... )` groups are kept whole; `# comments` are dropped. A trailing `;`
/// or newline counts as the end of the command.
pub fn shell_split_ops(command: &str) -> (Vec<String>, Vec<String>) {
    let text: Vec<char> = command.chars().collect();
    let n = text.len();
    let mut raw: Vec<(String, &'static str)> = Vec::new();
    let mut buf = String::new();
    let mut quote: Option<char> = None;
    let mut depth: usize = 0;
    let mut i = 0;

    let flush = |buf: &mut String, raw: &mut Vec<(String, &'static str)>, op: &'static str| {
        raw.push((buf.trim().to_string(), op));
        buf.clear();
    };

    while i < n {
        let ch = text[i];
        if let Some(q) = quote {
            buf.push(ch);
            if ch == '\\' && q == '"' && i + 1 < n {
                buf.push(text[i + 1]);
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < n {
            if text[i + 1] == '\n' {
                buf.push(' '); // line continuation
            } else {
                buf.push(ch);
                buf.push(text[i + 1]);
            }
            i += 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '#' && buf.chars().last().is_none_or(char::is_whitespace) {
            while i < n && text[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth = depth.saturating_sub(1);
        }
        if depth == 0 {
            let next = text.get(i + 1).copied();
            let prev = buf.chars().last();
            if (ch == '&' && next == Some('&')) || (ch == '|' && next == Some('|')) {
                flush(&mut buf, &mut raw, if ch == '&' { "&&" } else { "||" });
                i += 2;
                continue;
            }
            if ch == '|' && next == Some('&') {
                flush(&mut buf, &mut raw, "|");
                i += 2;
                continue;
            }
            if ch == ';' || ch == '\n' {
                flush(&mut buf, &mut raw, ";");
                i += 1;
                continue;
            }
            if ch == '|' && prev != Some('>') {
                flush(&mut buf, &mut raw, "|");
                i += 1;
                continue;
            }
            if ch == '&' && prev != Some('<') && prev != Some('>') && next != Some('>') {
                flush(&mut buf, &mut raw, "&");
                i += 1;
                continue;
            }
        }
        buf.push(ch);
        i += 1;
    }
    flush(&mut buf, &mut raw, "");

    let mut segs = Vec::new();
    let mut ops = Vec::new();
    for (seg, op) in raw {
        if !seg.is_empty() {
            // empty pieces (`a &&\n b`, blank lines) keep the operator before them
            segs.push(seg);
            ops.push(op.to_string());
        }
    }
    if ops.last().is_some_and(|o| o == ";") {
        *ops.last_mut().expect("non-empty") = String::new(); // `npm test;` or a trailing newline ends it
    }
    (segs, ops)
}

/// Segments of a cleaned command.
pub fn split_segments(command: &str) -> Vec<String> {
    shell_split_ops(&clean_command(command)).0
}

/// First word of a segment, for messages.
fn word(seg: &str) -> String {
    seg.split_whitespace().next().map(String::from).unwrap_or_else(|| seg.trim().to_string())
}

fn token_or_word(seg: &str) -> String {
    let t = first_token(seg);
    if t.is_empty() { word(seg) } else { t }
}

/// (why the command's exit code is not the check's, or None when it is; index of the last segment of the
/// check's pipeline). The exit code is trusted only when the check is the last command, or is joined to the
/// end by `&&` alone: no `;`, `||`, later pipe or trailing `&`, not an `if`/`while`/`until` condition, not
/// negated with `!`, and a pipe after it only with `set -o pipefail` set earlier.
pub fn exit_code_note(segs: &[String], ops: &[String], idx: usize) -> (Option<String>, usize) {
    let seg = &segs[idx];
    let first = word(seg);
    if CONDITION_WORDS.contains(&first.as_str()) {
        return (Some(format!("used as an `{first}` condition, so its exit code is not the command's")), idx);
    }
    if first == "!" || seg.starts_with('!') {
        return (Some("negated with `!`, so the exit code is flipped".into()), idx);
    }
    if idx > 0 && ops[idx - 1] == "||" {
        return (Some("runs only when the command before it fails (`||`), so it may not have run".into()), idx);
    }
    let mut j = idx;
    while j + 1 < segs.len() && ops[j] == "|" {
        j += 1;
    }
    if j > idx && !segs[..idx].iter().any(|s| PIPEFAIL.is_match(s)) {
        let to = token_or_word(&segs[idx + 1]);
        return (Some(format!("output piped to `{to}`, so the exit code may be `{to}`'s")), j);
    }
    let mut k = j;
    while k < segs.len() {
        let op = ops[k].as_str();
        let nxt = segs.get(k + 1).map(String::as_str).unwrap_or("");
        if op.is_empty() {
            return (None, j);
        }
        // Python's ops[k - 1] wraps to the last operator when k is 0.
        let prev = if k == 0 { ops.last().map(String::as_str).unwrap_or("") } else { ops[k - 1].as_str() };
        if op == "&&" || (op == "|" && (prev == "&&" || prev == "|")) {
            // `check && a | b` only reaches `a | b` after the check passed, so a failure still surfaces
            k += 1;
            continue;
        }
        let note = match op {
            "&" => "runs in the background (`&`), so there is no exit code".to_string(),
            "||" => {
                if MASK_WORDS.is_match(nxt.trim()) {
                    format!("`|| {}` hides the exit code", nxt.trim())
                } else {
                    let w = word(nxt);
                    format!("`|| {w}` runs when it fails, so the exit code may be `{w}`'s")
                }
            }
            "|" => format!("a later pipe to `{}` sets the exit code", token_or_word(nxt)),
            ";" if CLOSE_PASS.contains(&word(nxt).as_str()) => {
                // `if a; then check; fi`: the construct's exit code is the check's
                k += 1;
                continue;
            }
            ";" if word(nxt) == "done" => "runs in a loop, so only the last run's exit code counts".to_string(),
            // `check; rc=$?; ...; exit $rc`: the command exits with the check's own code
            ";" if SAVE_STATUS.captures(nxt.trim()).is_some_and(|c| {
                segs.last().and_then(|l| EXIT_VAR.captures(l.trim())).is_some_and(|e| e[1] == c[1])
                    && !segs[k + 2..segs.len() - 1].iter().any(|s| assigned(s).contains(&c[1].to_string()))
            }) =>
            {
                return (None, j);
            }
            ";" => {
                if EXIT_ZERO.is_match(nxt.trim()) {
                    "`; exit 0` hides the exit code".to_string()
                } else {
                    let w = token_or_word(nxt);
                    format!("`{w}` runs after it (`;`), so the exit code is `{w}`'s")
                }
            }
            other => format!("`{other}` after it hides the exit code"),
        };
        return (Some(note), j);
    }
    (None, j)
}

re!(
    INSTALL,
    concat!(
        r"^\s*(?:sudo\s+)?(?:npm|pnpm|yarn|bun|pip3?|pipx|uv(?:\s+pip)?|poetry|cargo|go|brew|apt(?:-get)?",
        r"|gem|composer|dotnet)\s+(?:install|add|i|ci|get|remove|uninstall|update|upgrade|sync|",
        r"init|create|new)\b|\bnpx\s+(?:--?\S+\s+)*shadcn(?:@\S+)?\s+(?:add|init)\b"
    )
);

/// The kind of check a segment runs, or None (read-only inspection, installs, anything else).
pub fn classify_segment(segment: &str) -> Option<&'static str> {
    if read_only(&first_token(segment)) || INSTALL.is_match(segment) || LOOKUP.is_match(segment) {
        return None;
    }
    // `node --check x.js`, `bash -n x.sh`, `python -m py_compile x.py` only parse the file
    if SYNTAX_ONLY.is_match(segment) {
        return Some("check");
    }
    if NO_RUN.is_match(segment) {
        return Some("build");
    }
    if NODE_TEST.is_match(segment) {
        return Some("test");
    }
    let Some(kind) = KIND_PATTERNS.iter().find(|(_, pat)| py_search(pat, segment)).map(|(kind, _)| *kind) else {
        return wrapper_kind(segment);
    };
    // `verify`/`smoke` as a word, flag (`--verify`) or test name (`ui.sh app-smoke`), not the end of a folder
    // name in a path such as `/tmp/shadcn-smoke/x`
    let in_name = |at: usize| {
        let before = &segment.as_bytes()[..at];
        let word = segment[..at].rsplit(char::is_whitespace).next().unwrap_or("");
        let after = segment[at..].split(char::is_whitespace).next().unwrap_or("");
        before.len() >= 2
            && before[before.len() - 1] == b'-'
            && before[before.len() - 2].is_ascii_alphanumeric()
            && (word.contains('/') || after.contains('/'))
    };
    if kind == "verify" && !VERIFY_WORD.find_iter(segment).any(|m| !in_name(m.start())) {
        return None;
    }
    Some(kind)
}

/// `bash "$Q/ui.sh" a b`, `python3 -I tools/local-engine.py --test`, `./run.sh`: a script run directly, as
/// (script path, its arguments). None for anything else.
fn script_run(segment: &str) -> Option<(String, Vec<String>)> {
    // `bash "$Q/ui.sh"`: the words keep their quotes
    let mut ws: Vec<String> =
        shell_words(segment).into_iter().map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_string()).collect();
    let is_env = |w: &str| {
        w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    };
    while ws.first().is_some_and(|w| PREFIX_WORDS.contains(&w.as_str()) || is_env(w)) {
        ws.remove(0);
    }
    let first = ws.first()?.clone();
    let base = first.rsplit('/').next().unwrap_or(&first);
    let interp = matches!(
        base,
        "bash" | "sh" | "zsh" | "dash" | "python" | "python3" | "node" | "bun" | "deno" | "tsx" | "ruby" | "perl"
    );
    let rest: Vec<String> =
        if interp { ws[1..].iter().skip_while(|w| w.starts_with('-')).cloned().collect() } else { ws };
    let script = rest.first()?.clone();
    (SCRIPT_EXT.is_match(&script) && (interp || script.contains('/'))).then(|| (script, rest[1..].to_vec()))
}

/// A test wrapper by its own words: a `--test`-style argument, a name such as `run-tests.sh` or `qa.py`, or
/// a script kept in a tests folder. `ui.sh engine-views` says none of that; its output may (`checks_in`).
fn wrapper_kind(segment: &str) -> Option<&'static str> {
    let (script, args) = script_run(segment)?;
    let file = script.rsplit('/').next().unwrap_or(&script);
    let stem = file.split('.').next().unwrap_or(file);
    let in_tests = script.split('/').rev().skip(1).any(|d| matches!(d, "tests" | "test" | "__tests__" | "qa" | "e2e"));
    (args.iter().any(|a| TEST_ARGS.contains(&a.as_str())) || TESTISH_NAME.is_match(stem) || in_tests).then_some("test")
}

const TEST_ARGS: &[&str] = &["--test", "--tests", "test", "tests", "--selftest", "--self-test", "--e2e", "--smoke", "--verify"];
re!(SCRIPT_EXT, r"\.(?:sh|bash|zsh|py|[cm]?js|ts|rb|pl)$");
re!(TESTISH_NAME, r"(?i)(?:^|[-_.])(?:tests?|qa|e2e|smoke|verify|selftest)(?:$|[-_.])");
// what a test runner prints: `PASS x`, `not ok 3`, `12 passed`, `test result: ok`
re!(
    REPORT,
    r"(?m)^\s*(?:PASS|FAIL|FAILED)\b|^not ok \d|^ok \d+ |\b\d+ (?:tests? )?(?:passed|failed|passing|failing)\b|\btest result:"
);

/// Output that reports failures even though the command exited 0: a script that catches its own
/// failures (`FAILED`, `not ok 3`, `2 failed`), which an exit code of 0 does not prove passed.
pub fn printed_failure(output: &str) -> bool {
    output.lines().any(|l| {
        let t = l.trim_start();
        if t.starts_with("not ok ") || t.starts_with("FAIL ") || t == "FAIL" || l.contains("test result: FAILED") {
            return true;
        }
        if FAILED_COUNT.is_match(l) {
            return true;
        }
        // `FAILED` alone, except a zero count such as `FAILED: 0` or `failed=0`
        FAILED_WORD.find_iter(l).any(|m| !ZERO_AFTER.is_match(&l[m.end()..]))
    })
}
re!(FAILED_COUNT, r"\b[1-9][0-9]* (?:tests? |checks? |specs? )?(?:failed|failing|failures?)\b");
re!(FAILED_WORD, r"\bFAILED\b");
re!(ZERO_AFTER, r"^\s*[:=]?\s*0\b");

// `command -v ruff`, `type cargo`, `hash node`: asks whether a tool exists, runs nothing
re!(LOOKUP, r"^\s*(?:command\s+-[vV]|type|hash|which)\b");
re!(
    SYNTAX_ONLY,
    r"^\s*(?:\S*/)?(?:node\s+(?:-\S+\s+)*(?:--check|-c)\b|(?:ba|z|da)?sh\s+-n\b|python3?\s+-m\s+py_compile\b)"
);
re!(NO_RUN, r"\bcargo\s+(?:test|nextest\s+run)\b.*\s--no-run\b");
re!(NODE_TEST, r"\b(?:node|bun|deno)\s+(?:-\S+\s+)*--test\b|\s--test-threads\b");
re!(VERIFY_WORD, r"\b(?:verify|smoke|selftest|self-test)\b");

/// What a command checks: its kind, the expected check it runs, why its exit code cannot be trusted, and
/// the text to show on the card (the check segment and any pipe after it, never the rest of a long
/// compound command; heredoc bodies and inline code stay out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckMatch<'a> {
    pub kind: String,
    pub expected: Option<&'a ExpectedCheck>,
    pub note: Option<String>,
    pub shown: String,
    /// The check alone, runnable: `cd`/variable segments before it plus the check's own segment. None for
    /// a loop or `if` body and for text with heredocs or inline code stripped out.
    pub rerun: Option<String>,
    /// `cd` targets before the check, in order (`cd repo && cd app` gives ["repo", "app"]).
    pub cds: Vec<String>,
    /// A loop body using the loop variable, one entry per value: (shown, rerun) with the value filled in.
    /// `for t in a b; do node t/$t.js; done` runs `node t/a.js` and `node t/b.js`.
    pub each: Vec<(String, Option<String>)>,
    /// Variables the check expands that nothing before it in this command sets (environment ones excepted).
    pub unset: Vec<String>,
    /// Variables the check expands that an earlier segment of this command sets.
    pub set_here: Vec<String>,
    /// The `note` holds only when the command failed: exit 0 proves the check passed (`set -e` before it,
    /// or several checks joined by `&&`).
    pub ok_if_zero: bool,
    /// `check; echo "EXIT=$?"`: the text before `$?`, so the check's exit code can be read from the output.
    pub echo_prefix: Option<String>,
    /// Literal values set earlier in the command for variables the check expands (`B=/a/x.app; codesign "$B"`),
    /// so runs on different values stay apart.
    pub values: Vec<(String, String)>,
}

/// The check a command runs, or None when it is not a check (read-only inspection, editing, git...). With
/// several checks in one command, the one matching an expected check, else the last ([`command_checks`]
/// lists them all).
pub fn command_check<'a>(command: &str, expected: &'a [ExpectedCheck]) -> Option<CheckMatch<'a>> {
    let mut all = command_checks(command, expected);
    let pos = all.iter().position(|m| m.expected.is_some()).or(all.len().checked_sub(1))?;
    Some(all.swap_remove(pos))
}

/// Every check a command runs, in order: `tsc --noEmit | tail; eslint src | tail; vitest run` gives three.
pub fn command_checks<'a>(command: &str, expected: &'a [ExpectedCheck]) -> Vec<CheckMatch<'a>> {
    checks_in(command, expected, false)
}

/// [`command_checks`], knowing whether the output reads like a test report: then a script run directly
/// (`bash "$Q/ui.sh" engine-views`) counts as a test even when nothing in its name says so.
pub fn checks_in<'a>(command: &str, expected: &'a [ExpectedCheck], report: bool) -> Vec<CheckMatch<'a>> {
    let command = clean_command(command);
    let (segs, ops) = shell_split_ops(&command);
    let mut hits: Vec<(String, Option<&'a ExpectedCheck>, usize, Option<CheckMatch<'a>>)> = Vec::new();
    for (i, seg) in segs.iter().enumerate() {
        if read_only(&first_token(seg)) || CONSTRUCT_WORDS.contains(&word(seg).as_str()) {
            continue;
        }
        if let Some(inner) = shell_c_inner(seg).filter(|t| t.trim() != command.trim()) {
            let inner = checks_in(&inner, expected, report);
            if !inner.is_empty() {
                hits.extend(inner.into_iter().map(|m| (m.kind.clone(), m.expected, i, Some(m))));
                continue;
            }
        }
        let exp = expected.iter().find(|e| e.kind != "preview" && e.matches(seg));
        let kind = match exp {
            Some(e) => Some(e.kind.clone()),
            None => classify_segment(seg)
                .or_else(|| (report && script_run(seg).is_some()).then_some("test"))
                .map(String::from),
        };
        if let Some(kind) = kind.filter(|k| !k.is_empty()) {
            hits.push((kind, exp, i, None));
        }
    }
    let idxs: Vec<usize> = hits.iter().map(|h| h.2).collect();
    hits.into_iter().map(|(kind, exp, idx, inner)| match_at(&segs, &ops, &idxs, kind, exp, idx, inner)).collect()
}

re!(SAVE_STATUS, r"^(?:local\s+|export\s+)?([A-Za-z_][A-Za-z0-9_]*)=\$\?$");
re!(EXIT_VAR, r#"^exit\s+"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?$"#);
re!(ERREXIT, r"^\s*set\s+(?:[-+][A-Za-z]+\s+)*(?:-[A-Za-z]*e[A-Za-z]*\b|-o\s+errexit\b)");
re!(ECHO_STATUS, r#"^echo\s+(?:-\w+\s+)*["']?([^"'$\s]*)["']?\$\?"#);

/// One check at segment `idx`; `checks` holds the segment of every check in the command.
fn match_at<'a>(
    segs: &[String],
    ops: &[String],
    checks: &[usize],
    kind: String,
    exp: Option<&'a ExpectedCheck>,
    idx: usize,
    inner_hit: Option<CheckMatch<'a>>,
) -> CheckMatch<'a> {
    let (mut note, last) = exit_code_note(segs, ops, idx);
    let mut ok_if_zero = false;
    if let Some(n) = &note {
        // under `set -e` the script stops at the first failure, so exit 0 means this check passed
        let errexit = segs[..idx].iter().any(|s| ERREXIT.is_match(s));
        let pipe = n.starts_with("output piped") || n.starts_with("a later pipe");
        let blocked = ["used as an", "negated", "runs only when", "runs in the background", "`|| "].iter().any(|b| n.starts_with(b));
        ok_if_zero = errexit && !blocked && (!pipe || segs[..idx].iter().any(|s| PIPEFAIL.is_match(s)));
    } else if checks.iter().any(|&j| j != idx && segs.get(j).is_some() && chained(ops, idx.min(j), idx.max(j))) {
        // `a && b`: exit 0 means both passed, a failure does not say which
        note = Some("another check joined by `&&` may have failed instead".into());
        ok_if_zero = true;
    }
    // `check; echo "exit=$?"` prints the check's own exit code
    let echo_prefix = (ops.get(idx).map(String::as_str) == Some(";") && last == idx)
        .then(|| segs.get(idx + 1).and_then(|n| ECHO_STATUS.captures(n.trim())).map(|c| c[1].to_string()))
        .flatten();
    let rerun = rerun_of(segs, idx);
    let set_before: HashSet<String> = segs[..idx].iter().flat_map(|p| assigned(p)).collect();
    let used = vars_used(&segs[idx]);
    let unset: Vec<String> =
        used.iter().filter(|v| !KNOWN_ENV.contains(&v.as_str()) && !set_before.contains(*v)).cloned().collect();
    let loop_var = loop_of(segs, idx).filter(|(v, _)| used.contains(v));
    let set_here: Vec<String> =
        used.iter().filter(|v| set_before.contains(*v) && loop_var.as_ref().is_none_or(|(l, _)| l != *v)).cloned().collect();
    let expand = |shown: &str| -> Vec<(String, Option<String>)> {
        let Some((v, values)) = &loop_var else { return Vec::new() };
        values
            .iter()
            .map(|val| {
                let mut one = segs.to_vec();
                one[idx] = strip_body_words(&fill_var(&segs[idx], v, val));
                (fill_var(shown, v, val), rerun_of(&one, idx))
            })
            .collect()
    };
    let values = literal_values(&segs[..idx], &set_here);
    let cds: Vec<String> = segs[..idx]
        .iter()
        .filter_map(|p| {
            let ws = shell_words(p);
            (ws.first().map(String::as_str) == Some("cd")).then(|| ws.get(1).cloned()).flatten()
        })
        .collect();
    if let Some(m) = inner_hit {
        // the wrapper's exit code is the script's: a problem inside the script comes first
        let cds = [cds, m.cds.clone()].concat();
        let each = expand(&m.shown);
        let ok_if_zero = if m.note.is_some() { m.ok_if_zero } else { ok_if_zero };
        let echo_prefix = m.echo_prefix.clone().or(echo_prefix);
        let values = if m.values.is_empty() { values } else { m.values.clone() };
        return CheckMatch { note: m.note.clone().or(note), rerun, cds, each, unset, set_here, ok_if_zero, echo_prefix, values, ..m };
    }
    let shown = segs[idx..=last]
        .iter()
        .enumerate()
        .map(|(n, s)| if n == 0 { strip_body_words(s) } else { s.split_whitespace().collect::<Vec<_>>().join(" ") })
        .collect::<Vec<_>>()
        .join(" | ");
    let each = expand(&shown);
    CheckMatch { kind, expected: exp, note, shown, rerun, cds, each, unset, set_here, ok_if_zero, echo_prefix, values }
}

/// True when segments `a` and `b` (a < b) are joined by `&&` alone, so `b` runs only after `a` passed.
fn chained(ops: &[String], a: usize, b: usize) -> bool {
    (a..b).all(|k| ops.get(k).map(String::as_str) == Some("&&"))
}

re!(LOOP_VALUE, r"^[A-Za-z0-9_./@:+-]+$");

/// The open `for NAME in a b c` loop around segment `idx`: its variable and plain values (no globs or
/// expansions; at most 50).
fn loop_of(segs: &[String], idx: usize) -> Option<(String, Vec<String>)> {
    let mut depth = 0;
    for j in (0..idx).rev() {
        match word(&segs[j]).as_str() {
            "done" => depth += 1,
            "for" | "while" | "until" | "select" if depth > 0 => depth -= 1,
            "for" => {
                let ws = shell_words(&segs[j]);
                if ws.get(2).map(String::as_str) != Some("in") {
                    return None;
                }
                let values: Vec<String> = ws[3..].to_vec();
                let plain = !values.is_empty() && values.len() <= 50 && values.iter().all(|v| LOOP_VALUE.is_match(v));
                return plain.then(|| (ws[1].clone(), values));
            }
            "while" | "until" | "select" => return None,
            _ => {}
        }
    }
    None
}

/// `text` with `$var` and `${var}` replaced by `value`.
fn fill_var(text: &str, var: &str, value: &str) -> String {
    let v = regex::escape(var);
    let re = regex::Regex::new(&format!(r"\$\{{{v}\}}|\${v}\b")).expect("a valid pattern");
    re.replace_all(text, regex::NoExpand(value)).into_owned()
}

re!(ASSIGN, r"^[A-Za-z_][A-Za-z0-9_]*=");

/// Words of a shell command, quotes kept, a quoted string with spaces staying one word.
pub fn shell_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            // `a\ b` is one word
            None if ch == '\\' => {
                cur.push(ch);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                cur.push(ch);
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The check segment with the `cd` and `VAR=value` segments before it, or None when it cannot run alone.
fn rerun_of(segs: &[String], idx: usize) -> Option<String> {
    let seg = segs.get(idx)?;
    let w = word(seg);
    if BODY_WORDS.contains(&w.as_str()) || CONDITION_WORDS.contains(&w.as_str()) || seg.contains("<<HEREDOC") {
        return None;
    }
    if py_search(r"\s-[ce]\s+CODE\b", seg) {
        return None;
    }
    // `cd`, `export` and plain `VAR=value` segments before the check always come along
    let mut keep: Vec<bool> = segs[..idx]
        .iter()
        .map(|p| {
            let ws = shell_words(p);
            ws.first().is_some_and(|f| f == "cd" || f == "export") || (!ws.is_empty() && ws.iter().all(|t| ASSIGN.is_match(t)))
        })
        .collect();
    // every variable the kept text expands must be set by a kept segment or by the environment; pull in the
    // segment that sets it (even `B=$(ls -d ...)`), and give up when nothing in this command sets it
    loop {
        let mut need: BTreeSet<String> = vars_used(seg);
        for (j, p) in segs[..idx].iter().enumerate() {
            if keep[j] {
                need.extend(vars_used(p));
            }
        }
        let set: HashSet<String> =
            segs[..idx].iter().enumerate().filter(|(j, _)| keep[*j]).flat_map(|(_, p)| assigned(p)).collect();
        let missing: Vec<String> = need.into_iter().filter(|v| !KNOWN_ENV.contains(&v.as_str()) && !set.contains(v)).collect();
        let Some(v) = missing.first() else { break };
        let j = (0..idx).rev().find(|&j| assigned(&segs[j]).contains(v))?;
        if word(&segs[j]) == "for" || keep[j] {
            return None; // a loop variable, or a value the kept text cannot supply
        }
        keep[j] = true;
    }
    let mut parts: Vec<&str> = segs[..idx].iter().enumerate().filter(|(j, _)| keep[*j]).map(|(_, p)| p.as_str()).collect();
    parts.push(seg.as_str());
    Some(parts.join(" && "))
}

/// Variables the environment supplies, so a rerun may use them without setting them.
const KNOWN_ENV: &[&str] = &["HOME", "PATH", "USER", "PWD", "OLDPWD", "TMPDIR", "SHELL", "LANG"];

re!(VAR_REF, r"\$\{?([A-Za-z_][A-Za-z0-9_]*)");
re!(SINGLE_QUOTED, r"'[^']*'");

/// Variables a segment expands (`$B`, `${B}`); text in single quotes is not expanded, so it is skipped.
fn vars_used(seg: &str) -> BTreeSet<String> {
    let bare = SINGLE_QUOTED.replace_all(seg, "''");
    VAR_REF.captures_iter(&bare).map(|c| c[1].to_string()).collect()
}

/// Variables a segment sets: leading `NAME=...` words, `export NAME=...`, or the variable of `for NAME in`.
fn assigned(seg: &str) -> Vec<String> {
    let ws = shell_words(seg);
    let mut it = ws.iter().peekable();
    if it.peek().is_some_and(|w| *w == "for" || *w == "select") {
        it.next();
        return it.next().map(|n| vec![n.clone()]).unwrap_or_default();
    }
    if it.peek().is_some_and(|w| *w == "export") {
        it.next();
    }
    it.take_while(|w| ASSIGN.is_match(w)).filter_map(|w| w.split('=').next().map(String::from)).collect()
}

/// The last literal value each of `vars` gets in `segs` (`B=/a/x.app`, `export B="x"`); a value built from
/// other variables or command output is left out.
fn literal_values(segs: &[String], vars: &[String]) -> Vec<(String, String)> {
    let mut out: HashMap<&str, String> = HashMap::new();
    for seg in segs {
        let ws = shell_words(seg);
        let mut it = ws.iter().peekable();
        if it.peek().is_some_and(|w| *w == "export" || *w == "local") {
            it.next();
        }
        for w in it.take_while(|w| ASSIGN.is_match(w)) {
            let Some((name, val)) = w.split_once('=') else { continue };
            if let Some(v) = vars.iter().find(|v| *v == name) {
                if val.contains(['$', '`']) || val.starts_with('(') {
                    out.remove(v.as_str());
                } else {
                    out.insert(v.as_str(), unquote(val));
                }
            }
        }
    }
    let mut v: Vec<(String, String)> = out.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    v.sort();
    v
}

/// `v` as one shell word.
fn shell_quote(v: &str) -> String {
    if !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:=@,".contains(c)) {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}

/// The command as shown on a card row: leading `VAR=value` words dropped so the check itself fits.
pub fn display_command(shown: &str) -> String {
    let words = shell_words(shown);
    let start = words.iter().position(|t| !ASSIGN.is_match(t)).unwrap_or(0);
    let mut out: Vec<&str> = Vec::new();
    let mut i = start;
    while i < words.len() {
        let t = words[i].as_str();
        if REDIRECT.is_match(t) {
            let bare = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&').trim_start_matches('>').is_empty();
            i += if bare { 2 } else { 1 };
            continue;
        }
        out.push(t);
        i += 1;
    }
    out.join(" ")
}

re!(SCRIPT_PATH, r#"^['"]?([^$'"\s]*?([\w.-]+\.(?:[cm]?[jt]sx?|py|sh|rb)))['"]?$"#);

/// The script file a check runs (`node app/tests/x.js` gives `app/tests/x.js`), if any.
pub fn script_of(identity: &str) -> Option<(String, String)> {
    shell_words(identity).iter().skip(1).take(3).find_map(|t| {
        SCRIPT_PATH.captures(t).map(|c| (c[1].to_string(), c[2].to_string()))
    })
}

/// The folder a check ran in after its `cd`s (absolute, against `root`), or None without a `cd`. A target
/// built from a variable other than `$HOME` is unknown, so the result is None.
pub fn cd_base(cds: &[String], root: &Path) -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut at: Option<PathBuf> = None;
    for d in cds {
        let d = d.trim_matches(|c| c == '"' || c == '\'');
        let rest = d.strip_prefix("~/").or_else(|| d.strip_prefix("$HOME/"));
        if rest.is_none() && d.contains('$') {
            return None;
        }
        let here = at.clone().unwrap_or_else(|| root.to_path_buf());
        let next = match rest {
            Some(r) => Path::new(&home).join(r),
            None => here.join(d),
        };
        // `a/../b` and `./x` read as the same folder as `b` and `x`
        let mut clean = PathBuf::new();
        for c in next.components() {
            match c {
                std::path::Component::ParentDir => {
                    clean.pop();
                }
                std::path::Component::CurDir => {}
                other => clean.push(other),
            }
        }
        at = Some(clean);
    }
    at
}

/// True for a cargo command whose result does not depend on the folder inside its workspace: it names its
/// packages (`-p`, `--package`) or the whole workspace (`--workspace`, `--all`).
fn cargo_any_folder(identity: &str) -> bool {
    let ws = shell_words(identity);
    ws.first().map(String::as_str) == Some("cargo")
        && ws.iter().any(|t| matches!(t.as_str(), "-p" | "--package" | "--workspace" | "--all") || t.starts_with("--package="))
}

/// The cargo workspace root holding `dir`: the nearest folder up whose Cargo.toml has `[workspace]`, else
/// the nearest Cargo.toml's folder.
fn cargo_workspace(dir: &Path) -> Option<PathBuf> {
    let mut nearest = None;
    for a in dir.ancestors() {
        let toml = a.join("Cargo.toml");
        if toml.is_file() {
            if read_text(&toml).contains("[workspace]") {
                return Some(a.to_path_buf());
            }
            nearest.get_or_insert_with(|| a.to_path_buf());
        }
    }
    nearest
}

/// True when the script or cargo test target a check ran no longer exists (a throwaway debug script).
pub fn script_gone(identity: &str, base: &Path) -> bool {
    if !base.is_dir() {
        return false;
    }
    if let Some((path, _)) = script_of(identity) {
        return !base.join(path).exists();
    }
    let words = shell_words(identity);
    if words.first().map(String::as_str) == Some("cargo")
        && let Some(i) = words.iter().position(|t| t == "--test")
        && let Some(name) = words.get(i + 1)
        && base.join("Cargo.toml").is_file()
    {
        let file = format!("{name}.rs");
        let mut dirs = vec![base.join("tests")];
        for sub in ["", "crates"] {
            if let Ok(rd) = std::fs::read_dir(base.join(sub)) {
                dirs.extend(rd.flatten().map(|e| e.path().join("tests")));
            }
        }
        return !dirs.iter().any(|d| d.join(&file).is_file());
    }
    false
}

const NOISE_ARGS: &[&str] = &["--quiet", "-q", "--nocapture", "--no-fail-fast", "-v", "--verbose", "--"];
const BROAD_ARGS: &[&str] = &["--all-targets", "--workspace", "--all", "--all-features"];

/// True when a passing run of `wide` also covers `narrow`: same program and subcommand, and `wide` adds no
/// filter `narrow` lacks (`cargo test --quiet` covers `cargo test --lib proof`; `-p` packages must be a
/// subset of the wider run's).
pub fn covers(wide: &str, narrow: &str) -> bool {
    let (w, n) = (shell_words(wide), shell_words(narrow));
    if w.len() < 2 || n.len() < 2 || w[..2] != n[..2] {
        return false;
    }
    let split = |args: &[String], drop_broad: bool| {
        let (mut pkgs, mut other) = (BTreeSet::new(), BTreeSet::new());
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "-p" || a == "--package" {
                if let Some(v) = it.next() {
                    pkgs.insert(v.clone());
                }
            } else if !NOISE_ARGS.contains(&a.as_str()) && !(drop_broad && BROAD_ARGS.contains(&a.as_str())) {
                other.insert(a.clone());
            }
        }
        (pkgs, other)
    };
    let (wp, wo) = split(&w[2..], true);
    let (np, no) = split(&n[2..], false);
    (wp.is_empty() || (!np.is_empty() && np.is_subset(&wp))) && wo.is_subset(&no)
}

// ---------------------------------------------------------------- expected checks

const PM_RUN: &str = r"(?:npm|pnpm|yarn|bun)\s+(?:run(?:-script)?\s+)?";
const WRAPPERS: &[&str] =
    &["npx", "bunx", "pnpx", "cross-env", "dotenv", "env", "node", "uv", "poetry", "pipenv", "hatch"];
const TWO_WORD_TOOLS: &[&str] = &[
    "cargo", "go", "make", "next", "vite", "turbo", "nx", "deno", "bun", "python", "python3", "py", "dotnet", "mvn",
    "gradle", "./gradlew", "gradlew", "swift", "mix", "astro", "biome", "ruff", "playwright", "cypress",
];
pub const PACKAGE_SCRIPT_KINDS: &[(&str, &str)] = &[
    ("test", "test"),
    ("lint", "lint"),
    ("typecheck", "typecheck"),
    ("type-check", "typecheck"),
    ("build", "build"),
    ("check", "check"),
    ("e2e", "e2e"),
    ("test:e2e", "e2e"),
    ("format:check", "format"),
];
re!(TOOL_NAME, r"^[A-Za-z][\w.-]+$");

/// Regexes for the tools a script body or CI `run:` line calls, e.g. 'vitest run' -> `\bvitest\b`.
pub fn tool_patterns(body: &str) -> Vec<String> {
    let esc = regex::escape;
    let mut pats = Vec::new();
    for seg in split_segments(body) {
        let mut toks: Vec<&str> = seg.split_whitespace().filter(|t| !ENV_ASSIGN.is_match(t)).collect();
        while toks.first().is_some_and(|t| WRAPPERS.contains(t)) {
            toks.remove(0);
            while toks.first().is_some_and(|t| t.starts_with('-')) {
                toks.remove(0);
            }
            if toks.first() == Some(&"run") {
                toks.remove(0); // uv run / poetry run
            }
        }
        let Some(first) = toks.first() else { continue };
        let t0 = first.rsplit('/').next().unwrap_or(first);
        let pm3 = ["npm", "pnpm", "yarn"].contains(&t0);
        if read_only(t0) || (pm3 && toks.len() > 1 && ["ci", "install", "i"].contains(&toks[1])) {
            continue;
        }
        if (pm3 || t0 == "bun") && toks.len() >= 2 {
            let name = if (toks[1] == "run" || toks[1] == "run-script") && toks.len() >= 3 { toks[2] } else { toks[1] };
            if ["install", "ci", "i", "add"].contains(&name) {
                continue;
            }
            pats.push(format!(r"\b{PM_RUN}{}(?![\w:-])", esc(name)));
            continue;
        }
        if ["python", "python3", "py"].contains(&t0) && toks.len() >= 3 && toks[1] == "-m" {
            pats.push(format!(r"\b{}\b", esc(toks[2])));
            continue;
        }
        if (t0 == "turbo" || t0 == "nx") && toks.len() >= 3 && toks[1] == "run" {
            pats.push(format!(r"\b{}\b.*\b{}\b", esc(t0), esc(toks[2])));
            continue;
        }
        if TWO_WORD_TOOLS.contains(&t0) && toks.len() >= 2 && !toks[1].starts_with('-') {
            pats.push(format!(r"\b{}\b.*\b{}\b", esc(t0), esc(toks[1])));
            continue;
        }
        if TOOL_NAME.is_match(t0) {
            pats.push(format!(r"\b{}\b", esc(t0)));
        }
    }
    pats
}

fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

fn package_checks(root: &Path) -> Vec<ExpectedCheck> {
    let mut out = Vec::new();
    let p = root.join("package.json");
    if !p.is_file() {
        return out;
    }
    let Ok(bytes) = std::fs::read(&p) else { return out };
    let Ok(data) = serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&bytes)) else { return out };
    let Some(scripts) = data.get("scripts").and_then(|s| s.as_object()) else { return out };
    let pm = if root.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if root.join("yarn.lock").is_file() {
        "yarn"
    } else if root.join("bun.lockb").is_file() || root.join("bun.lock").is_file() {
        "bun"
    } else {
        "npm"
    };
    let mut taken: HashSet<&str> = HashSet::new();
    for &(script, kind) in PACKAGE_SCRIPT_KINDS {
        let Some(body) = scripts.get(script).and_then(|b| b.as_str()) else { continue };
        if taken.contains(kind) && kind != "check" {
            continue;
        }
        if script == "test" && body.contains("no test specified") {
            continue;
        }
        taken.insert(kind);
        let mut pats = vec![format!(r"\b{PM_RUN}{}(?![\w:-])", regex::escape(script))];
        if script == "test" {
            pats.push(r"\bnpm\s+t\b".to_string());
        }
        pats.extend(tool_patterns(body));
        let hint = if script == "test" { format!("{pm} test") } else { format!("{pm} run {script}") };
        let name = if kind != "check" {
            format!("{} ({hint})", kind_label(kind).unwrap_or(script))
        } else {
            hint.clone()
        };
        out.push(ExpectedCheck {
            name,
            kind: kind.into(),
            source: format!("package.json scripts.{script}"),
            patterns: dedupe(pats),
            ci_names: Vec::new(),
            hint: Some(hint),
        });
    }
    out
}

/// One job of a GitHub Actions workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowJob {
    pub id: String,
    pub name: Option<String>,
    pub runs: Vec<String>,
}

re!(JOBS_LINE, r"^jobs:\s*(#.*)?$");
re!(JOB_ID, r"^([A-Za-z0-9_\-]+)\s*:\s*$");
re!(JOB_NAME, r"^name\s*:\s*(.+?)\s*$");
re!(RUN_LINE, r"^(?:-\s+)?run\s*:\s*(.*)$");

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ').count()
}

fn strip_quotes(s: &str) -> &str {
    s.trim_matches(|c| c == '\'' || c == '"')
}

/// Jobs in a GitHub Actions workflow. A small indentation-based reader that understands the subset
/// workflows use (no anchors, no flow mappings across lines).
pub fn parse_workflow_jobs(text: &str) -> Vec<WorkflowJob> {
    let text = text.replace('\t', "  ");
    let lines = py_splitlines(&text);
    let n = lines.len();
    let mut jobs: Vec<WorkflowJob> = Vec::new();
    let Some(start) = lines.iter().position(|l| JOBS_LINE.is_match(l)) else { return jobs };
    let mut i = start + 1;
    let mut job_indent: Option<usize> = None;
    while i < n {
        let raw = lines[i];
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = indent_of(raw);
        if indent == 0 {
            break; // left the jobs block
        }
        let ji = *job_indent.get_or_insert(indent);
        if indent == ji {
            if let Some(m) = JOB_ID.captures(stripped) {
                jobs.push(WorkflowJob { id: m[1].to_string(), name: None, runs: Vec::new() });
            }
            i += 1;
            continue;
        }
        let Some(cur) = jobs.last_mut() else {
            i += 1;
            continue;
        };
        if indent == ji + 2
            && cur.name.is_none()
            && let Some(m) = JOB_NAME.captures(stripped)
        {
            cur.name = Some(strip_quotes(&m[1]).to_string());
        }
        if let Some(m) = RUN_LINE.captures(stripped) {
            let val = m[1].trim();
            if ["|", ">", "|-", ">-", "|+", ">+", ""].contains(&val) {
                let base = indent;
                i += 1;
                while i < n {
                    let nxt = lines[i];
                    if !nxt.trim().is_empty() && indent_of(nxt) <= base {
                        break;
                    }
                    if !nxt.trim().is_empty() {
                        cur.runs.push(nxt.trim().to_string());
                    }
                    i += 1;
                }
                continue;
            }
            cur.runs.push(strip_quotes(val).to_string());
        }
        i += 1;
    }
    jobs
}

fn read_text(p: &Path) -> String {
    std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn workflow_checks(root: &Path, known: &mut [ExpectedCheck]) -> Vec<ExpectedCheck> {
    let mut out = Vec::new();
    let wf_dir = root.join(".github").join("workflows");
    let Ok(entries) = std::fs::read_dir(&wf_dir) else { return out };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "yml" || x == "yaml"))
        .collect();
    files.sort();
    for f in files {
        let fname = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if fname.starts_with("awaito-") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&f) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for job in parse_workflow_jobs(&text) {
            let mut label = job.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| job.id.clone());
            if label.contains("${{") {
                label = job.id.clone();
            }
            let runs: Vec<&String> = job.runs.iter().filter(|r| !r.is_empty() && !r.starts_with('#')).collect();
            let mut kinds: Vec<String> = Vec::new();
            for r in &runs {
                for seg in split_segments(r) {
                    if let Some(k) = classify_segment(&seg).filter(|k| *k != "verify") {
                        kinds.push(k.to_string());
                    }
                }
            }
            if kinds.is_empty() {
                let probe = format!("{} {}", job.id.replace(['-', '_'], " "), job.name.clone().unwrap_or_default());
                let mut k = classify_segment(&probe).map(String::from);
                if k.is_none() {
                    let jk = job.id.to_lowercase();
                    k = ["test", "lint", "typecheck", "build", "e2e"]
                        .iter()
                        .find(|kk| jk.contains(*kk))
                        .map(|s| s.to_string());
                }
                let Some(k) = k else { continue }; // deploy, release, labeler...: not a check
                kinds.push(k);
            }
            // Fold into a known check when the job just runs it.
            let mut folded = false;
            for r in &runs {
                let segs = split_segments(r);
                for pc in known.iter_mut() {
                    if segs.iter().any(|s| pc.matches(s)) {
                        if !pc.ci_names.contains(&label) {
                            pc.ci_names.push(label.clone());
                        }
                        folded = true;
                    }
                }
            }
            if folded {
                continue;
            }
            let kind = kinds[0].clone();
            let mut pats = Vec::new();
            for r in &runs {
                for seg in split_segments(r) {
                    if classify_segment(&seg).is_some() {
                        pats.extend(tool_patterns(&seg));
                    }
                }
            }
            out.push(ExpectedCheck {
                name: format!("{} (CI job {label})", kind_label(&kind).unwrap_or(&kind)),
                kind,
                source: format!(".github/workflows/{fname} job {}", job.id),
                patterns: dedupe(pats),
                ci_names: vec![label],
                hint: runs.first().map(|r| one_line(r, 60)),
            });
        }
    }
    out
}

re!(PYTEST_WORD, r"\bpytest\b");

fn has_py_tests(root: &Path) -> bool {
    for d in ["tests", "test"] {
        let Ok(entries) = std::fs::read_dir(root.join(d)) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".py") && name.len() > 3 && name.starts_with("test") {
                return true;
            }
        }
    }
    false
}

fn python_checks(root: &Path) -> Vec<ExpectedCheck> {
    let mut out = Vec::new();
    let pyproject = read_text(&root.join("pyproject.toml"));
    let setup_cfg = read_text(&root.join("setup.cfg"));
    let tox = read_text(&root.join("tox.ini"));
    let has_tests = root.join("tests").is_dir() || root.join("test").is_dir();
    let pytest_cfg = pyproject.contains("[tool.pytest")
        || setup_cfg.contains("[tool:pytest]")
        || tox.contains("[pytest]")
        || root.join("pytest.ini").is_file()
        || root.join("conftest.py").is_file();
    let py_project = !pyproject.is_empty()
        || !setup_cfg.is_empty()
        || root.join("setup.py").is_file()
        || !tox.is_empty()
        || root.join("requirements.txt").is_file()
        || has_py_tests(root);
    if pytest_cfg || (has_tests && py_project) {
        let runner = if pytest_cfg || PYTEST_WORD.is_match(&format!("{pyproject}{setup_cfg}")) {
            "pytest"
        } else {
            "pytest or unittest"
        };
        out.push(ExpectedCheck {
            name: format!("Python tests ({runner})"),
            kind: "test".into(),
            source: if pyproject.is_empty() { "tests/" } else { "pyproject.toml / tests/" }.into(),
            patterns: [r"\bpytest\b", r"\bunittest\b", r"\btox\b", r"\bnox\b"].map(String::from).to_vec(),
            ci_names: Vec::new(),
            hint: Some(if runner == "pytest" { "pytest" } else { "python -m unittest" }.into()),
        });
    }
    let check = |name: &str, kind: &str, source: &str, pat: &str, hint: &str| ExpectedCheck {
        name: name.into(),
        kind: kind.into(),
        source: source.into(),
        patterns: vec![pat.into()],
        ci_names: Vec::new(),
        hint: Some(hint.into()),
    };
    if pyproject.contains("[tool.ruff") || root.join("ruff.toml").is_file() || root.join(".ruff.toml").is_file() {
        out.push(check("Lint (ruff)", "lint", "ruff config", r"\bruff\b(?!\s+format)", "ruff check ."));
    } else if setup_cfg.contains("[flake8]") || root.join(".flake8").is_file() {
        out.push(check("Lint (flake8)", "lint", "flake8 config", r"\bflake8\b", "flake8"));
    }
    if pyproject.contains("[tool.mypy") || setup_cfg.contains("[mypy") || root.join("mypy.ini").is_file() {
        out.push(check("Typecheck (mypy)", "typecheck", "mypy config", r"\bmypy\b", "mypy ."));
    } else if pyproject.contains("[tool.pyright") || root.join("pyrightconfig.json").is_file() {
        out.push(check("Typecheck (pyright)", "typecheck", "pyright config", r"\bpyright\b", "pyright"));
    }
    out
}

re!(MAKE_TARGET, r"(?m)^([A-Za-z][\w-]*)\s*:(?:[^=]|$)");

fn rust_go_make_checks(root: &Path) -> Vec<ExpectedCheck> {
    let mut out = Vec::new();
    let check = |name: &str, kind: &str, source: &str, pat: &str, hint: &str| ExpectedCheck {
        name: name.into(),
        kind: kind.into(),
        source: source.into(),
        patterns: vec![pat.into()],
        ci_names: Vec::new(),
        hint: Some(hint.into()),
    };
    if root.join("Cargo.toml").is_file() {
        out.push(check("Tests (cargo test)", "test", "Cargo.toml", r"\bcargo\s+(?:test|nextest)\b", "cargo test"));
        out.push(check("Lint (cargo clippy)", "lint", "Cargo.toml", r"\bcargo\s+clippy\b", "cargo clippy"));
        out.push(check(
            "Build (cargo check)",
            "build",
            "Cargo.toml",
            r"\bcargo\s+(?:check|build|clippy)\b",
            "cargo check",
        ));
    }
    if root.join("go.mod").is_file() {
        out.push(check("Tests (go test)", "test", "go.mod", r"\bgo\s+test\b", "go test ./..."));
    }
    let mut mk = read_text(&root.join("Makefile"));
    if mk.is_empty() {
        mk = read_text(&root.join("makefile"));
    }
    if !mk.is_empty() {
        let targets: HashSet<String> = MAKE_TARGET.captures_iter(&mk).map(|c| c[1].to_string()).collect();
        for (t, kind) in [("test", "test"), ("lint", "lint"), ("check", "check"), ("build", "build")] {
            if targets.contains(t) {
                out.push(check(
                    &format!("{} (make {t})", kind_label(kind).unwrap_or(kind)),
                    kind,
                    "Makefile",
                    &format!(r"\bmake\s+(?:-\S+\s+)*{t}\b"),
                    &format!("make {t}"),
                ));
            }
        }
    }
    out
}

/// Make targets that duplicate a package script of the same kind are dropped.
fn merge_same_kind(primary: Vec<ExpectedCheck>, extra: Vec<ExpectedCheck>) -> Vec<ExpectedCheck> {
    let kinds: HashSet<String> = primary.iter().map(|c| c.kind.clone()).collect();
    let mut out = primary;
    out.extend(extra.into_iter().filter(|c| !(kinds.contains(&c.kind) && c.source == "Makefile")));
    out
}

re!(DEPLOY_CHECK, r"(?i)vercel|netlify|cloudflare|pages|render|railway|fly|deploy|preview");
const DEPLOY_CONFIGS: &[&str] = &[
    "vercel.json", "netlify.toml", "wrangler.toml", "wrangler.json", "wrangler.jsonc", "render.yaml", "fly.toml",
    "railway.json", "railway.toml",
];

/// Every check this repo expects, in card order.
pub fn detect_expected_checks(repo_root: &Path, pr: Option<&PrInfo>) -> Vec<ExpectedCheck> {
    let mut extra = python_checks(repo_root);
    extra.extend(rust_go_make_checks(repo_root));
    let mut base = merge_same_kind(package_checks(repo_root), extra);
    let ci = workflow_checks(repo_root, &mut base); // CI jobs that just run a known check fold into it
    base.extend(ci);
    let has_deploy_cfg = DEPLOY_CONFIGS.iter().any(|f| repo_root.join(f).is_file());
    let pr_deploy =
        pr.is_some_and(|p| !p.deploys.is_empty() || p.checks.iter().any(|c| DEPLOY_CHECK.is_match(&c.name)));
    if has_deploy_cfg || pr_deploy {
        base.push(ExpectedCheck::new(
            "Preview deploy",
            "preview",
            if pr_deploy { "PR deploy check or comment" } else { "deploy config in repo" },
        ));
    }
    base
}

// ---------------------------------------------------------------- CI cross-check

fn ci_for<'a>(check: Option<&ExpectedCheck>, kind: Option<&str>, pr: Option<&'a PrInfo>) -> Vec<&'a CiCheck> {
    let Some(pr) = pr.filter(|p| !p.checks.is_empty()) else { return Vec::new() };
    let names: Vec<String> = check.map(|c| c.ci_names.iter().map(|n| n.to_lowercase()).collect()).unwrap_or_default();
    let hits: Vec<&CiCheck> = pr
        .checks
        .iter()
        .filter(|c| {
            let cn = c.name.to_lowercase();
            names.iter().any(|n| cn == *n || cn.starts_with(&format!("{n} ")) || cn.starts_with(&format!("{n}(")))
        })
        .collect();
    if !hits.is_empty() || !names.is_empty() {
        return hits;
    }
    let Some(kind) = kind.filter(|k| *k != "verify" && *k != "preview") else { return Vec::new() };
    let words: Vec<&str> = match kind {
        "test" => vec!["test"],
        "lint" => vec!["lint", "clippy", "ruff", "eslint"],
        "typecheck" => vec!["type", "tsc", "mypy"],
        "build" => vec!["build"],
        "e2e" => vec!["e2e", "playwright", "cypress"],
        "format" => vec!["format", "prettier", "fmt"],
        "check" => vec!["check"],
        other => vec![other],
    };
    pr.checks.iter().filter(|c| words.iter().any(|w| c.name.to_lowercase().contains(w))).collect()
}

/// "CI: fail" beats "CI: pending" beats "CI: pass"; None when CI did not run it.
pub fn ci_label(runs: &[&CiCheck]) -> Option<&'static str> {
    let outs: Vec<&str> = runs.iter().map(|r| r.outcome()).collect();
    if outs.contains(&"fail") {
        Some("CI: fail")
    } else if outs.contains(&"pending") {
        Some("CI: pending")
    } else if outs.contains(&"pass") {
        Some("CI: pass")
    } else {
        None
    }
}

// ---------------------------------------------------------------- the four states

fn ts_of(c: &CommandRun) -> Option<&str> {
    nonempty(&c.ended_at).or(nonempty(&c.started_at))
}

/// When the check started; a run that began before a code change did not test that change, even if it
/// finished after it.
fn start_of(c: &CommandRun) -> Option<&str> {
    nonempty(&c.started_at).or(nonempty(&c.ended_at))
}

/// True when the committed tree differs between `sha` and HEAD (`git diff --quiet <sha>..HEAD` exits
/// non-zero). An unknown commit or a git error also counts as changed: nothing is assumed.
pub fn code_changed_since(repo_root: Option<&str>, sha: &str) -> bool {
    let Some(root) = repo_root.filter(|r| !r.is_empty()) else { return true };
    let range = format!("{sha}..HEAD");
    git(&["diff", "--quiet", &range, "--"], root).0 != 0
}

fn same_sha(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.filter(|s| !s.is_empty()), b.filter(|s| !s.is_empty())) {
        (Some(a), Some(b)) => {
            let (a, b) = (a.to_lowercase(), b.to_lowercase());
            a.starts_with(&b) || b.starts_with(&a)
        }
        _ => false,
    }
}

/// Notes and docs: editing them does not change what a check tests.
pub fn is_doc_file(path: &str) -> bool {
    let p = path.replace('\\', "/").to_ascii_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    [".md", ".mdx", ".markdown", ".rst", ".adoc"].iter().any(|e| name.ends_with(e))
        || p.starts_with("handover/")
        || p.contains("/handover/")
        || ["license", "licence", "changelog", "authors"].contains(&name)
}

/// The repository a folder belongs to (the nearest parent holding `.git`), or None.
fn repo_of(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|a| a.join(".git").exists()).map(Path::to_path_buf)
}

/// The last change to code in `repo`: the agent's own edits there (notes and docs left out), or a newer
/// uncommitted file on disk when `repo` is the card's repository. Edits in another repository do not count.
fn effective_last_edit(
    session: Option<&SessionRecord>,
    git: &GitInfo,
    repo: &Path,
    root: &Path,
) -> (Option<String>, Option<String>) {
    let base = session.and_then(|s| nonempty(&s.cwd)).map(PathBuf::from).unwrap_or_else(|| root.to_path_buf());
    let mut edit: Option<String> = None;
    for e in session.map(|s| s.edits.as_slice()).unwrap_or(&[]) {
        let p = Path::new(&e.path);
        let abs = if p.is_absolute() { p.to_path_buf() } else { base.join(p) };
        if is_doc_file(&e.path) || !abs.starts_with(repo) {
            continue;
        }
        if tsv(e.timestamp.as_deref()) > tsv(edit.as_deref()) {
            edit = e.timestamp.clone();
        }
    }
    if session.is_some_and(|s| s.edits.is_empty()) && repo == root {
        edit = session.and_then(|s| nonempty(&s.last_edit_at)).map(String::from);
    }
    let mut source = edit.as_ref().map(|_| "agent edit".to_string());
    if repo != root {
        return (edit, source);
    }
    if let Some(disk) = nonempty(&git.latest_dirty_mtime_iso) {
        let start = session.and_then(|s| nonempty(&s.started_at)).map_or(f64::NEG_INFINITY, |s| tsv(Some(s)));
        let d = tsv(Some(disk));
        if d >= start && d > tsv(edit.as_deref()) + 1.0 {
            edit = Some(disk.to_string());
            source = Some(match nonempty(&git.latest_dirty_file) {
                Some(f) => format!("file on disk ({f})"),
                None => "file on disk".into(),
            });
        }
    }
    (edit, source)
}

fn derive_state(pr: Option<&PrInfo>, git: &GitInfo, deploys: &[DeployLink]) -> String {
    let has = |kind: &str| deploys.iter().any(|d| d.kind == kind);
    let s = match pr.map(|p| p.state.as_str()) {
        Some("MERGED") => {
            if has("live") {
                "Merged, live"
            } else {
                "Merged"
            }
        }
        Some("OPEN") if pr.is_some_and(|p| p.is_draft) => {
            if has("preview") {
                "On preview"
            } else {
                "Pushed (draft PR)"
            }
        }
        Some("OPEN") => {
            if has("preview") {
                "In review, on preview"
            } else {
                "In review"
            }
        }
        Some("CLOSED") => "PR closed without merge",
        _ if git.upstream.is_some() && git.ahead_of_upstream == Some(0) => "Pushed",
        _ => "Written",
    };
    s.to_string()
}

fn state_detail(git: &GitInfo) -> Option<String> {
    let mut bits = Vec::new();
    match git.ahead_of_upstream {
        Some(n) if n != 0 => bits.push(format!("{n} local commit{} not pushed", if n != 1 { "s" } else { "" })),
        _ if git.upstream.is_none() && git.is_repo && git.branch.is_some() => bits.push("branch not pushed".into()),
        _ => {}
    }
    if !git.dirty_files.is_empty() {
        let n = git.dirty_files.len();
        bits.push(format!("{n} uncommitted file{}", plural(n)));
    }
    (!bits.is_empty()).then(|| bits.join(", "))
}

fn what_changed(pr: Option<&PrInfo>, git: &GitInfo) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(p) = pr.filter(|p| !p.title.is_empty()) {
        out.push(p.title.clone());
    }
    let subjects: Vec<&String> = git.commit_subjects.iter().filter(|s| pr.is_none_or(|p| **s != p.title)).collect();
    if !subjects.is_empty() {
        let shown: Vec<&String> = subjects.iter().take(3).copied().collect();
        let total = git.commit_subjects.len() as i64;
        let more = if git.commits_since_base <= total {
            total - shown.len() as i64
        } else {
            git.commits_since_base - shown.len() as i64
        };
        let mut line =
            format!("Commits: {}", shown.iter().map(|s| one_line(s, 70)).collect::<Vec<_>>().join("; "));
        if more > 0 {
            line.push_str(&format!(" (+{more} more)"));
        }
        out.push(line);
    }
    if !git.changed_files.is_empty() {
        let n = git.changed_files.len();
        let shown: Vec<String> = git.changed_files.iter().take(5).map(|f| format!("`{f}`")).collect();
        let mut line = format!("{n} file{} changed: {}", plural(n), shown.join(", "));
        if n > 5 {
            line.push_str(&format!(" (+{} more)", n - 5));
        }
        out.push(line);
    }
    if out.is_empty() {
        out.push("No changes found in git".into());
    }
    out
}

re!(REDIRECT, r"^(?:\d*|&)>>?(?:&\d+|\S+)?$|^\d*<\S*$");

/// What a check run is, for grouping repeat runs: the command without env assignments, prefixes,
/// redirections and later pipes. `cargo test --quiet > a.log 2>&1` and `cargo test --quiet | tail` are the
/// same check, so a later clean run of it replaces an older piped one on the card.
pub fn check_identity(shown: &str) -> String {
    let head = shown.split(" | ").next().unwrap_or(shown);
    let words = shell_words(head);
    let toks: Vec<&str> = words.iter().map(String::as_str).collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        if out.is_empty() && (ASSIGN.is_match(t) || PREFIX_WORDS.contains(&t) || BODY_WORDS.contains(&t)) {
            i += 1;
            continue;
        }
        if REDIRECT.is_match(t) {
            // a bare `>` or `2>` takes the next word as its file
            let bare = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&').trim_start_matches('>').is_empty();
            i += if bare { 2 } else { 1 };
            continue;
        }
        if out.is_empty() && t == "timeout" {
            // `timeout 300 cmd`: skip its options and duration
            i += 1;
            while i < toks.len() && (toks[i].starts_with('-') || toks[i].starts_with(|c: char| c.is_ascii_digit())) {
                i += 1;
            }
            continue;
        }
        out.push(t);
        i += 1;
    }
    // a launcher in front (`agent-browser-mcp --script -- node t.js`): the check is what follows `--`
    if let Some(at) = out.iter().position(|t| *t == "--") {
        let rest = out[at + 1..].join(" ");
        if classify_segment(&rest).is_some() && classify_segment(&out[..at].join(" ")).is_none() {
            return check_identity(&rest);
        }
    }
    // `"a b"`, `'a b'` and `a\ b` are the same word; cargo's output flags do not change what is checked
    let cargo = out.first() == Some(&"cargo");
    if cargo {
        out.retain(|t| !CARGO_NOISE.contains(t));
        if out.last() == Some(&"--") {
            out.pop();
        }
    }
    let words: Vec<String> = out
        .iter()
        .map(|t| {
            let w = unquote(t);
            if w.is_empty() || w.contains(char::is_whitespace) { format!("\"{w}\"") } else { w }
        })
        .collect();
    canonical_order(words).join(" ")
}

/// Value-taking cargo flags: `-p x` is one unit when flags are put in order.
const CARGO_VALUE_FLAGS: &[&str] = &[
    "-p", "--package", "--bin", "--test", "--bench", "--example", "--features", "-F", "--manifest-path", "--target",
    "--target-dir", "-j", "--jobs", "--profile", "--exclude", "--config", "-Z",
];
/// Linters whose files and flags can come in any order.
const ANY_ORDER: &[&str] = &[
    "ruff", "eslint", "prettier", "biome", "black", "flake8", "pylint", "mypy", "pyright", "stylelint", "shellcheck",
    "rustfmt", "isort",
];

/// Flags and arguments in a fixed order where order does not change what runs: `cargo test --locked
/// --offline -p a` and `cargo test -p a --offline --locked` are the same check, as are `ruff check b a` and
/// `ruff check a b`.
fn canonical_order(mut words: Vec<String>) -> Vec<String> {
    // a tool called through its install folder is the same tool: `/usr/bin/codesign`, `~/.cargo/bin/rustfmt` and
    // `node_modules/.bin/eslint` are `codesign`, `rustfmt` and `eslint`; a script path keeps its folder
    if let Some(w) = words.first_mut()
        && let Some((dir, name)) = w.rsplit_once('/')
        && (dir.ends_with("/bin") || dir.ends_with("/sbin") || dir.ends_with("/.bin") || dir == "~/.cargo/bin")
        && !name.is_empty()
    {
        *w = name.to_string();
    }
    let Some(first) = words.first().map(String::as_str) else { return words };
    if first == "cargo" {
        // `cargo [+toolchain] sub ...`; arguments after `--` go to the test binary and keep their order
        let Some(sub) = words.iter().skip(1).position(|w| !w.starts_with(['-', '+'])).map(|p| p + 1) else {
            return words;
        };
        let end = words.iter().position(|w| w == "--").unwrap_or(words.len());
        if end <= sub {
            return words;
        }
        let mut units: Vec<String> = Vec::new();
        let mut pos: Vec<String> = Vec::new();
        let mut i = sub + 1;
        while i < end {
            let w = &words[i];
            if CARGO_VALUE_FLAGS.contains(&w.as_str()) && i + 1 < end {
                units.push(format!("{w} {}", words[i + 1]));
                i += 2;
            } else if w.starts_with('-') {
                units.push(w.clone());
                i += 1;
            } else {
                pos.push(w.clone());
                i += 1;
            }
        }
        units.sort();
        let mut out: Vec<String> = words[..=sub].to_vec();
        out.extend(pos);
        out.extend(units);
        out.extend(words[end..].iter().cloned());
        return out;
    }
    let tool = first.rsplit('/').next().unwrap_or(first);
    if ANY_ORDER.contains(&tool) {
        let keep = if words.get(1).is_some_and(|w| ["check", "format", "lint", "ci"].contains(&w.as_str())) { 2 } else { 1 };
        let mut rest: Vec<String> = words[keep.min(words.len())..].to_vec();
        rest.sort();
        let mut out = words[..keep.min(words.len())].to_vec();
        out.extend(rest);
        return out;
    }
    words
}

const CARGO_NOISE: &[&str] = &["--quiet", "-q", "--verbose", "-v", "--nocapture"];

/// A shell word with its quotes and backslash escapes removed (`"a b"`, `'a b'`, `a\ b` all give `a b`).
fn unquote(t: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut chars = t.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '\'') | (None, '"') => quote = Some(ch),
            (Some(q), c) if c == q => quote = None,
            (None, '\\') | (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            }
            (_, c) => out.push(c),
        }
    }
    out
}

type Run<'s> = (&'s CommandRun, Option<String>, String, Option<String>);

struct Group<'s> {
    exp: Option<ExpectedCheck>,
    kind: String,
    /// What the runs share ([`check_identity`]) and the folder they `cd` into ("" for none).
    ident: String,
    base: String,
    runs: Vec<Run<'s>>,
}

/// Build the evidence. `git` and `expected` are collected when None; `now` defaults to the current time.
pub fn build_evidence(
    cwd: &str,
    session: Option<&SessionRecord>,
    pr: Option<&PrInfo>,
    git: Option<GitInfo>,
    expected: Option<Vec<ExpectedCheck>>,
    now: Option<&str>,
) -> HandoffEvidence {
    build_evidence_with(cwd, session, pr, git, expected, now, &code_changed_since)
}

/// [`build_evidence`] with the HEAD-drift check injected (tests replace `git diff --quiet`).
pub fn build_evidence_with(
    cwd: &str,
    session: Option<&SessionRecord>,
    pr: Option<&PrInfo>,
    git: Option<GitInfo>,
    expected: Option<Vec<ExpectedCheck>>,
    now: Option<&str>,
    changed_since: &dyn Fn(Option<&str>, &str) -> bool,
) -> HandoffEvidence {
    let git = git.unwrap_or_else(|| collect_git_info(cwd, pr.and_then(|p| p.base_ref.as_deref())));
    let root = PathBuf::from(nonempty(&git.repo_root).unwrap_or(cwd));
    let expected = expected.unwrap_or_else(|| detect_expected_checks(&root, pr));
    let generated = now.filter(|n| !n.is_empty()).map(String::from).unwrap_or_else(now_iso);
    let (edit_at, edit_source) = effective_last_edit(session, &git, &root, &root);
    let read_only = edit_at.is_none()
        && session.is_some_and(|s| {
            s.edits.is_empty() && nonempty(&s.last_edit_at).is_none() && !s.commands.iter().any(|c| writes(&c.command))
        });

    // One entry per check a command ran: a loop body counts once per loop value, and a command running
    // several checks (`tsc | tail; eslint src; vitest run`) gives one entry per check.
    let mut found: Vec<(CommandRun, CheckMatch, String, Option<String>, String, String)> = Vec::new();
    for c in session.map(|s| s.commands.as_slice()).unwrap_or(&[]) {
        let all = checks_in(&c.command, &expected, REPORT.is_match(&c.output_excerpt));
        // `check; echo "EXIT=$?"` prints each check's own code: the n-th check with a prefix reads the n-th
        // printed code, and only when the counts agree (a cut-off output says nothing)
        let mut seen: HashMap<String, usize> = HashMap::new();
        for mut m in all.iter().cloned() {
            let mut run = c.clone();
            if let Some(p) = m.echo_prefix.clone() {
                let nth = *seen.entry(p.clone()).and_modify(|n| *n += 1).or_insert(0);
                let want = all.iter().filter(|o| o.echo_prefix.as_deref() == Some(p.as_str())).count();
                let re = Regex::new(&format!(r"(?m)^\s*{}\s*(-?[0-9]+)\s*$", regex::escape(&p))).expect("escaped");
                let codes: Vec<i64> = re.captures_iter(&c.output_excerpt).filter_map(|x| x[1].parse().ok()).collect();
                if codes.len() == want
                    && let Some(&code) = codes.get(nth)
                {
                    run.exit_code = Some(code);
                    run.status = if code == 0 { CommandStatus::Passed } else { CommandStatus::Failed };
                    m.note = None;
                }
            }
            if m.ok_if_zero && run.exit_code == Some(0) && run.status != CommandStatus::Unknown {
                m.note = None;
            }
            if run.exit_code == Some(0) && printed_failure(&c.output_excerpt) {
                m.note = Some("it printed a failure but exited 0, so the exit code proves nothing".into());
            }
            let variants = if m.each.is_empty() { vec![(m.shown.clone(), m.rerun.clone())] } else { m.each.clone() };
            for (shown, rerun) in variants {
                let src = if shown.is_empty() { c.command.clone() } else { shown.clone() };
                let raw = one_line(&check_identity(&src), 200);
                let filled = m.values.iter().fold(src, |t, (k, v)| fill_var(&t, k, &shell_quote(v)));
                let ident = one_line(&check_identity(&filled), 200);
                // the row shows the value (`codesign --verify /a/X.app`), so runs on two values read apart
                let shown = if m.values.is_empty() || shown.is_empty() { shown } else { filled };
                found.push((run.clone(), m.clone(), shown, rerun, ident, raw));
            }
        }
    }
    // Group check commands by what they check; the latest run of each decides its bucket.
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    // `codesign "$B"` failing in a command that never set `$B`, when other runs of it set `$B` themselves,
    // ran with an empty value: it says nothing about the code
    let set_vars: HashSet<(&str, &str)> =
        found.iter().flat_map(|(_, m, _, _, _, raw)| m.set_here.iter().map(move |v| (raw.as_str(), v.as_str()))).collect();
    for (c, m, shown, rerun, ident, raw) in &found {
        let failed = c.status == CommandStatus::Failed || c.exit_code.is_some_and(|x| x != 0);
        if failed && m.unset.iter().any(|v| set_vars.contains(&(raw.as_str(), v.as_str()))) {
            continue;
        }
        // a folder that is gone (a throwaway checkout) cannot be rerun; its runs count with the repo's own
        let base_dir = cd_base(&m.cds, &root).map(|b| if b.is_dir() || !root.is_dir() { b } else { root.clone() });
        // `cargo build -p x` builds the same thing from any folder of its workspace
        let base_dir = base_dir.map(|b| if cargo_any_folder(ident) { cargo_workspace(&b).unwrap_or(b) } else { b });
        if m.expected.is_none() && script_gone(ident, base_dir.as_deref().unwrap_or(&root)) {
            continue; // a throwaway script that is gone proves nothing about the code now
        }
        let base = base_dir.map(|b| b.to_string_lossy().trim_end_matches('/').to_string()).unwrap_or_default();
        let key = match m.expected {
            Some(e) => e.name.clone(),
            None => format!("cmd:{base}\u{0}{ident}"),
        };
        let gi = *index.entry(key).or_insert_with(|| {
            groups.push(Group { exp: m.expected.cloned(), kind: m.kind.clone(), ident: ident.clone(), base, runs: Vec::new() });
            groups.len() - 1
        });
        groups[gi].runs.push((c, m.note.clone(), shown.clone(), rerun.clone()));
    }
    // a session that ran checks, or has a PR, is checking a change: its unrun checks still count
    let read_only = read_only && groups.is_empty() && pr.is_none();

    let mut ran: Vec<CheckEntry> = Vec::new();
    let mut unverified: Vec<CheckEntry> = Vec::new();
    let mut covered: HashSet<String> = HashSet::new();
    // (index into ran or unverified, group) for the coverage pass below
    let mut ran_of: Vec<(usize, usize)> = Vec::new();
    let mut unv_of: Vec<(usize, usize)> = Vec::new();
    for (gi, g) in groups.iter_mut().enumerate() {
        g.runs.sort_by(|a, b| tsv(ts_of(a.0)).total_cmp(&tsv(ts_of(b.0))));
        // The latest run whose exit code is the check's decides; a piped or backgrounded run only decides when
        // no trustworthy run exists. So a clean rerun supersedes older unverified runs of the same check.
        let trusted = |r: &&Run| {
            r.1.is_none() && r.0.status != CommandStatus::Unknown && (r.0.exit_code.is_some() || r.0.status == CommandStatus::Failed)
        };
        let (c, note, shown, rerun) =
            g.runs.iter().rev().find(trusted).or_else(|| g.runs.last()).expect("a group has runs");
        let exp = g.exp.as_ref();
        let name = match (exp, script_of(&g.ident)) {
            (Some(e), _) => e.name.clone(),
            (None, Some((_, file))) => format!("{} · {file}", kind_label(&g.kind).unwrap_or("Check")),
            (None, None) => kind_label(&g.kind).unwrap_or("Check").to_string(),
        };
        let ci = ci_label(&ci_for(exp, Some(&g.kind), pr)).unwrap_or("local only");
        let at = ts_of(c).map(String::from);
        let shown_cmd = if shown.is_empty() { &c.command } else { shown };
        let mut entry = CheckEntry {
            name,
            kind: Some(g.kind.clone()),
            command: Some(one_line(&redact_text(&display_command(shown_cmd)), 90)),
            exit_code: c.exit_code,
            status: Some(c.status.as_str().to_string()),
            at,
            ci: Some(ci.to_string()),
            runs: g.runs.len() as u32,
            source: exp.map(|e| e.source.clone()),
            rerun: rerun.as_deref().map(|r| one_line(&redact_text(r), 2000)),
            ..Default::default()
        };
        if let Some(e) = exp {
            covered.insert(e.name.clone());
        }
        let start = start_of(c);
        if c.status == CommandStatus::Unknown || (c.exit_code.is_none() && c.status != CommandStatus::Failed) {
            entry.reason = Some("no exit code in the session log".into());
            unv_of.push((unverified.len(), gi));
            unverified.push(entry);
        } else if let Some(n) = note {
            entry.reason = Some(n.clone());
            unv_of.push((unverified.len(), gi));
            unverified.push(entry);
        } else if let Some((g_at, g_src)) = {
            // edits count only in the repository the check ran in
            let repo = (!g.base.is_empty()).then(|| repo_of(Path::new(&g.base))).flatten().unwrap_or_else(|| root.clone());
            let (at, src) = if repo == root { (edit_at.clone(), edit_source.clone()) } else { effective_last_edit(session, &git, &repo, &root) };
            at.filter(|a| tsv(start) < tsv(Some(a))).map(|a| (a, src))
        } {
            let edit_v = tsv(Some(&g_at));
            // show the day when the run and the edit fall on different days
            let days = (tsv(start).div_euclid(86_400.0) - edit_v.div_euclid(86_400.0)).abs() >= 1.0;
            let mut when = fmt_time(start, days);
            if let (Some(_), Some(end)) = (nonempty(&c.started_at), nonempty(&c.ended_at))
                && tsv(Some(end)) >= edit_v
            {
                when = format!("{when} to {}", fmt_time(Some(end), days));
            }
            let mut reason = format!("ran {when}, code changed {}", fmt_time(Some(&g_at), days));
            if let Some(src) = g_src.as_deref().filter(|s| *s != "agent edit") {
                reason.push_str(&format!(" ({src})"));
            }
            entry.reason = Some(reason);
            unv_of.push((unverified.len(), gi));
            unverified.push(entry);
        } else if let (Some(h), Some(head)) = (nonempty(&c.head), nonempty(&git.head_sha))
            && !same_sha(Some(h), Some(head))
            && changed_since(git.repo_root.as_deref(), h)
        {
            let now_short = nonempty(&git.short_sha).map(String::from).unwrap_or_else(|| first_chars(head, 7));
            entry.reason = Some(format!("ran at {}, HEAD is now {now_short}", first_chars(h, 7)));
            unv_of.push((unverified.len(), gi));
            unverified.push(entry);
        } else {
            ran_of.push((ran.len(), gi));
            ran.push(entry);
        }
    }

    // A clean, passing run of a wider command in the same folder covers narrower unverified ones that ran
    // before it: `cargo test --quiet` passing at 12:10 covers `cargo test --lib proof | grep` from 11:40.
    let latest = |gi: usize| groups[gi].runs.iter().map(|r| tsv(ts_of(r.0))).fold(f64::MIN, f64::max);
    let mut drop: HashSet<usize> = HashSet::new();
    for &(ui, ug) in &unv_of {
        let g = &groups[ug];
        let wider = ran_of.iter().any(|&(ri, rg)| {
            let h = &groups[rg];
            rg != ug
                && ran[ri].status.as_deref() == Some("passed")
                && h.base == g.base
                && h.kind == g.kind
                && tsv(ran[ri].at.as_deref()) >= latest(ug)
                && covers(&h.ident, &g.ident)
        });
        if wider {
            drop.insert(ui);
        }
    }
    let mut i = 0;
    unverified.retain(|_| {
        i += 1;
        !drop.contains(&(i - 1))
    });

    let pr_head = pr.and_then(|p| nonempty(&p.head_sha));
    let head_mismatch = matches!((pr_head, nonempty(&git.head_sha)), (Some(a), Some(b)) if a != b);
    let short_display = git.short_sha.clone().unwrap_or_else(|| "None".into());

    let mut not_run: Vec<CheckEntry> = Vec::new();
    for exp in &expected {
        if exp.kind == "preview" {
            if pr.is_some_and(|p| p.deploys.iter().any(|d| d.kind == "preview")) {
                continue;
            }
            let reason = if pr.is_some() { "no preview URL found on the PR" } else { "no PR, so no preview to check" };
            not_run.push(CheckEntry {
                name: exp.name.clone(),
                kind: Some("preview".into()),
                origin: "expected".into(),
                reason: Some(reason.into()),
                source: Some(exp.source.clone()),
                ..Default::default()
            });
            continue;
        }
        if covered.contains(&exp.name) {
            continue;
        }
        let ci_runs = if exp.ci_names.is_empty() { Vec::new() } else { ci_for(Some(exp), Some(&exp.kind), pr) };
        let label = ci_label(&ci_runs);
        if let Some(label @ ("CI: pass" | "CI: fail")) = label {
            let names: BTreeSet<&str> = ci_runs.iter().map(|r| r.name.as_str()).collect();
            let joined = names.into_iter().collect::<Vec<_>>().join(", ");
            let mut entry = CheckEntry {
                name: exp.name.clone(),
                kind: Some(exp.kind.clone()),
                origin: "ci".into(),
                ci: Some(label.into()),
                status: Some(if label == "CI: pass" { "ci-pass" } else { "ci-fail" }.into()),
                command: Some(first_chars(&joined, 90)),
                source: Some(exp.source.clone()),
                ..Default::default()
            };
            if head_mismatch {
                entry.reason = Some(format!(
                    "CI ran on PR head `{}`, local HEAD is `{short_display}`",
                    first_chars(pr_head.unwrap_or(""), 7)
                ));
                unverified.push(entry);
            } else if !git.dirty_files.is_empty() && label == "CI: pass" {
                let n = git.dirty_files.len();
                entry.reason = Some(format!(
                    "CI tested the pushed commit; {n} uncommitted local file{} {} not in it, not run locally",
                    plural(n),
                    if n != 1 { "are" } else { "is" }
                ));
                unverified.push(entry);
            } else {
                entry.reason = Some("not run locally".into());
                ran.push(entry);
            }
            continue;
        }
        not_run.push(CheckEntry {
            name: exp.name.clone(),
            kind: Some(exp.kind.clone()),
            origin: "expected".into(),
            source: Some(exp.source.clone()),
            command: exp.hint.clone(),
            reason: (label == Some("CI: pending")).then(|| "CI still running".to_string()),
            ..Default::default()
        });
    }

    if read_only {
        not_run.clear();
    }

    if head_mismatch {
        unverified.insert(
            0,
            CheckEntry {
                name: "PR head".into(),
                origin: "git".into(),
                reason: Some(format!(
                    "PR head is `{}` but local HEAD is `{short_display}`: push or pull before trusting CI results",
                    first_chars(pr_head.unwrap_or(""), 7)
                )),
                ..Default::default()
            },
        );
    }

    let claims: Vec<String> = session.map(|s| s.claims.iter().map(|c| redact_text(&c.text)).collect()).unwrap_or_default();
    let claims = claims[claims.len().saturating_sub(CLAIMS_ON_CARD)..].to_vec();
    let todos: Vec<String> = session
        .map(|s| {
            s.todos
                .iter()
                .filter(|t| t.status == "pending" || t.status == "in_progress")
                .map(|t| redact_text(&t.text))
                .collect()
        })
        .unwrap_or_default();

    let deploys: Vec<DeployLink> = pr.map(|p| p.deploys.clone()).unwrap_or_default();
    let reviewers: Vec<String> = pr.map(|p| p.requested_reviewers.clone()).unwrap_or_default();
    let (waiting, next_person) = if reviewers.is_empty() {
        ("Unassigned".to_string(), "Unassigned".to_string())
    } else {
        let who = reviewers.iter().map(|r| format!("@{r}")).collect::<Vec<_>>().join(", ");
        (format!("{who} for review, since {}", fmt_time(Some(&generated), true)), who)
    };

    let local_ran = ran.iter().any(|e| e.origin == "local");
    let age = if head_mismatch {
        "Unverified: local HEAD differs from PR HEAD".to_string()
    } else if unverified.iter().any(|e| e.origin == "local" && e.reason.as_deref().is_some_and(|r| r.starts_with("ran ")))
    {
        "Unverified: code changed after the last check run".to_string()
    } else if local_ran {
        format!("Fresh (matches HEAD {})", nonempty(&git.short_sha).unwrap_or("?"))
    } else if !unverified.is_empty() {
        "Unverified: no exit code for the checks that ran".to_string()
    } else {
        "No checks ran in this session".to_string()
    };

    HandoffEvidence {
        state: derive_state(pr, &git, &deploys),
        state_detail: state_detail(&git),
        what_changed: what_changed(pr, &git),
        generated_at: generated,
        pr: pr.cloned(),
        deploys,
        ran,
        unverified,
        not_run,
        agent_says: claims,
        still_open: todos,
        waiting_on: waiting,
        expected_result_date: "Not set".into(),
        next_person,
        evidence_age: age,
        effective_last_edit_at: edit_at,
        last_edit_source: edit_source,
        session_agent: session.map(|s| s.agent.clone()),
        session_id: session.map(|s| s.session_id.clone()),
        session_path: session.map(|s| s.path.clone()),
        git,
        expected,
        read_only,
    }
}

/// A command that may change files: git history moves, in-place edits, file tools, installs, or output
/// redirected into a file outside the temp folders. False positives only keep the old Not run list.
pub fn writes(command: &str) -> bool {
    WRITES.is_match(command)
        || FILE_REDIRECT.captures_iter(command).any(|c| {
            let to = c[1].trim_matches(['"', '\'']);
            !["/dev/", "/tmp/", "/private/tmp/", "/var/folders/", "$TMPDIR", "${TMPDIR"].iter().any(|t| to.starts_with(t))
        })
}
re!(
    WRITES,
    concat!(
        r"\bgit\s+(?:-C\s+\S+\s+)?(?:commit|merge|rebase|cherry-pick|am|apply|pull|reset|revert|restore|switch|checkout|stash|mv|rm)\b",
        r"|\bsed\s+(?:-\S+\s+)*-i|\bperl\s+-\S*i|\b(?:tee|mv|cp|rm|patch|touch|ln|truncate|apply_patch)\s",
        r"|\b(?:npm|pnpm|yarn|bun|cargo|pip3?|uv)\s+(?:install|add|i|remove|update)\b"
    )
);
re!(FILE_REDIRECT, r#"(?:^|[^0-9&>])>>?\s*("[^"]+"|'[^']+'|[^\s&|;)]+)"#);

#[cfg(test)]
mod git_status_tests {
    use super::*;

    #[test]
    fn copy_conflict_and_missing_upstream() {
        let info = read_status(concat!(
            "# branch.oid abcdef123456\0# branch.head topic\0# branch.upstream origin/gone\0",
            "2 C. N... 100644 100644 100644 a b C100 copy here\0? source\0",
            "u UU N... 100644 100644 100644 100644 a b c conflict path\0",
            "! ignored\0?  leading space\0"
        ));
        assert_eq!(info.dirty_files, ["copy here", "conflict path", " leading space"]);
        assert_eq!(info.upstream, None);
        assert_eq!(info.ahead_of_upstream, None);
    }
}
