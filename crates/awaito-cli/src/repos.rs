//! The multi-repo inbox: repos found from session folders, grouped by GitHub owner, with pins, mutes, the
//! setup state of each repo, and the signed-in GitHub account each owner posts as.
//!
//! GitHub tokens never leave this module as data. [`GhToken`] has no `Serialize` and a redacted `Debug`; a
//! token is read with `gh auth token --user <login>` for one command, passed to that command as `GH_TOKEN`,
//! and dropped. The user's active gh account is never changed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use awaito_card::{GhClient, SystemRunner, render_stale_workflow};
use awaito_sessions::discover::{DiscoverOptions, DiscoveryCache, FoundRepo, discover_repos, origin_url, repo_key};
use awaito_sessions::hooks;
use awaito_sessions::paths::{find_repo_root, normalize_cwd};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{ApiError, ApiResult, SetupResult, settings_have_hook, setup_repo};

// ---------------------------------------------------------------- validation

/// A GitHub login as gh prints it: 1 to 39 letters, digits, hyphens or underscores (enterprise managed users
/// have logins like `jdoe_acme`), not starting with a hyphen (GitHub refuses that too, and gh would read it as
/// an option). Anything else from the webview is refused before it reaches gh.
pub fn is_valid_login(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && !login.starts_with('-')
        && login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `owner/repo` with a valid owner and a repo name of letters, digits, `-`, `_` and `.` (not `.` or `..`).
pub fn is_owner_repo(s: &str) -> bool {
    let Some((owner, repo)) = s.split_once('/') else { return false };
    is_valid_login(owner)
        && (1..=100).contains(&repo.len())
        && repo != "."
        && repo != ".."
        && repo.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The repo root the app may run git and gh in: an existing folder that is the top of a git repo. Returns the
/// normalized root.
pub fn validate_repo_root(root: &str) -> ApiResult<String> {
    let bad = || ApiError::new("not_a_repo", "that folder is not the top of a git repository");
    if root.trim().is_empty() || root.contains('\0') {
        return Err(bad());
    }
    let norm = normalize_cwd(root);
    if !Path::new(&norm).is_absolute() || !Path::new(&norm).is_dir() {
        return Err(bad());
    }
    match find_repo_root(&norm) {
        Some(r) if r == norm => Ok(norm),
        _ => Err(bad()),
    }
}

/// `owner/repo` when `url` is a github.com remote; None for other hosts and local paths.
pub fn github_owner_repo(url: &str) -> Option<String> {
    let u = url.trim();
    let host = if let Some((_, rest)) = u.split_once("://") {
        let auth = rest.split('/').next()?;
        auth.rsplit('@').next()?.split(':').next()?.to_ascii_lowercase()
    } else {
        let (h, _) = u.split_once(':')?;
        h.rsplit('@').next()?.to_ascii_lowercase()
    };
    if host != "github.com" && host != "www.github.com" && host != "ssh.github.com" {
        return None;
    }
    crate::api::owner_repo_from_remote(u).filter(|r| is_owner_repo(r))
}

// ---------------------------------------------------------------- repos

/// One repo in the inbox.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoSummary {
    pub root: String,
    /// The repo's shared git dir: one value for the main checkout and every worktree, so a repo found from
    /// sessions and the same repo added by hand are listed once. Empty when unknown.
    pub common_dir: String,
    /// The GitHub repo name, else the folder name.
    pub name: String,
    /// GitHub owner; None when the repo has no github.com `origin`.
    pub owner: Option<String>,
    pub owner_repo: Option<String>,
    /// Sessions in the last 30 days.
    pub sessions: usize,
    /// Epoch seconds of the newest session, 0 when none.
    pub last_activity: f64,
    pub pinned: bool,
    pub muted: bool,
    /// Picked in the "Add repo" dialog rather than found from sessions.
    pub added: bool,
}

fn summary(root: &str, common_dir: &str, origin: Option<&str>, sessions: usize, last_activity: f64) -> RepoSummary {
    let owner_repo = origin.and_then(github_owner_repo);
    let folder = Path::new(root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.to_string());
    let (owner, name) = match owner_repo.as_deref().and_then(|r| r.split_once('/')) {
        Some((o, n)) => (Some(o.to_string()), n.to_string()),
        None => (None, folder),
    };
    RepoSummary {
        root: root.to_string(),
        common_dir: common_dir.to_string(),
        name,
        owner,
        owner_repo,
        sessions,
        last_activity,
        ..Default::default()
    }
}

/// Inbox rows for repos found by [`discover_repos`].
pub fn summarize_found(found: &[FoundRepo]) -> Vec<RepoSummary> {
    found.iter().map(|f| summary(&f.root, &f.common_dir, f.origin_url.as_deref(), f.sessions, f.last_activity)).collect()
}

/// Repos with sessions in the last `opts.days` days, as inbox rows.
pub fn discover_repo_summaries(opts: &DiscoverOptions, cache: &mut DiscoveryCache) -> Vec<RepoSummary> {
    summarize_found(&discover_repos(opts, cache))
}

/// The inbox row for a folder picked in the "Add repo" dialog, with no sessions counted. Keyed and rooted the
/// way discovery does it (the main checkout when it exists), so a repo added by hand and found from sessions is
/// one row.
pub fn summary_for_root(folder: &str) -> ApiResult<RepoSummary> {
    let folder_n = normalize_cwd(folder);
    let mut s = match repo_key(&folder_n) {
        Some(k) => summary(&k.inbox_root(), &k.key, origin_url(&k.common).as_deref(), 0, 0.0),
        None => {
            let root = find_repo_root(&folder_n)
                .ok_or_else(|| ApiError::new("not_a_repo", format!("{folder} is not in a git repository")))?;
            let origin = hooks::common_git_dir(&root).and_then(|c| origin_url(&c));
            summary(&root, "", origin.as_deref(), 0, 0.0)
        }
    };
    s.added = true;
    Ok(s)
}

/// `owner/repo` of the GitHub `origin` of the repo that holds `folder` (a main checkout or a worktree). None
/// when the folder is not in a repo or origin is not on github.com.
pub fn origin_github_repo(folder: &str) -> Option<String> {
    let k = repo_key(&normalize_cwd(folder))?;
    github_owner_repo(&origin_url(&k.common)?)
}

/// The key that makes two rows the same repo: the common git dir, else the root.
pub fn repo_identity(r: &RepoSummary) -> &str {
    if r.common_dir.is_empty() { &r.root } else { &r.common_dir }
}

/// Pinned and muted repo roots, saved by the app.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoPrefs {
    pub pinned: Vec<String>,
    pub muted: Vec<String>,
}

