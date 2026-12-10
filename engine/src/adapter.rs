//! The adapter contract (engine/ENGINE.md, "Adapter contract").
//!
//! An adapter wraps one agent command line. It runs turns and reports what happens as event objects
//! through `emit`; it never writes records.
//!
//! Python's `check_caps` tests that each declared capability has its method overridden. Rust cannot
//! see overrides, so each optional method lives on its own trait (`Steer`, `Interrupt`, `Respond`,
//! `Fork`, `Sessions`) and the adapter hands it out through an accessor that returns `None` by
//! default. Returning `Some(self)` only compiles when the adapter implements that trait, and
//! `check_caps` refuses a declared capability whose accessor returns `None`.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use crate::types::{Access, Decision, InterruptLevel, RequestType};

/// Called by the adapter, from any thread, once per event.
pub type Emit = Arc<dyn Fn(Value) + Send + Sync>;

/// What the adapter needs for one turn. On a first turn `session` is the id the engine picked when
/// the adapter has `preset_session`, else None. `options` holds only keys the adapter allow-lists.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSpec {
    pub thread_id: String,
    pub project_path: String,
    pub prompt: String,
    pub session: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub options: Map<String, Value>,
    pub access: Access,
    pub parent_thread_id: Option<String>,
}

/// `available()`: cheap, no model call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Availability {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub reason: String,
}

impl Availability {
    pub fn ok(version: &str) -> Self {
        Availability {
            ok: true,
            version: version.into(),
            reason: String::new(),
        }
    }
}

/// A decision on an open request: `{"decision": ..., "option"?: id, "text"?: str}`. The engine adds
/// `reason: "expired"` when it declines an expired request itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Answer {
    pub fn new(decision: Decision) -> Self {
        Answer {
            decision,
            option: None,
            text: None,
            reason: None,
        }
    }

    /// `{"decision": "option", "option": id}`.
    pub fn option(id: &str) -> Self {
        Answer {
            option: Some(id.into()),
            ..Answer::new(Decision::ChooseOption)
        }
    }

    /// `{"decision": "answer", "text": text}`.
    pub fn text(text: &str) -> Self {
        Answer {
            text: Some(text.into()),
            ..Answer::new(Decision::Answer)
        }
    }
}

/// Why an adapter call failed. `Unsupported` is what an optional method an adapter did not
/// implement would have raised in Python (`NotImplementedError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    Unsupported(&'static str),
    Failed(String),
}

impl AdapterError {
    pub fn failed(msg: impl Into<String>) -> Self {
        AdapterError::Failed(msg.into())
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdapterError::Unsupported(m) => {
                write!(f, "NotImplementedError: {m} is not implemented")
            }
            AdapterError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for AdapterError {}

/// One item of `sessions()`: a session started anywhere. `session` and `project_path` are required;
/// `running` is None when unknown; `owner` is None when the key is absent and Some(null) when it is
/// explicitly null.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub project_path: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, rename = "createdAt")]
    pub created_at: Option<String>,
    #[serde(default, rename = "updatedAt")]
    pub updated_at: Option<String>,
    #[serde(default, rename = "lastUser")]
    pub last_user: Option<String>,
    #[serde(default, rename = "lastAgent")]
    pub last_agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub running: Option<bool>,
    #[serde(default)]
    pub status_source: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner: Option<Option<Value>>,
    /// Set while the session waits on a person in the agent's own UI (a question or a permission
    /// prompt). The engine shows it as one `not_resumable` request; it is answered where the agent runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Waiting>,
}

/// What an outside session waits on. `id` changes with each new wait, so a second prompt is a new
/// request and not the old one again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: RequestType,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub payload: Map<String, Value>,
}

/// Deserialize a field that is present (even as null) into Some.
pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// The contract every agent plugs into. All calls come from the engine.
///
/// `start` and `send` register the turn (process, pipe) before they return, so `is_running` and
/// `stop` see it at once; the turn itself runs in the background and calls `emit` from any thread.
/// Each turn ends with one `finished` or `error` event.
pub trait Adapter: Send + Sync {
    /// Adapter name: `claude`, `t3`, `codex`, `fake`.
    fn name(&self) -> &str;

    /// The capability declaration (a JSON object with `version: 1`), checked by `check_caps` at
    /// register. A JSON value rather than the struct, so a bad declaration can be refused.
    fn capabilities(&self) -> Value;

    /// Cheap: no model call.
    fn available(&self) -> Result<Availability, AdapterError>;

