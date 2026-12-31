//! Awaito desktop: thin Tauri commands over `awaito_cli::api`.
//!
//! Every command runs its git, gh and file work on a blocking thread, so the webview paints the next
//! state at once and fills in the data when it lands.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod folders;
mod pathfix;
mod preview;
mod state;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use awaito_card::types::{HandoffCardData, PostResult};
use awaito_cli::api::{
    self, AccessCache, ApiError, CompareResult, DiffRequest, DiffStat, DraftResult, GhLogin, PrSummary, RepoAccess,
    RepoStatus, RepoSummary, SessionSummary, SetupPlanItem, SetupResult, SetupState,
};
use awaito_cli::post::{Conflict, PostIntent, PostRequest, SeenCard, check_card_as_login, post_card_as_login};
use awaito_sessions::discover::{DiscoverOptions, DiscoveryCache};
use awaito_sessions::paths::{AgentFolders, folder_key};
use folders::FolderRow;
use serde::Serialize;
use state::Saved;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;

type Res<T> = Result<T, ApiError>;

/// The saved state, kept in memory and written after each change.
#[derive(Default)]
struct AppState {
    saved: Mutex<Option<Saved>>,
    access: Arc<Mutex<AccessState>>,
    /// The login shell was asked for its agent folders this launch.
    shell_checked: AtomicBool,
}

/// Repo access answers and the background job that refreshes them. Holds no token.
#[derive(Default)]
struct AccessState {
    cache: AccessCache,
    /// The saved cache was read from disk.
    loaded: bool,
    logins: Option<Vec<GhLogin>>,
    logins_at: Option<Instant>,
    error: Option<ApiError>,
    running: bool,
    /// A forced refresh came in while a job ran: run once more when it ends.
    again: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn config_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok()
}

fn saved_path(app: &AppHandle) -> Option<PathBuf> {
    config_dir(app).map(|d| d.join("state.json"))
}

impl AppState {
    /// Read or change the saved state; a changed state is written back.
    fn with<T>(&self, app: &AppHandle, f: impl FnOnce(&mut Saved) -> T) -> T {
        let mut guard = self.saved.lock().unwrap_or_else(|e| e.into_inner());
        let saved = guard.get_or_insert_with(|| saved_path(app).map(|p| Saved::load(&p)).unwrap_or_default());
        let before = saved.clone();
        let out = f(saved);
        if *saved != before
            && let Some(p) = saved_path(app)
        {
            let _ = saved.save(&p);
        }
        out
    }

    /// The agent folders to search: defaults, shell folders that are on, and added ones.
    fn folders(&self, app: &AppHandle) -> AgentFolders {
        let defaults = AgentFolders::defaults();
        self.with(app, |s| s.agent_folders(&defaults))
    }

    /// `root` when it is the top of a git repo the app found or the user added. Every command that runs git
    /// or gh in a repo goes through here, since the root comes from the webview.
    fn root(&self, app: &AppHandle, root: &str) -> Res<String> {
        let known = self.with(app, |s| s.known_roots());
        checked_root(&known, root)
    }
}

fn checked_root(known: &[String], root: &str) -> Res<String> {
    let norm = api::validate_repo_root(root)?;
    if known.iter().any(|k| *k == norm || k == root) {
        Ok(norm)
    } else {
        Err(ApiError::new("not_a_repo", "Add this repo first"))
    }
}

fn checked_login(login: Option<String>) -> Res<Option<String>> {
    match login.filter(|l| !l.is_empty()) {
        Some(l) if !api::is_valid_login(&l) => Err(ApiError::new("bad_login", "that is not a GitHub login")),
        other => Ok(other),
    }
}

/// Run blocking work off the async runtime's threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| ApiError::new("io", e.to_string()))?
}

// ---------------------------------------------------------------- repos

/// What the window paints first: the repos from the last scan, with no git or file work.
#[derive(Debug, Serialize)]
struct Boot {
    repos: Vec<RepoSummary>,
    view: String,
    owner_logins: BTreeMap<String, String>,
    /// False on the very first launch: the list is empty until the first scan lands.
    scanned: bool,
}

fn repos_of(s: &Saved) -> Vec<RepoSummary> {
    api::recent_repos(s.repos.clone())
}

