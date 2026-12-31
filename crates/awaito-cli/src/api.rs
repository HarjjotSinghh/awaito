//! In-process API for the desktop app (Tauri 2 commands call these directly; no subprocess).
//!
//! Every request and response type is JSON-serializable. Errors come back as [`ApiError`] with a short
//! message a person can act on and a stable `code`.

use std::path::{Path, PathBuf};

use awaito_card::types::{HandoffCardData, PostResult};
use awaito_card::{GhClient, install_stale_workflow, mark_card_stale, parse_card_marker, render_card, render_stale_workflow};
use awaito_sessions::paths::{AgentFolders, find_repo_root, is_within, normalize_cwd};
use awaito_sessions::{FindOptions, SessionHit, SessionRecord, find_sessions_with, hooks, read_latest_session_with};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::evidence::{GitInfo, HandoffEvidence, build_evidence, collect_git_info};
pub use crate::repos::*;

/// A failed API call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub message: String,
    /// not_a_repo | no_session | no_gh | gh_failed | no_pr | io | post_failed | no_marker | plan_changed,
    /// and from [`crate::post`]: no_login | no_permission | offline | rate_limited | pr_closed | pr_merged |
    /// post_unknown | post_absent | not_updated | card_edited | card_exists | card_deleted
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<crate::post::Conflict>,
}

impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ApiError { message: message.into(), code: code.into(), conflict: None }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

/// The repo root for `cwd` (or the normalized folder when it is not in a repo).
pub fn repo_root(cwd: &str) -> PathBuf {
    let base = normalize_cwd(cwd);
    PathBuf::from(find_repo_root(&base).unwrap_or(base))
}

// ---------------------------------------------------------------- status

/// One coding agent as seen on this machine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentStatus {
    /// claude | codex
    pub agent: String,
    /// Its config folder exists (`~/.claude`, `~/.codex`, or the env override).
    pub installed: bool,
    pub config_dir: String,
    /// Sessions found for this repo (capped at the scan limit).
    pub sessions_for_repo: usize,
}

/// What `awaito init` would set up, and what is already in place.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RepoStatus {
    pub cwd: String,
    pub repo_root: Option<String>,
    pub is_repo: bool,
    pub branch: Option<String>,
    /// `owner/repo` from the `origin` remote, when it has one.
    pub owner_repo: Option<String>,
    pub agents: Vec<AgentStatus>,
    pub gh_available: bool,
    pub gh_login: Option<String>,
    /// The Claude Code hook is in this project's settings.local.json.
    pub hook_installed_project: bool,
    /// The Claude Code hook is in the user's settings.json.
    pub hook_installed_global: bool,
    pub hook_project_path: String,
    pub hook_global_path: String,
    pub workflow_path: String,
    pub workflow_installed: bool,
    pub workflow_up_to_date: bool,
    /// The argv to put in `notify = [...]` in `~/.codex/config.toml`.
    pub codex_notify: Vec<String>,
}

const STATUS_SESSION_SCAN: usize = 50;

/// True when the Claude Code settings file at `path` already runs Awaito's hook.
pub fn settings_have_hook(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else { return false };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return false };
    fn walk(v: &Value) -> bool {
        match v {
            Value::Object(m) => {
                if m.get("command").and_then(Value::as_str).is_some_and(|c| c.contains("awaito") && c.contains(hooks::MARKER))
                {
                    return true;
                }
                m.values().any(walk)
            }
            Value::Array(a) => a.iter().any(walk),
            _ => false,
        }
    }
    v.get("hooks").is_some_and(walk)
}

/// Agents, gh, hook and workflow state for the repo at `cwd`.
pub fn check_repo_status(cwd: &str) -> RepoStatus {
    check_repo_status_in(cwd, &AgentFolders::defaults())
}

/// [`check_repo_status`] reading sessions from `folders`. An agent counts as installed when any of its
/// folders exists; `config_dir` is the first that does (else the first listed).
pub fn check_repo_status_in(cwd: &str, folders: &AgentFolders) -> RepoStatus {
    let root = repo_root(cwd);
    let root_s = root.to_string_lossy().into_owned();
    let git = collect_git_info(&root_s, None);
    let opts = FindOptions::in_folders(folders);
    let mut agents = Vec::new();
    for (agent, dirs) in [("claude", &folders.claude), ("codex", &folders.codex)] {
        let dir = dirs.iter().find(|d| d.is_dir()).or(dirs.first());
        agents.push(AgentStatus {
            agent: agent.into(),
            installed: dir.is_some_and(|d| d.is_dir()),
            config_dir: dir.map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
            sessions_for_repo: find_sessions_with(&root_s, agent, STATUS_SESSION_SCAN, &opts).len(),
        });
    }
    let gh = GhClient::system();
    let gh_available = gh.gh_available();
    let gh_login = if gh_available { gh.current_login(Some(&root)) } else { None };
    let project = hooks::claude_settings_path(Some(&root), false);
    let global = hooks::claude_settings_path(None, true);
    let wf = root.join(awaito_card::WORKFLOW_REL_PATH);
    let wf_text = std::fs::read(&wf).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
    RepoStatus {
        cwd: cwd.to_string(),
        repo_root: git.repo_root.clone(),
        is_repo: git.is_repo,
        branch: git.branch.clone(),
        owner_repo: git.repo_root.as_deref().and_then(remote_owner_repo),
        agents,
        gh_available,
        gh_login,
        hook_installed_project: settings_have_hook(&project),
        hook_installed_global: settings_have_hook(&global),
        hook_project_path: project.to_string_lossy().into_owned(),
        hook_global_path: global.to_string_lossy().into_owned(),
        workflow_path: wf.to_string_lossy().into_owned(),
        workflow_installed: wf_text.is_some(),
        workflow_up_to_date: wf_text.as_deref() == Some(render_stale_workflow()),
        codex_notify: hooks::hook_argv("codex"),
    }
}

// ---------------------------------------------------------------- setup