    /// The first turn; returns at once.
    fn start(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError>;

    /// The next turn on `spec.session` (or queued mid-turn with send mode `queue`).
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError>;

    /// The hard stop. True when a running turn was asked to stop, false when nothing was running.
    fn stop(&self, thread_id: &str, session: Option<&str>) -> Result<bool, AdapterError>;

    /// True while this adapter has a live turn or process for the thread.
    fn is_running(&self, _thread_id: &str) -> bool {
        false
    }

    /// Account usage windows; may be `{}`.
    fn usage(&self) -> Value {
        json!({})
    }

    /// `{"ok": bool, ...}` about the adapter's own processes.
    fn health(&self) -> Value {
        json!({"ok": true})
    }

    /// End every process this adapter started.
    fn shutdown(&self) {}

    /// Send mode `steer`. Needed when `send_modes` holds `steer`.
    fn steerer(&self) -> Option<&dyn Steer> {
        None
    }

    /// Needed when `interrupt` is not empty.
    fn interrupter(&self) -> Option<&dyn Interrupt> {
        None
    }

    /// Needed when `approvals` or `questions` is not `none`.
    fn responder(&self) -> Option<&dyn Respond> {
        None
    }

    /// Reserved (M2). Needed when `fork` is not `none`.
    fn forker(&self) -> Option<&dyn Fork> {
        None
    }

    /// Needed when `sessions` is true.
    fn lister(&self) -> Option<&dyn Sessions> {
        None
    }
}

/// Fold text into the running turn. No new turn, no extra `finished`.
pub trait Steer: Send + Sync {
    fn steer(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError>;
}

/// End the running turn. `soft` keeps the process and session warm; `hard` may end the process.
pub trait Interrupt: Send + Sync {
    fn interrupt(&self, thread_id: &str, level: InterruptLevel) -> Result<bool, AdapterError>;
}

/// Answer a live `request` event. False when the agent no longer waits on it.
pub trait Respond: Send + Sync {
    fn respond(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &Answer,
    ) -> Result<bool, AdapterError>;
}

/// Reserved (M2): a new session that branches from `session`. Returns the new session id.
pub trait Fork: Send + Sync {
    fn fork(
        &self,
        thread_id: &str,
        session: &str,
        at: Option<&str>,
    ) -> Result<String, AdapterError>;
}

/// Sessions the agent knows, started anywhere.
pub trait Sessions: Send + Sync {
    fn sessions(&self, project_path: Option<&str>) -> Vec<SessionInfo>;

    /// The tool that runs `session` when it is not this agent's own command line (ENGINE.md rule 6),
    /// for example `"t3-code"`. `sessions()` never lists such a session; this answers the same
    /// question for one already in the store. None when the agent runs it, or it cannot tell.
    fn run_elsewhere(&self, _session: &str, _project_path: &str) -> Option<String> {
        None
    }

    /// Only the sessions a person has open now, plus the ones named in `also` (session id and
    /// project path of sessions the engine tracks as busy), so a session that ended is read once
    /// more. Cheap enough to call every few seconds. None when the agent cannot tell which
    /// sessions run; the caller then uses `sessions()` for one project at a time.
    fn sessions_live(&self, _also: &[(String, String)]) -> Option<Vec<SessionInfo>> {
        None
    }
}

/// The most of a tool's output (or command) the thread log keeps per event. A longer output keeps
/// its head and its tail (errors and totals sit at the end) with one marker line between them.
pub const TOOL_TEXT_HEAD: usize = 12_000;
pub const TOOL_TEXT_TAIL: usize = 4_000;

/// `s` as the thread log keeps it: whole when it fits, else head + marker + tail. The bool says
/// whether anything was left out.
pub fn clip_tool_text(s: &str) -> (String, bool) {
    let total = s.chars().count();
    if total <= TOOL_TEXT_HEAD + TOOL_TEXT_TAIL {
        return (s.to_string(), false);
    }
    let head: String = s.chars().take(TOOL_TEXT_HEAD).collect();
    let tail: String = s.chars().skip(total - TOOL_TEXT_TAIL).collect();
    let gone = total - TOOL_TEXT_HEAD - TOOL_TEXT_TAIL;
    (
        format!("{head}\n... {gone} characters left out ...\n{tail}"),
        true,
    )
}

/// The `text` (and `truncated`) fields of a `tool_result` event, for output that is not empty.
pub fn tool_result_fields(ev: &mut Value, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let (t, cut) = clip_tool_text(text);
    ev["text"] = json!(t);
    if cut {
        ev["truncated"] = json!(true);
    }
}

#[cfg(test)]
mod tool_text_tests {
    use super::*;

    #[test]
    fn short_output_is_kept_whole() {
        assert_eq!(clip_tool_text("ok\n"), ("ok\n".to_string(), false));
    }

    #[test]
    fn long_output_keeps_head_and_tail() {
        let s = format!("{}{}", "a".repeat(20_000), "END");
        let (t, cut) = clip_tool_text(&s);
        assert!(cut);
        assert!(t.starts_with("aaaa"));
        assert!(t.ends_with("END"));
        assert!(t.contains("characters left out"));
        assert!(t.chars().count() < 16_100);
    }

    #[test]
    fn empty_output_adds_no_field() {
        let mut ev = json!({"kind": "tool_result", "id": "x"});
        tool_result_fields(&mut ev, "  \n");
        assert!(ev.get("text").is_none());
        tool_result_fields(&mut ev, "hello");
        assert_eq!(ev["text"], "hello");
        assert!(ev.get("truncated").is_none());
    }
}
