//! Shared v0.1 data model: what one local agent session did, as read from its transcript and hook log.
//!
//! Every field is evidence or `None`. Nothing here is inferred: an exit code that was not seen stays
//! `None` and the command's status stays `Unknown`. Port of `cli/awaito_cli/models.py`.

use serde::{Deserialize, Serialize};

/// Outcome of one command, serialized as `"passed"`, `"failed"` or `"unknown"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandStatus {
    Passed,
    Failed,
    Unknown,
}

impl CommandStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CommandStatus::Passed => "passed",
            CommandStatus::Failed => "failed",
            CommandStatus::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for CommandStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `Passed` for 0, `Failed` for any other seen code, `Unknown` when no code was seen.
pub fn status_for_exit(exit_code: Option<i64>) -> CommandStatus {
    match exit_code {
        None => CommandStatus::Unknown,
        Some(0) => CommandStatus::Passed,
        Some(_) => CommandStatus::Failed,
    }
}

/// One shell command the agent ran.
///
/// `exit_code` is `i64`, not `i32`: Windows reports crash codes such as `0xC0000005` as the unsigned
/// value 3221225477, which does not fit in an `i32`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRun {
    pub command: String,
    pub exit_code: Option<i64>,
    pub status: CommandStatus,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub output_excerpt: String,
    /// Where the evidence came from, e.g. `claude:transcript`, `codex:item_completed`, `hook`.
    pub source: String,
    #[serde(default)]
    pub tool_id: Option<String>,
    /// Git HEAD sha when the command ran (from the hook log), if known.
    #[serde(default)]
    pub head: Option<String>,
}

/// One file the agent changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    /// edit | write | create | update | multiedit | notebook | add | delete | move
    pub kind: String,
    pub timestamp: Option<String>,
    pub source: String,
}

/// A sentence where the agent says it tested, checked or fixed something. Never counted as proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentClaim {
    pub text: String,
    pub timestamp: Option<String>,
}

/// One todo item, as the agent wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub text: String,
    /// pending | in_progress | completed (as the agent wrote it)
    pub status: String,
}

/// What one Claude Code or Codex session did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// `claude` | `codex` (hook logs may carry another prefix)
    pub agent: String,
    pub session_id: String,
    pub path: String,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub started_at: Option<String>,
    pub updated_at: Option<String>,
    #[serde(default)]
    pub commands: Vec<CommandRun>,
    #[serde(default)]
    pub edits: Vec<FileEdit>,
    #[serde(default)]
    pub claims: Vec<AgentClaim>,
    #[serde(default)]
    pub todos: Vec<TodoItem>,
    #[serde(default)]
    pub last_edit_at: Option<String>,
    #[serde(default)]
    pub raw_event_count: u64,
}

impl SessionRecord {
    /// An empty record with only the identity fields set.
    pub fn new(agent: impl Into<String>, session_id: impl Into<String>, path: impl Into<String>) -> Self {
        SessionRecord {
            agent: agent.into(),
            session_id: session_id.into(),
            path: path.into(),
            cwd: None,
            branch: None,
            started_at: None,
            updated_at: None,
            commands: Vec::new(),
            edits: Vec::new(),
            claims: Vec::new(),
            todos: Vec::new(),
            last_edit_at: None,
            raw_event_count: 0,
        }
    }

    /// The record as a JSON value (Python `to_dict`).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_for_exit_codes() {
        assert_eq!(status_for_exit(None), CommandStatus::Unknown);
        assert_eq!(status_for_exit(Some(0)), CommandStatus::Passed);
        assert_eq!(status_for_exit(Some(2)), CommandStatus::Failed);
        assert_eq!(status_for_exit(Some(3_221_225_477)), CommandStatus::Failed);
    }

    #[test]
    fn status_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&CommandStatus::Passed).unwrap(), "\"passed\"");
        let s: CommandStatus = serde_json::from_str("\"unknown\"").unwrap();
        assert_eq!(s, CommandStatus::Unknown);
    }

    #[test]
    fn record_round_trips() {
        let mut r = SessionRecord::new("claude", "s1", "/t/s1.jsonl");
        r.commands.push(CommandRun {
            command: "npm test".into(),
            exit_code: Some(0),
            status: CommandStatus::Passed,
            started_at: None,
            ended_at: Some("2026-12-01T10:00:00Z".into()),
            output_excerpt: String::new(),
            source: "hook".into(),
            tool_id: None,
            head: None,
        });
        let v = r.to_json();
        assert_eq!(v["commands"][0]["status"], "passed");
        let back: SessionRecord = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
    }
}