impl RepoPrefs {
    /// Pin or unpin (`kind` "pin") or mute or unmute (`kind` "mute") `root`. False for an unknown kind.
    pub fn set(&mut self, root: &str, kind: &str, on: bool) -> bool {
        let list = match kind {
            "pin" => &mut self.pinned,
            "mute" => &mut self.muted,
            _ => return false,
        };
        list.retain(|r| r != root);
        if on {
            list.push(root.to_string());
        }
        true
    }
}

/// Repos of one GitHub owner (or the repos with no GitHub remote, `owner` None).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OwnerGroup {
    pub owner: Option<String>,
    /// "acme · 4 repos"
    pub label: String,
    pub repos: Vec<RepoSummary>,
}

/// The grouped inbox. Muted repos are left out of the groups and listed apart, so one click unmutes them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Inbox {
    pub groups: Vec<OwnerGroup>,
    pub muted: Vec<RepoSummary>,
}

fn count_label(name: &str, n: usize) -> String {
    format!("{name} · {n} {}", if n == 1 { "repo" } else { "repos" })
}

/// One flat list, newest session first, then by name. A repo listed twice (found and added, by root or by
/// common git dir) is kept once.
pub fn recent_repos(repos: Vec<RepoSummary>) -> Vec<RepoSummary> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut all: Vec<RepoSummary> = Vec::new();
    for r in repos {
        let hit = seen.get(&r.root).or_else(|| seen.get(repo_identity(&r))).copied();
        if let Some(i) = hit {
            let e = &mut all[i];
            e.added |= r.added;
            e.sessions = e.sessions.max(r.sessions);
            e.last_activity = e.last_activity.max(r.last_activity);
            continue;
        }
        seen.insert(r.root.clone(), all.len());
        seen.insert(repo_identity(&r).to_string(), all.len());
        all.push(r);
    }
    all.sort_by(|a, b| {
        b.last_activity
            .total_cmp(&a.last_activity)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    all
}

/// Group repos by GitHub owner (case-insensitive). Within a group pinned repos come first, then the newest
/// activity. Groups holding a pin come first, then by newest activity; repos with no GitHub remote last.
/// A repo listed twice (found and added, by root or by common git dir) is kept once.
pub fn group_repos(repos: Vec<RepoSummary>, prefs: &RepoPrefs) -> Inbox {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut all: Vec<RepoSummary> = Vec::new();
    for mut r in repos {
        r.pinned = prefs.pinned.contains(&r.root);
        r.muted = prefs.muted.contains(&r.root);
        let hit = seen.get(&r.root).or_else(|| seen.get(repo_identity(&r))).copied();
        if let Some(i) = hit {
            let e = &mut all[i];
            e.added |= r.added;
            e.pinned |= r.pinned;
            e.muted |= r.muted;
            e.sessions = e.sessions.max(r.sessions);
            e.last_activity = e.last_activity.max(r.last_activity);
            continue;
        }
        seen.insert(r.root.clone(), all.len());
        seen.insert(repo_identity(&r).to_string(), all.len());
        all.push(r);
    }
    let by_recent = |a: &RepoSummary, b: &RepoSummary| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.last_activity.total_cmp(&a.last_activity))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    };
    let (mut muted, live): (Vec<_>, Vec<_>) = all.into_iter().partition(|r| r.muted);
    muted.sort_by(by_recent);
    let mut groups: Vec<OwnerGroup> = Vec::new();
    let mut index: HashMap<Option<String>, usize> = HashMap::new();
    for r in live {
        let key = r.owner.as_ref().map(|o| o.to_lowercase());
        let i = *index.entry(key).or_insert_with(|| {
            groups.push(OwnerGroup { owner: r.owner.clone(), ..Default::default() });
            groups.len() - 1
        });
        groups[i].repos.push(r);
    }
    for g in &mut groups {
        g.repos.sort_by(by_recent);
        g.label = count_label(g.owner.as_deref().unwrap_or("Not on GitHub"), g.repos.len());
    }
    let newest = |g: &OwnerGroup| g.repos.iter().map(|r| r.last_activity).fold(0.0, f64::max);
    groups.sort_by(|a, b| {
        a.owner
            .is_none()
            .cmp(&b.owner.is_none())
            .then_with(|| b.repos.iter().any(|r| r.pinned).cmp(&a.repos.iter().any(|r| r.pinned)))
            .then_with(|| newest(b).total_cmp(&newest(a)))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    Inbox { groups, muted }
}

// ---------------------------------------------------------------- setup per repo

/// Hook and workflow state of one repo, read from files only (no git, no gh).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupState {
    pub root: String,
    /// ready | missing
    pub hook: String,
    /// ready | missing | differs
    pub workflow: String,
    pub ready: bool,
}