#[tauri::command]
fn boot(app: AppHandle, state: State<'_, AppState>) -> Boot {
    state.with(&app, |s| Boot {
        repos: repos_of(s),
        view: s.view.clone(),
        owner_logins: s.owner_logins.clone(),
        scanned: !s.repos.is_empty(),
    })
}

/// Scan session folders for repos (cached by file time, so a repeat scan is cheap) and merge the added ones.
#[tauri::command]
async fn discover(app: AppHandle, state: State<'_, AppState>) -> Res<Vec<RepoSummary>> {
    let added = state.with(&app, |s| s.added.clone());
    let folders = state.folders(&app);
    let cache_path = config_dir(&app).map(|d| api::discovery_cache_path(&d));
    let repos = blocking(move || {
        let mut cache: DiscoveryCache = cache_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let mut repos = api::discover_repo_summaries(&DiscoverOptions::in_folders(&folders), &mut cache);
        if let Some(p) = cache_path
            && let Ok(text) = serde_json::to_string(&cache)
        {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(p, text);
        }
        for root in added {
            if let Ok(r) = api::summary_for_root(&root)
                && !repos.iter().any(|f| same_repo(f, &r))
            {
                repos.push(r);
            }
        }
        Ok(repos)
    })
    .await?;
    Ok(state.with(&app, |s| {
        s.repos = merge_scan(&s.repos, &s.added, repos);
        repos_of(s)
    }))
}

/// Same repo: same root, or the same shared git dir (a worktree and its main checkout).
fn same_repo(a: &RepoSummary, b: &RepoSummary) -> bool {
    a.root == b.root || (!a.common_dir.is_empty() && a.common_dir == b.common_dir)
}

/// The new repo list after a scan. Rows come from the scan; a repo added while the scan ran (or one the scan
/// could not read) keeps its old row, so a scan never drops an added repo.
fn merge_scan(old: &[RepoSummary], added: &[String], scan: Vec<RepoSummary>) -> Vec<RepoSummary> {
    let was_added = |r: &RepoSummary| added.contains(&r.root) || old.iter().any(|o| o.added && same_repo(o, r));
    let mut out: Vec<RepoSummary> = Vec::new();
    for mut r in scan {
        r.added = was_added(&r);
        if !out.iter().any(|o| same_repo(o, &r)) {
            out.push(r);
        }
    }
    for o in old {
        if (o.added || added.contains(&o.root)) && !out.iter().any(|r| same_repo(r, o)) {
            out.push(RepoSummary { added: true, ..o.clone() });
        }
    }
    out
}

#[derive(Debug, Serialize)]
struct Added {
    repos: Vec<RepoSummary>,
    root: String,
}

/// Add a repo with the folder dialog. None when the dialog is cancelled.
#[tauri::command]
async fn add_repo(app: AppHandle, state: State<'_, AppState>) -> Res<Option<Added>> {
    let dialog_app = app.clone();
    let picked = blocking(move || {
        Ok(dialog_app
            .dialog()
            .file()
            .set_title("Add a repo")
            .blocking_pick_folder()
            .and_then(|f| f.into_path().ok()))
    })
    .await?;
    let Some(dir) = picked else { return Ok(None) };
    let dir = dir.to_string_lossy().into_owned();
    let row: RepoSummary = blocking(move || {
        let r = api::summary_for_root(&dir)?;
        api::validate_repo_root(&r.root)?;
        Ok(r)
    })
    .await?;
    let root = row.root.clone();
    let repos = state.with(&app, |s| {
        if !s.added.contains(&row.root) {
            s.added.push(row.root.clone());
        }
        if let Some(r) = s.repos.iter_mut().find(|r| same_repo(r, &row)) {
            r.added = true;
        } else {
            s.repos.push(row);
        }
        s.view = format!("repo:{root}");
        repos_of(s)
    });
    Ok(Some(Added { repos, root }))
}

/// List sessions from all repos or from one.
#[tauri::command]
fn set_view(view: String, app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    if state.with(&app, |s| s.set_view(&view)) {
        Ok(())
    } else {
        Err(ApiError::new("io", "unknown view"))
    }
}

/// Post cards for `owner` as `login`, or go back to the default with None.
#[tauri::command]
fn set_owner_login(owner: String, login: Option<String>, app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    let login = checked_login(login)?;
    if state.with(&app, |s| s.set_owner_login(&owner, login.as_deref())) {
        Ok(())
    } else {
        Err(ApiError::new("bad_login", "that is not a GitHub login"))
    }
}

