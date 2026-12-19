//! Shared ACP transport. The original Antigravity profile uses `agy acp`, the Agent Client Protocol (JSON-RPC 2.0 over stdio, one
//! JSON object per line). Wire traffic recorded from agy 1.5.28 is in
//! `tests/fixtures/agy/1.5.28`.
//!
//! OpenCode runs `opencode acp --pure` with supervised permissions. It uses opaque model
//! IDs and session/load, whose response may omit the ID. No Antigravity modes or effort.
//!
//! Grok Build runs with explicit default permissions. Muse Code must confirm
//! promptUnmatched on every turn. Both use session/load and one-time approvals.
//!
//! One ACP child per running thread. The child gets `initialize`, then `session/new` (a first
//! turn) or `session/resume` (a thread whose child has exited; `session/load` when resume fails),
//! then the `session/set_config_option` calls the turn needs (model, thinking level, mode), one at a
//! time, then `session/prompt`. Lines the adapter writes before the `initialize` reply wait in an
//! outbox.
//!
//! - agy picks the session id: the `session/new` reply's `sessionId` is sent on as the `session`
//!   event.
//! - `session/update` notifications become engine events: `agent_message_chunk` text is gathered
//!   per `messageId` and sent as one `text` event when the message ends, consecutive
//!   `agent_thought_chunk` text becomes one `thinking` event (every chunk of either also sends a
//!   `partial` event with the text so far), `tool_call` becomes `tool`, a finished
//!   `tool_call_update` becomes `tool_result`, `usage_update` becomes `context`.
//!   `session/request_permission` becomes a permission `request`. The `session/prompt` reply ends
//!   the turn (`stopReason` and `usage`). Other server requests get a JSON-RPC error.
//! - Model and effort: agy lists folded models (`gemini-4-neon`) and a separate thinking level
//!   (`low` .. `xhigh`) as config options. A full id from `agy models` (`gemini-4-neon-high`) is
//!   split into the two.
//! - Access: `supervised`, `accept-edits` and `auto` are agy's modes (`default`, `accept-edits`,
//!   `auto`); `full` starts the child with `--dangerously-skip-permissions`, so moving a thread into
//!   or out of `full` restarts its child on the same session. agy has no read-only mode.
//! - Soft interrupt is `session/cancel` (the child stays up; open permission prompts are answered
//!   `cancelled`, as ACP asks); stop cancels, closes stdin, waits the grace window, then kills the
//!   process group.
//! - agy reports no usage windows and no structured limit; a prompt error whose text reads as a
//!   usage limit becomes a `limit` event (`source: "text"`, not verified).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::adapter::{
    Adapter, AdapterError, Answer, Availability, Emit, Interrupt, ModelCache, Respond, RunSpec,
    clip_tool_text, tool_result_fields,
};
use crate::health;
use crate::sync::{Flag, lock};
use crate::types::{Access, Decision, InterruptLevel};

/// How to run `agy`. The binary path is a field so tests can point it at a fake.
#[derive(Debug, Clone)]
pub struct AgyConfig {
    /// The `agy` executable (a bare name is looked up on PATH).
    pub bin: PathBuf,
    /// Extra environment for every child.
    pub env: Vec<(String, String)>,
    /// Extra arguments after `acp`.
    pub extra_args: Vec<String>,
    /// Seconds between closing stdin and killing the process group on stop.
    pub stop_grace: f64,
}

impl Default for AgyConfig {
    fn default() -> Self {
        AgyConfig {
            bin: "agy".into(),
            env: vec![],
            extra_args: vec![],
            stop_grace: 5.0,
        }
    }
}

/// The `model` config option values agy 1.5.28 offers (the picker's list; agy refuses one the
/// account cannot use, and the turn fails with its message).
pub const MODELS: [&str; 8] = [
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-hydrogen",
    "gemini-pro-orchestrator-neon",
    "gemini-pro-orchestrator",
    "gemini-pro-orchestrator-argon",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
];

/// The `thought_level` config option values on 1.5.28.
pub const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// The agy mode for an access ceiling. None for `full`, which is a child flag instead
/// (`--dangerously-skip-permissions`), and for `read-only`, which agy cannot enforce.
pub fn mode_for(access: Access) -> Option<&'static str> {
    match access {
        Access::Supervised => Some("default"),
        Access::AcceptEdits => Some("accept-edits"),
        Access::Auto => Some("auto"),
        Access::Full | Access::ReadOnly => None,
    }
}

/// `gemini-4-neon-high` to (`gemini-4-neon`, `high`); an id with no effort suffix stays whole.
/// An effort given apart wins over the suffix.
pub fn split_model(model: &str, effort: Option<&str>) -> (String, Option<String>) {
    // longest first, so `-xhigh` is not read as `-high`
    let mut by_len = EFFORTS;
    by_len.sort_by_key(|e| std::cmp::Reverse(e.len()));
    for e in by_len {
        if let Some(base) = model.strip_suffix(&format!("-{e}"))
            && !base.is_empty()
        {
            let eff = effort.map(String::from).unwrap_or_else(|| e.to_string());
            return (base.to_string(), Some(eff));
        }
    }
    (model.to_string(), effort.map(String::from))
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// The words a JSON-RPC error carries for a person. Agents such as Grok Build send
/// `"Internal error"` and put the real reason (`402 Payment Required: usage balance
/// exhausted`) in `data`, so the detail wins over a generic JSON-RPC name.
fn rpc_error_text(e: &Value) -> Option<String> {
    let msg = str_of(e, "message").map(str::trim).filter(|m| !m.is_empty());
    let data = &e["data"];
    let detail = data
        .as_str()
        .or_else(|| str_of(data, "message"))
        .or_else(|| str_of(data, "details"))
        .or_else(|| str_of(data, "error"))
        .map(str::trim)
        .filter(|d| !d.is_empty() && Some(*d) != msg);
    let generic = msg.is_none_or(|m| {
        matches!(
            m.to_ascii_lowercase().as_str(),
            "internal error" | "server error" | "invalid params" | "invalid request" | "error"
        )
    });
    match (msg, detail) {
        (Some(m), Some(d)) if !generic => Some(cut(&format!("{m}: {d}"), 400)),
        (_, Some(d)) => Some(cut(d, 400)),
        (m, None) => m.map(str::to_owned),
    }
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// What an open `session/request_permission` asked, kept until it is answered.
#[derive(Debug, Clone)]
struct Ask {
    /// The JSON-RPC id, echoed back in the answer.
    rpc_id: Value,
    /// `(optionId, kind)` of each option agy offered.
    options: Vec<(String, String)>,
}

/// What a JSON-RPC request of ours is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Init,
    /// `session/new`, `session/resume` or `session/load` (the method).
    Open(String),
    /// `session/set_config_option` (the option id and value).
    Config(String, String),
    Prompt,
    Other,
}

/// The settings a turn wants before its prompt.
#[derive(Debug, Clone, Default)]
struct Turn {
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<&'static str>,
}

/// Time the turn spends on the model: wall time from the prompt with tool runs and open asks left
/// out (agy reports no model time).
#[derive(Default)]
struct ModelClock {
    ms: u64,
    since: Option<Instant>,
    waits: HashSet<String>,
}

impl ModelClock {
    fn start(&mut self) {
        *self = ModelClock {
            since: Some(Instant::now()),
            ..ModelClock::default()
        };
    }
    fn pause(&mut self, id: &str) {
        if let Some(t) = self.since.take() {
            self.ms += t.elapsed().as_millis() as u64;
        }
        self.waits.insert(id.to_string());
    }
    fn resume(&mut self, id: &str) {
        if self.waits.remove(id) && self.waits.is_empty() && self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }
    fn stop(&mut self) -> u64 {
        if let Some(t) = self.since.take() {
            self.ms += t.elapsed().as_millis() as u64;
        }
        self.waits.clear();
        std::mem::take(&mut self.ms)
    }
}

#[derive(Default)]
struct ProcState {
    bridge: bridge::Bridge,
    pi_startup: Option<String>,
    model_option: Option<String>,
    named_profile: bool,
    auto_once: bool,
    profile: AcpProfile,
    /// `initialize` answered: lines are written at once instead of queued.
    ready: bool,
    outbox: Vec<String>,
    next_id: u64,
    calls: HashMap<u64, Call>,
    /// The session call, written once `initialize` is answered.
    opener: Option<(String, Value)>,
    /// The project folder (`cwd` of a `session/load` fallback).
    cwd: String,
    /// agy's session id once known.
    session: Option<String>,
    /// `session/load` replays the old conversation as updates: they are not this turn's.
    loading: bool,
    /// agy's version from the `initialize` reply.
    version: Option<String>,
    /// The turn to run once the session is open.
    queued: Option<Turn>,
    /// The config calls left before the prompt, and the prompt itself.
    steps: VecDeque<(String, Value, Call)>,
    /// What the session is set to now (from agy's own `configOptions`).
    cur_model: Option<String>,
    cur_effort: Option<String>,
    cur_mode: Option<String>,
    /// A turn is in flight.
    turn: bool,
    emit: Option<Emit>,
    stopping: bool,
    interrupting: bool,
    /// Open permission prompts by the request id the engine sees.
    asks: HashMap<String, Ask>,
    /// The message being streamed (`messageId`) and its text so far.
    msg_id: Option<String>,
    /// The message being streamed is fx's startup diagnostic, sent as a notice, not a reply.
    fx_notice: bool,
    // OpenCode streams automatic summaries and continuations as ordinary messages.
    replies_since_tool: HashSet<String>,
    forced_shutdown: bool,
    buf: String,
    /// The thought being streamed: consecutive `agent_thought_chunk` text, one `thinking` event
    /// when anything else (message, tool call, plan, turn end) arrives.
    thought: String,
    /// The last message text of this turn.
    text: Option<String>,
    /// Tool calls already reported, and the ones whose result was sent.
    tools: HashSet<String>,
    // Native Muse permission requests contain only a toolCallId.
    muse_inputs: HashMap<String, Value>,
    requested_model: Option<String>,
    requested_effort: Option<String>,
    requested_mode: Option<String>,
    tools_done: HashSet<String>,
    plan_calls: HashSet<String>,
    // ACP often sends a diff or text before an otherwise empty completion.
    tool_previews: HashMap<String, Value>,
    ctx_used: u64,
    ctx_window: Option<u64>,
    error: Option<String>,
    clock: ModelClock,
}

/// How fx opens the diagnostic message it sends when a skill folder fails to load.
const FX_SKILL_WARNING: &str = "skill discovery warning: candidate \"";

fn fx_model(value: &str) -> Option<(&str, &str)> {
    let (backend, model) = value.split_once(':')?;
    (!backend.is_empty()
        && !model.is_empty()
        && !backend.starts_with('-')
        && !model.starts_with('-'))
    .then_some((backend, model))
}

impl ProcState {
    fn rpc(&mut self, method: &str, params: Value, call: Call) -> String {
        self.next_id += 1;
        self.calls.insert(self.next_id, call);
        json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
            .to_string()
    }

    /// The thought and then the message streamed so far, as `thinking` and `text` events. Only one
    /// of them is ever pending: a chunk of one closes the other.
    fn flush_text(&mut self) -> Vec<Value> {
        let mut out: Vec<Value> = self.flush_thought().into_iter().collect();
        out.extend(self.flush_message());
        out
    }

    /// The thought streamed so far, as one `thinking` event.
    fn flush_thought(&mut self) -> Option<Value> {
        let t = std::mem::take(&mut self.thought);
        let t = t.trim();
        (!t.is_empty()).then(|| json!({"kind": "thinking", "text": t}))
    }

    /// The text of the message streamed so far, as one `text` event.
    fn flush_message(&mut self) -> Option<Value> {
        self.msg_id = None;
        let t = std::mem::take(&mut self.buf);
        let t = t.trim();
        if std::mem::take(&mut self.fx_notice) {
            let body = t.strip_prefix("skill discovery warning: ").unwrap_or(t);
            return Some(json!({"kind": "notice", "severity": "warning",
                "title": "Skill discovery warning", "message": body}));
        }
        if t.is_empty() {
            return None;
        }
        self.text = Some(t.to_string());
        Some(json!({"kind": "text", "text": t}))
    }

    /// Read agy's `configOptions` (from a session reply or a `config_option_update`).
    fn take_config(&mut self, opts: &Value) {
        if self.profile == AcpProfile::Fx {
            let current = |key: &str| {
                opts.as_array()?.iter().find(|o| o["id"] == key)?["currentValue"].as_str()
            };
            self.cur_model = current("provider")
                .zip(current("model"))
                .map(|(b, m)| format!("{b}:{m}"));
            self.cur_mode = current("mode").map(String::from);
            return;
        }
        for o in opts.as_array().into_iter().flatten() {
            let cur = str_of(o, "currentValue").map(String::from);
            if self.profile == AcpProfile::Portable {
                match str_of(o, "category") {
                    Some("model") => {
                        self.model_option = str_of(o, "id").map(String::from);
                        self.cur_model = cur;
                        continue;
                    }
                    Some("mode") => {self.cur_mode=cur;continue;}
                    _=>{}
                }
            }
            match str_of(o, "id") {
                Some("amp-model") if self.profile == AcpProfile::Amp => self.cur_model = cur,
                Some("model") => self.cur_model = cur,
                Some("thought_level") => self.cur_effort = cur,
                Some("mode") => self.cur_mode = cur,
                _ => {}
            }
        }
    }

    /// The config calls `t` needs on this session, then its prompt.
    fn plan(&mut self, t: Turn) {
        let Some(sid) = self.session.clone() else {
            self.queued = Some(t);
            return;
        };
        let mut set = |id: &str, want: &Option<String>, cur: &Option<String>| {
            if let Some(w) = want.as_ref().filter(|w| Some(*w) != cur.as_ref()) {
                self.steps.push_back((
                    "session/set_config_option".into(),
                    json!({"sessionId": sid, "configId": id, "value": w}),
                    Call::Config(id.into(), w.clone()),
                ));
            }
        };
        // Keep the picker ID intact for the persisted session event. Only ACP needs
        // the base model and thinking level as separate settings.
        let (model, effort) = match t.model {
            Some(id) if self.profile == AcpProfile::Antigravity => {
                let (base, level) = split_model(&id, t.effort.as_deref());
                (Some(base), level)
            }
            other => (other, t.effort),
        };
        let mode = t.mode.map(String::from);
        let (cm, ce, cmo) = (
            self.cur_model.clone(),
            self.cur_effort.clone(),
            self.cur_mode.clone(),
        );
        self.requested_model = model.clone();
        self.requested_effort = effort.clone();
        self.requested_mode = mode.clone();
        if self.profile == AcpProfile::Fx {
            if let Some((backend, id)) = model.as_deref().and_then(fx_model) {
                if cm.as_deref().and_then(fx_model).map(|pair| pair.0) != Some(backend) {
                    set("provider", &Some(backend.into()), &None);
                }
                if cm != model {
                    set("model", &Some(id.into()), &None);
                }
            }
            set("mode", &Some("ask".into()), &None);
        } else if self.profile == AcpProfile::Amp {
            set("execution-environment", &Some("local".into()), &None);
            set("permission", &Some("default".into()), &None);
            set("amp-model", &model, &cm);
        } else if self.profile != AcpProfile::Gemini {
            set(self.model_option.as_deref().unwrap_or("model"), &model, &cm);
        }
        // Changing models can reset even a previously matching thinking level.
        let same_model = model.is_none() || model == cm;
        set(
            "thought_level",
            &effort,
            if same_model { &ce } else { &None },
        );
        if self.profile == AcpProfile::Muse {
            // A new session may default to allowAll. Confirm after any model change.
            set("mode", &Some("promptUnmatched".into()), &None);
        } else {
            set("mode", &mode, &cmo);
        }
        self.steps.push_back((
            "session/prompt".into(),
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": t.prompt}]}),
            Call::Prompt,
        ));
    }

    /// Per-turn state back to idle; the `finished` event for the prompt reply.
    fn finished(&mut self, result: Option<&Value>, err: Option<&Value>) -> Vec<Value> {
        let mut out: Vec<Value> = self.flush_text();
        let mut closed: Vec<String> = self.asks.drain().map(|(r, _)| r).collect();
        closed.sort();
        for rid in closed {
            out.push(json!({"kind": "request_closed", "id": rid, "state": "cancelled"}));
        }
        let mut ev = json!({"kind": "finished"});
        let ms = self.clock.stop();
        if let Some(u) = result
            .and_then(|r| r.get("usage"))
            .filter(|u| u.is_object())
        {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            ev["usage"] = json!({
                "input_tokens": n("inputTokens"),
                "cache_read_input_tokens": n("cachedReadTokens"),
                "cache_creation_input_tokens": n("cachedWriteTokens"),
                "output_tokens": n("outputTokens"),
            });
            if ms > 0 {
                ev["usage"]["api_ms"] = json!(ms);
            }
        }
        let reason = result.and_then(|r| str_of(r, "stopReason"));
        // agy sometimes streams a terminal warning and still reports end_turn.
        // Only trust its standalone banner, never a discussion or a cancellation.
        let mut not_found = false;
        if self.profile == AcpProfile::Antigravity
            && err.is_none()
            && self.error.is_none()
            && matches!(reason, Some("end_turn") | None)
            && let Some(text) = self.text.as_deref()
            && let Some(warning) = text.strip_prefix('⚠')
        {
            let warning = warning.trim_start_matches('\u{fe0f}').trim_start();
            not_found = warning == "NOT_FOUND (code 404): Requested entity was not found.";
            if not_found || warning.starts_with("Individual quota reached.") {
                self.error = Some(text.to_owned());
                if out.last().is_some_and(|ev| ev["kind"] == "text") {
                    out.pop();
                }
            }
        }
        match (err, reason) {
            (None, Some("cancelled")) => {
                ev["ok"] = json!(false);
                ev["stopped"] = json!(true);
                ev["stop_reason"] = json!(if self.stopping {
                    "stopped"
                } else {
                    "interrupted"
                });
            }
            (None, Some("end_turn" | "max_tokens") | None) if self.error.is_none() => {
                ev["ok"] = json!(true);
                ev["stop_reason"] = json!("end_turn");
                if let Some(t) = &self.text {
                    ev["text"] = json!(t);
                }
            }
            (None, Some("max_turn_requests")) => {
                ev["ok"] = json!(true);
                ev["stop_reason"] = json!("max_turns");
                if let Some(t) = &self.text {
                    ev["text"] = json!(t);
                }
            }
            _ => {
                let msg = err
                    .and_then(rpc_error_text)
                    .or_else(|| self.error.clone())
                    .unwrap_or_else(|| match reason {
                        Some("refusal") => "ACP agent refused to continue the turn".to_string(),
                        Some(r) => format!("ACP agent turn ended {r}"),
                        None => "ACP agent turn failed".to_string(),
                    });
                // Plugin discovery is not proof that the account can use --model.
                // Never replay a chargeable prompt or silently change an explicit model.
                let msg = if self.profile == AcpProfile::Amp
                    && self.requested_model.as_deref().is_some_and(|m| m != "default")
                {
                    if msg.contains("The --model flag is not enabled for your account") {
                        "This Amp account cannot select a model. Choose default in a new Amp thread.".into()
                    } else if msg.contains("Failed to create thread-actors thread: 400")
                        && msg.contains("invalid_union")
                    {
                        "Amp rejected the thread settings. Choose default in a new Amp thread.".into()
                    } else {
                        msg
                    }
                } else {
                    msg
                };
                let blocked = health::classify_text(&msg) == "usage_limit";
                if blocked {
                    out.push(
                        json!({"kind": "limit", "scope": "unknown", "reset_at": null,
                                    "verified": false, "source": "text", "state": "blocked",
                                    "info": {"reason": "usage_limit", "message": msg}}),
                    );
                }
                let code = err
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_i64)
                    .map(|c| c.to_string());
                ev["errorInfo"] = if not_found {
                    json!({"kind":"api_error", "status":404, "code":"NOT_FOUND",
                        "message":msg, "retryable":false})
                } else {
                    health::error_info(&health::Failure {
                        code: code.as_deref(),
                        message: &msg,
                        blocked,
                        ..health::Failure::default()
                    })
                };
                ev["ok"] = json!(false);
                ev["error"] = json!(msg);
                ev["stop_reason"] = json!(if blocked { "limit" } else { "error" });
            }
        }
        ev["open_requests"] = json!([]);
        ev["background_pending"] = json!(false);
        out.push(ev);
        self.turn = false;
        self.interrupting = false;
        self.steps.clear();
        self.queued = None;
        self.text = None;
        self.error = None;
        self.replies_since_tool.clear();
        self.tools.clear();
        self.muse_inputs.clear();
        self.requested_model = None;
        self.tools_done.clear();
        self.plan_calls.clear();
        self.tool_previews.clear();
        out
    }
}