/// The setup state of the repo at `root`. The hook counts as ready when it is in the project's or the
/// user's Claude Code settings.
pub fn repo_setup_state(root: &str) -> SetupState {
    let r = Path::new(root);
    let hook_ok = settings_have_hook(&hooks::claude_settings_path(Some(r), false))
        || settings_have_hook(&hooks::claude_settings_path(None, true));
    let wf = r.join(awaito_card::WORKFLOW_REL_PATH);
    let workflow = match std::fs::read(&wf) {
        Err(_) => "missing",
        Ok(b) if String::from_utf8_lossy(&b) == render_stale_workflow() => "ready",
        Ok(_) => "differs",
    };
    SetupState {
        root: root.to_string(),
        hook: if hook_ok { "ready" } else { "missing" }.into(),
        workflow: workflow.into(),
        ready: hook_ok && workflow == "ready",
    }
}

/// One file a bulk setup would write.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedFile {
    pub path: String,
    /// create | update
    pub action: String,
    /// hook | workflow
    pub kind: String,
}

/// What "Set up all repos" would write in one repo. Nothing is committed or pushed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPlanItem {
    pub root: String,
    pub files: Vec<PlannedFile>,
    /// A workflow file exists with other content; it is kept as it is.
    pub workflow_kept: bool,
}

/// The files a bulk setup would write in each repo: the project hook where no hook runs yet, and the
/// stale-mark workflow where none exists. A workflow with other content is never overwritten.
pub fn setup_plan(roots: &[String]) -> Vec<SetupPlanItem> {
    roots
        .iter()
        .map(|root| {
            let st = repo_setup_state(root);
            let mut files = Vec::new();
            if st.hook == "missing" {
                let p = hooks::claude_settings_path(Some(Path::new(root)), false);
                files.push(PlannedFile {
                    action: if p.is_file() { "update" } else { "create" }.into(),
                    path: p.to_string_lossy().into_owned(),
                    kind: "hook".into(),
                });
            }
            if st.workflow == "missing" {
                files.push(PlannedFile {
                    path: Path::new(root).join(awaito_card::WORKFLOW_REL_PATH).to_string_lossy().into_owned(),
                    action: "create".into(),
                    kind: "workflow".into(),
                });
            }
            SetupPlanItem { root: root.clone(), files, workflow_kept: st.workflow == "differs" }
        })
        .collect()
}