// ---------------------------------------------------------------- GitHub accounts

#[derive(Debug, Serialize)]
struct Access {
    logins: Vec<GhLogin>,
    repos: Vec<RepoAccess>,
    /// Lowercase owner to the login that sees most of its repos.
    defaults: BTreeMap<String, String>,
    /// A refresh is running: ask again soon for more answers.
    busy: bool,
    /// gh could not list the signed-in accounts. The code is `no_gh` when gh is missing.
    error: Option<ApiError>,
}

/// How often the list of signed-in accounts is read again.
const LOGINS_TTL: Duration = Duration::from_secs(60);

fn access_path(app: &AppHandle) -> Option<PathBuf> {
    config_dir(app).map(|d| d.join("access.json"))
}

fn access_snapshot(st: &AccessState, names: &[String]) -> Access {
    let logins = st.logins.clone().unwrap_or_default();
    let ids: Vec<String> = logins.iter().map(|l| l.login.clone()).collect();
    let mut repos = st.cache.snapshot(names, &ids, st.running);
    if st.running && st.logins.is_none() {
        for r in &mut repos {
            r.pending = true; // the accounts are not known yet
        }
    }
    let defaults = api::default_owner_logins(&repos, &logins);
    Access { logins, repos, defaults, busy: st.running, error: st.error.clone() }
}

/// Which signed-in account can read each listed GitHub repo. Returns what is known at once (saved and
/// cached answers) and refreshes old or missing answers in the background; while `busy` is true the window
/// asks again for the answers that landed since. `force` re-checks every repo ("Look again").
#[tauri::command]
async fn repo_access(force: Option<bool>, app: AppHandle, state: State<'_, AppState>) -> Res<Access> {
    let names: Vec<String> = state.with(&app, |s| s.repos.iter().filter_map(|r| r.owner_repo.clone()).collect());
    let path = access_path(&app);
    let shared = state.access.clone();
    let force = force.unwrap_or(false);
    blocking(move || {
        let mut st = lock(&shared);
        if !st.loaded {
            st.loaded = true;
            if let Some(c) = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()) {
                st.cache = c;
            }
        }
        let ids: Vec<String> = st.logins.iter().flatten().map(|l| l.login.clone()).collect();
        let logins_old = st.logins_at.is_none_or(|t| t.elapsed() >= LOGINS_TTL);
        let due = !st.cache.due(&names, &ids, api::now_secs(), false).is_empty();
        if st.running {
            st.again |= force;
        } else if force || logins_old || due {
            st.running = true;
            let job = shared.clone();
            let names = names.clone();
            std::thread::spawn(move || access_job(&job, &names, force, path.as_deref()));
        }
        Ok(access_snapshot(&st, &names))
    })
    .await
}

/// Read the signed-in accounts, check every due (account, repo) pair from one queue, store each answer as
/// it lands, then save the known answers.
fn access_job(shared: &Mutex<AccessState>, names: &[String], mut force: bool, path: Option<&Path>) {
    loop {
        let read = api::gh_logins();
        let ids: Vec<String> = {
            let mut st = lock(shared);
            st.logins_at = Some(Instant::now());
            match read {
                Ok(l) => {
                    st.logins = Some(l);
                    st.error = None;
                }
                Err(e) => {
                    st.error = Some(e);
                    st.logins.get_or_insert_with(Vec::new);
                }
            }
            st.logins.iter().flatten().map(|l| l.login.clone()).collect()
        };
        let pairs = lock(shared).cache.due(names, &ids, api::now_secs(), force);
        api::check_access(&pairs, |login, repo, can| lock(shared).cache.put(login, repo, can, api::now_secs()));
        let keep = lock(shared).cache.to_save(api::now_secs());
        if let Some(p) = path
            && let Ok(text) = serde_json::to_string(&keep)
        {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(p, text);
        }
        let mut st = lock(shared);
        if st.again {
            st.again = false;
            force = true;
            continue;
        }
        st.running = false;
        return;
    }
}

// ---------------------------------------------------------------- agent folders