/// What `setup_repo` did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupResult {
    pub repo_root: String,
    pub hook_path: Option<String>,
    pub hook_error: Option<String>,
    pub codex_notify: Vec<String>,
    /// The same line `awaito init` prints: `notify = [...]`.
    pub codex_notify_line: String,
    pub workflow_path: Option<String>,
    /// written | up_to_date | kept_differs | skipped
    pub workflow_status: String,
    pub workflow_error: Option<String>,
    pub ok: bool,
}

/// `awaito init`: install the Claude Code hook (project or global) and the stale-mark workflow.
pub fn setup_repo(cwd: &str, global_hook: bool, install_hook: bool, install_workflow: bool, force: bool) -> SetupResult {
    let root = repo_root(cwd);
    let mut res = SetupResult {
        repo_root: root.to_string_lossy().into_owned(),
        codex_notify: hooks::hook_argv("codex"),
        workflow_status: "skipped".into(),
        ok: true,
        ..Default::default()
    };
    res.codex_notify_line = format!("notify = {}", py_json_list(&res.codex_notify));
    if install_hook {
        match hooks::install_claude_hook(if global_hook { None } else { Some(&root) }, global_hook) {
            Ok(p) => res.hook_path = Some(p.to_string_lossy().into_owned()),
            Err(e) => {
                res.hook_error = Some(e.to_string());
                res.ok = false;
            }
        }
    }
    if install_workflow {
        match install_stale_workflow(&root, force) {
            Ok((path, written)) => {
                let same = std::fs::read(&path)
                    .ok()
                    .is_some_and(|b| String::from_utf8_lossy(&b) == render_stale_workflow());
                res.workflow_status = if written {
                    "written"
                } else if path.is_file() && same {
                    "up_to_date"
                } else {
                    "kept_differs"
                }
                .into();
                res.workflow_path = Some(path.to_string_lossy().into_owned());
            }
            Err(e) => {
                res.workflow_error = Some(e.to_string());
                res.workflow_path = Some(root.join(awaito_card::WORKFLOW_REL_PATH).to_string_lossy().into_owned());
                res.workflow_status = "error".into();
                res.ok = false;
            }
        }
    }
    res
}

/// Python `json.dumps(list_of_str)`: `["a", "b"]`, non-ASCII escaped as `\uXXXX`.
pub fn py_json_list(items: &[String]) -> String {
    let parts: Vec<String> = items.iter().map(|s| py_json_str(s)).collect();
    format!("[{}]", parts.join(", "))
}

/// Python `json.dumps(str)` with the default `ensure_ascii=True`.
pub fn py_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------- sessions

/// Recent agent sessions for the repo at `cwd`, newest first. `agent` is auto, claude or codex.
pub fn list_repo_sessions(cwd: &str, agent: &str, limit: usize) -> Vec<SessionHit> {
    list_repo_sessions_in(cwd, agent, limit, &AgentFolders::defaults())
}

/// [`list_repo_sessions`] reading the agent folders in `folders`.
pub fn list_repo_sessions_in(cwd: &str, agent: &str, limit: usize, folders: &AgentFolders) -> Vec<SessionHit> {
    let root = repo_root(cwd);
    find_sessions_with(&root.to_string_lossy(), agent, limit, &FindOptions::in_folders(folders))
}

// ---------------------------------------------------------------- draft

/// The other checkout of the repo at `root` (main checkout or linked worktree) that holds `session_cwd`, when
/// that is not `root` itself and the folder still exists.
pub fn sibling_checkout(root: &str, session_cwd: &str) -> Option<String> {
    let scwd = normalize_cwd(session_cwd);
    if is_within(Some(&scwd), Some(root)) {
        return None;
    }
    awaito_sessions::hooks::repo_checkouts(root)
        .into_iter()
        .map(|p| normalize_cwd(&p.to_string_lossy()))
        .find(|c| is_within(Some(&scwd), Some(c)))
}


/// A drafted card: the evidence it came from, the renderer's input and the Markdown to approve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftResult {
    pub evidence: HandoffEvidence,
    pub card: HandoffCardData,
    pub markdown: String,
    /// Notes for the author, e.g. "this session ran in another folder".
    pub warnings: Vec<String>,
    pub session_path: Option<String>,
}

/// Draft the handoff card (same steps as `awaito card --dry-run`). `pr` is a number or URL; None means
/// the PR for the current branch, when gh can see one.
pub fn draft_card(cwd: &str, agent: &str, session_path: Option<&str>, pr: Option<&str>) -> ApiResult<DraftResult> {
    draft_card_as(cwd, agent, session_path, pr, None)
}

/// [`draft_card`] reading the PR as the account of `token` (gh's active account when None).
pub fn draft_card_as(
    cwd: &str,
    agent: &str,
    session_path: Option<&str>,
    pr: Option<&str>,
    token: Option<&GhToken>,
) -> ApiResult<DraftResult> {
    draft_card_in(cwd, agent, session_path, pr, token, &AgentFolders::defaults())
}

