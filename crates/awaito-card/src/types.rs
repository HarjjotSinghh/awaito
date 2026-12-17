//! Plain data types shared by the card renderer, the GitHub client and the desktop shell.
//!
//! Every struct is `serde` (de)serializable with `#[serde(default)]`, so a Tauri command or a JSON file can
//! omit any field. Text fields use an empty string for "not known"; the renderer treats empty the same way
//! the Python CLI treats `None`.

use serde::{Deserialize, Serialize};

/// One CI check from `gh pr view --json statusCheckRollup` (CheckRun or StatusContext).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CiCheck {
    pub name: String,
    /// queued | in_progress | completed (StatusContext states are mapped onto these).
    pub status: String,
    /// success | failure | cancelled | timed_out | skipped | neutral | ... (lowercase), or None.
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
    pub workflow: Option<String>,
}

impl CiCheck {
    /// pass | fail | pending | skipped | neutral
    pub fn outcome(&self) -> &'static str {
        if self.status != "completed" {
            return "pending";
        }
        match self.conclusion.as_deref().unwrap_or("").to_lowercase().as_str() {
            "success" => "pass",
            "failure" | "cancelled" | "timed_out" | "action_required" | "startup_failure" | "error" => "fail",
            "skipped" => "skipped",
            _ => "neutral",
        }
    }
}

/// A preview or live URL found on a PR.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployLink {
    /// "preview" | "live"
    pub kind: String,
    pub url: String,
    /// Where it was found: "check <name>", "PR comment by <login>", "GitHub deployment <env>".
    pub source: String,
    /// Display name used as the link text in the card ("Vercel", "Netlify", ...). Empty renders as "Deploy".
    pub provider: String,
}

/// A submitted PR review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrReview {
    pub author: Option<String>,
    pub state: Option<String>,
    pub submitted_at: Option<String>,
}

/// PR facts read through `gh pr view`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrInfo {
    pub number: u64,
    pub url: String,
    pub title: String,
    /// OPEN | CLOSED | MERGED
    pub state: String,
    pub is_draft: bool,
    pub head_sha: Option<String>,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    /// "owner/repo", parsed from the PR URL.
    pub owner_repo: Option<String>,
    /// The PR author's login.
    pub author: Option<String>,
    pub merged_at: Option<String>,
    pub requested_reviewers: Vec<String>,
    pub reviews: Vec<PrReview>,
    pub checks: Vec<CiCheck>,
    pub deploys: Vec<DeployLink>,
}

/// A check with a known result after the last code change ("Ran" section).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RanCheck {
    pub label: String,
    /// Redacted, one line. Never command output.
    pub command: String,
    pub exit_code: Option<i64>,
    /// passed | failed | unknown | ci-pass | ci-fail | ci-pending
    pub status: String,
    /// ISO time the run ended.
    pub timestamp: String,
    /// "CI: pass" | "CI: fail" | "CI: pending" | "local only" | "".
    pub ci_status: String,
    /// How many times it ran; 0 and 1 both mean once.
    pub run_count: u32,
    /// A command that runs this check again on its own; "" when it cannot run alone.
    pub rerun: String,
    /// local | ci. "ci" means the result comes only from CI ("not run locally").
    pub origin: String,
}

/// A check whose result cannot be trusted ("Unverified" section).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnverifiedCheck {
    pub label: String,
    pub command: String,
    pub exit_code: Option<i64>,
    pub status: String,
    pub reason: String,
    pub timestamp: String,
    /// local | ci | git. "git" renders only the reason; "ci" renders `<label>: <ci_status>, but <reason>`.
    pub origin: String,
    pub ci_status: String,
    /// How many times it ran; 0 and 1 both mean once.
    pub run_count: u32,
    /// A command that runs this check again on its own; "" when it cannot run alone.
    pub rerun: String,
}

/// A check the repo expects that did not run ("Not run" section).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExpectedCheck {
    pub label: String,
    /// Where the expectation came from, e.g. "package.json".
    pub source: String,
    /// test | lint | typecheck | build | preview | ...
    pub kind: String,
    /// The command a developer would type, e.g. "npm run build".
    pub command: String,
    pub reason: String,
}

/// Everything the card shows, in posting order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffCardData {
    pub state: String,
    pub state_detail: String,
    pub what_changed: Vec<String>,
    /// Carried for the desktop UI; never rendered into the posted card.
    pub files_changed: Vec<String>,
    pub commit_sha: String,
    pub short_sha: String,
    pub branch: String,
    pub pr: Option<PrInfo>,
    pub deploys: Vec<DeployLink>,
    pub ran: Vec<RanCheck>,
    pub not_run: Vec<ExpectedCheck>,
    pub unverified: Vec<UnverifiedCheck>,
    /// Agent claims, quoted as "not proof".
    pub agent_says: Vec<String>,
    pub still_open: Vec<String>,
    pub waiting_on: String,
    pub expected_result_date: String,
    pub next_person: String,
    pub evidence_age: String,
    /// Agent id ("claude", "codex", ...) or display name. Empty means no local agent session.
    pub agent_name: String,
    /// ISO time the card was drafted.
    pub drafted_at: String,
}

/// Result of posting or updating the PR comment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostResult {
    /// "created" | "updated"
    pub action: String,
    pub id: u64,
    pub url: String,
}