/// One running `agy acp` child.
struct Proc {
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: u32,
    /// Started with `--dangerously-skip-permissions` (access `full`).
    full: bool,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    st: Mutex<ProcState>,
    stderr: Mutex<VecDeque<String>>,
    exited: Flag,
    guard_dir: Option<tempfile::TempDir>,
}

impl Proc {
    /// Write one line. The caller holds `st` when order matters (lock order: `st`, then `stdin`).
    fn write(&self, line: &str) -> Result<(), AdapterError> {
        let mut g = lock(&self.stdin);
        let Some(w) = g.as_mut() else {
            return Err(AdapterError::failed("ACP agent's stdin is closed"));
        };
        let res = w
            .write_all(line.as_bytes())
            .and_then(|_| w.write_all(b"\n"))
            .and_then(|_| w.flush());
        res.map_err(|e| AdapterError::failed(format!("cannot write to ACP agent: {e}")))
    }

    /// Write now, or hold until `initialize` is answered.
    fn send(&self, st: &mut ProcState, line: String) -> Result<(), AdapterError> {
        if st.ready {
            self.write(&line)
        } else {
            st.outbox.push(line);
            Ok(())
        }
    }

    /// Write the next config call or the prompt.
    fn next_step(&self, st: &mut ProcState) -> Result<(), AdapterError> {
        let Some((method, params, call)) = st.steps.pop_front() else {
            return Ok(());
        };
        if call == Call::Prompt {
            if st.profile==AcpProfile::Portable && st.cur_mode.as_deref().is_some_and(|mode| matches!(mode.to_lowercase().as_str(),"allowall"|"auto"|"yolo"|"bypasspermissions"|"full"|"danger-full-access")){
                return Err(AdapterError::failed("Custom ACP agent reports automatic permission mode"));
            }
            if st.profile == AcpProfile::Pi
                && !self
                    .guard_dir
                    .as_ref()
                    .is_some_and(|d| d.path().join("ready").is_file())
            {
                return Err(AdapterError::failed(
                    "Pi did not load its approval extension. Update pi and pi-acp.",
                ));
            }
            if st.profile == AcpProfile::Fx
                && (st.cur_mode.as_deref() != Some("ask")
                    || st.requested_model.as_deref().and_then(fx_model).is_none())
            {
                return Err(AdapterError::failed(
                    "fx did not confirm Ask first and a model",
                ));
            }
            if st.profile == AcpProfile::Gemini && st.cur_mode.as_deref() != Some("default") {
                return Err(AdapterError::failed("Gemini did not confirm default permissions"));
            }
            if st.profile == AcpProfile::Muse && st.cur_mode.as_deref() != Some("promptUnmatched") {
                return Err(AdapterError::failed("Muse did not confirm Ask first"));
            }
            // A later config reply can reset a previously confirmed selection.
            if st.profile == AcpProfile::Antigravity
                && ((st.requested_effort.is_some() && st.requested_effort != st.cur_effort)
                    || (st.requested_mode.is_some() && st.requested_mode != st.cur_mode))
            {
                return Err(AdapterError::failed("Antigravity changed effort or access"));
            }
            if st.requested_model.is_some() && st.requested_model != st.cur_model {
                return Err(AdapterError::failed(
                    "ACP model selection was not confirmed",
                ));
            }
            st.clock.start();
        }
        let line = st.rpc(&method, params, call);
        self.send(st, line)
    }

    /// `session/cancel`, and `cancelled` for every open permission prompt. Returns the
    /// `request_closed` events.
    fn cancel(&self, st: &mut ProcState) -> Vec<Value> {
        st.interrupting = true;
        let mut out = vec![];
        out.extend(st.bridge.cancel());
        if let Some(sid) = st.session.clone() {
            let line = json!({"jsonrpc": "2.0", "method": "session/cancel",
                              "params": {"sessionId": sid}});
            let _ = self.send(st, line.to_string());
        }
        let mut open: Vec<(String, Ask)> = st.asks.drain().collect();
        open.sort_by(|a, b| a.0.cmp(&b.0));
        for (rid, ask) in open {
            let line = json!({"jsonrpc": "2.0", "id": ask.rpc_id,
                              "result": {"outcome": {"outcome": "cancelled"}}});
            let _ = self.write(&line.to_string());
            st.clock.resume(&rid);
            out.push(json!({"kind": "request_closed", "id": rid, "state": "cancelled"}));
        }
        out
    }

    fn close_stdin(&self) {
        lock(&self.stdin).take();
    }

    fn alive(&self) -> bool {
        if self.exited.is_set() || lock(&self.st).stopping {
            return false;
        }
        lock(&self.stdin).is_some()
    }

    fn stderr_tail(&self) -> String {
        let g = lock(&self.stderr);
        let joined: Vec<&str> = g.iter().map(String::as_str).collect();
        cut(joined.join(" | ").trim(), 300)
    }

    /// Kill the child and everything it started.
    fn kill(&self) {
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            const SIGKILL: i32 = 9;
            if let Ok(pid) = i32::try_from(self.pid)
                && pid > 0
            {
                // SAFETY: the child leads its own process group, so -pid names that group only.
                unsafe {
                    kill(-pid, SIGKILL);
                }
            }
        }
        if let Some(c) = lock(&self.child).as_mut() {
            let _ = c.kill();
        }
    }
}

struct Shared {
    cfg: AgyConfig,
    procs: Mutex<HashMap<String, Arc<Proc>>>,
    avail: Mutex<Option<(Instant, Availability)>>,
    models: Arc<ModelCache>,
}

/// Provider-specific launch and session behavior on the shared ACP transport.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum AcpProfile {
    #[default]
    Antigravity,
    OpenCode,
    Grok,
    Gemini,
    Muse,
    Pi,
    Amp,
    Fx,
    Kiro,
    Portable,
}

impl AcpProfile {
    fn key(self) -> &'static str {
        match self {
            Self::Antigravity => "agy",
            Self::OpenCode => "opencode",
            Self::Gemini => "gemini",
            Self::Grok => "grok-build",
            Self::Muse => "muse-code",
            Self::Pi => "pi-acp",
            Self::Amp => "amp-acp",
            Self::Fx => "fx",
            Self::Kiro => "kiro",
            Self::Portable => "acp",
        }
    }
}

mod bridge;
pub use bridge::DISPATCH;

pub struct AcpAdapter {
    saved: Value,
    name: String,
    profile: AcpProfile,
    lightweight: bool,
    inner: Arc<Shared>,
}

pub type AgyAdapter = AcpAdapter;
pub type AcpConfig = AgyConfig;

/// Keep the private extension alive for the entire probe or session.
#[cfg(unix)]
pub fn prepare_pi(cmd: &mut Command) -> Result<tempfile::TempDir, AdapterError> {
    use std::os::unix::fs::PermissionsExt;
    let prepare = || -> std::io::Result<tempfile::TempDir> {
        let d = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        std::fs::write(d.path().join("guard.ts"), include_str!("pi_guard.ts"))?;
        let wrapper = d.path().join("launch");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
exec pi --no-extensions --no-builtin-tools --extension "$STAVELL_PI_EXTENSION" "$@"
"#,
        )?;
        std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700))?;
        Ok(d)
    };
    let d = prepare().map_err(|_| AdapterError::failed("Cannot prepare Pi approval extension"))?;
    cmd.env("PI_ACP_PI_COMMAND", d.path().join("launch"))
        .env("STAVELL_PI_EXTENSION", d.path().join("guard.ts"))
        .env("STAVELL_PI_READY", d.path().join("ready"));
    Ok(d)
}

/// OpenCode filters denied tools out of its model request. Keep the wildcard
/// first so the explicit built-ins stay supervised. Never mutate CLI settings.
pub fn opencode_permissions(lightweight: bool) -> &'static str {
    if lightweight {
        r#"{"*":"deny","read":"ask","edit":"ask","bash":"ask","glob":"ask","grep":"ask","list":"ask","webfetch":"ask","websearch":"ask","todowrite":"ask","task":"ask","question":"ask","external_directory":"ask"}"#
    } else {
        r#"{"*":"ask"}"#
    }
}

/// Explicit presets have stricter launch and account checks. An invalid
/// preset must never fall back to a portable executable.
pub fn portable_provider(provider: &str) -> bool {
    !provider.is_empty() && !matches!(provider,
        "opencode" | "gemini" | "grok-build" | "amp-acp" | "fx" |
        "kiro" | "pi-acp" | "muse-code" | "antigravity-acp")
}

impl AcpAdapter {
    pub fn new(cfg: AcpConfig) -> Self {
        Self::named("agy", cfg)
    }