/// Run the plan from [`setup_plan`] for each root with [`setup_repo`]. Files are written only; nothing is
/// staged, committed or pushed.
///
/// `approved` is the list of file paths the user saw and approved. The plan is built again here, and when it
/// holds a write that is not in `approved` (for example a global hook was removed after the preview), nothing
/// is written and a `plan_changed` error asks the caller to show the plan again. Approved files that no longer
/// need writing are skipped.
pub fn setup_repos(roots: &[String], approved: &[String]) -> ApiResult<Vec<SetupResult>> {
    let plan = setup_plan(roots);
    let approved: HashSet<&str> = approved.iter().map(String::as_str).collect();
    if let Some(f) = plan.iter().flat_map(|p| &p.files).find(|f| !approved.contains(f.path.as_str())) {
        return Err(ApiError::new(
            "plan_changed",
            format!("the setup plan changed since you approved it ({} is new); check the plan again", f.path),
        ));
    }
    Ok(plan
        .into_iter()
        .filter(|p| !p.files.is_empty())
        .map(|p| {
            let hook = p.files.iter().any(|f| f.kind == "hook");
            let wf = p.files.iter().any(|f| f.kind == "workflow");
            setup_repo(&p.root, false, hook, wf, false)
        })
        .collect())
}

// ---------------------------------------------------------------- GitHub logins

/// One account gh is signed in to on github.com. Never carries a token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhLogin {
    pub login: String,
    /// gh's active account for github.com.
    pub active: bool,
}

fn push_login(out: &mut Vec<GhLogin>, login: &str, active: bool) {
    if !is_valid_login(login) {
        return;
    }
    if let Some(e) = out.iter_mut().find(|l| l.login.eq_ignore_ascii_case(login)) {
        e.active |= active;
    } else {
        out.push(GhLogin { login: login.to_string(), active });
    }
}

/// Logins from `gh auth status --hostname github.com --json hosts`. Accounts gh reports in an error state are
/// left out.
pub fn parse_auth_status_json(text: &str) -> Vec<GhLogin> {
    let mut out = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(text) else { return out };
    let Some(hosts) = v.get("hosts").and_then(Value::as_object) else { return out };
    for (host, list) in hosts {
        if !host.eq_ignore_ascii_case("github.com") {
            continue;
        }
        for acct in list.as_array().into_iter().flatten() {
            let ok = acct.get("state").and_then(Value::as_str).is_none_or(|s| s == "success");
            if let (true, Some(login)) = (ok, acct.get("login").and_then(Value::as_str)) {
                push_login(&mut out, login, acct.get("active").and_then(Value::as_bool).unwrap_or(false));
            }
        }
    }
    out
}

/// Logins from the plain text of `gh auth status` (older gh). Reads only the account lines; token lines are
/// never looked at.
pub fn parse_auth_status_text(text: &str) -> Vec<GhLogin> {
    let mut out = Vec::new();
    let mut host_ok = true;
    let mut last: Option<String> = None;
    for line in text.lines() {
        let t = line.trim().trim_start_matches(['✓', 'X', '✗', '-', '*', ' ']).trim();
        if !line.starts_with(' ') && !line.starts_with('\t') && !t.is_empty() && !t.contains(' ') {
            host_ok = t.eq_ignore_ascii_case("github.com");
            continue;
        }
        if !host_ok {
            continue;
        }
        let login = t
            .split_once(" account ")
            .or_else(|| t.split_once(" as "))
            .filter(|(head, _)| head.starts_with("Logged in to"))
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(|s| s.trim_end_matches(['.', ',']));
        if let Some(l) = login {
            push_login(&mut out, l, false);
            last = Some(l.to_string());
        } else if t.starts_with("Active account:")
            && let (Some(l), true) = (last.as_deref(), t.ends_with("true"))
        {
            push_login(&mut out, l, true);
        }
    }
    if out.len() == 1 && !out[0].active && !text.contains("Active account") {
        out[0].active = true; // old gh: one account per host, always the active one
    }
    out
}