/// [`draft_card_as`] looking for the latest session (when no `session_path` is given) in `folders`.
pub fn draft_card_in(
    cwd: &str,
    agent: &str,
    session_path: Option<&str>,
    pr: Option<&str>,
    token: Option<&GhToken>,
    folders: &AgentFolders,
) -> ApiResult<DraftResult> {
    let cwd = normalize_cwd(cwd);
    let mut warnings = Vec::new();
    let session = load_session_in(&cwd, agent, session_path, &mut warnings, folders)?;
    // A session from another checkout of this repo (a linked worktree) is drafted there: that is where its
    // branch is checked out, so git and gh read the right HEAD.
    let cwd = session
        .as_ref()
        .and_then(|s| s.cwd.as_deref())
        .and_then(|scwd| sibling_checkout(&find_repo_root(&cwd).unwrap_or_else(|| cwd.clone()), scwd))
        .unwrap_or(cwd);
    let gh = token.map_or_else(GhClient::system, GhToken::client);
    let pr_info = if !gh.gh_available() {
        None
    } else if let Some(t) = token {
        // A token run never happens inside the checkout (see `repos::neutral_dir`): name the repo with -R and
        // find the branch's PR by its head name.
        origin_github_repo(&cwd).and_then(|repo| {
            let named = pr.filter(|p| !p.is_empty()).map(str::to_string);
            let pr = named.or_else(|| {
                let branch = git_line(&["rev-parse", "--abbrev-ref", "HEAD"], &cwd).filter(|b| b != "HEAD")?;
                pr_for_branch(&repo, &branch, t)
            })?;
            gh.fetch_pr_info_in(Path::new(&cwd), Some(&repo), Some(&pr), true)
        })
    } else {
        gh.fetch_pr_info(Path::new(&cwd), pr)
    };
    if let Some(p) = pr.filter(|p| !p.is_empty())
        && pr_info.is_none()
    {
        warnings.push(format!("could not read PR {p} with gh (is gh installed and logged in?)"));
    }
    let git = collect_git_info(&cwd, pr_info.as_ref().and_then(|p| p.base_ref.as_deref()));
    if !git.is_repo {
        return Err(ApiError::new("not_a_repo", format!("{cwd} is not a git repository")));
    }
    warnings.extend(checkout_warnings(session.as_ref().and_then(|s| s.branch.as_deref()), &git, pr_info.as_ref()));
    Ok(draft_from(&cwd, session.as_ref(), pr_info.as_ref(), git, warnings))
}

/// The number of the open PR whose head branch is `branch` in `repo`, read as the token's account from
/// [`neutral_dir`].
fn pr_for_branch(repo: &str, branch: &str, token: &GhToken) -> Option<String> {
    if !is_owner_repo(repo) || !is_safe_rev(branch) {
        return None;
    }
    let args = ["pr", "list", "--state", "open", "--head", branch, "--limit", "1", "--json", "number"];
    let (args, dir) = gh_plan(&args, Path::new("."), Some(repo), true).ok()?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, out) = run_out_env("gh", &args, &dir, &token.env());
    if code != 0 {
        return None;
    }
    let data: Value = serde_json::from_str(&out).ok()?;
    data.as_array()?.first()?.get("number")?.as_u64().map(|n| n.to_string())
}

/// Where a gh command runs and the arguments it gets. Without a token it runs in the repo at `root`, as
/// before. With a token it runs in [`neutral_dir`], never in the repo, so git config, hooks or helpers in
/// that repo never see `GH_TOKEN`; `pr` commands then name the repo with `-R owner/repo` (an error when the
/// repo is unknown). `api` commands carry the repo in their path.
pub fn gh_plan(args: &[&str], root: &Path, repo: Option<&str>, token: bool) -> ApiResult<(Vec<String>, PathBuf)> {
    let mut out: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
    if !token {
        return Ok((out, root.to_path_buf()));
    }
    if args.first() == Some(&"pr") {
        let Some(r) = repo.filter(|r| is_owner_repo(r)) else {
            return Err(ApiError::new("gh_failed", "the GitHub repo of this folder is unknown (no GitHub origin)"));
        };
        out.splice(2.min(out.len())..2.min(out.len()), ["-R".to_string(), r.to_string()]);
    }
    Ok((out, neutral_dir()))
}

/// Read the session for `cwd`. A missing explicit `session_path` is an error; a missing latest session is
/// a warning (the card is drafted from git and CI only).
pub fn load_session(
    cwd: &str,
    agent: &str,
    session_path: Option<&str>,
    warnings: &mut Vec<String>,
) -> ApiResult<Option<SessionRecord>> {
    load_session_in(cwd, agent, session_path, warnings, &AgentFolders::defaults())
}

/// [`load_session`] looking for the latest session in `folders`.
pub fn load_session_in(
    cwd: &str,
    agent: &str,
    session_path: Option<&str>,
    warnings: &mut Vec<String>,
    folders: &AgentFolders,
) -> ApiResult<Option<SessionRecord>> {
    let explicit = session_path.filter(|s| !s.is_empty());
    let session = match read_latest_session_with(cwd, agent, explicit, &FindOptions::in_folders(folders)) {
        Ok(s) => Some(s),
        Err(e) if explicit.is_some() => return Err(ApiError::new("no_session", e.to_string())),
        Err(e) => {
            warnings.push(format!("{e}; drafting from git and CI only"));
            None
        }
    };
    if let Some(s) = session.as_ref()
        && let Some(scwd) = s.cwd.as_deref().filter(|c| !c.is_empty())
    {
        let root = find_repo_root(cwd).unwrap_or_else(|| cwd.to_string());
        if !is_within(Some(scwd), Some(&root)) && sibling_checkout(&root, scwd).is_none() {
            warnings.push(format!(
                "warning: this session ran in {scwd}, not in {root}; its checks may not apply here"
            ));
        }
    }
    Ok(session)
}

/// Build the evidence and render the card from already-collected inputs.
pub fn draft_from(
    cwd: &str,
    session: Option<&SessionRecord>,
    pr: Option<&awaito_card::types::PrInfo>,
    git: GitInfo,
    warnings: Vec<String>,
) -> DraftResult {
    let evidence = build_evidence(cwd, session, pr, Some(git), None, None);
    let card = evidence.to_card_data();
    let markdown = render_card(&card, None);
    DraftResult { evidence, card, markdown, warnings, session_path: session.map(|s| s.path.clone()) }
}

// ---------------------------------------------------------------- post

/// Post the approved card on the PR, or edit the author's existing Awaito comment in place. The text must
/// already be approved by the author (the desktop app shows it first).
pub fn post_approved_card(
    cwd: &str,
    pr_number: u64,
    owner_repo: Option<&str>,
    approved_markdown: &str,
) -> ApiResult<PostResult> {
    post_approved_card_as(cwd, pr_number, owner_repo, approved_markdown, None)
}