    pub fn named(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Antigravity, cfg)
    }

    pub fn opencode(cfg: AcpConfig) -> Self {
        Self::with_profile("opencode", AcpProfile::OpenCode, cfg)
    }

    pub fn named_opencode(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::OpenCode, cfg)
    }

    pub(crate) fn lightweight(mut self, enabled: bool) -> Self {
        self.lightweight = enabled;
        self
    }

    pub(crate) fn gemini(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Gemini, cfg)
    }

    pub(crate) fn grok(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Grok, cfg)
    }

    pub(crate) fn amp(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Amp, cfg)
    }

    pub(crate) fn fx(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Fx, cfg)
    }

    pub(crate) fn kiro(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Kiro, cfg)
    }

    pub(crate) fn pi(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Pi, cfg)
    }

    pub(crate) fn muse(name: &str, cfg: AcpConfig) -> Self {
        Self::with_profile(name, AcpProfile::Muse, cfg)
    }

    fn with_profile(name: &str, profile: AcpProfile, cfg: AcpConfig) -> Self {
        Self {
            name: name.into(),
            profile,
            lightweight: false,
            saved:Value::Null,
            inner: Arc::new(Shared {
                cfg,
                procs: Mutex::new(HashMap::new()),
                avail: Mutex::new(None),
                models: Arc::default(),
            }),
        }
    }

    // Named profiles keep their normal CLI flags. Approval is scoped to the current turn.
    fn native_full(&self, spec: &RunSpec) -> bool {
        spec.access == Access::Full && !self.name.starts_with("acp-")
    }

    pub(crate) fn portable(name:&str, cfg:AcpConfig)->Self {
        Self::with_profile(name,AcpProfile::Portable,cfg)
    }

    pub(crate) fn saved(mut self, profile:&Value)->Self{
        self.saved=profile.clone();
        self
    }

    fn validate(&self, spec: &RunSpec) -> Result<(), AdapterError> {
        // A scoped turn must use the same launcher the host checked. Standalone
        // sessions carry no host binding and retain their existing access modes.
        let scope = crate::adapter::host(spec)?;
        if !scope["route"].is_null() {
            // Say which check failed: "provider or access changed" left the user guessing.
            // Every write through the relay asks the user first (bridge::intercept),
            // whatever the thread's own access, so Full access adds nothing there.
            let why = if spec.access == Access::ReadOnly {
                Some("Stavell tools are not offered to read-only threads")
            } else if scope["profile"] != self.name {
                Some("Stavell tools were granted to a different agent. Start a new thread for this one")
            } else if self.orchestration_route().as_ref() != Some(&scope["route"]) {
                Some("This agent's launcher changed since Stavell granted its tools. Start a new thread")
            } else if spec.model.as_deref().is_none_or(str::is_empty) {
                Some("Pick a model for this agent: Stavell tools need one")
            } else {
                None
            };
            if let Some(why) = why {
                return Err(AdapterError::failed(why));
            }
        } else if crate::adapter::bound(scope)
            && (self.name != "agy"
                || self.profile != AcpProfile::Antigravity
                || spec.access != Access::Supervised
                || !spec.model.as_deref().is_some_and(|id| id.starts_with("gemini-"))
                || scope["agyBin"] != json!(self.inner.cfg.bin))
        {
            return Err(AdapterError::failed("Invalid Antigravity worker binding"));
        }

        if (self.profile == AcpProfile::OpenCode || self.name.starts_with("acp-"))
            && (!(spec.access == Access::Supervised
                || (self.name.starts_with("acp-") && spec.access == Access::Full))
                || spec.effort.as_ref().is_some_and(|e| !e.is_empty()))
        {
            return Err(AdapterError::failed(
                "Unsupported ACP access mode or effort override",
            ));
        }
        Ok(())
    }

    fn proc(&self, tid: &str) -> Option<Arc<Proc>> {
        lock(&self.inner.procs).get(tid).cloned()
    }

    fn turn_of(&self, spec: &RunSpec) -> Turn {
        let agy = self.profile == AcpProfile::Antigravity;
        Turn {
            prompt: match crate::adapter::host(spec).ok().and_then(|s|s["relay"]["instructions"].as_str()) {
                Some(prefix)=>format!("{prefix}\n\n{}",spec.prompt),
                None=>spec.prompt.clone()
            },
            // An omitted Amp selection must clear a persisted bridge override.
            // Record the same choice in the session event and the config request.
            model: spec.model.clone().filter(|m| !m.is_empty() && !(self.profile==AcpProfile::Portable && m=="@default")).or_else(|| {
                (self.profile == AcpProfile::Amp).then(|| "default".to_owned())
            }),
            effort: spec.effort.clone().filter(|e| agy && !e.is_empty()),
            mode: if agy && self.name.starts_with("acp-") {
                Some("default")
            } else if agy {
                mode_for(spec.access)
            } else {
                None
            },
        }
    }

    /// Start a child for `spec` and register it, with a turn in flight for `spec.prompt`. With
    /// `resume`, the child reopens `spec.session`.
    fn spawn(&self, spec: &RunSpec, emit: Emit, resume: bool) -> Result<(), AdapterError> {
        let cfg = &self.inner.cfg;
        let session = spec.session.as_deref().filter(|s| !s.is_empty());
        if resume && session.is_none() {
            return Err(AdapterError::failed("no ACP agent session to resume"));
        }
        let mut params = json!({"cwd": spec.project_path, "mcpServers": []});
        let opener = match session {
            Some(s) if resume => {
                params["sessionId"] = json!(s);
                (
                    if self.profile != AcpProfile::Antigravity {
                        "session/load"
                    } else {
                        "session/resume"
                    }
                    .to_string(),
                    params,
                )
            }
            _ => ("session/new".to_string(), params),
        };
        let full = self.native_full(spec);
        let mut cmd = Command::new(&cfg.bin);
        let mut guard_dir = None;
        if self.profile == AcpProfile::Portable {
            // Use only the exact launch arguments tested and saved by the desktop.
        } else if self.profile == AcpProfile::Pi {
            #[cfg(not(unix))]
            return Err(AdapterError::failed("Pi supervision requires Unix"));
            #[cfg(unix)]
            {
                let d = prepare_pi(&mut cmd)?;
                guard_dir = Some(d);
            }
        } else if self.profile == AcpProfile::Amp {
            #[cfg(not(unix))]
            return Err(AdapterError::failed("Amp supervision requires Unix"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let d = tempfile::Builder::new()
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in("/tmp")
                    .map_err(|_| AdapterError::failed("Cannot prepare Amp approvals"))?;
                cmd = Command::new("node");
                cmd.args(["--input-type=commonjs", "-e", include_str!("amp_guard.cjs")])
                    .arg(&cfg.bin)
                    .arg(d.path());
                guard_dir = Some(d);
            }
        } else if self.profile == AcpProfile::Fx {
            let (backend, model) = spec
                .model
                .as_deref()
                .and_then(fx_model)
                .ok_or_else(|| AdapterError::failed("Choose an fx provider and model"))?;
            cmd.args([
                "acp",
                "--permission-mode",
                "ask",
                "--provider",
                backend,
                "--model",
                model,
            ]);
        } else if self.profile == AcpProfile::Kiro {
            cmd.args([
                "acp",
                "--agent-engine",
                "v3",
                "--workspace-trust",
                "untrusted",
            ]);
        } else if self.profile == AcpProfile::Gemini {
            cmd.args(["--acp", "--approval-mode", "default"]);
            if let Some(model) = spec.model.as_deref().filter(|m| !m.is_empty()) {
                cmd.arg(format!("--model={model}"));
            }
        } else if self.profile == AcpProfile::Grok {
            cmd.args(["--permission-mode", "default", "agent", "stdio"]);
        } else {
            cmd.arg("acp");
        }
        if self.profile == AcpProfile::OpenCode {
            // A hard free-tier rejection can leave session/prompt pending forever.
            cmd.args(["--pure", "--print-logs", "--log-level", "ERROR"]);
        }
        if full {
            cmd.arg("--dangerously-skip-permissions");
        }
        cmd.args(&cfg.extra_args)
            .current_dir(&spec.project_path)
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
            .envs(crate::adapter::host_env(crate::adapter::host(spec)?))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.profile == AcpProfile::OpenCode {
            // Standard sends the complete MCP and skill catalog every turn. When that
            // alone exceeds the compaction threshold, summarizing cannot shrink it.
            // OpenCode otherwise auto-continues even after a complete answer.
            if !self.lightweight {
                cmd.env("OPENCODE_DISABLE_AUTOCOMPACT", "1");
            }
            cmd.env(
                "OPENCODE_PERMISSION",
                opencode_permissions(self.lightweight),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0); // stop kills the whole group, tools included
        }
        let mut child = cmd.spawn().map_err(|e| {
            AdapterError::failed(format!("cannot start {}: {e}", cfg.bin.display()))
        })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            return Err(AdapterError::failed("ACP agent started without pipes"));
        };
        let proc = Arc::new(Proc {
            pid: child.id(),
            full,
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            st: Mutex::new(ProcState::default()),
            stderr: Mutex::new(VecDeque::new()),
            exited: Flag::default(),
            guard_dir,
        });
        {
            let mut st = lock(&proc.st);
            st.turn = true;
            st.named_profile = self.name.starts_with("acp-");
            st.auto_once = !full && spec.access == Access::Full;
            st.emit = Some(emit);
            st.bridge=bridge::Bridge::new(spec);
            st.cwd = spec.project_path.clone();
            st.profile = self.profile;
            if resume {
                st.session = session.map(str::to_owned);
            }
            st.loading = opener.0 == "session/load";
            st.opener = Some(opener);
            let mut first = self.turn_of(spec);
            // Who and where this thread is (Stavell DECK.836), once per child: ACP has no
            // system prompt, so it leads the first turn the child sees.
            if let Some(intro) = crate::adapter::host(spec)
                .ok()
                .and_then(|s| s["appendPrompt"].as_str())
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                first.prompt = format!("{intro}\n\n{}", first.prompt);
            }
            st.queued = Some(first);
            let init = st.rpc(
                "initialize",
                json!({"protocolVersion": 1,
                       "clientCapabilities": {"session": {"notices": {}}, "fs": {"readTextFile": false,
                                                     "writeTextFile": false},
                                              "terminal": false},
                       "clientInfo": {"name": "awaito", "title": "Awaito",
                                      "version": env!("CARGO_PKG_VERSION")}}),
                Call::Init,
            );
            if let Err(e) = proc.write(&init) {
                st.turn = false;
                drop(st);
                proc.close_stdin();
                proc.kill();
                return Err(e);
            }
        }
        lock(&self.inner.procs).insert(spec.thread_id.clone(), proc.clone());
        let tid = spec.thread_id.clone();
        let (p2, sh2) = (proc.clone(), Arc::downgrade(&self.inner));
        thread::spawn(move || read_stdout(p2, sh2, tid, stdout));
        let p3 = proc.clone();
        let opencode = self.profile == AcpProfile::OpenCode;
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if opencode {
                    if let Some((emit, events)) = opencode_limit(&p3, &line) {
                        shutdown_turn(&p3);
                        if let Some(emit) = emit {
                            for event in events {
                                emit(event);
                            }
                        }
                    }
                    continue; // Never retain OpenCode diagnostics or forward raw logs.
                }
                let mut g = lock(&p3.stderr);
                g.push_back(cut(&line, 200));
                if g.len() > 5 {
                    g.pop_front();
                }
            }
        });
        Ok(())
    }

    /// Wait for a child that is on its way out; kill it after the grace window.
    fn reap(&self, p: &Proc) {
        lock(&p.st).stopping = true;
        p.close_stdin();
        if !p.exited.wait(self.inner.cfg.stop_grace) {
            p.kill();
            p.exited.wait(2.0);
        }
    }
}

// Only accept a terminal primary-model error for this child's active session.
// In particular, don't interrupt for a title generation error or a transient 429.
fn opencode_limit(p: &Proc, line: &str) -> Option<(Option<Emit>, Vec<Value>)> {
    let (fields, error) = line.split_once(" error.error=")?;
    if !fields.starts_with("timestamp=")
        || !fields.contains(" level=ERROR ")
        || !fields.contains(r#" message="stream error" "#)
        || !fields.contains(" small=false ")
        || !fields.ends_with(" mode=primary")
        || !error.starts_with(r#""AI_APICallError: Free usage limit reached."#)
    {
        return None;
    }
    let sid = fields
        .split_whitespace()
        .find_map(|field| field.strip_prefix("session.id="))?;
    let mut st = lock(&p.st);
    if st.profile != AcpProfile::OpenCode
        || st.session.as_deref() != Some(sid)
        || !st.turn
        || st.stopping
        || st.interrupting
        || st.loading
        || !st.calls.values().any(|call| *call == Call::Prompt)
    {
        return None;
    }
    st.forced_shutdown = true;
    st.stopping = true;
    let mut events = p.cancel(&mut st);
    st.error = Some(
        "OpenCode free usage limit reached. Choose a different model or try again later.".into(),
    );
    events.extend(st.finished(None, None));
    Some((st.emit.clone(), events))
}

fn shutdown_turn(p: &Arc<Proc>) {
    p.close_stdin();
    let child = p.clone();
    thread::spawn(move || {
        if !child.exited.wait(2.0) {
            child.kill();
        }
    });
}

/// The reader thread: one per child, until stdout closes.
fn read_stdout(p: Arc<Proc>, sh: Weak<Shared>, tid: String, stdout: std::process::ChildStdout) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue; // not a protocol line
        };
        let (emit, events) = on_line(&p, &v);
        if events.iter().any(|e| e["kind"] == "finished") && lock(&p.st).forced_shutdown {
            shutdown_turn(&p);
        }
        if let Some(emit) = emit {
            for ev in events {
                emit(ev);
            }
        }
        bridge::advance(&p,&tid);
    }
    // stdout closed: the process is ending
    let code = {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let status = lock(&p.child)
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten());
            if let Some(s) = status {
                break s.code();
            }
            if Instant::now() > end {
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    };
    let (emit, evs) = {
        let mut st = lock(&p.st);
        let mut evs: Vec<Value> = vec![];
        if st.turn {
            if st.stopping || st.interrupting {
                let mut closed: Vec<String> = st.asks.drain().map(|(rid, _)| rid).collect();
                closed.sort();
                for rid in closed {
                    evs.push(json!({"kind": "request_closed", "id": rid, "state": "cancelled"}));
                }
                evs.push(json!({"kind": "finished", "ok": false, "stopped": true,
                                "stop_reason": if st.stopping { "stopped" } else { "interrupted" }}));
            } else {
                let code = code.map_or_else(|| "?".to_string(), |c| c.to_string());
                let mut msg = st.error.clone().unwrap_or_else(|| {
                    format!("ACP agent exited (code {code}) before the turn ended")
                });
                let tail = p.stderr_tail();
                if st.profile == AcpProfile::Antigravity && st.error.is_none() && !tail.is_empty() {
                    msg.push_str(": ");
                    msg.push_str(&tail);
                }
                let mut closed: Vec<String> = st.asks.drain().map(|(rid, _)| rid).collect();
                closed.sort();
                for rid in closed {
                    evs.push(json!({"kind": "request_closed", "id": rid, "state": "cancelled"}));
                }
                let info = health::error_info(&health::Failure {
                    message: &msg,
                    exited: st.error.is_none(),
                    ..health::Failure::default()
                });
                evs.push(json!({"kind": "error", "message": msg, "errorInfo": info}));
            }
        }
        st.turn = false;
        st.calls.clear();
        (st.emit.clone(), evs)
    };
    p.close_stdin();
    p.exited.set();
    if let Some(sh) = sh.upgrade() {
        let mut procs = lock(&sh.procs);
        if procs.get(&tid).is_some_and(|q| Arc::ptr_eq(q, &p)) {
            procs.remove(&tid);
        }
    }
    if let Some(emit) = emit {
        for e in evs {
            emit(e);
        }
    }
}

/// The engine tool name for an ACP tool kind (Claude Code's names, which the clients know).
fn tool_name(tc: &Value) -> String {
    for name in [str_of(tc, "name"), str_of(tc, "title")].into_iter().flatten() {
        let name = name.strip_prefix("Run ").unwrap_or(name);
        if crate::task_plan::is_plan(name) || name == "manage_task" {
            return name.to_owned();
        }
    }
    match str_of(tc, "kind").unwrap_or("") {
        "execute" => "Bash".into(),
        "edit" | "delete" | "move" => "Edit".into(),
        "read" => "Read".into(),
        "search" => "Grep".into(),
        "fetch" => "WebFetch".into(),
        _ => str_of(tc, "name").unwrap_or("tool").to_string(),
    }
}

