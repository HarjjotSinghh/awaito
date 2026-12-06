//! Awaito handoff card: render the PR card, mark it stale when HEAD moves, install the stale-check
//! workflow, read and post through `gh`, and get the author's approval before anything posts.
//!
//! Rust port of `cli/awaito_cli/{card,stale,workflows,github,approve,redact}.py`. Pure logic, no network in
//! tests: every process call goes through [`github::CommandRunner`] and every prompt through injected
//! closures.

pub mod approve;
pub mod card;
pub mod github;
pub mod redact;
pub mod stale;
pub mod types;
pub mod util;
pub mod which;
pub mod workflows;

#[cfg(test)]
mod testutil;

pub use approve::{
    edit_in_editor, resolve_editor, review_and_approve, review_and_approve_stdio, split_editor_command,
    stdin_is_interactive, NON_TTY_ERROR, PROMPT,
};
pub use card::{render_card, render_card_at, FOOTER};
pub use github::{CmdOutput, CommandRunner, GhClient, GhError, SystemRunner, CARD_MARKER};
pub use redact::{has_secret, redact_text, REDACTED};
pub use stale::{mark_card_stale, parse_card_marker, CardMarker, MARKER_PATTERN};
pub use types::{
    CiCheck, DeployLink, ExpectedCheck, HandoffCardData, PostResult, PrInfo, PrReview, RanCheck, UnverifiedCheck,
};
pub use workflows::{install_stale_workflow, render_stale_workflow, WORKFLOW_REL_PATH};