#[derive(Debug, Serialize)]
struct ShellRefresh {
    rows: Vec<FolderRow>,
    /// The shell gave other folders than last time, so a new scan may find more sessions.
    changed: bool,
}

/// Run `f` on the saved state away from the main thread. Folder rows check each folder on disk, and a dead
/// network mount must not freeze the window.
async fn with_saved<T: Send + 'static>(app: &AppHandle, f: impl FnOnce(&mut Saved) -> T + Send + 'static) -> Res<T> {
    let app = app.clone();
    blocking(move || {
        let state = app.state::<AppState>();
        Ok(state.with(&app, f))
    })
    .await
}

/// Every agent folder, with its source (default, shell or added), for Settings and the empty states.
#[tauri::command]
async fn agent_folders(app: AppHandle) -> Res<Vec<FolderRow>> {
    with_saved(&app, |s| s.folder_rows(&AgentFolders::defaults())).await
}

/// Add a Claude Code config folder (`agent` claude) or a Codex home (`agent` codex) with the folder dialog.
/// The folder must hold `projects` or `sessions`. None when the dialog is cancelled.
#[tauri::command]
async fn add_agent_folder(agent: String, app: AppHandle) -> Res<Option<Vec<FolderRow>>> {
    let title = match agent.as_str() {
        "claude" => "Add a Claude Code config folder",
        "codex" => "Add a Codex home folder",
        _ => return Err(ApiError::new("bad_agent", "Pick Claude Code or Codex")),
    };
    let dialog_app = app.clone();
    let picked = blocking(move || {
        Ok(dialog_app.dialog().file().set_title(title).blocking_pick_folder().and_then(|f| f.into_path().ok()))
    })
    .await?;
    let Some(dir) = picked else { return Ok(None) };
    let rows = with_saved(&app, |s| s.folder_rows(&AgentFolders::defaults())).await?;
    let extra = blocking(move || folders::check_new_folder(&agent, &dir, &rows)).await?;
    // Checked again under the lock: two adds of one folder at once must not both land.
    let rows = with_saved(&app, move |s| {
        let defaults = AgentFolders::defaults();
        let key = folder_key(Path::new(&extra.path));
        let listed = s.folder_rows(&defaults).iter().any(|r| r.agent == extra.agent && folder_key(Path::new(&r.path)) == key);
        if !listed {
            s.extra_folders.push(extra);
        }
        s.folder_rows(&defaults)
    })
    .await?;
    Ok(Some(rows))
}

#[tauri::command]
async fn remove_agent_folder(path: String, app: AppHandle) -> Res<Vec<FolderRow>> {
    with_saved(&app, move |s| {
        s.remove_extra_folder(&path);
        s.folder_rows(&AgentFolders::defaults())
    })
    .await
}

/// Turn a folder found through the login shell on or off.
#[tauri::command]
async fn set_shell_folder(path: String, on: bool, app: AppHandle) -> Res<Vec<FolderRow>> {
    with_saved(&app, move |s| {
        if s.set_shell_folder(&path, on) {
            Ok(s.folder_rows(&AgentFolders::defaults()))
        } else {
            Err(ApiError::new("not_shell_folder", "That folder did not come from your shell"))
        }
    })
    .await?
}

/// Ask the login shell for `CLAUDE_CONFIG_DIR` and `CODEX_HOME`, once per launch. The saved answer is used
/// until this one lands. Skipped on Windows and when the app already has both variables.
#[tauri::command]
async fn refresh_shell_folders(app: AppHandle, state: State<'_, AppState>) -> Res<ShellRefresh> {
    let defaults = AgentFolders::defaults();
    let skip = cfg!(windows) || folders::env_has_both() || state.shell_checked.swap(true, Ordering::SeqCst);
    let read = if skip { None } else { blocking(|| Ok(folders::read_login_shell(Duration::from_secs(3)))).await? };
    with_saved(&app, move |s| {
        let changed = match read {
            Some(f) if f != s.shell_folders => {
                s.shell_folders = f;
                true
            }
            _ => false,
        };
        ShellRefresh { rows: s.folder_rows(&defaults), changed }
    })
    .await
}

// ---------------------------------------------------------------- setup

#[tauri::command]
async fn repo_status(root: String, app: AppHandle, state: State<'_, AppState>) -> Res<RepoStatus> {
    let root = state.root(&app, &root)?;
    let folders = state.folders(&app);
    blocking(move || Ok(api::check_repo_status_in(&root, &folders))).await
}