/// The command line of an `execute` tool call (agy's `run_command` takes `CommandLine`).
fn tool_command(tc: &Value) -> Option<String> {
    let input = tc.get("rawInput").or_else(|| tc.get("args"))?;
    ["CommandLine", "command", "cmd"]
        .iter()
        .find_map(|k| str_of(input, k))
        .map(String::from)
}

/// The `tool` event for a tool call agy starts.
fn tool_event(tc: &Value) -> Value {
    let name = tool_name(tc);
    let title = str_of(tc, "title").unwrap_or("").to_string();
    let mut ev = json!({"kind": "tool", "name": name, "summary": cut(&title, 160)});
    if let Some(id) = str_of(tc, "toolCallId") {
        ev["id"] = json!(id);
    }
    if name == "Bash"
        && let Some(c) = tool_command(tc)
    {
        ev["summary"] = json!(cut(&c, 160));
        ev["command"] = json!(clip_tool_text(&c).0);
    }
    let input = tc.get("rawInput").filter(|v| !v.is_null()).unwrap_or(&tc["args"]);
    if crate::task_plan::is_plan(&name)
        && let Some(tasks) = crate::task_plan::from_input(input)
    {
        ev["tasks"] = tasks;
    }
    if name == "manage_task" {
        let description = ["TaskName", "task_name", "title", "name", "TaskStatus", "task_status", "description"]
            .iter().filter_map(|k| str_of(input, k)).filter(|v| !v.trim().is_empty())
            .take(2).collect::<Vec<_>>().join(" · ");
        if !description.is_empty() {
            ev["summary"] = json!(cut(&description, 320));
        }
    }
    if crate::viewed_media::is_read(&name) {
        crate::viewed_media::paths(&mut ev, input, &tc["locations"]);
    }
    ev["sig"] = json!(health::signature(&name, input));
    ev
}

// ACP content is a list of blocks. Only display explicit output fields, never
// the entire response object (it can contain binary content and internal data).
fn display_output(tc: &Value) -> String {
    fn blocks(items: &Value) -> String {
        items.as_array().into_iter().flatten().filter_map(|c| {
            if c["type"] == "diff" {
                if let Some(patch) = str_of(c, "patch").or_else(|| str_of(&c["patch"], "text")) {
                    return Some(patch.to_owned());
                }
                let mut lines = Vec::new();
                for (key, sign) in [("oldText", "-"), ("newText", "+")] {
                    if let Some(text) = str_of(c, key) {
                        lines.extend(text.lines().map(|line| format!("{sign} {line}")));
                    }
                }
                return Some(lines.join("\n"));
            }
            str_of(&c["content"], "text").or_else(|| str_of(c, "text")).map(String::from)
        }).collect::<Vec<_>>().join("\n")
    }
    let content = blocks(&tc["content"]);
    if !content.trim().is_empty() {
        return content;
    }
    let raw = &tc["rawOutput"];
    let streams = ["stdout", "stderr"].iter().filter_map(|k| str_of(raw, k))
        .filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("\n");
    if !streams.is_empty() {
        return streams;
    }
    let result = blocks(&raw["content"]);
    if !result.trim().is_empty() {
        return result;
    }
    [raw.as_str(), str_of(raw, "output"), str_of(raw, "text"), str_of(raw, "result"),
        str_of(raw, "error"), str_of(&raw["error"], "message"), str_of(raw, "message")]
        .into_iter().flatten().find(|v| !v.trim().is_empty()).unwrap_or_default().to_owned()
}

/// The `tool_result` event for a tool call that ended.
fn tool_result(tc: &Value) -> Value {
    let id = str_of(tc, "toolCallId").unwrap_or("");
    let raw = tc.get("rawOutput").unwrap_or(&Value::Null);
    let failed = str_of(tc, "status") == Some("failed")
        || raw
            .get("exit_code")
            .and_then(Value::as_i64)
            .is_some_and(|c| c != 0);
    let shown = display_output(tc);
    let body = format!("{shown}|{raw}|{}", str_of(tc, "status").unwrap_or(""));
    let mut ev = json!({"kind": "tool_result", "id": id, "error": failed,
                        "digest": format!("{:016x}", health::fnv(&body))});
    // ACP can supply locations only on the final update. The UI still
    // requires a matching read tool before displaying these references.
    if !failed && (tc["kind"].is_null() || tool_name(tc) == "Read") {
        crate::viewed_media::paths(&mut ev, &tc["rawInput"], &tc["locations"]);
    }
    tool_result_fields(&mut ev, &shown);
    ev
}

/// A short label for a permission prompt, for the Inbox.
fn approval_summary(tc: &Value) -> String {
    let title = str_of(tc, "title").unwrap_or("");
    let what = match str_of(tc, "kind").unwrap_or("") {
        "execute" => format!("Run: {}", tool_command(tc).unwrap_or_else(|| title.into())),
        "edit" | "delete" | "move" => format!("Edit: {title}"),
        _ if !title.is_empty() => title.to_string(),
        _ => format!("Allow {}", str_of(tc, "name").unwrap_or("a tool")),
    };
    cut(&what, 160)
}

/// The `request` event for a `session/request_permission`, and what to keep to answer it.
fn request_event(provider: &str, params: &Value, rpc_id: &Value) -> (String, Ask, Value) {
    // JSON-RPC ids belong to this connection. A resumed peer may start at
    // 1 again, while a client still holds the previous approval dialog.
    let rid = format!("{provider}_{}", uuid::Uuid::new_v4().simple());
    let tc = params.get("toolCall").cloned().unwrap_or(json!({}));
    let options: Vec<(String, String)> = params
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| {
            Some((
                str_of(o, "optionId")?.to_string(),
                str_of(o, "kind").unwrap_or("").to_string(),
            ))
        })
        .collect();
    let mut payload = Map::new();
    payload.insert("method".into(), json!("session/request_permission"));
    for k in ["toolCallId", "name", "kind", "title"] {
        if let Some(x) = tc.get(k).filter(|x| !x.is_null()) {
            payload.insert(k.into(), x.clone());
        }
    }
    if let Some(c) = tool_command(&tc) {
        payload.insert("command".into(), json!(c));
    }
    // the same `tool` and `input` fields Claude's asks carry, so clients show what will run
    if let Some(n) = str_of(&tc, "name") {
        payload.insert("tool".into(), json!(n));
    }
    let input = ["rawInput", "args"]
        .iter()
        .find_map(|k| tc.get(*k).filter(|x| !x.is_null()))
        .cloned()
        .or_else(|| str_of(&tc, "title").map(|t| json!(t)));
    if let Some(i) = input {
        payload.insert("input".into(), i);
    }
    let ev = json!({"kind": "request", "id": rid, "type": "permission",
                    "response_capability": "live", "summary": approval_summary(&tc),
                    "payload": payload, "options": []});
    (
        rid,
        Ask {
            rpc_id: rpc_id.clone(),
            options,
        },
        ev,
    )
}