/// The accounts gh is signed in to on github.com. Empty when gh is missing or signed out.
pub fn gh_logins() -> ApiResult<Vec<GhLogin>> {
    if !GhClient::system().gh_available() {
        return Err(ApiError::new("no_gh", "GitHub accounts come from the GitHub CLI (gh)"));
    }
    let cwd = std::env::temp_dir();
    let (code, out) = crate::api::run_out_env("gh", &["auth", "status", "--hostname", "github.com", "--json", "hosts"], &cwd, &[]);
    let logins = if code == 0 { parse_auth_status_json(&out) } else { Vec::new() };
    if !logins.is_empty() {
        return Ok(logins);
    }
    let (_, text) = crate::api::run_out_env("gh", &["auth", "status", "--hostname", "github.com"], &cwd, &[]);
    Ok(parse_auth_status_text(&text))
}

/// A GitHub token for one command. Not serializable, not cloneable, and its `Debug` hides the value.
pub struct GhToken(String);

/// The folder every gh command that carries a token runs in: the system temp folder, never a repo. gh runs git
/// in its working folder, and a repo's own `.git/config` (a hook, an fsmonitor, a credential helper) could read
/// `GH_TOKEN` from that git process's environment.
pub fn neutral_dir() -> PathBuf {
    std::env::temp_dir()
}

impl std::fmt::Debug for GhToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GhToken(<hidden>)")
    }
}

impl GhToken {
    /// The environment to give one gh command so it acts as this token's account. The token is a github.com
    /// token, so `GH_HOST` is pinned to github.com: a `GH_HOST` naming an enterprise host would otherwise send
    /// a hostless `gh -R owner/repo` (and the token with it) to that host.
    pub(crate) fn env(&self) -> [(&str, &str); 2] {
        [("GH_TOKEN", self.0.as_str()), ("GH_HOST", "github.com")]
    }

    /// A gh client whose every command acts as this token's account on github.com and runs in [`neutral_dir`].
    pub fn client(&self) -> GhClient {
        GhClient::new(
            SystemRunner::default()
                .with_env("GH_TOKEN", self.0.clone())
                .with_env("GH_HOST", "github.com")
                .with_fixed_cwd(neutral_dir()),
        )
    }
}

/// How long a token read with `gh auth token` is reused in memory. It is never written to disk.
pub const TOKEN_TTL: Duration = Duration::from_secs(300);

static TOKENS: LazyLock<Mutex<HashMap<String, (Instant, String)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The token gh holds for `login` on github.com (`gh auth token --user`). Does not change the active account.
/// A token read in the last [`TOKEN_TTL`] is reused, so a batch of checks runs `gh auth token` once per login.
pub fn login_token(login: &str) -> ApiResult<GhToken> {
    if !is_valid_login(login) {
        return Err(ApiError::new("bad_login", "that is not a GitHub login"));
    }
    let key = login.to_lowercase();
    if let Ok(map) = TOKENS.lock()
        && let Some((at, tok)) = map.get(&key)
        && at.elapsed() < TOKEN_TTL
    {
        return Ok(GhToken(tok.clone()));
    }
    let (code, out) = crate::api::run_out_env(
        "gh",
        &["auth", "token", "--hostname", "github.com", &format!("--user={login}")],
        &std::env::temp_dir(),
        &[],
    );
    let tok = out.trim();
    if code != 0 || tok.is_empty() || tok.chars().any(|c| c.is_whitespace() || c.is_control()) {
        if let Ok(mut map) = TOKENS.lock() {
            map.remove(&key);
        }
        return Err(ApiError::new("no_login", format!("gh is not signed in to GitHub as {login}")));
    }
    if let Ok(mut map) = TOKENS.lock() {
        map.insert(key, (Instant::now(), tok.to_string()));
    }
    Ok(GhToken(tok.to_string()))
}

/// Run `f` as `login` (a token for its gh commands), or as gh's active account when `login` is None. The
/// token is dropped when `f` returns.
pub fn with_login<T>(login: Option<&str>, f: impl FnOnce(Option<&GhToken>) -> ApiResult<T>) -> ApiResult<T> {
    match login.filter(|l| !l.is_empty()) {
        None => f(None),
        Some(l) => {
            let tok = login_token(l)?;
            f(Some(&tok))
        }
    }
}