/// [`post_approved_card`] as the account of `token` (gh's active account when None). The author check for
/// "edit my existing card" uses the same account.
pub fn post_approved_card_as(
    cwd: &str,
    pr_number: u64,
    owner_repo: Option<&str>,
    approved_markdown: &str,
    token: Option<&GhToken>,
) -> ApiResult<PostResult> {
    if owner_repo.is_some_and(|r| !r.is_empty() && !is_owner_repo(r)) {
        return Err(ApiError::new("post_failed", "that is not a GitHub repo name"));
    }
    let gh = token.map_or_else(GhClient::system, GhToken::client);
    if !gh.gh_available() {
        return Err(ApiError::new(
            "no_gh",
            "posting needs the GitHub CLI (gh). Install it and run `gh auth login`, or use --dry-run.",
        ));
    }
    let cwd = normalize_cwd(cwd);
    // A token run happens outside the checkout, so `gh repo view` cannot name the repo there: name it here.
    let derived = (token.is_some() && owner_repo.is_none_or(str::is_empty))
        .then(|| origin_github_repo(&cwd))
        .flatten();
    if token.is_some() && owner_repo.is_none_or(str::is_empty) && derived.is_none() {
        return Err(ApiError::new("post_failed", "this repo has no GitHub origin to post to"));
    }
    let owner_repo = owner_repo.filter(|r| !r.is_empty()).or(derived.as_deref());
    gh.post_or_update_pr_comment(Path::new(&cwd), owner_repo, pr_number, approved_markdown)
        .map_err(|e| ApiError::new("post_failed", e.0))
}

// ---------------------------------------------------------------- stale

/// Result of [`check_stale`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleResult {
    pub body: String,
    pub changed: bool,
}

/// Mark a posted card stale for a new head commit. Errors when the body has no Awaito card marker.
pub fn check_stale(body: &str, head_sha: &str, commits_since: Option<u64>) -> ApiResult<StaleResult> {
    if parse_card_marker(body).is_none() {
        return Err(ApiError::new("no_marker", "the body has no Awaito card marker"));
    }
    let (body, changed) = mark_card_stale(body, head_sha, commits_since, None);
    Ok(StaleResult { body, changed })
}

// ================================================================ desktop app helpers
//
// Small read-only helpers the desktop app needs on top of the card flow: the repo's GitHub name, a summary
// per session, the open PRs with the viewer's card on each, diff sizes, the commits a stale card missed and
// the card text with a note on removed secrets. Each one reads git, gh or the session files; none invents a
// value. A value that cannot be read comes back as None (or an empty list) and the app hides it.