/// The `session/request_permission` result that answers `ask` with `d`.
fn answer_result(ask: &Ask, d: &Answer) -> Value {
    let by_kind = |kinds: &[&str]| {
        kinds.iter().find_map(|k| {
            ask.options
                .iter()
                .find(|(_, kind)| kind == k)
                .map(|(id, _)| id.clone())
        })
    };
    let pick = match d.decision {
        Decision::Accept => by_kind(&["allow_once", "allow_always"]),
        Decision::AcceptForSession => by_kind(&["allow_always", "allow_once"]),
        Decision::Decline => by_kind(&["reject_once", "reject_always"]),
        Decision::ChooseOption => d
            .option
            .clone()
            .filter(|o| ask.options.iter().any(|(id, _)| id == o)),
        Decision::Cancel | Decision::Answer => None,
    };
    match pick {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

// Never fall back to allow_always, even if that is the only approval offered.
fn once_answer(ask: &Ask) -> Option<Value> {
    let (id, _) = ask
        .options
        .iter()
        .find(|(id, kind)| kind == "allow_once" && !id.is_empty())?;
    if ask.options.iter().filter(|(other, _)| other == id).count() != 1 {
        return None;
    }
    Some(json!({"jsonrpc":"2.0","id":ask.rpc_id,
        "result":{"outcome":{"outcome":"selected","optionId":id}}}))
}

/// The reply that allows `ask` for the session, for a thread on full access. None when agy
/// offered no allow option, so the ask goes to the user as usual.
fn full_access_answer(ask: &Ask) -> Option<Value> {
    let res = answer_result(ask, &Answer::new(Decision::AcceptForSession));
    (res["outcome"]["outcome"] == "selected")
        .then(|| json!({"jsonrpc": "2.0", "id": ask.rpc_id, "result": res}))
}

/// Map one stdout line to engine events. Returns the emitter to use and the events, so they are
/// sent after the state lock is released.
/// The thought or message streamed so far as a `partial` event; none while it is only whitespace.
fn partial(block: &str, text: &str) -> Option<Value> {
    (!text.trim().is_empty()).then(|| json!({"kind": "partial", "block": block, "text": text}))
}

fn on_line(p: &Proc, v: &Value) -> (Option<Emit>, Vec<Value>) {
    let mut st = lock(&p.st);
    let mut out = vec![];
    let method = str_of(v, "method");
    let id = v.get("id").filter(|i| !i.is_null());
    // Loaded history and late requests from an earlier session must never
    // appear as actionable work on the current turn.
    if matches!(method, Some("session/update" | "session/request_permission"))
        && (!st.turn
            || (st.interrupting && method == Some("session/request_permission"))
            || !st.calls.values().any(|call| *call == Call::Prompt)
            || st.stopping
            || st.loading
            || st.session.is_none()
            || str_of(&v["params"], "sessionId") != st.session.as_deref())
    {
        if let Some(id) = id {
            let cancelled =
                json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}});
            let _ = p.write(&cancelled.to_string());
        }
        return (st.emit.clone(), out);
    }
    match (method, id) {
        // a reply to one of our requests
        (None, Some(id)) => {
            let call = id
                .as_u64()
                .and_then(|n| st.calls.remove(&n))
                .unwrap_or(Call::Other);
            let err = v.get("error").filter(|e| !e.is_null());
            let result = v.get("result");
            match call {
                Call::Init => {
                    if err.is_some()
                        || result.and_then(|r| r["protocolVersion"].as_u64()) != Some(1)
                        || ((st.loading || matches!(st.profile, AcpProfile::Fx | AcpProfile::Kiro | AcpProfile::Gemini))
                            && result.is_none_or(|r| r["agentCapabilities"]["loadSession"] != true))
                    {
                        st.error = Some(
                            if st.loading {
                                "ACP session loading unavailable"
                            } else {
                                "ACP initialization failed"
                            }
                            .into(),
                        );
                        p.close_stdin();
                        return (st.emit.clone(), st.finished(None, err));
                    }
                    st.ready = true;
                    st.version = result
                        .and_then(|r| r.get("agentInfo"))
                        .and_then(|a| str_of(a, "version"))
                        .map(String::from);
                    let mut lines = vec![];
                    if let Some((m, params)) = st.opener.take() {
                        lines.push(st.rpc(&m, params, Call::Open(m.clone())));
                    }
                    lines.append(&mut st.outbox);
                    for l in lines {
                        if p.write(&l).is_err() {
                            break; // the reader sees stdout close next
                        }
                    }
                }
                Call::Open(m) => {
                    if let Some(e) = err {
                        let msg = rpc_error_text(e).unwrap_or_else(|| "no reply".into());
                        if m == "session/resume" && !st.stopping {
                            // agy's own advice: a session it cannot resume may still load
                            let sid = st.session.clone();
                            let params = json!({"sessionId": sid, "cwd": st.cwd,
                                                "mcpServers": []});
                            st.loading = true;
                            let line =
                                st.rpc("session/load", params, Call::Open("session/load".into()));
                            let _ = p.send(&mut st, line);
                        } else {
                            p.close_stdin();
                            st.error = Some(format!("ACP agent could not open the session: {msg}"));
                            if st.turn {
                                st.turn = false;
                                st.queued = None;
                                let message = st.error.clone().unwrap_or_default();
                                let info = health::error_info(&health::Failure {
                                    message: &message,
                                    ..health::Failure::default()
                                });
                                out.push(json!({"kind": "error", "message": message,
                                                "errorInfo": info}));
                            }
                        }
                    } else {
                        st.loading = false;
                        let r = result.cloned().unwrap_or(json!({}));
                        let returned = str_of(&r, "sessionId").filter(|id| !id.is_empty());
                        if (m == "session/new" && returned.is_none())
                            || (m != "session/new"
                                && r.get("sessionId").is_some()
                                && (returned.is_none() || returned != st.session.as_deref()))
                        {
                            st.error = Some("Invalid ACP session identity".into());
                            p.close_stdin();
                            return (st.emit.clone(), st.finished(None, None));
                        }
                        if let Some(sid) = returned {
                            st.session = Some(sid.to_string());
                        }
                        if let Some(o) = r.get("configOptions") {
                            st.take_config(o);
                        }
                        if st.profile == AcpProfile::Pi {
                            // pi-acp repeats its local inventory as an assistant chunk.
                            st.pi_startup = r.pointer("/_meta/piAcp/startupInfo").and_then(Value::as_str).map(String::from);
                        }
                        if st.profile == AcpProfile::Portable {
                            if st.cur_model.is_none(){st.cur_model=str_of(&r["models"],"currentModelId").map(String::from);}
                            if st.cur_mode.is_none(){st.cur_mode=str_of(&r["modes"],"currentModeId").map(String::from);}
                        }
                        if st.profile == AcpProfile::Gemini {
                            // Gemini reports legacy ACP modes/models. Require explicit
                            // confirmation on both creation and reload, before sending text.
                            st.cur_mode = str_of(&r["modes"], "currentModeId").map(String::from);
                            st.cur_model = str_of(&r["models"], "currentModelId").map(String::from);
                        }
                        let sid = st.session.clone().unwrap_or_default();
                        let mut ev = json!({"kind": "session", "session": sid, "provider": st.profile.key()});
                        if let Some(ver) = &st.version {
                            ev["provider_version"] = json!(format!("{} {ver}", st.profile.key()));
                        }
                        let model = st
                            .queued
                            .as_ref()
                            .and_then(|t| t.model.clone())
                            .or_else(|| st.cur_model.clone());
                        if let Some(m) = model {
                            ev["model"] = json!(m);
                        }
                        out.push(ev);
                        if st.stopping || st.interrupting {
                            // stopped before the prompt went out
                            if st.turn {
                                out.extend(
                                    st.finished(Some(&json!({"stopReason": "cancelled"})), None),
                                );
                            }
                        } else if let Some(t) = st.queued.take() {
                            st.plan(t);
                            if let Err(e) = p.next_step(&mut st) {
                                st.turn = false;
                                out.push(json!({"kind": "error", "message": e.to_string()}));
                            }
                        }
                    }
                }
                Call::Config(key, value) => {
                    if let Some(e) = err {
                        let msg = rpc_error_text(e).unwrap_or_else(|| "refused".into());
                        if st.turn {
                            st.error = Some(format!("ACP agent refused {key} {value}: {msg}"));
                            out.extend(st.finished(None, None));
                        }
                    } else {
                        // An empty acknowledgement cannot establish which model will be billed.
                        let options = &v["result"]["configOptions"];
                        let confirmed = options.as_array().is_some_and(|opts| {
                            let mut matching = opts.iter().filter(|o| o["id"] == key);
                            matching.next().is_some_and(|o| o["currentValue"] == value)
                                && matching.next().is_none()
                        });
                        if !confirmed {
                            st.error = Some(format!("ACP agent did not confirm {key} {value}"));
                            return (st.emit.clone(), st.finished(None, None));
                        }
                        st.take_config(options);
                        if st.turn
                            && !st.interrupting
                            && let Err(e) = p.next_step(&mut st)
                        {
                            st.error = Some(e.to_string());
                            out.extend(st.finished(None, None));
                        } else if st.turn && st.interrupting {
                            out.extend(
                                st.finished(Some(&json!({"stopReason": "cancelled"})), None),
                            );
                        }
                    }
                }
                Call::Prompt => {
                    if st.turn && !(err.is_none() && bridge::intercept(&mut st,result,&mut out)) {
                        out.extend(st.finished(result, err));
                    }
                }
                Call::Other => {}
            }
        }
        // a request from the agent
        (Some(m), Some(id)) => {
            if m == "session/request_permission" {
                let mut params = v.get("params").cloned().unwrap_or(json!({}));
                if st.profile == AcpProfile::Pi {
                    let tc = &mut params["toolCall"];
                    let input = tc["rawInput"]["message"]
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .filter(Value::is_object);
                    if tc["rawInput"]["method"] != "confirm" || input.is_none() {
                        let _ = p.write(&json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}}).to_string());
                        return (st.emit.clone(), out);
                    }
                    tc["rawInput"] = input.unwrap();
                }
                if st.profile == AcpProfile::Muse {
                    let context = str_of(&params["toolCall"], "toolCallId")
                        .and_then(|tcid| st.muse_inputs.remove(tcid));
                    let Some(tc) =
                        context.filter(|_| st.cur_mode.as_deref() == Some("promptUnmatched"))
                    else {
                        let cancelled = json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}});
                        let _ = p.write(&cancelled.to_string());
                        return (st.emit.clone(), out);
                    };
                    params["toolCall"] = tc;
                }
                out.extend(st.flush_text());
                let mut tool = params.get("toolCall").and_then(|tc| {
                    let tcid = str_of(tc, "toolCallId")?;
                    st.tools.insert(tcid.to_string()).then(|| tool_event(tc))
                });
                let (rid, mut ask, mut ev) = request_event(st.profile.key(), &params, id);
                if matches!(
                    st.profile,
                    AcpProfile::Grok
                        | AcpProfile::Gemini
                        | AcpProfile::Muse
                        | AcpProfile::Pi
                        | AcpProfile::Amp
                        | AcpProfile::Fx
                        | AcpProfile::Kiro
                        | AcpProfile::Portable
                ) {
                    // allow_always may persist beyond this session. Never promote a one-off decision.
                    ask.options
                        .retain(|(_, kind)| matches!(kind.as_str(), "allow_once" | "reject_once"));
                    ev["payload"]["onceOnly"] = json!(true);
                    if !ask.options.iter().any(|(_, kind)| kind == "allow_once")
                        || ev["payload"]["input"].is_null()
                    {
                        let cancelled = json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}});
                        let _ = p.write(&cancelled.to_string());
                        return (st.emit.clone(), out);
                    }
                }
                // Full access: agy still asks for some tools (search_web in 1.5.28) even with
                // --dangerously-skip-permissions, so the engine says yes itself and notes it.
                let reply = if p.full {
                    full_access_answer(&ask)
                } else if st.auto_once {
                    once_answer(&ask)
                } else {
                    None
                };
                if let Some(line) = reply
                    && p.write(&line.to_string()).is_ok()
                {
                    if let Some(t) = tool.as_mut() {
                        t["autoAllowed"] = json!(true);
                    } else if st.auto_once {
                        out.push(json!({"kind":"permission","autoAllowed":true,
                            "toolCallId":params["toolCall"]["toolCallId"]}));
                    }
                    out.extend(tool);
                    return (st.emit.clone(), out);
                }
                if tool.is_some() {
                    st.replies_since_tool.clear();
                }
                out.extend(tool);
                st.clock.pause(&rid);
                st.asks.insert(rid, ask);
                out.push(ev);
            } else {
                let line = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601,
                                  "message": format!("{m} is not supported by Awaito")}});
                let _ = p.write(&line.to_string());
            }
        }
        // a notification
        (Some("session/update"), None) if !st.loading => {
            let u = v
                .get("params")
                .and_then(|p| p.get("update"))
                .cloned()
                .unwrap_or(json!({}));
            let kind = str_of(&u, "sessionUpdate").unwrap_or("");
            // anything with content closes a thought; usage, title, config and command lists
            // do not split one
            let passive = [
                "notice",
                "agent_thought_chunk",
                "usage_update",
                "session_info_update",
                "config_option_update",
                "current_mode_update",
                "available_commands_update",
            ];
            if !passive.contains(&kind) {
                out.extend(st.flush_thought());
            }
            match kind {
                "session_info_update" if st.named_profile => {
                    if let Some(title) =
                        str_of(&u, "title").map(str::trim).filter(|t| !t.is_empty())
                    {
                        out.push(json!({"kind":"session_title","title": title.chars().take(160).collect::<String>()}));
                    }
                }
                "notice" => {
                    // Operational notices must never enter the reply buffer or loop counter.
                    let title = str_of(&u, "title").unwrap_or("").trim();
                    let body = str_of(&u, "message").unwrap_or("").trim();
                    if !title.is_empty() || !body.is_empty() {
                        out.push(json!({"kind":"notice", "severity":str_of(&u,"severity").unwrap_or("info"),
                            "title":title, "message":body}));
                    }
                }
                "agent_thought_chunk" => {
                    out.extend(st.flush_message());
                    if let Some(t) = u.get("content").and_then(|c| str_of(c, "text")) {
                        st.thought.push_str(t);
                        out.extend(partial("thinking", &st.thought));
                    }
                }
                "agent_message_chunk" => {
                    if let Some(banner) = st.pi_startup.take()
                        && u["content"]["text"] == banner {
                        return (st.emit.clone(), out);
                    }
                    let mid = str_of(&u, "messageId").map(String::from);
                    // Count identities, never chunks or thoughts. Two full
                    // answer/summary pairs are allowed before the fifth reply.
                    if st.profile == AcpProfile::OpenCode
                        && !st.interrupting
                        && let Some(id) = mid.as_ref().filter(|id| !id.is_empty())
                        && st.replies_since_tool.insert(id.clone())
                        && st.replies_since_tool.len() >= 5
                    {
                        st.forced_shutdown = true;
                        st.stopping = true;
                        out.extend(p.cancel(&mut st));
                        st.error = Some("OpenCode sent five replies without a tool call. Stopped a possible loop. Try a lightweight profile or a model with more context.".into());
                        out.extend(st.finished(None, None));
                        return (st.emit.clone(), out);
                    }
                    if mid.is_some() && st.msg_id.is_some() && mid != st.msg_id {
                        out.extend(st.flush_text());
                    }
                    if mid.is_some() {
                        st.msg_id = mid;
                    }
                    if let Some(t) = u.get("content").and_then(|c| str_of(c, "text")) {
                        // fx sends a skipped-skill warning as its own message before the reply.
                        // Only that exact opening, and only with a message id to end it.
                        if st.profile == AcpProfile::Fx && st.buf.is_empty() && st.msg_id.is_some()
                            && t.starts_with(FX_SKILL_WARNING) {
                            st.fx_notice = true;
                        }
                        st.buf.push_str(t);
                        if !st.fx_notice {
                            out.extend(partial("text", &st.buf));
                        }
                    }
                }
                "plan" => {
                    if let Some(tasks) = crate::task_plan::snapshot(&u["entries"]) {
                        out.extend(st.flush_text());
                        out.push(json!({"kind":"plan", "tasks":tasks}));
                    }
                }
                "tool_call" | "tool_call_update" => {
                    let Some(tcid) = str_of(&u, "toolCallId").map(String::from) else {
                        return (st.emit.clone(), out);
                    };
                    let status = str_of(&u, "status").unwrap_or("");
                    if st.profile == AcpProfile::Muse {
                        if matches!(status, "completed" | "failed") {
                            st.muse_inputs.remove(&tcid);
                        } else if u["rawInput"].as_object().is_some_and(|i| !i.is_empty())
                            && !st.tools_done.contains(&tcid)
                        {
                            st.muse_inputs.insert(tcid.clone(), u.clone());
                        }
                    }
                    if st.tools_done.contains(&tcid) {
                        return (st.emit.clone(), out);
                    }
                    if crate::task_plan::is_plan(&tool_name(&u)) {
                        st.plan_calls.insert(tcid.clone());
                    }
                    if st.tools.insert(tcid.clone()) {
                        st.replies_since_tool.clear();
                        out.extend(st.flush_text());
                        out.push(tool_event(&u));
                    } else if st.plan_calls.contains(&tcid)
                        && let Some(tasks) = crate::task_plan::from_input(&u["rawInput"])
                    {
                        out.push(json!({"kind":"plan","toolId":tcid,"tasks":tasks}));
                    }
                    if !matches!(status, "completed" | "failed") && !st.plan_calls.contains(&tcid) {
                        let mut preview = json!({});
                        tool_result_fields(&mut preview, &display_output(&u));
                        if preview["text"].is_string() {
                            st.tool_previews.insert(tcid.clone(), preview);
                        }
                    }
                    match status {
                        "completed" | "failed" => {
                            st.clock.resume(&tcid);
                            st.plan_calls.remove(&tcid);
                            let preview = st.tool_previews.remove(&tcid);
                            if st.tools_done.insert(tcid) {
                                let mut result = tool_result(&u);
                                if result["text"].is_null()
                                    && let Some(Value::Object(fields)) = preview
                                {
                                    result.as_object_mut().unwrap().extend(fields);
                                }
                                out.push(result);
                            }
                        }
                        _ => st.clock.pause(&tcid),
                    }
                }
                "usage_update" => {
                    if let Some(used) = u.get("used").and_then(Value::as_u64)
                        && used > 0
                    {
                        let window = u.get("size").and_then(Value::as_u64);
                        if used != st.ctx_used || window != st.ctx_window {
                            st.ctx_used = used;
                            st.ctx_window = window;
                            out.push(health::context_event(used, window, None));
                        }
                    }
                }
                "config_option_update" => {
                    if let Some(o) = u.get("configOptions") {
                        st.take_config(o);
                    }
                }
                "current_mode_update" => {
                    st.cur_mode = str_of(&u, "currentModeId").map(String::from);
                }
                _ => {} // titles and commands: nothing for the record
            }
        }
        _ => {}
    }
    (st.emit.clone(), out)
}

impl Adapter for AcpAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> Value {
        let mut caps = json!({
            "version": 1,
            "send_modes": [],
            "interrupt": ["soft", "hard"],
            "fork": "transcript",
            "resume": "cold",
            "approvals": "protocol",
            "questions": "none",
            "usage_events": "text",
            "status_authority": "protocol",
            "deterministic_turn_end": true,
            "sessions": false,
            "preset_session": false,
            "thinking": true,
            "partial": true,
            "models": MODELS,
            "efforts": EFFORTS,
            "options": [],
            "access": ["supervised", "accept-edits", "auto", "full"],
        });
        if self.profile == AcpProfile::OpenCode || self.name.starts_with("acp-") {
            caps["access"] = if self.name.starts_with("acp-") {
                json!(["supervised", "full"])
            } else {
                json!(["supervised"])
            };
            caps["efforts"] = json!([]);
            caps["models"] = json!([]);
        }
        caps
    }

    fn orchestration_route(&self)->Option<Value>{
        let bin=&self.inner.cfg.bin;
        let meta=bin.metadata().ok()?;
        let modified=meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos().to_string();
        Some(json!({"agent":self.name,"adapter":self.profile.key(),"provider":self.saved["provider"],
            "launcher":bin,"target":bin.canonicalize().ok()?,"modified":modified,"size":meta.len(),
            "args":self.inner.cfg.extra_args,"lightweight":self.lightweight,
            "resume":self.saved.is_null() || self.saved["resume"]==true}))
    }

    fn available(&self) -> Result<Availability, AdapterError> {
        if self.profile==AcpProfile::Portable{
            return Ok(Availability::ok("ACP 1"));
        }
        if let Some((at, a)) = lock(&self.inner.avail).as_ref()
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(a.clone());
        }
        let cfg = &self.inner.cfg;
        let out = Command::new(&cfg.bin)
            .arg("--version")
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .output();
        let a = match out {
            Ok(o) if o.status.success() => {
                // `1.5.28`
                let s = String::from_utf8_lossy(&o.stdout);
                Availability::ok(s.split_whitespace().last().unwrap_or(""))
            }
            Ok(o) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("ACP agent --version failed ({})", o.status),
            },
            Err(e) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("cannot run {}: {e}", cfg.bin.display()),
            },
        };
        *lock(&self.inner.avail) = Some((Instant::now(), a.clone()));
        Ok(a)
    }

    fn start(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.validate(&spec)?;
        if let Some(old) = self.proc(&spec.thread_id) {
            self.reap(&old);
        }
        self.spawn(&spec, emit, false)
    }

    /// The next turn on the live child (model, effort and mode may change per turn), or a new
    /// child that reopens the session. A move into or out of `full` needs a new child.
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.validate(&spec)?;
        if let Some(p) = self.proc(&spec.thread_id) {
            if p.alive() && p.full == self.native_full(&spec) {
                let mut st = lock(&p.st);
                if st.turn {
                    return Err(AdapterError::failed("ACP agent is still running a turn"));
                }
                st.turn = true;
                st.auto_once = !p.full && spec.access == Access::Full;
                st.emit = Some(emit);
                st.bridge=bridge::Bridge::new(&spec);
                st.plan(self.turn_of(&spec));
                if let Err(e) = p.next_step(&mut st) {
                    st.turn = false;
                    st.steps.clear();
                    return Err(e);
                }
                return Ok(());
            }
            self.reap(&p); // on its way out; one writer per session
        }
        // A scoped, new-session-only client can recover through the host
        // transcript after a restart. It cannot load an ACP session ID.
        if self.saved["resume"] == false && (self.profile==AcpProfile::Portable || !crate::adapter::host(&spec)?["route"].is_null()) {
            let mut fresh=spec;
            fresh.session=None;
            let hint=if crate::adapter::host(&fresh)?["relay"].is_object() {" Use Stavell read for the current thread if needed."} else {""};
            fresh.prompt=format!("Fresh ACP session. Earlier messages are not in context.{hint}\n{}",fresh.prompt);
            return self.spawn(&fresh,emit,false);
        }
        self.spawn(&spec, emit, true)
    }

    fn stop(&self, thread_id: &str, _session: Option<&str>) -> Result<bool, AdapterError> {
        let Some(p) = self.proc(thread_id) else {
            return Ok(false);
        };
        let (was_turn, emit, evs) = {
            let mut st = lock(&p.st);
            st.stopping = true;
            let evs = if st.turn { p.cancel(&mut st) } else { vec![] };
            (st.turn, st.emit.clone(), evs)
        };
        if let Some(emit) = emit {
            for e in evs {
                emit(e);
            }
        }
        p.close_stdin();
        let grace = self.inner.cfg.stop_grace;
        thread::spawn(move || {
            if !p.exited.wait(grace) {
                p.kill();
            }
        });
        Ok(was_turn)
    }

    fn is_running(&self, thread_id: &str) -> bool {
        self.proc(thread_id).is_some_and(|p| !p.exited.is_set())
    }

    /// The models `agy models` lists, effort variants folded into one model each. No model call.
    fn models(&self) -> Vec<Value> {
        if self.profile != AcpProfile::Antigravity {
            let mut ids:Vec<_>=self.saved["models"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if let Some(m)=self.saved["model"].as_str().filter(|m| !ids.contains(m)){ids.push(m);}
            if ids.is_empty() && self.profile==AcpProfile::Portable {ids.push("@default");}
            return ids.into_iter().map(|id|json!({"id":id,"name":id,"efforts":[]})).collect();
        }
        let cfg = self.inner.cfg.clone();
        self.inner.models.get(move || agy_models(&cfg))
    }

    fn health(&self) -> Value {
        let procs: Vec<Arc<Proc>> = lock(&self.inner.procs).values().cloned().collect();
        let turns = procs.iter().filter(|p| lock(&p.st).turn).count();
        json!({"ok": true, "processes": procs.len(), "turns": turns})
    }

    fn shutdown(&self) {
        let procs: Vec<Arc<Proc>> = lock(&self.inner.procs).values().cloned().collect();
        for p in &procs {
            lock(&p.st).stopping = true;
            p.close_stdin();
        }
        let end = Instant::now() + Duration::from_secs_f64(self.inner.cfg.stop_grace.max(0.0));
        for p in &procs {
            let left = end.saturating_duration_since(Instant::now()).as_secs_f64();
            if !p.exited.wait(left) {
                p.kill();
            }
        }
        // An inherited pipe can outlive its owner. Reap a killed child here
        // instead of depending on EOF in the stdout reader during shutdown.
        for p in &procs {
            if !p.exited.is_set()
                && let Some(child) = lock(&p.child).as_mut()
                && child.wait().is_ok()
            {
                p.exited.set();
            }
        }
    }

    fn interrupter(&self) -> Option<&dyn Interrupt> {
        Some(self)
    }

    fn responder(&self) -> Option<&dyn Respond> {
        Some(self)
    }
}

