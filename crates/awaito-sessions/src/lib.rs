//! Awaito session reader: parses Claude Code and Codex session transcripts and Awaito's own hook logs into
//! one [`SessionRecord`] (commands with exit codes, file edits, todos and agent claims), finds the
//! sessions that belong to a working directory, installs the capture hooks and masks secrets.
//!
//! Pure std plus serde/regex; runs the same on macOS, Linux, WSL and Windows.

pub mod codex_exec;
pub mod discover;
pub mod hooks;
mod jsonl;
pub mod models;
pub mod paths;
mod pyjson;
pub mod redact;
pub mod sessions;
pub mod time;

pub use models::{AgentClaim, CommandRun, CommandStatus, FileEdit, SessionRecord, TodoItem, status_for_exit};
pub use redact::{REDACTED, has_secret, redact_text};
pub use sessions::{
    FindOptions, SessionHit, detect_agent, extract_claims, find_sessions, find_sessions_with, merge_session_with_hooks,
    parse_claude_session, parse_codex_session, parse_hook_log, parse_tool_events, read_latest_session, read_latest_session_with, read_session,
    read_session_in,
};