/// Run a program and return (exit code, stdout); stderr stands in when stdout is empty on failure. Spawn
/// failure gives 127. A run past `evidence::GIT_TIMEOUT` is killed and gives 124, so a hung `gh` (network,
/// auth prompt) never freezes the app.
///
/// `env` adds variables for this one command (for example `GH_TOKEN`); their values are never logged or
/// returned.
pub(crate) fn run_out_env(program: &str, args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> (i32, String) {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let Ok(mut child) = cmd.spawn() else { return (127, String::new()) };
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_t = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_t = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + crate::evidence::GIT_TIMEOUT;
    let mut wait = Duration::from_millis(1);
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
    let out = out_t.join().unwrap_or_default();
    let err = err_t.join().unwrap_or_default();
    let Some(st) = status else { return (124, String::new()) };
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !st.success() && text.trim().is_empty() {
        text = String::from_utf8_lossy(&err).into_owned();
    }
    (st.code().unwrap_or(1), text)
}

/// A commit id the app may pass to git: 7 to 64 hex characters. Values come from the webview (card JSON), so
/// anything else, above all a leading `-` that git would read as an option, is refused before git runs.
pub fn is_commit_id(sha: &str) -> bool {
    (7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A revision the app may pass to git: non-empty, no leading `-`, no whitespace or control characters.
fn is_safe_rev(rev: &str) -> bool {
    !rev.is_empty() && !rev.starts_with('-') && !rev.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn git_line(args: &[&str], cwd: &str) -> Option<String> {
    let (code, out) = crate::evidence::git(args, cwd);
    let out = out.trim().to_string();
    (code == 0 && !out.is_empty()).then_some(out)
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Same commit when one sha is a prefix of the other (both lowercase hex).
pub fn same_commit(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().to_lowercase(), b.trim().to_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
}

// ---------------------------------------------------------------- repo name

/// `owner/repo` from a git remote URL: `https://host/owner/repo(.git)`, `ssh://git@host/owner/repo` or
/// `git@host:owner/repo.git`. None for a local path or anything else.
pub fn owner_repo_from_remote(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    let u = u.strip_suffix(".git").unwrap_or(u);
    let path = if let Some((_, rest)) = u.split_once("://") {
        rest.split_once('/')?.1
    } else {
        let (host, p) = u.split_once(':')?;
        if host.is_empty() || host.contains('/') || host.contains('\\') || host.len() == 1 {
            return None; // a local path, or a Windows drive letter
        }
        p
    };
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let (owner, repo) = (parts[parts.len() - 2], parts[parts.len() - 1]);
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    (ok(owner) && ok(repo)).then(|| format!("{owner}/{repo}"))
}

/// `owner/repo` of the `origin` remote of the repo at `root`.
pub fn remote_owner_repo(root: &str) -> Option<String> {
    owner_repo_from_remote(&git_line(&["config", "--get", "remote.origin.url"], root)?)
}

/// The subject line of commit `sha`.
pub fn commit_subject(cwd: &str, sha: &str) -> Option<String> {
    if !is_commit_id(sha) {
        return None;
    }
    git_line(&["log", "-1", "--format=%s", "--end-of-options", sha, "--"], &repo_root(cwd).to_string_lossy())
}

// ---------------------------------------------------------------- session summaries

/// One row of the session picker: who worked, on which branch, how long, and what it ran.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// claude | codex
    pub agent: String,
    /// Claude Code | Codex
    pub agent_name: String,
    pub path: String,
    pub session_id: String,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    /// ISO times of the first and last event seen.
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    /// Whole minutes from the first to the last event.
    pub minutes: Option<u64>,
    /// One line: the agent's last claim that names something, else its first todo, else (in
    /// [`list_session_summaries`]) the first prompt the person typed, else a vague claim such as "Fixed it.",
    /// else a count of what it did. For the local list only, never for a card.
    pub summary: String,
    /// Distinct check commands it ran (tests, lint, typecheck, build...), whatever their result.
    pub checks_ran: usize,
    pub commands: usize,
    pub files_edited: usize,
    /// Set when the session file could not be read.
    pub error: Option<String>,
}

const SUMMARY_WIDTH: usize = 120;

fn clean_summary(text: &str) -> String {
    let t: String = text.chars().filter(|c| !matches!(c, '*' | '`' | '#')).collect();
    awaito_card::util::one_line(t.trim().trim_start_matches(['-', ' ']), SUMMARY_WIDTH)
}

/// Words that say work was done or checked without saying on what. A claim made only of these ("Fixed it.",
/// "All 12 tests pass.") does not help tell one session from another.
const VAGUE_WORDS: &[&str] = &[
    // glue
    "a", "about", "after", "again", "all", "already", "also", "am", "an", "and", "any", "are", "as", "at", "be",
    "been", "before", "both", "but", "by", "each", "every", "for", "from", "has", "have", "i", "in", "into", "is",
    "it", "its", "just", "me", "my", "no", "not", "now", "of", "on", "or", "our", "out", "so", "still", "that",
    "the", "their", "them", "then", "there", "these", "they", "this", "those", "to", "too", "up", "was", "we",
    "were", "while", "with", "without", "you", "your",
    // what is left of a contraction after the apostrophe
    "d", "ll", "m", "re", "s", "t", "ve",
    // done, checked, passed
    "addressed", "applied", "built", "changed", "checked", "checks", "clean", "cleanly", "compiled", "compiles",
    "complete", "completed", "confirmed", "correct", "correctly", "did", "done", "expected", "fine", "finished",
    "fixed", "good", "green", "handled", "implemented", "made", "ok", "okay", "pass", "passed", "passes", "passing",
    "ran", "ready", "reran", "reproduced", "resolved", "run", "running", "runs", "succeed", "succeeded", "succeeds",
    "success", "successful", "successfully", "tested", "updated", "validated", "verified", "working", "works",
    // things every session has
    "bug", "bugs", "build", "builds", "change", "changes", "check", "ci", "code", "command", "commands", "error",
    "errors", "everything", "file", "files", "fix", "fixes", "full", "issue", "issues", "lint", "problem", "problems",
    "project", "spec", "specs", "suite", "suites", "task", "test", "tests", "thing", "things", "typecheck", "whole",
    "work",
];

/// Whether a claim names what it is about: any word outside [`VAGUE_WORDS`], or an issue or PR number (`#42`).
/// A bare number is a count. Text in another script always counts as naming something.
fn names_something(claim: &str) -> bool {
    let issue = claim.split('#').skip(1).any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    issue
        || claim
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty() && !w.chars().all(|c| c.is_ascii_digit()))
            .any(|w| !VAGUE_WORDS.contains(&w.to_lowercase().as_str()))
}

/// The agent's last claim that names something, else its first todo.
fn agent_summary(rec: &SessionRecord) -> Option<String> {
    rec.claims
        .iter()
        .rev()
        .filter(|c| names_something(&c.text))
        .map(|c| clean_summary(&c.text))
        .chain(rec.todos.iter().map(|t| clean_summary(&t.text)))
        .find(|s| !s.is_empty())
}

/// The agent's last claim even when it is vague: still better than a count when nothing else is known.
fn vague_summary(rec: &SessionRecord) -> Option<String> {
    rec.claims.iter().rev().map(|c| clean_summary(&c.text)).find(|s| !s.is_empty())
}

/// The picker row for a parsed session.
pub fn summarize_session(rec: &SessionRecord) -> SessionSummary {
    use awaito_sessions::time::parse_iso;
    let minutes = match (rec.started_at.as_deref().and_then(parse_iso), rec.updated_at.as_deref().and_then(parse_iso)) {
        (Some(a), Some(b)) if b >= a => Some(((b - a) / 60.0).floor() as u64),
        _ => None,
    };
    let mut checks: Vec<String> = Vec::new();
    for c in &rec.commands {
        if let Some(m) = crate::evidence::command_check(&c.command, &[])
            && !checks.contains(&m.shown)
        {
            checks.push(m.shown);
        }
    }
    let mut files: Vec<&str> = rec.edits.iter().map(|e| e.path.as_str()).collect();
    files.sort_unstable();
    files.dedup();
    let summary = agent_summary(rec).or_else(|| vague_summary(rec)).unwrap_or_else(|| {
        let (n, f) = (rec.commands.len(), files.len());
        if n == 0 && f == 0 {
            "No commands or edits recorded".to_string()
        } else {
            format!(
                "{n} command{} and {f} file{} edited",
                if n == 1 { "" } else { "s" },
                if f == 1 { "" } else { "s" }
            )
        }
    });
    SessionSummary {
        agent: rec.agent.clone(),
        agent_name: awaito_card::card::agent_display_name(&rec.agent).to_string(),
        path: rec.path.clone(),
        session_id: rec.session_id.clone(),
        cwd: rec.cwd.clone(),
        branch: rec.branch.clone().filter(|b| !b.is_empty() && b != "HEAD"),
        started_at: rec.started_at.clone(),
        ended_at: rec.updated_at.clone(),
        minutes,
        summary,
        checks_ran: checks.len(),
        commands: rec.commands.len(),
        files_edited: files.len(),
        error: None,
    }
}

/// [`list_repo_sessions`], each read and summarized. A file that fails to parse still gets a row.
pub fn list_session_summaries(cwd: &str, agent: &str, limit: usize) -> Vec<SessionSummary> {
    list_session_summaries_in(cwd, agent, limit, &AgentFolders::defaults())
}

/// [`list_session_summaries`] reading the agent folders in `folders`.
pub fn list_session_summaries_in(cwd: &str, agent: &str, limit: usize, folders: &AgentFolders) -> Vec<SessionSummary> {
    list_repo_sessions_in(cwd, agent, limit, folders)
        .into_iter()
        .map(|hit| match awaito_sessions::read_session(&hit.path, &hit.agent, true) {
            Ok(rec) => {
                let mut row = summarize_session(&rec);
                if agent_summary(&rec).is_none()
                    && let Some(title) = crate::titles::prompt_title(&hit.path)
                {
                    row.summary = title;
                }
                row
            }
            Err(e) => SessionSummary {
                agent: hit.agent.clone(),
                agent_name: awaito_card::card::agent_display_name(&hit.agent).to_string(),
                path: hit.path.to_string_lossy().into_owned(),
                session_id: hit.session_id.clone(),
                cwd: hit.cwd.clone(),
                summary: "This session file could not be read".into(),
                error: Some(e.to_string()),
                ..Default::default()
            },
        })
        .collect()
}

// ---------------------------------------------------------------- open PRs and the card on each

/// The `**Ran**`, `**Not run**` and `**Unverified**` item counts of a card body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardCounts {
    pub ran: usize,
    pub not_run: usize,
    pub unverified: usize,
}

/// Count the check lines in a rendered card. The placeholder lines for an empty section count as zero.
pub fn card_counts(body: &str) -> CardCounts {
    // Card v2 states its counts in a marker; v1 cards only have the bullet sections parsed below.
    if let Some(m) = body.lines().find_map(|l| l.trim().strip_prefix("<!-- awaito:counts ")) {
        let n = |k: &str| {
            m.split_whitespace()
                .find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        };
        return CardCounts { ran: n("ran"), not_run: n("not_run"), unverified: n("unverified") };
    }
    const EMPTY: [&str; 3] =
        ["- No checks with a known result after the last code change", "- Nothing expected is missing", "- None"];
    let mut counts = CardCounts::default();
    let mut section: Option<u8> = None;
    for line in body.lines() {
        let t = line.trim_end();
        match t {
            "**Ran**" => section = Some(0),
            "**Not run**" => section = Some(1),
            "**Unverified**" => section = Some(2),
            _ if t.is_empty() || !t.starts_with("- ") => section = None,
            _ => {
                if EMPTY.contains(&t) {
                    continue;
                }
                match section {
                    Some(0) => counts.ran += 1,
                    Some(1) => counts.not_run += 1,
                    Some(2) => counts.unverified += 1,
                    _ => {}
                }
            }
        }
    }
    counts
}

/// The viewer's Awaito card on a PR.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardOnPr {
    /// The numeric comment id, from the comment URL.
    pub comment_id: Option<u64>,
    pub url: String,
    /// The commit the card's proof is for.
    pub sha: String,
    pub posted_at: String,
    /// The PR head moved past the card's commit, or the stale Action rewrote the banner.
    pub stale: bool,
    pub counts: CardCounts,
    pub body: String,
}

/// One open PR, as the picker needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrSummary {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub is_draft: bool,
    pub owner_repo: Option<String>,
    pub card: Option<CardOnPr>,
}