impl Interrupt for AcpAdapter {
    fn interrupt(&self, thread_id: &str, level: InterruptLevel) -> Result<bool, AdapterError> {
        if level == InterruptLevel::Hard {
            return self.stop(thread_id, None);
        }
        let Some(p) = self.proc(thread_id).filter(|p| p.alive()) else {
            return Ok(false);
        };
        let (emit, evs) = {
            let mut st = lock(&p.st);
            if !st.turn {
                return Ok(false);
            }
            let evs = if st.interrupting {
                vec![]
            } else {
                p.cancel(&mut st)
            };
            (st.emit.clone(), evs)
        };
        if let Some(emit) = emit {
            for e in evs {
                emit(e);
            }
        }
        Ok(true)
    }
}

impl Respond for AcpAdapter {
    /// Answer an open permission prompt. False when agy no longer waits on it.
    fn respond(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &Answer,
    ) -> Result<bool, AdapterError> {
        let Some(p) = self.proc(thread_id) else {
            return Ok(false);
        };
        let mut st = lock(&p.st);
        if let Some(ok)=st.bridge.answer(request_id,decision){return Ok(ok);}
        let Some(ask) = st.asks.get(request_id).cloned() else {
            return Ok(false);
        };
        let line = json!({"jsonrpc": "2.0", "id": ask.rpc_id,
                          "result": answer_result(&ask, decision)});
        p.write(&line.to_string())?;
        st.asks.remove(request_id);
        st.clock.resume(request_id);
        Ok(true)
    }
}

/// Run `agy models` (no model call) and fold its lines into the engine's model shape.
fn agy_models(cfg: &AgyConfig) -> Vec<Value> {
    let mut cmd = Command::new(&cfg.bin);
    cmd.arg("models")
        .envs(cfg.env.iter().map(|(k, v)| (k, v)))
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let Ok(mut child) = cmd.spawn() else {
        return vec![];
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        return vec![];
    };
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let got = rx.recv_timeout(Duration::from_secs(20)).ok();
    let _ = child.kill();
    let _ = child.wait();
    got.map(|s| agy_model_list(&s)).unwrap_or_default()
}