fn checked_roots(app: &AppHandle, state: &AppState, roots: &[String]) -> Res<Vec<String>> {
    roots.iter().map(|r| state.root(app, r)).collect()
}

/// Hook and workflow state per repo, from files only.
#[tauri::command]
async fn setup_states(roots: Vec<String>, app: AppHandle, state: State<'_, AppState>) -> Res<Vec<SetupState>> {
    let roots = checked_roots(&app, &state, &roots)?;
    blocking(move || Ok(roots.iter().map(|r| api::repo_setup_state(r)).collect())).await
}

/// The files "Set up all" would write, per repo.
#[tauri::command]
async fn setup_plan(roots: Vec<String>, app: AppHandle, state: State<'_, AppState>) -> Res<Vec<SetupPlanItem>> {
    let roots = checked_roots(&app, &state, &roots)?;
    blocking(move || Ok(api::setup_plan(&roots))).await
}

/// Write the planned files. `files` are the paths the user approved; a plan that now holds any other write
/// fails with `plan_changed` and writes nothing. Nothing is committed or pushed.
#[tauri::command]
async fn setup_repos(
    roots: Vec<String>,
    files: Vec<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<Vec<SetupResult>> {
    let roots = checked_roots(&app, &state, &roots)?;
    blocking(move || api::setup_repos(&roots, &files)).await
}

/// One setup step in one repo: `hook` (Claude Code hook, project level) or `workflow` (the stale-mark Action).
#[tauri::command]
async fn setup_step(root: String, step: String, app: AppHandle, state: State<'_, AppState>) -> Res<SetupResult> {
    let repo = state.root(&app, &root)?;
    blocking(move || {
        let res = match step.as_str() {
            "hook" => api::setup_repo(&repo, false, true, false, false),
            "workflow" => api::setup_repo(&repo, false, false, true, false),
            other => return Err(ApiError::new("io", format!("unknown setup step {other}"))),
        };
        match (&res.hook_error, &res.workflow_error) {
            (Some(e), _) | (None, Some(e)) => Err(ApiError::new("io", e.clone())),
            _ => Ok(res),
        }
    })
    .await
}

// ---------------------------------------------------------------- sessions and PRs

#[tauri::command]
async fn sessions(root: String, limit: Option<usize>, app: AppHandle, state: State<'_, AppState>) -> Res<Vec<SessionSummary>> {
    let repo = state.root(&app, &root)?;
    let limit = limit.unwrap_or(30).clamp(1, 50);
    let folders = state.folders(&app);
    blocking(move || Ok(api::list_session_summaries_in(&repo, "auto", limit, &folders))).await
}

/// Open PRs, read as `login` (gh's active account when None). `login` is also the viewer whose card is
/// looked for on each PR.
#[tauri::command]
async fn open_prs(root: String, login: Option<String>, app: AppHandle, state: State<'_, AppState>) -> Res<Vec<PrSummary>> {
    let repo = state.root(&app, &root)?;
    let login = checked_login(login)?;
    blocking(move || api::with_login(login.as_deref(), |tok| api::list_open_prs_as(&repo, login.as_deref(), tok))).await
}

#[tauri::command]
async fn diff_stats(root: String, reqs: Vec<DiffRequest>, app: AppHandle, state: State<'_, AppState>) -> Res<Vec<Option<DiffStat>>> {
    let repo = state.root(&app, &root)?;
    blocking(move || Ok(api::diff_stats(&repo, &reqs))).await
}

// ---------------------------------------------------------------- card

/// The card text and its preview, rendered the way it will post.
#[derive(Debug, Serialize)]
struct Rendered {
    markdown: String,
    html: String,
    secrets_removed: bool,
}

fn rendered(card: &HandoffCardData) -> Rendered {
    let r = api::render_for_review(card);
    Rendered { html: preview::render_markdown(&r.markdown), markdown: r.markdown, secrets_removed: r.secrets_removed }
}

#[derive(Debug, Serialize)]
struct Draft {
    draft: DraftResult,
    view: Rendered,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn draft(
    root: String,
    login: Option<String>,
    agent: String,
    session_path: String,
    pr: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<Draft> {
    let repo = state.root(&app, &root)?;
    let login = checked_login(login)?;
    let folders = state.folders(&app);
    blocking(move || {
        let session_path = checked_session(&session_path, &folders.session_roots())?;
        let pr = pr.map(|n| n.to_string());
        let mut d = api::with_login(login.as_deref(), |tok| {
            api::draft_card_in(&repo, &agent, Some(&session_path), pr.as_deref(), tok, &folders)
        })?;
        if d.card.drafted_at.is_empty() {
            d.card.drafted_at = awaito_card::util::now_iso();
        }
        let view = rendered(&d.card);
        Ok(Draft { draft: d, view })
    })
    .await
}

/// `path` when it is a `.jsonl` file inside one of `roots`, after resolving links and `..`. The path comes
/// from the webview, so anything else (another file on disk, a link out of the folder) is refused.
fn checked_session(path: &str, roots: &[PathBuf]) -> Res<String> {
    let bad = || ApiError::new("no_session", "that is not an agent session file");
    let real = std::fs::canonicalize(path).map_err(|_| bad())?;
    if !real.is_file() || real.extension().is_none_or(|e| e != "jsonl") {
        return Err(bad());
    }
    let inside = roots.iter().filter_map(|r| std::fs::canonicalize(r).ok()).any(|r| real.starts_with(&r));
    if !inside {
        return Err(bad());
    }
    Ok(real.to_string_lossy().into_owned())
}

/// The repo to post to: the GitHub origin of `root`. A name from the window must match it.
fn post_target(origin: Option<String>, asked: Option<&str>) -> Res<String> {
    let origin = origin.ok_or_else(|| ApiError::new("post_failed", "this repo has no GitHub origin to post to"))?;
    match asked.filter(|a| !a.is_empty()) {
        Some(a) if !a.eq_ignore_ascii_case(&origin) => {
            Err(ApiError::new("post_failed", format!("this card is for {a}, but this repo is {origin}")))
        }
        _ => Ok(origin),
    }
}

/// Re-render after an edit. Cheap and pure, but kept off the UI thread like the rest.
#[tauri::command]
async fn render(card: HandoffCardData) -> Res<Rendered> {
    blocking(move || Ok(rendered(&card))).await
}

#[derive(Debug, Serialize)]
struct Posted {
    result: PostResult,
    /// The comment's text on GitHub, which the window hands back as the card it has seen.
    body: String,
    sha: String,
    subject: Option<String>,
    secrets_removed: bool,
    login: Option<String>,
}

/// Post the approved card (rendered here again, secrets removed) or edit the viewer's card in place. `seen`
/// is the card the window shows on the PR, and `intent` is what the person chose after a warning.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn post(
    root: String,
    login: Option<String>,
    pr_number: u64,
    owner_repo: Option<String>,
    card: HandoffCardData,
    seen: Option<SeenCard>,
    intent: Option<PostIntent>,
    conflict: Option<Conflict>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<Posted> {
    let repo = state.root(&app, &root)?;
    let login = checked_login(login)?;
    let intent = intent.unwrap_or_default();
    blocking(move || send_card(&repo, login, pr_number, owner_repo, &card, seen, Some(intent), conflict)).await
}

/// Look for a card whose post had no clear result. Posts nothing.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn check_post(
    root: String,
    login: Option<String>,
    pr_number: u64,
    owner_repo: Option<String>,
    card: HandoffCardData,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<Posted> {
    let repo = state.root(&app, &root)?;
    let login = checked_login(login)?;
    blocking(move || send_card(&repo, login, pr_number, owner_repo, &card, None, None, None)).await
}

/// Post the card with `intent`, or only look for it when `intent` is None.
fn send_card(
    repo: &str,
    login: Option<String>,
    pr: u64,
    owner_repo: Option<String>,
    card: &HandoffCardData,
    seen: Option<SeenCard>,
    intent: Option<PostIntent>,
    conflict: Option<Conflict>,
) -> Res<Posted> {
    let target = post_target(api::origin_github_repo(repo), owner_repo.as_deref())?;
    let view = api::render_for_review(card);
    let text = awaito_card::redact::redact_text(&view.markdown);
    let req = PostRequest {
        repo: &target,
        pr,
        body: &text,
        login: login.as_deref(),
        seen: seen.as_ref(),
        intent: intent.unwrap_or_default(),
        conflict: conflict.as_ref(),
    };
    let sent = if intent.is_some() { post_card_as_login(&req) } else { check_card_as_login(&req) }?;
    Ok(Posted {
        result: sent.result,
        body: sent.body,
        subject: api::commit_subject(repo, &card.commit_sha),
        sha: card.commit_sha.clone(),
        secrets_removed: view.secrets_removed,
        login,
    })
}

/// The commits and files between the card's commit and the PR head.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn compare(
    root: String,
    login: Option<String>,
    base: String,
    head: String,
    owner_repo: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<CompareResult> {
    let repo = state.root(&app, &root)?;
    let login = checked_login(login)?;
    blocking(move || {
        api::with_login(login.as_deref(), |tok| api::compare_commits_as(&repo, owner_repo.as_deref(), &base, &head, tok))
    })
    .await
}

/// Only a plain https link on github.com may leave the app; anything else is refused.
fn checked_github_url(url: &str) -> Res<String> {
    let ok = url.len() <= 2048
        && url.starts_with("https://github.com/")
        && url.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '`' | '<' | '>' | '\\' | '^' | '|' | '{' | '}'));
    if ok { Ok(url.to_string()) } else { Err(ApiError::new("bad_url", "only github.com links open from here")) }
}

/// Open a GitHub link (a posted comment) in the default browser.
#[tauri::command]
async fn open_url(url: String) -> Res<()> {
    let url = checked_github_url(&url)?;
    blocking(move || {
        #[cfg(target_os = "macos")]
        let mut cmd = std::process::Command::new("open");
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let mut c = std::process::Command::new("rundll32");
            c.arg("url.dll,FileProtocolHandler");
            c
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| ApiError::new("open_failed", format!("could not open the browser: {e}")))
    })
    .await
}

