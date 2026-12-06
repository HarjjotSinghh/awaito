//! In-process API for the desktop app (Tauri 2 commands call these directly; no subprocess).
//!
//! Every request and response type is JSON-serializable. Errors come back as [`ApiError`] with a short
//! message a person can act on and a stable `code`.

use std::path::{Path, PathBuf};

use awaito_card::types::{HandoffCardData, PostResult};
use awaito_card::{GhClient, install_stale_workflow, mark_card_stale, parse_card_marker, render_card, render_stale_workflow};
use awaito_sessions::paths::{claude_config_dir, codex_home, find_repo_root, is_within, normalize_cwd};
use awaito_sessions::{SessionHit, SessionRecord, find_sessions, hooks, read_latest_session};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::evidence::{GitInfo, HandoffEvidence, build_evidence, collect_git_info};

/// A failed API call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub message: String,
    /// not_a_repo | no_session | no_gh | no_pr | io | post_failed | no_marker
    pub code: String,
}

impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ApiError { message: message.into(), code: code.into() }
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
    let root = repo_root(cwd);
    let root_s = root.to_string_lossy().into_owned();
    let git = collect_git_info(&root_s, None);
    let mut agents = Vec::new();
    for (agent, dir) in [("claude", claude_config_dir()), ("codex", codex_home())] {
        agents.push(AgentStatus {
            agent: agent.into(),
            installed: dir.is_dir(),
            config_dir: dir.to_string_lossy().into_owned(),
            sessions_for_repo: find_sessions(&root_s, agent, STATUS_SESSION_SCAN).len(),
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
    let root = repo_root(cwd);
    find_sessions(&root.to_string_lossy(), agent, limit)
}

// ---------------------------------------------------------------- draft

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
    let cwd = normalize_cwd(cwd);
    let mut warnings = Vec::new();
    let session = load_session(&cwd, agent, session_path, &mut warnings)?;
    let gh = GhClient::system();
    let pr_info = if gh.gh_available() { gh.fetch_pr_info(Path::new(&cwd), pr) } else { None };
    if let Some(p) = pr.filter(|p| !p.is_empty())
        && pr_info.is_none()
    {
        warnings.push(format!("could not read PR {p} with gh (is gh installed and logged in?)"));
    }
    let git = collect_git_info(&cwd, pr_info.as_ref().and_then(|p| p.base_ref.as_deref()));
    if !git.is_repo {
        return Err(ApiError::new("not_a_repo", format!("{cwd} is not a git repository")));
    }
    Ok(draft_from(&cwd, session.as_ref(), pr_info.as_ref(), git, warnings))
}

/// Read the session for `cwd`. A missing explicit `session_path` is an error; a missing latest session is
/// a warning (the card is drafted from git and CI only).
pub fn load_session(
    cwd: &str,
    agent: &str,
    session_path: Option<&str>,
    warnings: &mut Vec<String>,
) -> ApiResult<Option<SessionRecord>> {
    let explicit = session_path.filter(|s| !s.is_empty());
    let session = match read_latest_session(cwd, agent, explicit) {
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
        if !is_within(Some(scwd), Some(&root)) {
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
    let gh = GhClient::system();
    if !gh.gh_available() {
        return Err(ApiError::new(
            "no_gh",
            "posting needs the GitHub CLI (gh). Install it and run `gh auth login`, or use --dry-run.",
        ));
    }
    let cwd = normalize_cwd(cwd);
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