/// Fields asked of `gh pr list`.
pub const PR_LIST_FIELDS: &str = "number,title,url,headRefName,headRefOid,baseRefName,isDraft,comments";

fn comment_id_from_url(url: &str) -> Option<u64> {
    url.rsplit_once("#issuecomment-")?.1.parse().ok()
}

/// PRs from `gh pr list --json PR_LIST_FIELDS`. The card is the newest comment with the card marker written
/// by `viewer` (any author when the viewer is unknown).
pub fn prs_from_json(data: &Value, viewer: Option<&str>) -> Vec<PrSummary> {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_string();
    let want = viewer.filter(|v| !v.is_empty()).map(str::to_lowercase);
    let Some(list) = data.as_array() else { return Vec::new() };
    list.iter()
        .filter_map(|p| {
            let number = p.get("number").and_then(Value::as_u64)?;
            let url = s(p.get("url"));
            let head_sha = s(p.get("headRefOid"));
            let mut card = None;
            for c in p.get("comments").and_then(Value::as_array).into_iter().flatten() {
                let body = s(c.get("body"));
                let Some(marker) = parse_card_marker(&body) else { continue };
                let who = c.get("author").and_then(|a| a.get("login")).and_then(Value::as_str).unwrap_or_default();
                if want.as_ref().is_some_and(|w| *w != who.to_lowercase()) {
                    continue;
                }
                let curl = s(c.get("url"));
                let moved = !head_sha.is_empty() && !same_commit(&marker.sha, &head_sha);
                card = Some(CardOnPr {
                    comment_id: comment_id_from_url(&curl),
                    url: curl,
                    stale: moved || body.contains("> **Stale:"),
                    counts: card_counts(&body),
                    sha: marker.sha,
                    posted_at: marker.posted_at,
                    body,
                }); // comments come oldest first; keep the newest
            }
            Some(PrSummary {
                number,
                title: s(p.get("title")),
                owner_repo: awaito_card::github::owner_repo_from_url(&url),
                url,
                head_ref: s(p.get("headRefName")),
                head_sha,
                base_ref: s(p.get("baseRefName")),
                is_draft: p.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
                card,
            })
        })
        .collect()
}

/// Open PRs of the repo at `cwd` (newest 50), each with the viewer's card if there is one.
pub fn list_open_prs(cwd: &str, viewer: Option<&str>) -> ApiResult<Vec<PrSummary>> {
    list_open_prs_as(cwd, viewer, None)
}

/// [`list_open_prs`] as the account of `token` (gh's active account when None).
pub fn list_open_prs_as(cwd: &str, viewer: Option<&str>, token: Option<&GhToken>) -> ApiResult<Vec<PrSummary>> {
    if !GhClient::system().gh_available() {
        return Err(ApiError::new("no_gh", "reading pull requests needs the GitHub CLI (gh)"));
    }
    let root = repo_root(cwd);
    let env = token.map(GhToken::env);
    let repo = token.and_then(|_| origin_github_repo(&root.to_string_lossy()));
    let (args, dir) = gh_plan(
        &["pr", "list", "--state", "open", "--limit", "50", "--json", PR_LIST_FIELDS],
        &root,
        repo.as_deref(),
        token.is_some(),
    )?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, out) = run_out_env("gh", &args, &dir, env.as_ref().map_or(&[][..], |e| &e[..]));
    if code != 0 {
        let msg = out.lines().next().unwrap_or("gh pr list failed").trim().to_string();
        return Err(ApiError::new("gh_failed", msg));
    }
    let data: Value = serde_json::from_str(&out).map_err(|e| ApiError::new("gh_failed", e.to_string()))?;
    Ok(prs_from_json(&data, viewer))
}