/// Whether the token's account can read `owner/repo` (`gh api repos/{owner}/{repo}`): Some(true) when it can,
/// Some(false) when GitHub says not found or forbidden, None when gh failed for another reason (offline, rate
/// limited, timed out). A failed call is unknown, never "no access".
pub fn login_access(owner_repo: &str, token: &GhToken) -> Option<bool> {
    if !is_owner_repo(owner_repo) {
        return Some(false);
    }
    let path = format!("repos/{owner_repo}");
    let (code, out) = crate::api::run_out_env("gh", &["api", "--silent", &path], &neutral_dir(), &token.env());
    access_from_gh(code, &out)
}

/// Read `gh api --silent repos/...`'s exit code and output as [`login_access`] does.
pub fn access_from_gh(code: i32, out: &str) -> Option<bool> {
    if code == 0 {
        return Some(true);
    }
    // GitHub also answers 403 when the rate limit is spent: that says nothing about access.
    let low = out.to_ascii_lowercase();
    if low.contains("rate limit") || low.contains("x-ratelimit-remaining: 0") {
        return None;
    }
    let denied = ["HTTP 404", "HTTP 403", "Not Found"].iter().any(|m| out.contains(m));
    denied.then_some(false)
}

/// True when the token's account can read `owner/repo`.
pub fn login_can_see(owner_repo: &str, token: &GhToken) -> bool {
    login_access(owner_repo, token) == Some(true)
}

/// Which signed-in logins can read a repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoAccess {
    pub owner_repo: String,
    /// Logins that can read it.
    pub logins: Vec<String>,
    /// Logins whose check failed (offline, gh error): not known either way.
    pub unknown: Vec<String>,
    /// Some login has no answer yet and a check is running.
    pub pending: bool,
}

/// Run `check` on every item with `workers` threads pulling from one queue (no batches), and hand each result
/// to `done` as soon as it lands. Returns when every item is done.
pub fn run_queue<T: Sync, R>(items: &[T], workers: usize, check: impl Fn(&T) -> R + Sync, done: impl Fn(&T, R) + Sync) {
    let next = AtomicUsize::new(0);
    let workers = workers.clamp(1, items.len().max(1));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    done(item, check(item));
                }
            });
        }
    });
}

/// One (login, owner/repo) access check.
pub type AccessPair = (String, String);

/// Check each (login, repo) pair, 8 at a time from one queue, and report each answer through `done` as it
/// lands. A login gh holds no token for answers None for each of its repos. Tokens come from
/// [`login_token`]'s short memory cache and are dropped when this returns.
pub fn check_access(pairs: &[AccessPair], done: impl Fn(&str, &str, Option<bool>) + Sync) {
    let mut tokens: HashMap<String, Option<GhToken>> = HashMap::new();
    for (l, _) in pairs {
        tokens.entry(l.to_lowercase()).or_insert_with(|| login_token(l).ok());
    }
    run_queue(
        pairs,
        8,
        |(l, r)| tokens.get(&l.to_lowercase()).and_then(Option::as_ref).and_then(|t| login_access(r, t)),
        |(l, r), can| done(l, r, can),
    );
}

/// For each repo, the logins that can read it. Invalid repos and logins are skipped.
pub fn repo_access(owner_repos: &[String], logins: &[String]) -> Vec<RepoAccess> {
    let repos: Vec<&String> = owner_repos.iter().filter(|r| is_owner_repo(r)).collect();
    let ids: Vec<&String> = logins.iter().filter(|l| is_valid_login(l)).collect();
    let pairs: Vec<AccessPair> = repos.iter().flat_map(|r| ids.iter().map(|l| ((*l).clone(), (*r).clone()))).collect();
    let mut cache = AccessCache::default();
    let found = Mutex::new(Vec::new());
    check_access(&pairs, |l, r, can| {
        if let Ok(mut f) = found.lock() {
            f.push((l.to_string(), r.to_string(), can));
        }
    });
    let now = now_secs();
    for (l, r, can) in found.into_inner().unwrap_or_default() {
        cache.put(&l, &r, can, now);
    }
    let names: Vec<String> = repos.into_iter().cloned().collect();
    let ids: Vec<String> = ids.into_iter().cloned().collect();
    cache.snapshot(&names, &ids, false)
}

/// How long a known answer (can or cannot read) is trusted before it is checked again.
pub const ACCESS_TTL_SECS: u64 = 86_400;
/// How long a failed check waits before it is tried again.
pub const ACCESS_UNKNOWN_TTL_SECS: u64 = 120;