/// Claude Code and Codex run `<this binary> hook claude|codex` on every hook event when the desktop app
/// installed the hook and `awaito` is not on PATH (`hooks::hook_command` falls back to the running
/// executable). Those calls must record the event and exit: never start Tauri or open a window.
/// Returns the exit code for a hook launch, or None for a normal app launch.
fn hook_launch(args: &[String], stdin: impl FnOnce() -> String) -> Option<i32> {
    let (first, rest) = args.split_first()?;
    if first != "hook" {
        return None;
    }
    use awaito_sessions::hooks;
    let code = match rest.split_first() {
        Some((agent, _)) if agent == "claude" => hooks::handle_claude_hook(&stdin()),
        Some((agent, pos)) if agent == "codex" => {
            let text = if pos.is_empty() { stdin() } else { String::new() };
            hooks::handle_codex_hook(pos, &text)
        }
        // an unknown agent is not an app launch either: exit quietly, never open a window
        _ => 0,
    };
    Some(code.clamp(0, 255))
}

fn read_stdin_if_piped() -> String {
    use std::io::{IsTerminal, Read};
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn main() {
    pathfix::widen_path();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = hook_launch(&args, read_stdin_if_piped) {
        std::process::exit(code);
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            boot,
            discover,
            add_repo,
            set_view,
            set_owner_login,
            repo_access,
            repo_status,
            setup_states,
            setup_plan,
            setup_repos,
            setup_step,
            sessions,
            open_prs,
            diff_stats,
            draft,
            render,
            post,
            check_post,
            open_url,
            compare,
            agent_folders,
            add_agent_folder,
            remove_agent_folder,
            set_shell_folder,
            refresh_shell_folders
        ])
        .run(tauri::generate_context!())
        .expect("error while running the Awaito desktop app");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_github_links_open() {
        let ok = "https://github.com/acme/web/pull/2#issuecomment-7531386891";
        assert_eq!(checked_github_url(ok).unwrap(), ok);
        for bad in [
            "http://github.com/acme/web",
            "https://github.com.evil.io/x",
            "https://evil.io/https://github.com/",
            "file:///etc/passwd",
            "https://github.com/a b",
            "https://github.com/a\"&calc",
            "https://github.com/a\nb",
            "",
        ] {
            assert!(checked_github_url(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn hook_args_never_start_the_app() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(hook_launch(&a(&[]), String::new), None);
        assert_eq!(hook_launch(&a(&["--foo"]), String::new), None);
        assert_eq!(hook_launch(&a(&["hook"]), String::new), Some(0));
        assert_eq!(hook_launch(&a(&["hook", "gemini"]), String::new), Some(0));
        // `hook claude` and `hook codex` record into the real hook folder, so they are checked by
        // running the built binary (see the PR), not here
    }

    #[test]
    fn only_known_repo_roots_pass() {
        let tmp = std::env::temp_dir().join(format!("awaito-desktop-root-{}", std::process::id()));
        let repo = tmp.join("acme-frontend");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let root = api::validate_repo_root(&repo.to_string_lossy()).unwrap();
        let known = vec![root.clone()];
        assert_eq!(checked_root(&known, &root).unwrap(), root);
        assert!(checked_root(&[], &root).is_err(), "an unknown repo is refused");
        assert!(checked_root(&known, &repo.join("src").to_string_lossy()).is_err());
        assert!(checked_root(&known, "/").is_err());
        assert!(checked_login(Some("acme-dev".into())).unwrap().is_some());
        assert!(checked_login(Some(String::new())).unwrap().is_none());
        assert!(checked_login(Some("--user".into())).is_err());
        assert!(checked_login(Some("jdoe_acme".into())).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn only_session_files_in_agent_folders_are_read() {
        let tmp = std::env::temp_dir().join(format!("awaito-desktop-session-{}", std::process::id()));
        let projects = tmp.join("claude/projects/acme-frontend");
        let codex = tmp.join("codex/sessions/2026/12/08");
        for d in [&projects, &codex] {
            std::fs::create_dir_all(d).unwrap();
        }
        let ok = projects.join("s.jsonl");
        let rollout = codex.join("rollout.jsonl");
        let other = tmp.join("notes.jsonl");
        let wrong_ext = projects.join("s.json");
        for f in [&ok, &rollout, &other, &wrong_ext] {
            std::fs::write(f, "{}\n").unwrap();
        }
        let roots = vec![tmp.join("claude/projects"), tmp.join("codex/sessions")];
        let real = |p: &Path| std::fs::canonicalize(p).unwrap().to_string_lossy().into_owned();
        assert_eq!(checked_session(&ok.to_string_lossy(), &roots).unwrap(), real(&ok));
        assert_eq!(checked_session(&rollout.to_string_lossy(), &roots).unwrap(), real(&rollout));
        let escape = projects.join("../../../notes.jsonl");
        for bad in [other.clone(), wrong_ext, escape, projects.clone(), tmp.join("missing.jsonl")] {
            let e = checked_session(&bad.to_string_lossy(), &roots).unwrap_err();
            assert_eq!(e.code, "no_session", "{}", bad.display());
        }
        #[cfg(unix)]
        {
            let link = projects.join("link.jsonl");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            assert!(checked_session(&link.to_string_lossy(), &roots).is_err(), "a link out of the folder");
        }
        assert!(checked_session("", &roots).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_card_posts_only_to_the_repo_of_its_folder() {
        assert_eq!(post_target(Some("acme/frontend".into()), None).unwrap(), "acme/frontend");
        assert_eq!(post_target(Some("acme/frontend".into()), Some("Acme/Frontend")).unwrap(), "acme/frontend");
        assert!(post_target(Some("acme/frontend".into()), Some("globex/site")).is_err());
        assert!(post_target(None, Some("acme/frontend")).is_err());
    }

    fn row(root: &str, common: &str, added: bool) -> RepoSummary {
        RepoSummary { root: root.into(), common_dir: common.into(), added, ..Default::default() }
    }

    #[test]
    fn a_scan_keeps_added_repos_and_lists_each_repo_once() {
        let old = vec![row("/w/frontend", "/w/frontend/.git", true), row("/w/api", "/w/api/.git", true), row("/w/old", "", false)];
        let scan = vec![row("/w/frontend", "/w/frontend/.git", false), row("/w/frontend-wt", "/w/frontend/.git", false), row("/w/site", "", false)];
        let out = merge_scan(&old, &["/w/frontend".into(), "/w/api".into(), "/w/new".into()], scan);
        let roots: Vec<&str> = out.iter().map(|r| r.root.as_str()).collect();
        assert_eq!(roots, ["/w/frontend", "/w/site", "/w/api"]);
        assert!(out[0].added && !out[1].added && out[2].added);
    }
}