// ---------------------------------------------------------------- diff size

/// Lines added and removed, and files touched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStat {
    pub added: u64,
    pub removed: u64,
    pub files: u64,
}

/// Sum `git diff --numstat` output. Binary files (`-\t-\tpath`) count as files with no lines.
pub fn parse_numstat(out: &str) -> DiffStat {
    let mut d = DiffStat::default();
    for line in out.lines() {
        let mut it = line.splitn(3, '\t');
        let (Some(a), Some(r), Some(_)) = (it.next(), it.next(), it.next()) else { continue };
        d.added += a.parse::<u64>().unwrap_or(0);
        d.removed += r.parse::<u64>().unwrap_or(0);
        d.files += 1;
    }
    d
}

fn resolves(cwd: &str, rev: &str) -> bool {
    is_safe_rev(rev) && git_line(&["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")], cwd).is_some()
}

/// Size of a branch's change against its base (`base...head`, the PR view). `base` is a branch name (tried
/// as `origin/<base>` first) or None for the repo's default branch. `heads` are tried in order (a sha, then
/// branch names). None when nothing resolves locally.
pub fn branch_diff_stat(cwd: &str, base: Option<&str>, heads: &[&str]) -> Option<DiffStat> {
    let root = repo_root(cwd).to_string_lossy().into_owned();
    let base_ref = match base.filter(|b| !b.is_empty()) {
        Some(b) => [format!("origin/{b}"), b.to_string()].into_iter().find(|r| resolves(&root, r))?,
        None => crate::evidence::detect_base(&root, None).1?,
    };
    let head = heads.iter().find(|h| resolves(&root, h))?;
    let (code, out) = crate::evidence::git(&["diff", "--numstat", "--end-of-options", &format!("{base_ref}...{head}")], &root);
    (code == 0).then(|| parse_numstat(&out))
}

/// One diff size request from the app.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffRequest {
    pub base: Option<String>,
    pub heads: Vec<String>,
}

/// [`branch_diff_stat`] for several branches at once.
pub fn diff_stats(cwd: &str, reqs: &[DiffRequest]) -> Vec<Option<DiffStat>> {
    reqs.iter()
        .map(|r| {
            let heads: Vec<&str> = r.heads.iter().map(String::as_str).collect();
            branch_diff_stat(cwd, r.base.as_deref(), &heads)
        })
        .collect()
}

// ---------------------------------------------------------------- what a stale card missed

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub sha: String,
    pub short: String,
    pub subject: String,
    /// ISO committer time.
    pub at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub added: u64,
    pub removed: u64,
}

/// The commits from the card's commit to the PR head, and the files they changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareResult {
    /// Oldest first.
    pub commits: Vec<CommitInfo>,
    pub files: Vec<FileChange>,
    /// git | github
    pub source: String,
}

/// Parse `git log --format=%H%x1f%s%x1f%cI` output.
pub fn parse_log(out: &str) -> Vec<CommitInfo> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.split('\u{1f}');
            let sha = it.next()?.trim().to_string();
            if sha.is_empty() {
                return None;
            }
            Some(CommitInfo {
                short: short_sha(&sha),
                subject: it.next().unwrap_or_default().to_string(),
                at: it.next().map(str::to_string).filter(|s| !s.is_empty()),
                sha,
            })
        })
        .collect()
}

/// Parse `git diff --numstat` output per file.
pub fn parse_numstat_files(out: &str) -> Vec<FileChange> {
    out.lines()
        .filter_map(|line| {
            let mut it = line.splitn(3, '\t');
            let (a, r, p) = (it.next()?, it.next()?, it.next()?);
            Some(FileChange { path: p.to_string(), added: a.parse().unwrap_or(0), removed: r.parse().unwrap_or(0) })
        })
        .collect()
}

/// Commits and files between `base` and `head` from local git, when both commits are here.
pub fn compare_local(cwd: &str, base: &str, head: &str) -> Option<CompareResult> {
    let root = repo_root(cwd).to_string_lossy().into_owned();
    if !resolves(&root, base) || !resolves(&root, head) {
        return None;
    }
    let range = format!("{base}..{head}");
    let (c1, log) = crate::evidence::git(&["log", "--reverse", "--format=%H%x1f%s%x1f%cI", "--end-of-options", &range], &root);
    let (c2, num) = crate::evidence::git(&["diff", "--numstat", "--end-of-options", base, head], &root);
    (c1 == 0 && c2 == 0).then(|| CompareResult {
        commits: parse_log(&log),
        files: parse_numstat_files(&num),
        source: "git".into(),
    })
}

/// Parse GitHub's `GET /repos/{owner}/{repo}/compare/{base}...{head}` response.
pub fn compare_from_github_json(data: &Value) -> CompareResult {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_string();
    let commits = data
        .get("commits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| {
            let sha = s(c.get("sha"));
            let msg = s(c.get("commit").and_then(|m| m.get("message")));
            CommitInfo {
                short: short_sha(&sha),
                subject: msg.lines().next().unwrap_or_default().to_string(),
                at: c.get("commit").and_then(|m| m.get("committer")).and_then(|m| m.get("date")).and_then(Value::as_str)
                    .map(str::to_string),
                sha,
            }
        })
        .collect();
    let files = data
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|f| FileChange {
            path: s(f.get("filename")),
            added: f.get("additions").and_then(Value::as_u64).unwrap_or(0),
            removed: f.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        })
        .collect();
    CompareResult { commits, files, source: "github".into() }
}

/// What landed between the card's commit and the PR head: local git first, then GitHub through gh.
pub fn compare_commits(cwd: &str, owner_repo: Option<&str>, base: &str, head: &str) -> ApiResult<CompareResult> {
    compare_commits_as(cwd, owner_repo, base, head, None)
}