/// Seconds since 1970.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// One cached access answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessEntry {
    /// None when the check failed.
    pub can: Option<bool>,
    /// When it was checked, in seconds since 1970.
    pub at: u64,
}

/// Access answers by login and repo, kept in memory and saved (known answers only) so the next launch paints
/// them at once. Holds no token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessCache {
    /// `login\nowner/repo`, lowercase.
    pub entries: BTreeMap<String, AccessEntry>,
}

impl AccessCache {
    fn key(login: &str, repo: &str) -> String {
        format!("{}\n{}", login.to_lowercase(), repo.to_lowercase())
    }

    pub fn get(&self, login: &str, repo: &str) -> Option<AccessEntry> {
        self.entries.get(&Self::key(login, repo)).copied()
    }

    pub fn put(&mut self, login: &str, repo: &str, can: Option<bool>, now: u64) {
        self.entries.insert(Self::key(login, repo), AccessEntry { can, at: now });
    }

    /// True when the answer for this pair is recent enough to skip a check.
    pub fn fresh(&self, login: &str, repo: &str, now: u64) -> bool {
        self.get(login, repo).is_some_and(|e| {
            let ttl = if e.can.is_some() { ACCESS_TTL_SECS } else { ACCESS_UNKNOWN_TTL_SECS };
            now.saturating_sub(e.at) < ttl
        })
    }

    /// The pairs to check: every pair when `force`, else those with no answer or an old one.
    pub fn due(&self, repos: &[String], logins: &[String], now: u64, force: bool) -> Vec<AccessPair> {
        let mut out = Vec::new();
        for r in repos.iter().filter(|r| is_owner_repo(r)) {
            for l in logins.iter().filter(|l| is_valid_login(l)) {
                if force || !self.fresh(l, r, now) {
                    out.push((l.clone(), r.clone()));
                }
            }
        }
        out
    }

    /// What is known per repo right now, old answers included: an answer that is due for a check still shows
    /// until the check lands. `checking` marks repos with a login that has no answer at all as pending.
    pub fn snapshot(&self, repos: &[String], logins: &[String], checking: bool) -> Vec<RepoAccess> {
        let mut seen = HashSet::new();
        repos
            .iter()
            .filter(|r| is_owner_repo(r) && seen.insert(r.to_lowercase()))
            .map(|r| {
                let mut a = RepoAccess { owner_repo: r.clone(), ..Default::default() };
                for l in logins.iter().filter(|l| is_valid_login(l)) {
                    match self.get(l, r).map(|e| e.can) {
                        Some(Some(true)) => a.logins.push(l.clone()),
                        Some(Some(false)) => {}
                        Some(None) => a.unknown.push(l.clone()),
                        None if checking => a.pending = true,
                        None => a.unknown.push(l.clone()),
                    }
                }
                a
            })
            .collect()
    }

    /// The part worth saving: known answers younger than [`ACCESS_TTL_SECS`].
    pub fn to_save(&self, now: u64) -> AccessCache {
        AccessCache {
            entries: self
                .entries
                .iter()
                .filter(|(_, e)| e.can.is_some() && now.saturating_sub(e.at) < ACCESS_TTL_SECS)
                .map(|(k, e)| (k.clone(), *e))
                .collect(),
        }
    }
}

/// The default login per owner (lowercase key): the login that can read the most of that owner's repos,
/// ties going to gh's active account, then to a login named like the owner. Owners no login can see are
/// left out.
pub fn default_owner_logins(access: &[RepoAccess], logins: &[GhLogin]) -> BTreeMap<String, String> {
    let mut score: BTreeMap<String, HashMap<String, usize>> = BTreeMap::new();
    for a in access {
        let Some((owner, _)) = a.owner_repo.split_once('/') else { continue };
        let e = score.entry(owner.to_lowercase()).or_default();
        for l in &a.logins {
            *e.entry(l.clone()).or_default() += 1;
        }
    }
    let active = |l: &str| logins.iter().any(|g| g.active && g.login == l);
    score
        .into_iter()
        .filter_map(|(owner, counts)| {
            let best = counts.into_iter().max_by(|(la, ca), (lb, cb)| {
                ca.cmp(cb)
                    .then_with(|| active(la).cmp(&active(lb)))
                    .then_with(|| la.eq_ignore_ascii_case(&owner).cmp(&lb.eq_ignore_ascii_case(&owner)))
                    .then_with(|| lb.cmp(la))
            })?;
            Some((owner, best.0))
        })
        .collect()
}

