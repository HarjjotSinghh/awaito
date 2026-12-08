//! The multi-repo inbox: repos found from session folders, grouped by GitHub owner, with pins, mutes, the
//! setup state of each repo, and the signed-in GitHub account each owner posts as.
//!
//! GitHub tokens never leave this module as data. [`GhToken`] has no `Serialize` and a redacted `Debug`; a
//! token is read with `gh auth token --user <login>` for one command, passed to that command as `GH_TOKEN`,
//! and dropped. The user's active gh account is never changed.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use awaito_card::{GhClient, SystemRunner, render_stale_workflow};
use awaito_sessions::discover::{DiscoverOptions, DiscoveryCache, FoundRepo, discover_repos, origin_url};
use awaito_sessions::hooks;
use awaito_sessions::paths::{find_repo_root, normalize_cwd};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{ApiError, ApiResult, SetupResult, settings_have_hook, setup_repo};

// ---------------------------------------------------------------- validation

/// A GitHub login as gh prints it: 1 to 39 letters, digits or hyphens, not starting with a hyphen (GitHub
/// refuses that too, and gh would read it as an option). Anything else from the webview is refused before it
/// reaches gh.
pub fn is_valid_login(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && !login.starts_with('-')
        && login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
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

fn summary(root: &str, origin: Option<&str>, sessions: usize, last_activity: f64) -> RepoSummary {
    let owner_repo = origin.and_then(github_owner_repo);
    let folder = Path::new(root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.to_string());
    let (owner, name) = match owner_repo.as_deref().and_then(|r| r.split_once('/')) {
        Some((o, n)) => (Some(o.to_string()), n.to_string()),
        None => (None, folder),
    };
    RepoSummary { root: root.to_string(), name, owner, owner_repo, sessions, last_activity, ..Default::default() }
}

/// Inbox rows for repos found by [`discover_repos`].
pub fn summarize_found(found: &[FoundRepo]) -> Vec<RepoSummary> {
    found.iter().map(|f| summary(&f.root, f.origin_url.as_deref(), f.sessions, f.last_activity)).collect()
}

/// Repos with sessions in the last `opts.days` days, as inbox rows.
pub fn discover_repo_summaries(opts: &DiscoverOptions, cache: &mut DiscoveryCache) -> Vec<RepoSummary> {
    summarize_found(&discover_repos(opts, cache))
}

/// The inbox row for a folder picked in the "Add repo" dialog: its repo root, with no sessions counted.
pub fn summary_for_root(folder: &str) -> ApiResult<RepoSummary> {
    let root = find_repo_root(&normalize_cwd(folder))
        .ok_or_else(|| ApiError::new("not_a_repo", format!("{folder} is not in a git repository")))?;
    let origin = hooks::common_git_dir(&root).and_then(|c| origin_url(&c));
    let mut s = summary(&root, origin.as_deref(), 0, 0.0);
    s.added = true;
    Ok(s)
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

/// Group repos by GitHub owner (case-insensitive). Within a group pinned repos come first, then the newest
/// activity. Groups holding a pin come first, then by newest activity; repos with no GitHub remote last.
/// A root listed twice (found and added) is kept once.
pub fn group_repos(repos: Vec<RepoSummary>, prefs: &RepoPrefs) -> Inbox {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut all: Vec<RepoSummary> = Vec::new();
    for mut r in repos {
        r.pinned = prefs.pinned.contains(&r.root);
        r.muted = prefs.muted.contains(&r.root);
        if let Some(&i) = seen.get(&r.root) {
            let e = &mut all[i];
            e.added |= r.added;
            e.sessions = e.sessions.max(r.sessions);
            e.last_activity = e.last_activity.max(r.last_activity);
            continue;
        }
        seen.insert(r.root.clone(), all.len());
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
pub fn setup_repos(roots: &[String]) -> Vec<SetupResult> {
    setup_plan(roots)
        .into_iter()
        .filter(|p| !p.files.is_empty())
        .map(|p| {
            let hook = p.files.iter().any(|f| f.kind == "hook");
            let wf = p.files.iter().any(|f| f.kind == "workflow");
            setup_repo(&p.root, false, hook, wf, false)
        })
        .collect()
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

impl std::fmt::Debug for GhToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GhToken(<hidden>)")
    }
}

impl GhToken {
    /// The environment to give one gh command so it acts as this token's account.
    pub(crate) fn env(&self) -> [(&str, &str); 1] {
        [("GH_TOKEN", self.0.as_str())]
    }

    /// A gh client whose every command acts as this token's account.
    pub fn client(&self) -> GhClient {
        GhClient::new(SystemRunner::default().with_env("GH_TOKEN", self.0.clone()))
    }
}

/// The token gh holds for `login` on github.com (`gh auth token --user`). Does not change the active account.
pub fn login_token(login: &str) -> ApiResult<GhToken> {
    if !is_valid_login(login) {
        return Err(ApiError::new("bad_login", "that is not a GitHub login"));
    }
    let (code, out) = crate::api::run_out_env(
        "gh",
        &["auth", "token", "--hostname", "github.com", &format!("--user={login}")],
        &std::env::temp_dir(),
        &[],
    );
    let tok = out.trim();
    if code != 0 || tok.is_empty() || tok.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ApiError::new("no_login", format!("gh is not signed in to GitHub as {login}")));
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

/// True when the token's account can read `owner/repo` (`gh api repos/{owner}/{repo}`).
pub fn login_can_see(owner_repo: &str, token: &GhToken) -> bool {
    if !is_owner_repo(owner_repo) {
        return false;
    }
    let path = format!("repos/{owner_repo}");
    let (code, _) = crate::api::run_out_env("gh", &["api", "--silent", &path], &std::env::temp_dir(), &token.env());
    code == 0
}

/// Which signed-in logins can read a repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoAccess {
    pub owner_repo: String,
    pub logins: Vec<String>,
}

/// For each repo, the logins that can read it. Checks run 8 at a time; each login's token is read once and
/// dropped before this returns. Invalid repos and logins are skipped.
pub fn repo_access(owner_repos: &[String], logins: &[String]) -> Vec<RepoAccess> {
    let tokens: Vec<(String, GhToken)> = logins
        .iter()
        .filter(|l| is_valid_login(l))
        .filter_map(|l| login_token(l).ok().map(|t| (l.clone(), t)))
        .collect();
    let repos: Vec<&String> = owner_repos.iter().filter(|r| is_owner_repo(r)).collect();
    let pairs: Vec<(usize, usize)> = (0..repos.len()).flat_map(|r| (0..tokens.len()).map(move |t| (r, t))).collect();
    let mut seen = vec![false; pairs.len()];
    for (chunk_i, chunk) in pairs.chunks(8).enumerate() {
        let results: Vec<bool> = std::thread::scope(|s| {
            let handles: Vec<_> =
                chunk
                    .iter()
                    .map(|&(r, t)| {
                        let (repo, tok) = (repos[r], &tokens[t].1);
                        s.spawn(move || login_can_see(repo, tok))
                    })
                    .collect();
            handles.into_iter().map(|h| h.join().unwrap_or(false)).collect()
        });
        for (i, ok) in results.into_iter().enumerate() {
            seen[chunk_i * 8 + i] = ok;
        }
    }
    repos
        .iter()
        .enumerate()
        .map(|(ri, r)| RepoAccess {
            owner_repo: (*r).clone(),
            logins: pairs
                .iter()
                .zip(&seen)
                .filter(|((pr, _), ok)| *pr == ri && **ok)
                .map(|((_, t), _)| tokens[*t].0.clone())
                .collect(),
        })
        .collect()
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
}