/// [`compare_commits`] reading GitHub as the account of `token` (gh's active account when None).
pub fn compare_commits_as(
    cwd: &str,
    owner_repo: Option<&str>,
    base: &str,
    head: &str,
    token: Option<&GhToken>,
) -> ApiResult<CompareResult> {
    if !is_safe_rev(base) || !is_safe_rev(head) {
        return Err(ApiError::new("gh_failed", "that is not a commit"));
    }
    if let Some(local) = compare_local(cwd, base, head) {
        return Ok(local);
    }
    // The GitHub path takes commit ids only: a branch or tag name would land in the API path as is.
    if !is_commit_id(base) || !is_commit_id(head) {
        return Err(ApiError::new("gh_failed", "that is not a commit id"));
    }
    let Some(repo) = owner_repo.filter(|r| is_owner_repo(r)) else {
        return Err(ApiError::new("gh_failed", "these commits are not on this Mac, and the GitHub repo is unknown"));
    };
    if !GhClient::system().gh_available() {
        return Err(ApiError::new("no_gh", "these commits are not on this Mac; reading them needs the GitHub CLI (gh)"));
    }
    let path = format!("repos/{repo}/compare/{base}...{head}");
    let env = token.map(GhToken::env);
    let (args, dir) = gh_plan(&["api", &path], &repo_root(cwd), Some(repo), token.is_some())?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, out) = run_out_env("gh", &args, &dir, env.as_ref().map_or(&[][..], |e| &e[..]));
    if code != 0 {
        return Err(ApiError::new("gh_failed", out.lines().next().unwrap_or("gh api failed").trim().to_string()));
    }
    let data: Value = serde_json::from_str(&out).map_err(|e| ApiError::new("gh_failed", e.to_string()))?;
    Ok(compare_from_github_json(&data))
}

// ---------------------------------------------------------------- render for review

/// The card text to approve, and whether the redactor removed anything from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedCard {
    pub markdown: String,
    pub secrets_removed: bool,
}

/// Render the (possibly edited) card the way it will post.
pub fn render_for_review(card: &HandoffCardData) -> RenderedCard {
    let mut card = card.clone();
    if card.drafted_at.is_empty() {
        card.drafted_at = awaito_card::util::now_iso(); // one time for both renders
    }
    let keep = |s: &str| s.to_string();
    let raw = render_card(&card, Some(&keep));
    let markdown = render_card(&card, None);
    RenderedCard { secrets_removed: raw != markdown, markdown }
}

/// Notes when the local checkout does not match the session or the PR, so the proof may not apply.
pub fn checkout_warnings(
    session_branch: Option<&str>,
    git: &GitInfo,
    pr: Option<&awaito_card::types::PrInfo>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let (Some(s), Some(b)) = (session_branch.filter(|s| !s.is_empty() && *s != "HEAD"), git.branch.as_deref())
        && s != b
    {
        out.push(format!("This session ran on {s}, but {b} is checked out. Check out {s} first."));
    }
    if let (Some(p), Some(h)) =
        (pr.and_then(|p| p.head_sha.as_deref()).filter(|s| !s.is_empty()), git.head_sha.as_deref())
        && !same_commit(p, h)
    {
        out.push(format!(
            "The PR is at {}, but this Mac is at {}. Pull or push first.",
            short_sha(p),
            short_sha(h)
        ));
    }
    out
}

#[cfg(test)]
mod gh_plan_tests {
    use super::*;

    #[test]
    fn a_token_run_never_runs_in_the_repo() {
        let root = Path::new("/work/acme/frontend");
        let (args, dir) = gh_plan(&["pr", "list", "--state", "open"], root, Some("acme/frontend"), true).unwrap();
        assert_ne!(dir, root);
        assert_eq!(dir, neutral_dir());
        assert_eq!(args, ["pr", "list", "-R", "acme/frontend", "--state", "open"]);
        let (args, dir) = gh_plan(&["api", "repos/acme/frontend/compare/a...b"], root, Some("acme/frontend"), true).unwrap();
        assert_eq!(dir, neutral_dir());
        assert_eq!(args, ["api", "repos/acme/frontend/compare/a...b"]);
        assert!(gh_plan(&["pr", "list"], root, None, true).is_err(), "no repo name, no token run");
        assert!(gh_plan(&["pr", "list"], root, Some("--repo=x"), true).is_err());
    }

    #[test]
    fn a_run_without_a_token_stays_in_the_repo() {
        let root = Path::new("/work/acme/frontend");
        let (args, dir) = gh_plan(&["pr", "list"], root, None, false).unwrap();
        assert_eq!(dir, root);
        assert_eq!(args, ["pr", "list"]);
    }

    #[test]
    fn github_compare_takes_commit_ids_only() {
        let dir = std::env::temp_dir();
        let e = compare_commits(&dir.to_string_lossy(), Some("acme/frontend"), "main", "abcdef1").unwrap_err();
        assert_eq!(e.message, "that is not a commit id");
    }
}

#[cfg(test)]
mod claim_title_tests {
    use super::names_something;

    #[test]
    fn a_vague_claim_names_nothing() {
        for claim in [
            "Fixed it.",
            "I've fixed the issue.",
            "All tests pass.",
            "All 12 tests pass now.",
            "**Done**, everything is green!",
            "I ran the full test suite and it passes.",
            "It\u{2019}s fixed and verified.",
            "Fixed the bug, and CI is clean.",
            "",
        ] {
            assert!(!names_something(claim), "{claim}");
        }
    }

    #[test]
    fn a_specific_claim_names_something() {
        for claim in [
            "Fixed the login page.",
            "Fixed `src/total.js`.",
            "Verified checkout works.",
            "Fixed the rate limit bug",
            "Fixed #42.",
            "npm test passed.",
            "Built on Node 24.",
            "\u{4fee}\u{590d}\u{4e86}\u{767b}\u{5f55} fixed",
        ] {
            assert!(names_something(claim), "{claim}");
        }
    }
}
