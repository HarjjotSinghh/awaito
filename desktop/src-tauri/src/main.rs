//! Awaito desktop: thin Tauri commands over `awaito_cli::api`.
//!
//! Every command runs its git, gh and file work on a blocking thread, so the webview paints the next
//! state at once and fills in the data when it lands.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod preview;

use std::path::PathBuf;
use std::sync::Mutex;

use awaito_card::types::{HandoffCardData, PostResult};
use awaito_cli::api::{
    self, ApiError, CompareResult, DiffRequest, DiffStat, DraftResult, PrSummary, RepoStatus, SessionSummary,
    SetupResult,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;

type Res<T> = Result<T, ApiError>;

/// The repo this window works on, and the gh login that owns its cards.
#[derive(Default)]
struct AppState {
    repo: Mutex<Option<String>>,
    login: Mutex<Option<String>>,
}

impl AppState {
    fn repo(&self) -> Res<String> {
        self.repo
            .lock()
            .ok()
            .and_then(|r| r.clone())
            .ok_or_else(|| ApiError::new("not_a_repo", "Pick a repo first"))
    }
    fn login(&self) -> Option<String> {
        self.login.lock().ok().and_then(|l| l.clone())
    }
    fn remember(&self, status: &RepoStatus) {
        if let Ok(mut r) = self.repo.lock() {
            *r = status.repo_root.clone();
        }
        if let Ok(mut l) = self.login.lock() {
            *l = status.gh_login.clone();
        }
    }
}

/// Saved between launches.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    last_repo: Option<String>,
}

fn saved_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("state.json"))
}

fn load_saved(app: &AppHandle) -> Saved {
    saved_path(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save(app: &AppHandle, saved: &Saved) {
    if let Some(p) = saved_path(app) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(saved) {
            let _ = std::fs::write(p, text);
        }
    }
}

/// Run blocking work off the async runtime's threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| ApiError::new("io", e.to_string()))?
}

// ---------------------------------------------------------------- repo

/// The repo to open on launch: the last one picked, else the folder the app started in.
#[tauri::command]
async fn boot(app: AppHandle, state: State<'_, AppState>) -> Res<Option<RepoStatus>> {
    let saved = load_saved(&app);
    let status = blocking(move || {
        let cands = saved
            .last_repo
            .into_iter()
            .chain(std::env::current_dir().ok().map(|d| d.to_string_lossy().into_owned()));
        for c in cands {
            if PathBuf::from(&c).is_dir() {
                let st = api::check_repo_status(&c);
                if st.is_repo {
                    return Ok(Some(st));
                }
            }
        }
        Ok(None)
    })
    .await?;
    if let Some(st) = &status {
        state.remember(st);
    }
    Ok(status)
}

/// Pick a repo folder. None when the dialog is cancelled.
#[tauri::command]
async fn pick_repo(app: AppHandle, state: State<'_, AppState>) -> Res<Option<RepoStatus>> {
    let dialog_app = app.clone();
    let picked = blocking(move || {
        Ok(dialog_app
            .dialog()
            .file()
            .set_title("Pick a repo")
            .blocking_pick_folder()
            .and_then(|f| f.into_path().ok()))
    })
    .await?;
    let Some(dir) = picked else { return Ok(None) };
    let dir = dir.to_string_lossy().into_owned();
    let st = blocking(move || Ok(api::check_repo_status(&dir))).await?;
    if !st.is_repo {
        return Err(ApiError::new("not_a_repo", format!("{} is not a git repo", st.cwd)));
    }
    state.remember(&st);
    save(&app, &Saved { last_repo: st.repo_root.clone() });
    Ok(Some(st))
}

#[tauri::command]
async fn repo_status(state: State<'_, AppState>) -> Res<RepoStatus> {
    let repo = state.repo()?;
    let st = blocking(move || Ok(api::check_repo_status(&repo))).await?;
    state.remember(&st);
    Ok(st)
}

/// One setup step: `hook` (Claude Code hook, project level) or `workflow` (the stale-mark Action).
#[tauri::command]
async fn setup_step(step: String, state: State<'_, AppState>) -> Res<SetupResult> {
    let repo = state.repo()?;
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
async fn sessions(state: State<'_, AppState>) -> Res<Vec<SessionSummary>> {
    let repo = state.repo()?;
    blocking(move || Ok(api::list_session_summaries(&repo, "auto", 30))).await
}

#[tauri::command]
async fn open_prs(state: State<'_, AppState>) -> Res<Vec<PrSummary>> {
    let repo = state.repo()?;
    let login = state.login();
    blocking(move || api::list_open_prs(&repo, login.as_deref())).await
}

#[tauri::command]
async fn diff_stats(reqs: Vec<DiffRequest>, state: State<'_, AppState>) -> Res<Vec<Option<DiffStat>>> {
    let repo = state.repo()?;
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
async fn draft(agent: String, session_path: String, pr: Option<u64>, state: State<'_, AppState>) -> Res<Draft> {
    let repo = state.repo()?;
    blocking(move || {
        let pr = pr.map(|n| n.to_string());
        let mut d = api::draft_card(&repo, &agent, Some(&session_path), pr.as_deref())?;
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
async fn post(
    pr_number: u64,
    owner_repo: Option<String>,
    card: HandoffCardData,
    state: State<'_, AppState>,
) -> Res<Posted> {
    let repo = state.repo()?;
    let login = state.login();
    blocking(move || {
        let view = api::render_for_review(&card);
        let text = awaito_card::redact::redact_text(&view.markdown);
        let result = api::post_approved_card(&repo, pr_number, owner_repo.as_deref(), &text)?;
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
async fn compare(base: String, head: String, owner_repo: Option<String>, state: State<'_, AppState>) -> Res<CompareResult> {
    let repo = state.repo()?;
    blocking(move || api::compare_commits(&repo, owner_repo.as_deref(), &base, &head)).await
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            boot,
            pick_repo,
            repo_status,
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
