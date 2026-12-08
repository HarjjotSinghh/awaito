//! Awaito desktop: thin Tauri commands over `awaito_cli::api`.
//!
//! Every command runs its git, gh and file work on a blocking thread, so the webview paints the next
//! state at once and fills in the data when it lands.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod preview;
mod state;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use awaito_card::types::{HandoffCardData, PostResult};
use awaito_cli::api::{
    self, ApiError, CompareResult, DiffRequest, DiffStat, DraftResult, GhLogin, Inbox, PrSummary, RepoAccess,
    RepoStatus, RepoSummary, SessionSummary, SetupPlanItem, SetupResult, SetupState,
};
use awaito_sessions::discover::{DiscoverOptions, DiscoveryCache};
use serde::Serialize;
use state::Saved;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;

type Res<T> = Result<T, ApiError>;

/// The saved state, kept in memory and written after each change.
#[derive(Default)]
struct AppState {
    saved: Mutex<Option<Saved>>,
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

// ---------------------------------------------------------------- inbox

/// What the window paints first: the inbox from the last scan, with no git or file work.
#[derive(Debug, Serialize)]
struct Boot {
    inbox: Inbox,
    view: String,
    owner_logins: BTreeMap<String, String>,
    /// False on the very first launch: the list is empty until the first scan lands.
    scanned: bool,
}

fn inbox_of(s: &Saved) -> Inbox {
    api::group_repos(s.repos.clone(), &s.prefs)
}

#[tauri::command]
fn boot(app: AppHandle, state: State<'_, AppState>) -> Boot {
    state.with(&app, |s| Boot {
        inbox: inbox_of(s),
        view: s.view.clone(),
        owner_logins: s.owner_logins.clone(),
        scanned: !s.repos.is_empty(),
    })
}

/// Scan session folders for repos (cached by file time, so a repeat scan is cheap) and merge the added ones.
#[tauri::command]
async fn discover(app: AppHandle, state: State<'_, AppState>) -> Res<Inbox> {
    let added = state.with(&app, |s| s.added.clone());
    let cache_path = config_dir(&app).map(|d| api::discovery_cache_path(&d));
    let repos = blocking(move || {
        let mut cache: DiscoveryCache = cache_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let mut repos = api::discover_repo_summaries(&DiscoverOptions::default(), &mut cache);
        if let Some(p) = cache_path
            && let Ok(text) = serde_json::to_string(&cache)
        {
            let _ = std::fs::write(p, text);
        }
        for root in added {
            if !repos.iter().any(|r| r.root == root)
                && let Ok(r) = api::summary_for_root(&root)
            {
                repos.push(r);
            }
        }
        Ok(repos)
    })
    .await?;
    Ok(state.with(&app, |s| {
        let mut repos = repos;
        for r in &mut repos {
            r.added = s.added.contains(&r.root);
        }
        s.repos = repos;
        inbox_of(s)
    }))
}

#[derive(Debug, Serialize)]
struct Added {
    inbox: Inbox,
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
    let inbox = state.with(&app, |s| {
        if !s.added.contains(&row.root) {
            s.added.push(row.root.clone());
        }
        if !s.repos.iter().any(|r| r.root == row.root) {
            s.repos.push(row);
        }
        s.view = format!("repo:{root}");
        inbox_of(s)
    });
    Ok(Some(Added { inbox, root }))
}

/// Pin or mute a repo (`kind` pin | mute).
#[tauri::command]
fn set_repo_pref(root: String, kind: String, on: bool, app: AppHandle, state: State<'_, AppState>) -> Res<Inbox> {
    state.with(&app, |s| {
        if !s.known_roots().contains(&root) {
            return Err(ApiError::new("not_a_repo", "unknown repo"));
        }
        if !s.prefs.set(&root, &kind, on) {
            return Err(ApiError::new("io", format!("unknown setting {kind}")));
        }
        Ok(inbox_of(s))
    })
}

/// Show all repos, one owner or one repo.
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

#[tauri::command]
async fn gh_logins() -> Res<Vec<GhLogin>> {
    blocking(api::gh_logins).await
}

#[derive(Debug, Serialize)]
struct Access {
    logins: Vec<GhLogin>,
    repos: Vec<RepoAccess>,
    /// Lowercase owner to the login that sees most of its repos.
    defaults: BTreeMap<String, String>,
}

/// Which signed-in account can read each GitHub repo in the inbox.
#[tauri::command]
async fn repo_access(app: AppHandle, state: State<'_, AppState>) -> Res<Access> {
    let names: Vec<String> = state.with(&app, |s| s.repos.iter().filter_map(|r| r.owner_repo.clone()).collect());
    blocking(move || {
        let logins = api::gh_logins()?;
        let ids: Vec<String> = logins.iter().map(|l| l.login.clone()).collect();
        let repos = api::repo_access(&names, &ids);
        let defaults = api::default_owner_logins(&repos, &logins);
        Ok(Access { logins, repos, defaults })
    })
    .await
}

// ---------------------------------------------------------------- setup

#[tauri::command]
async fn repo_status(root: String, app: AppHandle, state: State<'_, AppState>) -> Res<RepoStatus> {
    let root = state.root(&app, &root)?;
    blocking(move || Ok(api::check_repo_status(&root))).await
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

/// Write the planned files. Nothing is committed or pushed.
#[tauri::command]
async fn setup_repos(roots: Vec<String>, app: AppHandle, state: State<'_, AppState>) -> Res<Vec<SetupResult>> {
    let roots = checked_roots(&app, &state, &roots)?;
    blocking(move || Ok(api::setup_repos(&roots))).await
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
    blocking(move || Ok(api::list_session_summaries(&repo, "auto", limit))).await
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
    blocking(move || {
        let pr = pr.map(|n| n.to_string());
        let mut d = api::with_login(login.as_deref(), |tok| {
            api::draft_card_as(&repo, &agent, Some(&session_path), pr.as_deref(), tok)
        })?;
        if d.card.drafted_at.is_empty() {
            d.card.drafted_at = awaito_card::util::now_iso();
        }
        let view = rendered(&d.card);
        Ok(Draft { draft: d, view })
    })
    .await
}

/// Re-render after an edit. Cheap and pure, but kept off the UI thread like the rest.
#[tauri::command]
async fn render(card: HandoffCardData) -> Res<Rendered> {
    blocking(move || Ok(rendered(&card))).await
}

#[derive(Debug, Serialize)]
struct Posted {
    result: PostResult,
    sha: String,
    subject: Option<String>,
    secrets_removed: bool,
    login: Option<String>,
}

/// Post the approved card (rendered here again, secrets removed) or edit the viewer's card in place.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn post(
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
    blocking(move || {
        let view = api::render_for_review(&card);
        let text = awaito_card::redact::redact_text(&view.markdown);
        let result = api::with_login(login.as_deref(), |tok| {
            api::post_approved_card_as(&repo, pr_number, owner_repo.as_deref(), &text, tok)
        })?;
        Ok(Posted {
            result,
            subject: api::commit_subject(&repo, &card.commit_sha),
            sha: card.commit_sha.clone(),
            secrets_removed: view.secrets_removed,
            login,
        })
    })
    .await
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

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            boot,
            discover,
            add_repo,
            set_repo_pref,
            set_view,
            set_owner_login,
            gh_logins,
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
            compare
        ])
        .run(tauri::generate_context!())
        .expect("error while running the Awaito desktop app");
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