/// Where the app keeps its discovery cache, next to its saved state.
pub fn discovery_cache_path(config_dir: &Path) -> PathBuf {
    config_dir.join("discovery.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_never_prints() {
        let t = GhToken("gho_secretvalue123".into());
        assert_eq!(format!("{t:?}"), "GhToken(<hidden>)");
        assert!(!format!("{:?}", t.client().runner()).contains("gho_"));
        assert_eq!(t.env()[0].0, "GH_TOKEN");
    }

    #[test]
    fn a_token_command_is_pinned_to_github_com() {
        let t = GhToken("gho_x".into());
        assert!(t.env().contains(&("GH_HOST", "github.com")));
        assert!(format!("{:?}", t.client().runner()).contains("GH_HOST"));
    }

    #[test]
    fn a_token_client_runs_outside_any_repo() {
        let t = GhToken("gho_x".into());
        assert_eq!(t.client().runner().fixed_cwd(), Some(neutral_dir().as_path()));
    }

    #[test]
    fn a_failed_check_is_unknown_not_no_access() {
        assert_eq!(access_from_gh(0, ""), Some(true));
        assert_eq!(access_from_gh(1, "gh: Not Found (HTTP 404)"), Some(false));
        assert_eq!(access_from_gh(1, "HTTP 403: forbidden"), Some(false));
        assert_eq!(access_from_gh(1, "error connecting to api.github.com"), None);
        assert_eq!(access_from_gh(1, "gh: API rate limit exceeded for user ID 1. (HTTP 403)"), None);
        assert_eq!(access_from_gh(1, "gh: You have exceeded a secondary rate limit. (HTTP 403)"), None);
        assert_eq!(access_from_gh(1, "HTTP/2.0 403 Forbidden\nX-RateLimit-Remaining: 0"), None);
        assert_eq!(access_from_gh(124, ""), None);
    }

    #[test]
    fn the_queue_reports_each_answer_as_it_lands() {
        let items: Vec<u32> = (0..40).collect();
        let seen = Mutex::new(Vec::new());
        run_queue(&items, 8, |n| n * 2, |n, r| seen.lock().unwrap().push((*n, r)));
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        assert_eq!(seen, items.iter().map(|n| (*n, n * 2)).collect::<Vec<_>>());
        run_queue(&[] as &[u32], 8, |n| *n, |_, _| panic!("no items, no calls"));
    }

    #[test]
    fn the_access_cache_serves_old_answers_and_rechecks_them() {
        let repos = vec!["acme/frontend".to_string(), "acme/api".to_string(), "globex/site".to_string()];
        let logins = vec!["dev-one".to_string(), "dev_two".to_string()];
        let mut c = AccessCache::default();
        c.put("dev-one", "acme/frontend", Some(true), 1_000);
        c.put("Dev_Two", "ACME/api", Some(false), 1_000);
        c.put("dev-one", "globex/site", None, 1_000);
        let now = 1_000 + 60;
        let due = c.due(&repos, &logins, now, false);
        assert!(!due.contains(&("dev-one".into(), "acme/frontend".into())));
        assert!(!due.contains(&("dev_two".into(), "acme/api".into())));
        assert!(due.contains(&("dev_two".into(), "acme/frontend".into())));
        assert_eq!(c.due(&repos, &logins, now, true).len(), 6);
        // An unknown answer is retried after 2 minutes, a known one after a day.
        assert!(c.due(&repos, &logins, 1_000 + ACCESS_UNKNOWN_TTL_SECS, false).contains(&("dev-one".into(), "globex/site".into())));
        assert!(c.due(&repos, &logins, 1_000 + ACCESS_TTL_SECS, false).contains(&("dev-one".into(), "acme/frontend".into())));
        let snap = c.snapshot(&repos, &logins, true);
        assert_eq!(snap[0].logins, vec!["dev-one".to_string()]);
        assert!(snap[0].pending, "dev_two has no answer yet");
        assert!(snap[1].logins.is_empty() && snap[1].pending);
        assert_eq!(snap[2].unknown, vec!["dev-one".to_string()]);
        let idle = c.snapshot(&repos, &logins, false);
        assert!(!idle[0].pending && idle[0].unknown == vec!["dev_two".to_string()]);
        let saved = c.to_save(now);
        assert_eq!(saved.entries.len(), 2, "unknown answers are not saved");
        assert!(c.to_save(1_000 + ACCESS_TTL_SECS).entries.is_empty());
    }
}