/// `agy models` output (`<id>\t<name>` per line) in the engine's shape (see `Adapter::models`).
/// `gemini-4-neon-high  Gemini 4 Neon (High)` and its siblings become one `gemini-4-neon` with the
/// efforts it lists, lowest first. The first model listed is agy's default.
pub fn agy_model_list(out: &str) -> Vec<Value> {
    let mut rows: Vec<(String, String, Vec<String>)> = vec![];
    for line in out.lines() {
        let Some((id, name)) = line.split_once('\t') else {
            continue;
        };
        let (id, name) = (id.trim(), name.trim());
        if id.is_empty() || name.is_empty() {
            continue;
        }
        let eff = name
            .rsplit_once(" (")
            .and_then(|(base, tail)| {
                tail.strip_suffix(')')
                    .map(|t| (base, t.to_ascii_lowercase()))
            })
            .filter(|(_, e)| EFFORTS.contains(&e.as_str()) && id.ends_with(&format!("-{e}")));
        let (base_id, base_name, effort) = match eff {
            Some((base, e)) => (
                id[..id.len() - e.len() - 1].to_string(),
                base.to_string(),
                Some(e),
            ),
            None => (id.to_string(), name.to_string(), None),
        };
        let i = match rows.iter().position(|r| r.0 == base_id) {
            Some(i) => i,
            None => {
                rows.push((base_id, base_name, vec![]));
                rows.len() - 1
            }
        };
        if let Some(e) = effort
            && !rows[i].2.contains(&e)
        {
            rows[i].2.push(e);
        }
    }
    rows.into_iter()
        .enumerate()
        .map(|(n, (id, name, mut ef))| {
            ef.sort_by_key(|e| EFFORTS.iter().position(|x| x == e));
            let def = if ef.iter().any(|e| e == "high") {
                json!("high")
            } else {
                ef.last().map_or(Value::Null, |e| json!(e))
            };
            json!({
                "id": id,
                "name": name,
                "description": "",
                "efforts": ef,
                "defaultEffort": def,
                "fast": false,
                "more": false,
                "default": n == 0,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delegated_gemini_checks_the_host_before_prompting() {
        let adapter = AcpAdapter::new(AgyConfig::default());
        let mut spec = RunSpec {
            thread_id: "qa".into(), project_path: "/tmp".into(), prompt: "test".into(),
            session: None, model: Some("gemini-4-neon".into()), effort: None,
            options: Map::new(), access: Access::Supervised, parent_thread_id: None,
        };
        assert!(adapter.validate(&spec).is_ok());
        for scope in [json!({"denied":true}),json!({"agyBin":"/different"}),json!({})] {
            spec.options.insert(crate::adapter::HOST.into(),scope);
            assert!(adapter.validate(&spec).is_err());
        }
        spec.options.insert(crate::adapter::HOST.into(),json!({"agyBin":"agy"}));
        assert!(adapter.validate(&spec).is_ok());
        assert!(AcpAdapter::named("acp-other",AgyConfig::default()).validate(&spec).is_err());
        spec.access=Access::Full;
        assert!(adapter.validate(&spec).is_err());
        spec.access=Access::Supervised;
        spec.model=Some("claude-opus-5-5".into());
        assert!(adapter.validate(&spec).is_err());
    }

    #[test]
    fn a_relay_route_runs_at_full_access_but_not_read_only() {
        // 19 Dec: Full-access Antigravity and Grok threads were refused their tools.
        let adapter = AcpAdapter::new(AgyConfig {
            bin: std::env::current_exe().unwrap(),
            ..AgyConfig::default()
        });
        let route = adapter.orchestration_route().unwrap();
        let mut spec = RunSpec {
            thread_id: "qa".into(), project_path: "/tmp".into(), prompt: "test".into(),
            session: None, model: Some("gemini-4-neon".into()), effort: None,
            options: Map::new(), access: Access::Full, parent_thread_id: None,
        };
        spec.options.insert(crate::adapter::HOST.into(),
            json!({"profile":"agy","route":route,"relay":{"grant":"g","instructions":"i"}}));
        assert!(adapter.validate(&spec).is_ok());
        spec.access = Access::Supervised;
        assert!(adapter.validate(&spec).is_ok());
        spec.access = Access::ReadOnly;
        let e = adapter.validate(&spec).unwrap_err().to_string();
        assert!(e.contains("read-only"), "{e}");
    }

    use std::sync::Mutex as M;

    const FIX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/agy/1.5.28");
    const SID: &str = "d8e62d28-9b52-45f5-acfd-ec168d01e808";

    fn lines(name: &str) -> Vec<Value> {
        std::fs::read_to_string(format!("{FIX}/{name}.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    #[test]
    fn task_steps_and_results() {
        let p = bare();
        let update = |u: Value| on_line(&p, &json!({"method":"session/update",
            "params":{"sessionId":SID,"update":u}})).1;
        let start = update(json!({"sessionUpdate":"tool_call","title":"Run update_steps",
            "kind":"other","toolCallId":"a","rawInput":{"steps":[{"title":"One","status":"done"}]}}));
        assert_eq!(start[0]["tasks"][0]["status"], "completed");
        let next = update(json!({"sessionUpdate":"tool_call_update","toolCallId":"a",
            "rawInput":{"steps":[{"title":"Two","status":"in_progress"}]}}));
        assert_eq!(next[0]["tasks"][0]["status"], "running");
        assert_eq!(next[0]["toolId"], "a");
        let end = update(json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed"}));
        assert_eq!(end.len(), 1);
        assert_eq!(end[0]["kind"], "tool_result");
        let plan = update(json!({"sessionUpdate":"plan","entries":[{"content":"Three","status":"pending"}]}));
        assert_eq!(plan[0]["tasks"][0]["text"], "Three");
        update(json!({"sessionUpdate":"tool_call","toolCallId":"b","kind":"edit",
            "content":[{"type":"diff","oldText":"a","newText":"b"}]}));
        let edit = update(json!({"sessionUpdate":"tool_call_update","toolCallId":"b","status":"completed"}));
        assert_eq!(edit[0]["text"], "- a\n+ b");
        assert_eq!(display_output(&json!({"rawOutput":{"stdout":"a","stderr":"b"}})), "a\nb");
        assert_eq!(display_output(&json!({"rawOutput":{"secret":"hidden"}})), "");
    }

    /// A proc with no child: writes go nowhere (stdin None), so only events are checked. One
    /// prompt is in flight with id 1.
    fn bare() -> Proc {
        let mut st = ProcState {
            turn: true,
            ready: true,
            session: Some(SID.into()),
            ..ProcState::default()
        };
        st.calls.insert(1, Call::Prompt);
        st.next_id = 1;
        Proc {
            pid: 0,
            full: false,
            child: M::new(None),
            stdin: M::new(None),
            st: M::new(st),
            stderr: M::new(VecDeque::new()),
            exited: Flag::default(),
            guard_dir: None,
        }
    }

    #[test]
    fn amp_reports_model_rejections_without_replaying_the_prompt() {
        for (model, message, hint) in [
            ("vendor/a", "The --model flag is not enabled for your account.", true),
            ("vendor/a", "Failed to create thread-actors thread: 400 invalid_union", true),
            ("default", "Failed to create thread-actors thread: 400 invalid_union", false),
            ("vendor/a", "Network unavailable", false),
        ] {
            let p = bare();
            {
                let mut st = lock(&p.st);
                st.profile = AcpProfile::Amp;
                st.requested_model = Some(model.into());
            }
            let (_, events) = on_line(
                &p,
                &json!({"id":1,"error":{"code":-32603,"message":message}}),
            );
            let result = events.last().unwrap();
            assert_eq!(result["ok"], false);
            if hint {
                assert!(result["error"].as_str().unwrap().contains("Choose default"));
            } else {
                assert_eq!(result["error"], message);
            }
            let st = lock(&p.st);
            assert!(!st.turn && st.steps.is_empty() && st.calls.is_empty());
        }
    }

    #[test]
    fn grok_stops_if_the_agent_confirms_a_different_model() {
        let p = bare();
        {
            let mut st = lock(&p.st);
            st.profile = AcpProfile::Grok;
            st.calls
                .insert(2, Call::Config("model".into(), "grok-4.6".into()));
        }
        let (_, events) = on_line(
            &p,
            &json!({"id":2,"result":{"configOptions":[
                {"id":"model","currentValue":"grok-4.7"}
            ]}}),
        );
        let result = events.last().unwrap();
        assert_eq!(result["ok"], false);
        assert!(
            result
                .to_string()
                .contains("did not confirm model grok-4.6")
        );
        assert!(!lock(&p.st).turn);
    }

    #[test]
    fn muse_requires_explicit_mode_confirmation_before_each_prompt() {
        let p = bare();
        {
            let mut st = lock(&p.st);
            st.profile = AcpProfile::Muse;
            st.cur_mode = Some("promptUnmatched".into());
            st.plan(Turn::default());
            let (_, params, call) = st.steps.pop_front().unwrap();
            assert_eq!(params["configId"], "mode");
            assert_eq!(params["value"], "promptUnmatched");
            st.calls.insert(2, call);
        }
        let (_, events) = on_line(&p, &json!({"id":2,"result":{}}));
        assert_eq!(events.last().unwrap()["ok"], false);
        assert!(lock(&p.st).steps.is_empty());
    }

    #[test]
    fn muse_pairs_only_current_tool_input_and_offers_single_use() {
        let p = bare();
        {
            let mut st = lock(&p.st);
            st.profile = AcpProfile::Muse;
            st.cur_mode = Some("promptUnmatched".into());
        }
        let ask = |id| {
            on_line(
                &p,
                &json!({"id":id,"method":"session/request_permission","params":{
            "sessionId":SID,"toolCall":{"toolCallId":"t"},"options":[
                {"kind":"allow_always","optionId":"always"},{"kind":"allow_once","optionId":"once"},
                {"kind":"reject_once","optionId":"deny"}]}}),
            )
            .1
        };
        assert!(ask(2).is_empty());
        let tool = |sid| {
            on_line(
                &p,
                &json!({"method":"session/update","params":{"sessionId":sid,
            "update":{"sessionUpdate":"tool_call","toolCallId":"t","rawInput":{"command":"printf test"}}}}),
            )
        };
        tool("other");
        assert!(ask(3).is_empty());
        tool(SID);
        let events = ask(4);
        let payload = &events.last().unwrap()["payload"];
        assert_eq!(payload["command"], "printf test");
        assert_eq!(payload["onceOnly"], true);
        assert_eq!(lock(&p.st).asks.values().next().unwrap().options.len(), 2);
        assert!(ask(5).is_empty());
    }

    #[test]
    fn rpc_errors_keep_the_real_reason_from_data() {
        // Grok Build, 19 Dec: the user only ever saw "Internal error".
        let grok = json!({"code":-32603,"message":"Internal error","data":{"message":"API error (status 402 Payment Required): Grok Build usage balance exhausted","http_status":402}});
        let text = rpc_error_text(&grok).unwrap();
        assert!(text.starts_with("API error (status 402") && !text.contains("Internal"));
        assert_eq!(crate::health::classify_text(&text), "budget");
        assert_eq!(rpc_error_text(&json!({"message":"Unauthorized: run agy login"})).unwrap(), "Unauthorized: run agy login");
        assert_eq!(rpc_error_text(&json!({"message":"Bad model","data":"no such id"})).unwrap(), "Bad model: no such id");
        assert_eq!(rpc_error_text(&json!({"message":"Internal error"})).unwrap(), "Internal error");
        assert!(rpc_error_text(&json!({})).is_none());
    }

    #[test]
    fn opencode_limit_is_scoped_and_finishes_once() {
        let p = bare();
        let line = format!(
            r#"timestamp=now level=ERROR run=abc message="stream error" providerID=opencode modelID=big-pickle session.id={SID} small=false agent=build mode=primary error.error="AI_APICallError: Free usage limit reached. PRIVATE""#
        );
        assert!(opencode_limit(&p, &line).is_none());
        lock(&p.st).profile = AcpProfile::OpenCode;
        for unrelated in [
            line.replace(SID, "other"),
            line.replace("small=false", "small=true"),
            line.replace("Free usage limit reached.", "Retry later."),
        ] {
            assert!(opencode_limit(&p, &unrelated).is_none());
        }
        let (_, events) = opencode_limit(&p, &line).unwrap();
        assert_eq!(events.last().unwrap()["errorInfo"]["kind"], "usage_limit");
        assert!(!format!("{events:?}").contains("PRIVATE"));
        assert!(opencode_limit(&p, &line).is_none());
        assert!(
            on_line(&p, &json!({"id":1,"result":{"stopReason":"cancelled"}}))
                .1
                .is_empty()
        );
    }

    #[test]
    fn notices_are_separate_from_streaming_replies() {
        let p = bare();
        let update = |u: Value| {
            on_line(
                &p,
                &json!({"method":"session/update",
            "params":{"sessionId":SID,"update":u}}),
            )
            .1
        };
        update(json!({"sessionUpdate":"agent_message_chunk","content":{"text":"hello"}}));
        lock(&p.st).named_profile = true;
        assert_eq!(
            update(json!({"sessionUpdate":"session_info_update","title":"Fix test"})),
            vec![json!({"kind":"session_title","title":"Fix test"})]
        );
        let events = update(
            json!({"sessionUpdate":"notice","title":"skill discovery warning",
            "message":"unavailable","severity":"warning"}),
        );
        assert_eq!(
            events,
            vec![json!({"kind":"notice","title":"skill discovery warning",
            "message":"unavailable","severity":"warning"})]
        );
        assert!(update(json!({"sessionUpdate":"notice"})).is_empty());
        assert_eq!(lock(&p.st).buf, "hello");
    }

    #[test]
    fn opencode_loop_guard_counts_distinct_replies_between_tools() {
        let p = bare();
        lock(&p.st).profile = AcpProfile::OpenCode;
        let update = |u: Value| {
            on_line(
                &p,
                &json!({"method":"session/update",
            "params":{"sessionId":SID,"update":u}}),
            )
            .1
        };
        let reply = |id: usize| {
            update(json!({"sessionUpdate":"agent_message_chunk",
            "messageId":id.to_string(),"content":{"type":"text","text":"ok"}}))
        };
        for i in 0..12 {
            reply(i / 3);
        }
        update(json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"read"}));
        for i in 4..8 {
            reply(i);
        }
        assert!(lock(&p.st).turn);
        let events = reply(8);
        let end = events.last().unwrap();
        assert_eq!(end["kind"], "finished");
        assert_eq!(end["ok"], false);
        assert!(end["error"].as_str().unwrap().contains("possible loop"));
        assert!(reply(9).is_empty());
        assert!(
            on_line(&p, &json!({"id":1,"result":{"stopReason":"cancelled"}}))
                .1
                .is_empty()
        );
    }

    #[test]
    fn opencode_rejects_missing_or_wrong_session() {
        for (call, result) in [
            (
                Call::Init,
                json!({"protocolVersion":1, "agentCapabilities":{}}),
            ),
            (
                Call::Open("session/load".into()),
                json!({"sessionId":"different"}),
            ),
            (Call::Open("session/new".into()), json!({})),
        ] {
            let p = bare();
            {
                let mut st = lock(&p.st);
                st.profile = AcpProfile::OpenCode;
                st.loading = true;
                st.calls.insert(1, call);
            }
            let (_, events) = on_line(&p, &json!({"id":1,"result":result}));
            assert_eq!(kinds(&events), ["finished"]);
            assert_eq!(events[0]["ok"], false);
            assert!(!lock(&p.st).turn);
        }
    }

    #[test]
    fn opencode_ignores_foreign_requests_and_text() {
        let p = bare();
        lock(&p.st).profile = AcpProfile::OpenCode;
        let (_, events) = on_line(
            &p,
            &json!({"method":"session/request_permission", "id":4,"params":{"sessionId":"other"}}),
        );
        assert!(events.is_empty());
        assert!(lock(&p.st).asks.is_empty());
        let (_, events) = on_line(
            &p,
            &json!({"method":"session/update","params":{"sessionId":"other",
            "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old"}}}}),
        );
        assert!(events.is_empty());
    }

    /// Replay a fixture; `{"fake": "result"}` is the prompt reply (id 1), other fake markers are
    /// skipped.
    fn replay(name: &str) -> (Vec<Value>, Proc) {
        let p = bare();
        let mut evs = vec![];
        for mut v in lines(name) {
            if v.get("fake").and_then(Value::as_str) == Some("result") {
                v["id"] = json!(1);
                v.as_object_mut().unwrap().remove("fake");
            } else if v.get("fake").is_some() {
                continue;
            }
            let events = logged(on_line(&p, &v).1);
            for req in events.iter().filter(|e| e["kind"] == "request") {
                let rid = req["id"].as_str().unwrap();
                assert_eq!(lock(&p.st).asks[rid].rpc_id, v["id"]);
            }
            evs.extend(events);
        }
        (evs, p)
    }

    fn kinds(evs: &[Value]) -> Vec<&str> {
        evs.iter().filter_map(|e| str_of(e, "kind")).collect()
    }

    /// The events the engine logs: `partial` ones only move the thread's live block.
    fn logged(evs: Vec<Value>) -> Vec<Value> {
        evs.into_iter().filter(|e| e["kind"] != "partial").collect()
    }

    /// Every chunk sends the thought or message so far as a `partial` event, growing, before the
    /// final event of that stretch; no `partial` comes after its final event.
    #[test]
    fn chunks_stream_as_partial_before_the_final_event() {
        let p = bare();
        let mut evs = vec![];
        for mut v in lines("acp_thinking") {
            if v.get("fake").and_then(Value::as_str) == Some("result") {
                v["id"] = json!(1);
                v.as_object_mut().unwrap().remove("fake");
            }
            evs.extend(on_line(&p, &v).1);
        }
        let k: Vec<&str> = kinds(&evs)
            .into_iter()
            .filter(|k| *k != "context")
            .collect();
        assert_eq!(
            k,
            [
                "partial",
                "partial",
                "partial",
                "partial",
                "thinking",
                "tool",
                "tool_result",
                "partial",
                "thinking",
                "partial",
                "text",
                "finished"
            ]
        );
        let parts: Vec<&Value> = evs.iter().filter(|e| e["kind"] == "partial").collect();
        for w in parts[..4].windows(2) {
            let (a, b) = (
                w[0]["text"].as_str().unwrap(),
                w[1]["text"].as_str().unwrap(),
            );
            assert!(b.starts_with(a) && b.len() > a.len(), "grows: {a:?} {b:?}");
        }
        assert!(parts[..5].iter().all(|e| e["block"] == "thinking"));
        assert_eq!(parts[5]["block"], "text");
        assert_eq!(parts[5]["text"], "None.");
        // the stretch's final event holds what the last partial showed, trimmed
        let th = evs.iter().find(|e| e["kind"] == "thinking").unwrap();
        assert_eq!(th["text"], parts[3]["text"].as_str().unwrap().trim());
    }

    #[test]
    fn ok_turn_is_context_text_then_finished() {
        let (evs, p) = replay("acp_ok");
        assert_eq!(kinds(&evs), ["context", "text", "finished"]);
        assert_eq!(evs[0]["used"], 31285);
        assert_eq!(evs[0]["window"], 1048576);
        assert_eq!(evs[1]["text"], "ok");
        let f = &evs[2];
        assert_eq!(f["ok"], true);
        assert_eq!(f["stop_reason"], "end_turn");
        assert_eq!(f["text"], "ok");
        assert_eq!(f["usage"]["input_tokens"], 31139);
        assert_eq!(f["usage"]["output_tokens"], 146);
        assert_eq!(f["usage"]["cache_read_input_tokens"], 0);
        assert!(!lock(&p.st).turn);
    }

    #[test]
    fn thought_chunks_are_one_thinking_event_per_stretch() {
        let (evs, _) = replay("acp_thinking");
        let k: Vec<&str> = kinds(&evs)
            .into_iter()
            .filter(|k| *k != "context")
            .collect();
        assert_eq!(
            k,
            [
                "thinking",
                "tool",
                "tool_result",
                "thinking",
                "text",
                "finished"
            ]
        );
        let th: Vec<&Value> = evs.iter().filter(|e| e["kind"] == "thinking").collect();
        // four chunks with a usage update among them: one block, trimmed
        let first = th[0]["text"].as_str().unwrap();
        assert!(first.starts_with("Evaluating primality"));
        assert!(first.contains("\n\nFactoring 391"));
        assert!(first.ends_with("Re-evaluating the run steps."));
        assert!(
            th[1]["text"]
                .as_str()
                .unwrap()
                .starts_with("Initial assumption")
        );
        assert_eq!(
            evs.iter().find(|e| e["kind"] == "text").unwrap()["text"],
            "None."
        );
    }

    #[test]
    fn a_thought_closes_at_turn_end_and_a_message_closes_on_a_thought() {
        let p = bare();
        let upd = |u: Value| {
            json!({"jsonrpc": "2.0", "method": "session/update",
                   "params": {"sessionId": SID, "update": u}})
        };
        let mut evs = vec![];
        for v in [
            upd(
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1",
                       "content": {"type": "text", "text": "hi"}}),
            ),
            upd(json!({"sessionUpdate": "agent_thought_chunk",
                       "content": {"type": "text", "text": "  hmm "}})),
            upd(json!({"sessionUpdate": "agent_thought_chunk",
                       "content": {"type": "text", "text": " "}})),
            json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
        ] {
            evs.extend(logged(on_line(&p, &v).1));
        }
        assert_eq!(kinds(&evs), ["text", "thinking", "finished"]);
        assert_eq!(evs[1]["text"], "hmm");
        assert_eq!(evs[2]["text"], "hi");
    }

    /// fx's skipped-skill warning (its own message, before the reply) becomes one notice; the
    /// reply stays the turn's text. The same text from another profile, or a reply that only
    /// mentions it, is left alone.
    #[test]
    fn fx_skill_warning_is_a_notice_not_the_reply() {
        let warn = "skill discovery warning: candidate \"/x/skills/demo\" was skipped because its metadata is invalid (malformed_quote); relaunch with FX_TRACE=1 to write a trace log";
        let run = |profile: AcpProfile, first: &str| {
            let p = bare();
            lock(&p.st).profile = profile;
            let upd = |id: &str, t: &str| {
                json!({"jsonrpc": "2.0", "method": "session/update",
                       "params": {"sessionId": SID, "update": {"sessionUpdate": "agent_message_chunk",
                           "messageId": id, "content": {"type": "text", "text": t}}}})
            };
            let mut all = vec![];
            for v in [
                upd("w1", first),
                upd("w1", "\n\n[context] skill descriptions shortened: 450; source=compiled default\n"),
                upd("r1", "\nok"),
                json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
            ] {
                all.extend(on_line(&p, &v).1);
            }
            all
        };
        let all = run(AcpProfile::Fx, warn);
        assert!(all.iter().all(|e| !e.to_string().contains("skill discovery warning: candidate")
            || e["kind"] == "notice"), "{all:?}");
        let evs = logged(all);
        assert_eq!(kinds(&evs), ["notice", "text", "finished"]);
        assert_eq!(evs[0]["severity"], "warning");
        assert!(str_of(&evs[0], "message").unwrap().starts_with("candidate \"/x/skills/demo\""));
        assert!(str_of(&evs[0], "message").unwrap().ends_with("source=compiled default"));
        assert_eq!(evs[1]["text"], "ok");

        let other = logged(run(AcpProfile::Antigravity, warn));
        assert_eq!(kinds(&other), ["text", "text", "finished"]);
        let mention = logged(run(AcpProfile::Fx, "The skill discovery warning: candidate line is noise."));
        assert_eq!(kinds(&mention), ["text", "text", "finished"]);
    }

    #[test]
    fn approval_is_a_permission_request_then_tool_result() {
        let (evs, _) = replay("acp_approval");
        assert_eq!(
            kinds(&evs),
            [
                "context",
                "tool",
                "request",
                "tool_result",
                "context",
                "text",
                "request_closed",
                "finished"
            ]
        );
        let tool = &evs[1];
        assert_eq!(tool["name"], "Bash");
        assert_eq!(tool["command"], "echo hi > probe.txt");
        assert_eq!(tool["id"], "call_2535218187725144348");
        let req = &evs[2];
        let rid = req["id"].as_str().unwrap();
        let nonce = rid.strip_prefix("agy_").unwrap();
        assert_eq!(uuid::Uuid::parse_str(nonce).unwrap().get_version_num(), 4);
        assert_eq!(req["type"], "permission");
        assert_eq!(req["summary"], "Run: echo hi > probe.txt");
        assert_eq!(req["payload"]["command"], "echo hi > probe.txt");
        assert_eq!(req["payload"]["tool"], "run_command");
        assert_eq!(
            req["payload"]["input"]["CommandLine"],
            "echo hi > probe.txt"
        );
        let res = &evs[3];
        assert_eq!(res["error"], false);
        assert!(res["text"].as_str().unwrap().contains("exited with code 0"));
        assert_eq!(evs[5]["text"], "done");
        // the replay never answered: the turn's end closes the ask
        assert_eq!(evs[6]["id"], rid);
        assert_eq!(evs[7]["text"], "done");
        assert_eq!(evs[7]["usage"]["cache_read_input_tokens"], 29333);
    }

    #[test]
    fn reused_rpc_ids_only_identify_the_wire_reply() {
        for wire in [json!(1), json!("1"), json!(2)] {
            let (old, _, _) = request_event("agy", &json!({}), &wire);
            let (new, ask, event) = request_event("agy", &json!({}), &wire);
            assert_ne!(old, new);
            assert_eq!(event["id"], new);
            assert_eq!(ask.rpc_id, wire);
        }
    }

    fn permission(tc: Value, options: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
               "params": {"sessionId": SID, "toolCall": tc, "options": options}})
    }

    #[test]
    fn full_access_answers_allow_for_the_session_itself() {
        let ask = |opts: &[(&str, &str)]| Ask {
            rpc_id: json!(7),
            options: opts
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        };
        let line =
            full_access_answer(&ask(&[("allow", "allow_once"), ("deny", "reject_once")])).unwrap();
        assert_eq!(line["id"], 7);
        assert_eq!(line["result"]["outcome"]["optionId"], "allow");
        let line = full_access_answer(&ask(&[("once", "allow_once"), ("always", "allow_always")]))
            .unwrap();
        assert_eq!(line["result"]["outcome"]["optionId"], "always");
        let once =
            once_answer(&ask(&[("always", "allow_always"), ("once", "allow_once")])).unwrap();
        assert_eq!(once["result"]["outcome"]["optionId"], "once");
        assert!(once_answer(&ask(&[("always", "allow_always")])).is_none());
        assert!(once_answer(&ask(&[("a", "allow_once"), ("a", "reject_once")])).is_none());
        // nothing to allow with: the ask goes to the user
        assert!(full_access_answer(&ask(&[("deny", "reject_once")])).is_none());
        assert!(full_access_answer(&ask(&[])).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn full_access_allows_without_a_request() {
        use std::io::Read;
        use std::process::Stdio;
        let mut cat = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut p = bare();
        p.full = true;
        *lock(&p.stdin) = cat.stdin.take();
        let tc = json!({"toolCallId": "c1", "name": "search_web", "kind": "search",
                        "rawInput": {"query": "rust"}});
        let evs = logged(
            on_line(
                &p,
                &permission(
                    tc,
                    json!([
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "deny", "name": "Deny", "kind": "reject_once"}]),
                ),
            )
            .1,
        );
        assert_eq!(kinds(&evs), ["tool"]);
        assert_eq!(evs[0]["autoAllowed"], true);
        assert!(lock(&p.st).asks.is_empty());
        *lock(&p.stdin) = None;
        let mut sent = String::new();
        cat.stdout
            .take()
            .unwrap()
            .read_to_string(&mut sent)
            .unwrap();
        let _ = cat.wait();
        let v: Value = serde_json::from_str(sent.trim()).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["result"]["outcome"]["optionId"], "allow");
    }

    #[test]
    fn full_access_still_asks_when_the_answer_cannot_be_written() {
        let mut p = bare();
        p.full = true;
        let tc = json!({"toolCallId": "c1", "name": "search_web", "kind": "search",
                        "title": "\"rust\" on Web", "rawInput": {"query": "rust"}});
        let evs = logged(
            on_line(
                &p,
                &permission(
                    tc,
                    json!([
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"}]),
                ),
            )
            .1,
        );
        assert_eq!(kinds(&evs), ["tool", "request"]);
        assert!(evs[0].get("autoAllowed").is_none());
        assert_eq!(evs[1]["payload"]["tool"], "search_web");
        assert_eq!(evs[1]["payload"]["input"]["query"], "rust");
        let rid = evs[1]["id"].as_str().unwrap();
        assert_eq!(lock(&p.st).asks[rid].rpc_id, json!(7));
    }

    #[test]
    fn ask_input_falls_back_to_args_then_title() {
        let p = bare();
        let evs = logged(on_line(&p, &permission(
            json!({"toolCallId": "c2", "name": "view_file", "args": {"AbsolutePath": "/a"}}),
            json!([]))).1);
        assert_eq!(evs[1]["payload"]["input"]["AbsolutePath"], "/a");
        let evs = logged(
            on_line(
                &p,
                &permission(
                    json!({"toolCallId": "c3", "title": "Fetch page"}),
                    json!([]),
                ),
            )
            .1,
        );
        assert_eq!(evs[1]["payload"]["input"], "Fetch page");
        assert!(evs[1]["payload"].get("tool").is_none());
    }

    #[test]
    fn cancelled_turn_ends_interrupted_and_failed_tool_is_an_error() {
        let (evs, _) = replay("acp_interrupt");
        let res = evs.iter().find(|e| e["kind"] == "tool_result").unwrap();
        assert_eq!(res["error"], true);
        let f = evs.last().unwrap();
        assert_eq!(f["kind"], "finished");
        assert_eq!(f["ok"], false);
        assert_eq!(f["stopped"], true);
        assert_eq!(f["stop_reason"], "interrupted");
        // the ask the replay left open is closed with the turn
        let req = evs.iter().find(|e| e["kind"] == "request").unwrap();
        let rid = req["id"].as_str().unwrap();
        assert!(
            evs.iter()
                .any(|e| e["kind"] == "request_closed" && e["id"] == rid)
        );
    }

    #[test]
    fn prompt_error_has_an_error_kind_and_a_limit_reads_as_blocked() {
        let p = bare();
        let evs = on_line(
            &p,
            &json!({"jsonrpc": "2.0", "id": 1,
                    "error": {"code": -32603, "message": "Unauthorized: run agy login"}}),
        )
        .1;
        let f = evs.last().unwrap();
        assert_eq!(f["ok"], false);
        assert_eq!(f["stop_reason"], "error");
        assert_eq!(f["errorInfo"]["kind"], "auth");
        let p = bare();
        let evs = on_line(
            &p,
            &json!({"jsonrpc": "2.0", "id": 1,
                    "error": {"code": -32603, "message": "You have reached your usage limit"}}),
        )
        .1;
        assert_eq!(kinds(&evs), ["limit", "finished"]);
        assert_eq!(evs[0]["state"], "blocked");
        assert_eq!(evs[0]["verified"], false);
        assert_eq!(evs[1]["stop_reason"], "limit");
        assert_eq!(evs[1]["errorInfo"]["kind"], "usage_limit");
    }

    #[test]
    fn agy_terminal_not_found_banner_is_an_api_failure() {
        let banner = "⚠ NOT_FOUND (code 404): Requested entity was not found.";
        for (profile, text, reason, failed) in [
            (AcpProfile::Antigravity, banner, "end_turn", true),
            (
                AcpProfile::Antigravity,
                "⚠️ NOT_FOUND (code 404): Requested entity was not found.\n",
                "end_turn",
                true,
            ),
            (
                AcpProfile::Antigravity,
                "The warning says ⚠ NOT_FOUND (code 404): Requested entity was not found.",
                "end_turn",
                false,
            ),
            (AcpProfile::Antigravity, banner, "cancelled", false),
            (AcpProfile::OpenCode, banner, "end_turn", false),
        ] {
            let p = bare();
            lock(&p.st).profile = profile;
            for part in [
                text.chars().take(8).collect::<String>(),
                text.chars().skip(8).collect(),
            ] {
                on_line(
                    &p,
                    &json!({"method":"session/update","params":{"sessionId":SID,"update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":part}}}}),
                );
            }
            let events = on_line(&p, &json!({"id":1,"result":{"stopReason":reason}})).1;
            let finish = events.last().unwrap();
            if failed {
                assert_eq!(kinds(&events), ["finished"]);
                assert_eq!(finish["ok"], false);
                assert_eq!(finish["stop_reason"], "error");
                assert_eq!(finish["errorInfo"]["kind"], "api_error");
                assert_eq!(finish["errorInfo"]["status"], 404);
                assert_eq!(finish["errorInfo"]["retryable"], false);
            } else if reason == "cancelled" {
                assert_eq!(finish["stop_reason"], "interrupted");
            } else {
                assert_eq!(finish["text"], text);
                assert_eq!(finish["ok"], true);
            }
        }
    }

    #[test]
    fn agy_quota_banner_is_a_limit_even_with_a_successful_end_turn() {
        let banner = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 30h16m23s.";
        for (profile, text, reason, expected) in [
            (AcpProfile::Antigravity, banner, "end_turn", "limit"),
            (
                AcpProfile::Antigravity,
                "⚠️ Individual quota reached.",
                "end_turn",
                "limit",
            ),
            (
                AcpProfile::Antigravity,
                "The warning says ⚠ Individual quota reached.",
                "end_turn",
                "end_turn",
            ),
            (AcpProfile::Antigravity, banner, "cancelled", "interrupted"),
            (AcpProfile::OpenCode, banner, "end_turn", "end_turn"),
        ] {
            let p = bare();
            lock(&p.st).profile = profile;
            for part in [
                text.chars().take(5).collect::<String>(),
                text.chars().skip(5).collect(),
            ] {
                on_line(
                    &p,
                    &json!({"method":"session/update","params":{"sessionId":SID,"update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":part}}}}),
                );
            }
            let events = on_line(&p, &json!({"id":1,"result":{"stopReason":reason}})).1;
            let finish = events.last().unwrap();
            assert_eq!(finish["stop_reason"], expected);
            if expected == "limit" {
                assert_eq!(kinds(&events), ["limit", "finished"]);
                assert_eq!(finish["errorInfo"]["kind"], "usage_limit");
                assert_eq!(finish["error"], text);
                assert_eq!(finish["ok"], false);
                assert_eq!(events[0]["verified"], false);
            }
        }
    }

    #[test]
    fn chunks_of_one_message_join_and_a_new_message_flushes() {
        let p = bare();
        let chunk = |mid: &str, t: &str| {
            json!({"jsonrpc": "2.0", "method": "session/update",
                   "params": {"sessionId": SID, "update": {"sessionUpdate": "agent_message_chunk",
                              "content": {"type": "text", "text": t}, "messageId": mid}}})
        };
        let mut evs = vec![];
        for v in [chunk("m1", "Hel"), chunk("m1", "lo"), chunk("m2", "Bye")] {
            evs.extend(logged(on_line(&p, &v).1));
        }
        assert_eq!(kinds(&evs), ["text"]);
        assert_eq!(evs[0]["text"], "Hello");
        let evs = on_line(
            &p,
            &json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
        )
        .1;
        assert_eq!(kinds(&evs), ["text", "finished"]);
        assert_eq!(evs[1]["text"], "Bye");
    }

    #[test]
    fn answers_have_the_wire_shape() {
        let ask = Ask {
            rpc_id: json!("1"),
            options: vec![
                ("allow".into(), "allow_once".into()),
                ("always".into(), "allow_always".into()),
                ("deny".into(), "reject_once".into()),
            ],
        };
        let sel = |d: &Answer| answer_result(&ask, d)["outcome"]["optionId"].clone();
        assert_eq!(sel(&Answer::new(Decision::Accept)), "allow");
        assert_eq!(sel(&Answer::new(Decision::AcceptForSession)), "always");
        assert_eq!(sel(&Answer::new(Decision::Decline)), "deny");
        assert_eq!(sel(&Answer::option("deny")), "deny");
        assert_eq!(
            answer_result(&ask, &Answer::new(Decision::Cancel))["outcome"]["outcome"],
            "cancelled"
        );
        // no allow_always offered: accept for session falls back to allow once
        let once = Ask {
            rpc_id: json!("2"),
            options: vec![("allow".into(), "allow_once".into())],
        };
        assert_eq!(
            answer_result(&once, &Answer::new(Decision::AcceptForSession))["outcome"]["optionId"],
            "allow"
        );
    }

    #[test]
    fn model_ids_split_into_model_and_effort() {
        assert_eq!(
            split_model("gemini-4-neon-high", None),
            ("gemini-4-neon".into(), Some("high".into()))
        );
        assert_eq!(
            split_model("gemini-4-neon-xhigh", None),
            ("gemini-4-neon".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_model("gemini-4-neon-high", Some("low")),
            ("gemini-4-neon".into(), Some("low".into()))
        );
        assert_eq!(
            split_model("gemini-pro-orchestrator-neon", None),
            ("gemini-pro-orchestrator-neon".into(), None)
        );
        assert_eq!(
            split_model("claude-opus-5-5", Some("medium")),
            ("claude-opus-5-5".into(), Some("medium".into()))
        );
    }

    #[test]
    fn plan_sets_only_what_changed_then_prompts() {
        let mut st = ProcState {
            session: Some(SID.into()),
            cur_model: Some("gemini-4-neon".into()),
            cur_effort: Some("high".into()),
            cur_mode: Some("default".into()),
            ..ProcState::default()
        };
        st.plan(Turn {
            prompt: "hi".into(),
            model: Some("gemini-4-neon".into()),
            effort: Some("low".into()),
            mode: Some("accept-edits"),
        });
        let steps: Vec<(String, Value)> = st
            .steps
            .iter()
            .map(|(m, p, _)| (m.clone(), p.clone()))
            .collect();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].1["configId"], "thought_level");
        assert_eq!(steps[0].1["value"], "low");
        assert_eq!(steps[1].1["configId"], "mode");
        assert_eq!(steps[1].1["value"], "accept-edits");
        assert_eq!(steps[2].0, "session/prompt");
        assert_eq!(steps[2].1["prompt"][0]["text"], "hi");
    }

    #[test]
    fn model_change_reapplies_matching_effort_before_prompt() {
        let mut st = ProcState {
            profile: AcpProfile::Antigravity,
            session: Some(SID.into()),
            cur_model: Some("gemini-4-neon".into()),
            cur_effort: Some("low".into()),
            ..ProcState::default()
        };
        st.plan(Turn {
            model: Some("claude-sonnet-5-5-low".into()),
            ..Turn::default()
        });
        assert_eq!(st.steps[0].1["value"], "claude-sonnet-5-5");
        assert_eq!(st.steps[1].1["configId"], "thought_level");
        assert_eq!(st.steps[1].1["value"], "low");
        assert_eq!(st.steps[2].0, "session/prompt");
    }

    #[test]
    fn fx_switches_backend_before_model_and_reasserts_ask() {
        let mut st = ProcState {
            profile: AcpProfile::Fx,
            session: Some(SID.into()),
            ..ProcState::default()
        };
        st.take_config(&json!([
            {"id":"model","currentValue":"shared"},
            {"id":"provider","currentValue":"codex"},
            {"id":"mode","currentValue":"ask"}
        ]));
        assert_eq!(st.cur_model.as_deref(), Some("codex:shared"));
        st.plan(Turn {
            prompt: "hi".into(),
            model: Some("gateway:shared".into()),
            effort: None,
            mode: None,
        });
        assert_eq!(st.steps[0].1["value"], "gateway");
        assert_eq!(st.steps[1].1["value"], "shared");
        assert_eq!(st.steps[2].1["value"], "ask");
        assert_eq!(st.steps[3].0, "session/prompt");
        st.take_config(&json!([{"id":"model","currentValue":"shared"}]));
        assert!(st.cur_model.is_none() && st.cur_mode.is_none());
        assert!(fx_model("shared").is_none());
    }

    #[test]
    fn session_reply_reads_config_options() {
        let raw = std::fs::read_to_string(format!("{FIX}/session_new.json")).unwrap();
        let r: Value = serde_json::from_str(&raw).unwrap();
        let mut st = ProcState::default();
        st.take_config(&r["configOptions"]);
        assert_eq!(st.cur_model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(st.cur_effort.as_deref(), Some("high"));
        assert_eq!(st.cur_mode.as_deref(), Some("default"));
    }

    #[test]
    fn access_maps_to_modes() {
        assert_eq!(mode_for(Access::Supervised), Some("default"));
        assert_eq!(mode_for(Access::AcceptEdits), Some("accept-edits"));
        assert_eq!(mode_for(Access::Auto), Some("auto"));
        assert_eq!(mode_for(Access::Full), None);
    }

    #[test]
    fn model_list_folds_effort_variants() {
        let out = "Fetching available models...\n\
                   gemini-4-neon-high\tGemini 4 Neon (High)\n\
                   gemini-4-neon-low\tGemini 4 Neon (Low)\n\
                   gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n\
                   gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
                   claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)\n";
        let m = agy_model_list(out);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0]["id"], "gemini-4-neon");
        assert_eq!(m[0]["name"], "Gemini 4 Neon");
        assert_eq!(m[0]["efforts"], json!(["low", "high", "xhigh"]));
        assert_eq!(m[0]["defaultEffort"], "high");
        assert_eq!(m[0]["default"], true);
        assert_eq!(m[1]["id"], "gemini-pro-orchestrator");
        assert_eq!(m[1]["name"], "Orchestrator (Carbon)");
        assert_eq!(m[1]["efforts"], json!([]));
        assert_eq!(m[2]["id"], "claude-opus-5-5");
        assert_eq!(m[2]["defaultEffort"], "medium");
    }
}
