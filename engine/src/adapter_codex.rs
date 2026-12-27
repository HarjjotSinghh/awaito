//! The Codex adapter (docs/SPIKE-M2-CODEX.md): `codex app-server`, JSON-RPC 2.0 over stdio, one
//! JSON object per line.
//!
//! One `codex app-server` child per running thread. The child gets `initialize`, then the
//! `initialized` notification, then `thread/start` (a first turn) or `thread/resume` (a thread
//! whose child has exited), then `turn/start` with the prompt. Lines the adapter writes before the
//! `initialize` reply wait in an outbox.
//!
//! - Codex picks the session id: `thread/start` returns `thread.id`, sent on as the `session`
//!   event. The rollout file (`thread.path`) is the session file.
//! - A reader thread per child turns stdout lines into engine events: `item/completed`
//!   `agentMessage` to `text`, `reasoning` to `thinking` (its summary, asked for with `turn/start`
//!   `summary`), `item/started` `commandExecution` / `fileChange` to `tool`,
//!   approval and `requestUserInput` server requests to `request`, `serverRequest/resolved` to
//!   `request_closed`, `turn/completed` to `finished`. Other server requests get a JSON-RPC error.
//!   `item/agentMessage/delta` and the reasoning deltas (`item/reasoning/summaryTextDelta`,
//!   `item/reasoning/textDelta`) of the thread's own items become `partial` events (the item's
//!   text so far, shaped like its final event); `item/completed` still makes the final event.
//! - Usage limit: `error {codexErrorInfo: usageLimitExceeded}` (or a `turn/completed` that failed
//!   with it) becomes a blocked `limit` event with `info.reason: "usage_limit"`, and the turn ends
//!   `finished {stop_reason: "limit"}`, so the thread pauses until the window resets.
//! - Steer is `turn/steer`; soft interrupt is `turn/interrupt` (the child stays up); stop
//!   interrupts, closes stdin, waits the grace window, then kills the process group.
//! - `sessions()` reads the rollout files under `$CODEX_HOME/sessions` (default `~/.codex`), so
//!   threads started outside Awaito are listed read-only, like Claude's.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::adapter::{
    Adapter, AdapterError, Answer, Availability, Emit, Fork, ForkPoint, Interrupt, ModelCache,
    Respond, RunSpec, SessionInfo, Sessions, Steer, clip_tool_text, fork_cut, probe_json,
    tool_result_fields,
};
use crate::health;
use crate::store::realpath;
use crate::sync::{Flag, lock};
use crate::time::{iso, parse_iso};
use crate::types::{Access, Decision, InterruptLevel};

/// How to run `codex`. The binary path is a field so tests can point it at a fake.
#[derive(Debug, Clone)]
pub struct CodexConfig {
    /// The `codex` executable (a bare name is looked up on PATH).
    pub bin: PathBuf,
    /// Extra environment for every child.
    pub env: Vec<(String, String)>,
    /// Extra arguments after `app-server`.
    pub extra_args: Vec<String>,
    /// Seconds between closing stdin and killing the process group on stop.
    pub stop_grace: f64,
    /// Codex's home folder (rollout files live in `<dir>/sessions`). None reads `CODEX_HOME` from
    /// `env` or the process, then falls back to `~/.codex`.
    pub codex_home: Option<PathBuf>,
    /// `turn/start` `summary`: the reasoning summary codex writes into `reasoning` items, which
    /// become `thinking` events. Codex sends them empty unless a summary is asked for (0.173), and
    /// with "auto" gpt-6.2-sol still sends `summary: []` for short reasoning, so the default is
    /// "detailed". None leaves codex's own setting.
    pub reasoning_summary: Option<String>,
    /// The desktop's `compaction.json`: `{<adapter name>: {autoCompactWindow: tokens}}` passes
    /// `-c model_auto_compact_token_limit=<tokens>` to each new turn process. None leaves codex's
    /// own default.
    pub compaction_file: Option<PathBuf>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        CodexConfig {
            bin: "codex".into(),
            env: vec![],
            extra_args: vec![],
            stop_grace: 5.0,
            codex_home: None,
            reasoning_summary: Some("detailed".into()),
            compaction_file: None,
        }
    }
}

/// The models `model/list` returned for a ChatGPT plan on 0.172.0 (the picker's list; Codex
/// itself refuses one the plan does not allow, and the turn fails with its message).
pub const MODELS: [&str; 10] = [
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.1-terra",
    "gpt-6.1-sol",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
];

/// Reasoning efforts on 0.172.0.
pub const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];

/// `thread/start` sandbox and approval policy for an access ceiling. Approvals always go to the
/// user (`approvalsReviewer: "user"`), never to Codex's own reviewer.
pub fn policy_for(access: Access) -> (&'static str, &'static str) {
    match access {
        Access::ReadOnly => ("read-only", "never"),
        Access::Supervised => ("workspace-write", "untrusted"),
        Access::AcceptEdits | Access::Auto => ("workspace-write", "on-request"),
        Access::Full => ("danger-full-access", "never"),
    }
}

/// `turn/start` overrides for an access ceiling, the same policy as `policy_for` in the turn's own
/// shapes. Codex keeps them for the turns after it too.
pub fn turn_policy_for(access: Access) -> (Value, &'static str) {
    let (sandbox, approval) = policy_for(access);
    let kind = match sandbox {
        "read-only" => "readOnly",
        "danger-full-access" => "dangerFullAccess",
        _ => "workspaceWrite",
    };
    (json!({"type": kind}), approval)
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `codexErrorInfo` is a bare string (`"usageLimitExceeded"`) or a one-key object
/// (`{"httpConnectionFailed": {...}}`). Its name either way.
fn error_kind(err: &Value) -> Option<String> {
    match err.get("codexErrorInfo")? {
        Value::String(s) => Some(s.clone()),
        Value::Object(m) => m.keys().next().cloned(),
        _ => None,
    }
}

/// The auto-compact limit saved for adapter `name` in `file`, 100,000 to 1,000,000 tokens.
fn auto_compact_limit(file: Option<&std::path::Path>, name: &str) -> Option<u64> {
    let saved: Value = serde_json::from_slice(&std::fs::read(file?).ok()?).ok()?;
    saved
        .get(name)?
        .get("autoCompactWindow")?
        .as_u64()
        .filter(|w| (100_000..=1_000_000).contains(w))
}

/// A `contextCompaction` item, from `item/started` or `item/completed`: reported once per item id.
/// Codex 0.173 sends `item/started`, then the `tokenUsage` with the size after, then
/// `item/completed`, so the compaction must start on whichever notice comes first.
/// A finished `reasoning` item as one `thinking` event: its summary parts joined with blank lines,
/// else its raw content. Empty (no summary asked for, or encrypted only): nothing.
fn reasoning_event(item: &Value) -> Option<Value> {
    if str_of(item, "type") != Some("reasoning") {
        return None;
    }
    let join = |key: &str| {
        let parts: Vec<&str> = item
            .get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).collect())
            .unwrap_or_default();
        let t = parts
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        (!t.is_empty()).then_some(t)
    };
    let text = join("summary").or_else(|| join("content"))?;
    Some(json!({"kind": "thinking", "text": text}))
}

fn codex_compaction_item(st: &mut ProcState, item: &Value) -> Option<Value> {
    if str_of(item, "type") != Some("contextCompaction") {
        return None;
    }
    if let Some(id) = str_of(item, "id") {
        if st.compact_item.as_deref() == Some(id) {
            return None;
        }
        st.compact_item = Some(id.to_string());
    }
    codex_compacted(st)
}

/// Codex compacted the thread: a running compaction with the size before; the next `tokenUsage`
/// ends it with the size after. Repeated notices for one compaction add nothing.
fn codex_compacted(st: &mut ProcState) -> Option<Value> {
    if st.compacting {
        return None;
    }
    st.compacting = true;
    let trigger = if std::mem::take(&mut st.manual_compact) {
        "manual"
    } else {
        "auto"
    };
    let mut ev = json!({"kind": "compaction", "state": "running", "trigger": trigger});
    if st.ctx_used > 0 {
        ev["before"] = json!(st.ctx_used);
    }
    Some(ev)
}

/// The HTTP status inside `codexErrorInfo` (`{"responseStreamDisconnected": {"httpStatusCode":
/// 502}}`), when there is one.
fn http_status(err: &Value) -> Option<u64> {
    err.get("codexErrorInfo")?
        .as_object()?
        .values()
        .find_map(|v| v.get("httpStatusCode").and_then(Value::as_u64))
}

/// A window's scope name from its length: `five_hour`, `seven_day`, else `<n>m`.
fn scope_for(mins: Option<i64>) -> String {
    match mins {
        Some(300) => "five_hour".into(),
        Some(10080) => "seven_day".into(),
        Some(n) => format!("{n}m"),
        None => "unknown".into(),
    }
}

/// The windows of an `account/rateLimits/updated` payload, primary first.
fn windows(limits: &Value) -> Vec<(String, f64, Option<f64>)> {
    ["primary", "secondary"]
        .iter()
        .filter_map(|k| limits.get(*k).filter(|w| w.is_object()))
        .map(|w| {
            let mins = w.get("windowDurationMins").and_then(Value::as_i64);
            let used = w.get("usedPercent").and_then(Value::as_f64).unwrap_or(0.0);
            let reset = w.get("resetsAt").and_then(Value::as_f64);
            (scope_for(mins), used, reset)
        })
        .collect()
}

/// The blocked `limit` event for a usage-limit error. `scope` and `reset_at` come from the window
/// that is full (else the fullest one) of the last rate limits Codex reported.
pub fn usage_limit_event(limits: &Value, message: &str) -> Value {
    let ws = windows(limits);
    let full = ws
        .iter()
        .filter(|w| w.1 >= 100.0)
        .max_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
        .or_else(|| {
            ws.iter()
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        });
    let (scope, reset) = full
        .map(|w| (w.0.clone(), w.2))
        .unwrap_or_else(|| ("unknown".into(), None));
    let mut info = json!({"reason": "usage_limit", "message": message});
    if let Some(t) = limits.get("rateLimitReachedType").filter(|t| !t.is_null()) {
        info["type"] = t.clone();
    }
    json!({
        "kind": "limit",
        "scope": scope,
        "reset_at": reset.map(iso),
        "verified": reset.is_some(),
        "source": "structured",
        "state": "blocked",
        "info": info,
    })
}

/// What an open server request asked, kept until it is answered or resolved.
#[derive(Debug, Clone)]
struct Ask {
    /// The JSON-RPC id, echoed back in the answer (a number or a string).
    rpc_id: Value,
    stavell_once: bool,
    question: bool,
    /// `requestUserInput`: the question ids, in order.
    qids: Vec<String>,
}

/// What a JSON-RPC request of ours is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Init,
    Account,
    Thread,
    Turn,
    Other,
}

#[derive(Default)]
struct ProcState {
    // A workspace read denial can persist for the lifetime of this app-server.
    // Reopen only this thread on its next send. Never replay a failed turn here.
    reopen_workspace: bool,
    children: HashMap<String, ChildRun>,
    viewing: HashSet<String>,
    had_servers: bool,
    expected_account: Option<String>,
    stavell_bound: bool,
    stavell_items: HashMap<String, String>,
    /// `initialize` answered: lines are written at once instead of queued.
    ready: bool,
    outbox: Vec<String>,
    next_id: u64,
    calls: HashMap<u64, Call>,
    /// `thread/start` or `thread/resume`, written once `initialize` is answered.
    opener: Option<(String, Value)>,
    /// Codex's thread id (the session id) once known.
    thread: Option<String>,
    /// The prompt (and model, effort) for the turn to start once the thread is open.
    queued: Option<(String, Option<String>, Option<String>)>,
    turn_id: Option<String>,
    /// A turn is in flight.
    turn: bool,
    emit: Option<Emit>,
    stopping: bool,
    interrupting: bool,
    /// A usage-limit error was seen this turn.
    blocked: bool,
    limit_told: bool,
    /// Open server requests by the request id the engine sees.
    asks: HashMap<String, Ask>,
    /// The last final-answer (else commentary) text of this turn.
    text: Option<String>,
    usage: Option<Value>,
    error: Option<String>,
    /// The `codexErrorInfo` name and HTTP status of this turn's last final error.
    error_code: Option<String>,
    error_status: Option<u64>,
    /// The context in use from the last `tokenUsage` (`last.totalTokens`), and a compaction whose
    /// size after is the next `tokenUsage` (codex's notification has no counts).
    ctx_used: u64,
    /// The `modelContextWindow` of that `tokenUsage`, so a window change alone still reports.
    ctx_window: Option<u64>,
    compacting: bool,
    /// A `/compact` the user sent: the next compaction is manual.
    manual_compact: bool,
    /// The `contextCompaction` item already reported: codex sends it as `item/started` and again
    /// as `item/completed`, with the `tokenUsage` for the size after in between.
    compact_item: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    access: Access,
    /// Only the desktop may opt in to proposed plans, independently of task lists.
    plan_first: Option<bool>,
    /// The model time of this turn: codex reports none, so the turn's clock runs while no tool
    /// item and no ask is open.
    clock: ModelClock,
    /// `total.totalTokens` of the last `tokenUsage` counted: codex can repeat a notification
    /// (a rate-limit update resends it), and a repeat has the same total.
    seen_total: Option<u64>,
    /// The agent message or reasoning item being streamed, for `partial` events.
    partial: Option<Streamed>,
}

/// An item streamed by deltas: an `agentMessage` (its text in `content[0]`) or a `reasoning` item
/// (summary parts by `summaryIndex`, raw content parts by `contentIndex`).
struct Streamed {
    item: String,
    kind: &'static str,
    summary: Vec<String>,
    content: Vec<String>,
}

impl Streamed {
    /// The text so far, as the final event will have it: a message as is; reasoning as its
    /// summary parts joined with blank lines, else its content parts.
    fn text(&self) -> String {
        if self.kind == "text" {
            return self.content.concat();
        }
        let join = |parts: &[String]| {
            parts
                .iter()
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let s = join(&self.summary);
        if s.is_empty() { join(&self.content) } else { s }
    }
}

/// A delta notification of the thread's own item: append it to the streamed item (a new item id
/// starts over) and return the `partial` event for the text so far. `summary`: a summary part
/// (else a content part); `idx`: the part index.
fn stream_delta(
    st: &mut ProcState,
    params: &Value,
    kind: &'static str,
    summary: bool,
    idx: usize,
) -> Option<Value> {
    let item = str_of(params, "itemId")?;
    // another codex thread's item (a subagent's): never the main thread's block
    if let (Some(t), Some(mine)) = (str_of(params, "threadId"), st.thread.as_deref())
        && t != mine
    {
        return None;
    }
    let fresh = st
        .partial
        .as_ref()
        .is_none_or(|p| p.item != item || p.kind != kind);
    if fresh {
        st.partial = Some(Streamed {
            item: item.to_string(),
            kind,
            summary: vec![],
            content: vec![],
        });
    }
    let p = st.partial.as_mut()?;
    let parts = if summary {
        &mut p.summary
    } else {
        &mut p.content
    };
    let idx = idx.min(64); // a sane bound on the part list
    if parts.len() <= idx {
        parts.resize(idx + 1, String::new());
    }
    parts[idx].push_str(str_of(params, "delta").unwrap_or(""));
    let text = p.text();
    (!text.trim().is_empty()).then(|| json!({"kind": "partial", "block": kind, "text": text}))
}

/// Codex item types that run a tool: the model waits while one is open.
const TOOL_ITEMS: [&str; 7] = [
    "imageView",
    "commandExecution",
    "fileChange",
    "mcpToolCall",
    "webSearch",
    "dynamicToolCall",
    "collabAgentToolCall",
];

/// Time the turn spends on the model: wall time from `turn/started` with tool runs and open asks
/// left out. It includes network time, as Claude's `duration_api_ms` does.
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
    /// The model time so far; the clock stops.
    fn stop(&mut self) -> u64 {
        if let Some(t) = self.since.take() {
            self.ms += t.elapsed().as_millis() as u64;
        }
        self.waits.clear();
        std::mem::take(&mut self.ms)
    }
}

impl ProcState {
    fn rpc(&mut self, method: &str, params: Value, call: Call) -> String {
        self.next_id += 1;
        self.calls.insert(self.next_id, call);
        json!({"id": self.next_id, "method": method, "params": params}).to_string()
    }

    /// Per-turn state back to idle; the `finished` event for `status`.
    fn finished(&mut self, status: &str, err: Option<&Value>) -> Value {
        let mut ev = json!({"kind": "finished"});
        let ms = self.clock.stop();
        if let Some(u) = &self.usage {
            ev["usage"] = u.clone();
            if ms > 0 {
                ev["usage"]["api_ms"] = json!(ms);
            }
        }
        let blocked = self.blocked || err.and_then(error_kind).as_deref() == Some(USAGE_LIMIT);
        match status {
            "completed" => {
                ev["ok"] = json!(true);
                ev["stop_reason"] = json!("end_turn");
                if let Some(t) = &self.text {
                    ev["text"] = json!(t);
                }
            }
            "interrupted" => {
                ev["ok"] = json!(false);
                ev["stopped"] = json!(true);
                ev["stop_reason"] = json!(if self.stopping {
                    "stopped"
                } else {
                    "interrupted"
                });
            }
            _ => {
                let msg = err
                    .and_then(|e| str_of(e, "message"))
                    .map(String::from)
                    .or_else(|| self.error.clone())
                    .unwrap_or_else(|| format!("codex turn ended {status}"));
                let lower = msg.to_ascii_lowercase();
                self.reopen_workspace = lower.contains("failed to load workspace requirements")
                    && (lower.contains("permission denied")
                        || lower.contains("operation not permitted"));
                let code = err.and_then(error_kind).or_else(|| self.error_code.clone());
                ev["errorInfo"] = health::error_info(&health::Failure {
                    code: code.as_deref(),
                    status: err.and_then(http_status).or(self.error_status),
                    message: &msg,
                    blocked,
                    exited: false,
                });
                ev["ok"] = json!(false);
                ev["error"] = json!(msg);
                ev["stop_reason"] = json!(if blocked { "limit" } else { "error" });
            }
        }
        let mut open: Vec<&String> = self.asks.keys().collect();
        open.sort();
        ev["open_requests"] = json!(open);
        ev["background_pending"] = json!(false);
        self.turn = false;
        self.turn_id = None;
        self.interrupting = false;
        self.blocked = false;
        self.limit_told = false;
        self.text = None;
        self.usage = None;
        self.error = None;
        self.error_code = None;
        self.error_status = None;
        ev
    }
}

const USAGE_LIMIT: &str = "usageLimitExceeded";

/// One running `codex app-server` child.
struct Proc {
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: u32,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    st: Mutex<ProcState>,
    stderr: Mutex<VecDeque<String>>,
    exited: Flag,
    first_turn: Flag,
    /// `CodexConfig.reasoning_summary`, sent with every `turn/start`.
    summary: Option<String>,
}

impl Proc {
    /// Write one line. The caller holds `st` when order matters (lock order: `st`, then `stdin`).
    fn write(&self, line: &str) -> Result<(), AdapterError> {
        let mut g = lock(&self.stdin);
        let Some(w) = g.as_mut() else {
            return Err(AdapterError::failed("codex's stdin is closed"));
        };
        let res = w
            .write_all(line.as_bytes())
            .and_then(|_| w.write_all(b"\n"))
            .and_then(|_| w.flush());
        res.map_err(|e| AdapterError::failed(format!("cannot write to codex: {e}")))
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

    fn start_turn(
        &self,
        st: &mut ProcState,
        prompt: &str,
        model: Option<String>,
        effort: Option<String>,
        access: Option<Access>,
    ) -> Result<(), AdapterError> {
        let Some(tid) = st.thread.clone() else {
            st.queued = Some((prompt.to_string(), model, effort));
            return Ok(());
        };
        // `/compact` is the user's "compact now": codex runs it as a turn of its own
        // (`turn/started`, the `contextCompaction` item, `turn/completed`; live on codex 0.173)
        if prompt.trim() == "/compact" {
            st.manual_compact = true;
            let line = st.rpc("thread/compact/start", json!({"threadId": tid}), Call::Turn);
            return self.send(st, line);
        }
        let mut params = json!({"threadId": tid, "input": [{"type": "text", "text": prompt}]});
        if let Some(m) = &model {
            params["model"] = json!(m);
            st.model = Some(m.clone());
        }
        if let Some(e) = &effort {
            params["effort"] = json!(e);
            st.effort = Some(e.clone());
        }
        if let Some(sum) = self.summary.as_deref().filter(|s| !s.is_empty()) {
            params["summary"] = json!(sum);
        }
        if let Some(a) = access {
            let (sandbox, approval) = turn_policy_for(a);
            params["sandboxPolicy"] = sandbox;
            params["approvalPolicy"] = json!(approval);
        }
        if let Some(plan) = st.plan_first {
            if plan && st.access != Access::ReadOnly {
                return Err(AdapterError::failed("Plan first requires read-only access"));
            }
            let model = st.model.as_deref().filter(|m| !m.is_empty())
                .ok_or_else(|| AdapterError::failed("Choose a Codex model to review a plan"))?;
            params["collaborationMode"] = json!({
                "mode": if plan { "plan" } else { "default" },
                "settings": {"model":model,"reasoning_effort":st.effort,"developer_instructions":null}
            });
        }
        let line = st.rpc("turn/start", params, Call::Turn);
        self.send(st, line)
    }

    fn interrupt(&self, st: &mut ProcState) -> Result<(), AdapterError> {
        if let (Some(tid), Some(turn)) = (st.thread.clone(), st.turn_id.clone()) {
            let line = st.rpc(
                "turn/interrupt",
                json!({"threadId": tid, "turnId": turn}),
                Call::Other,
            );
            self.send(st, line)?;
        }
        // no turn id yet: sent when `turn/start` answers
        st.interrupting = true;
        Ok(())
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

/// What `read_rollout` gives for one file.
type SessionRead = Option<SessionInfo>;
type SeenKey = (Option<std::time::SystemTime>, u64);
const SEEN_MAX: usize = 512;

/// Stored rate limits older than this are read again (`account/rateLimits/read`).
const LIMITS_FRESH: f64 = 60.0;
/// After a failed read, wait this long before the next one.
const LIMITS_RETRY: f64 = 60.0;

/// When the stored rate limits were last updated, and the background read.
#[derive(Debug, Default, Clone)]
struct LimitsState {
    /// Unix seconds of the last update (notification or read).
    at: Option<f64>,
    /// A background read is running.
    reading: bool,
    /// Unix seconds of the last failed read.
    failed_at: Option<f64>,
}

impl LimitsState {
    /// Whether a background read should start at `now`: none is running, the stored limits are
    /// missing or stale, and the last failure is old enough.
    fn wants_read(&self, now: f64) -> bool {
        !self.reading
            && self.at.is_none_or(|t| now - t >= LIMITS_FRESH)
            && self.failed_at.is_none_or(|t| now - t >= LIMITS_RETRY)
    }
}

/// Start `read` on a background thread when the stored limits want it (see
/// `LimitsState::wants_read`). Never blocks; true when a read was started.
fn refresh_limits(
    sh: &Arc<Shared>,
    now: f64,
    read: impl FnOnce() -> Option<Value> + Send + 'static,
) -> bool {
    {
        let mut st = lock(&sh.limits_st);
        if !st.wants_read(now) {
            return false;
        }
        st.reading = true;
    }
    let sh = Arc::clone(sh);
    std::thread::spawn(move || {
        let got = read();
        sh.finish_read(got, now, crate::time::now());
    });
    true
}

struct Shared {
    cfg: CodexConfig,
    procs: Mutex<HashMap<String, Arc<Proc>>>,
    avail: Mutex<Option<(Instant, Availability)>>,
    /// The last `rateLimits` Codex reported.
    limits: Mutex<Value>,
    /// When `limits` was last updated, and the on-demand `account/rateLimits/read` state.
    limits_st: Mutex<LimitsState>,
    seen: Mutex<HashMap<PathBuf, (SeenKey, SessionRead)>>,
    /// The model list `model/list` reported.
    models: Arc<ModelCache>,
}

impl Shared {
    /// Store rate limits read or reported at `at` (Unix seconds), unless newer ones are stored.
    fn set_limits(&self, rl: Value, at: f64) -> bool {
        let mut st = lock(&self.limits_st);
        if st.at.is_some_and(|t| t > at) {
            return false;
        }
        st.at = Some(at);
        *lock(&self.limits) = rl;
        true
    }

    /// End a background read that was sent at `sent`: store what it got (unless a notification
    /// newer than `sent` already did), or mark the failure so the next try waits.
    fn finish_read(&self, got: Option<Value>, sent: f64, now: f64) {
        let newer = lock(&self.limits_st).at.is_some_and(|t| t > sent);
        match got {
            Some(rl) if !newer => {
                self.set_limits(rl, now);
            }
            Some(_) => {}
            None => lock(&self.limits_st).failed_at = Some(now),
        }
        lock(&self.limits_st).reading = false;
    }

    fn codex_home(&self) -> PathBuf {
        if let Some(d) = &self.cfg.codex_home {
            return d.clone();
        }
        let from_env = self
            .cfg
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "CODEX_HOME")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("CODEX_HOME").ok())
            .filter(|v| !v.is_empty());
        match from_env {
            Some(d) => PathBuf::from(d),
            None => {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
                Path::new(&home).join(".codex")
            }
        }
    }

    fn read_cached(&self, path: &Path) -> SessionRead {
        let meta = fs::metadata(path).ok()?;
        let key: SeenKey = (meta.modified().ok(), meta.len());
        if let Some((k, v)) = lock(&self.seen).get(path)
            && *k == key
        {
            return v.clone();
        }
        let v = read_rollout(path);
        let mut seen = lock(&self.seen);
        if seen.len() >= SEEN_MAX {
            seen.clear();
        }
        seen.insert(path.to_path_buf(), (key, v.clone()));
        v
    }
}

/// The Codex adapter. Cheap to share: clones of the inner state go to reader threads.
pub struct CodexAdapter {
    name: String,
    inner: Arc<Shared>,
}

impl CodexAdapter {
    pub fn new(cfg: CodexConfig) -> Self {
        CodexAdapter::named("codex", cfg)
    }

    /// The same adapter under another name (tests register several).
    pub fn named(name: &str, cfg: CodexConfig) -> Self {
        CodexAdapter {
            name: name.into(),
            inner: Arc::new(Shared {
                cfg,
                procs: Mutex::new(HashMap::new()),
                avail: Mutex::new(None),
                limits: Mutex::new(json!({})),
                limits_st: Mutex::default(),
                seen: Mutex::new(HashMap::new()),
                models: Arc::default(),
            }),
        }
    }

    fn proc(&self, tid: &str) -> Option<Arc<Proc>> {
        lock(&self.inner.procs).get(tid).cloned()
    }

    /// Start a child for `spec` and register it, with a turn in flight for `spec.prompt`. With
    /// `resume`, the child reopens `spec.session` from disk.
    fn spawn(&self, spec: &RunSpec, emit: Emit, resume: bool) -> Result<(), AdapterError> {
        let cfg = &self.inner.cfg;
        let session = spec.session.as_deref().filter(|s| !s.is_empty());
        if resume && session.is_none() {
            return Err(AdapterError::failed("no codex thread to resume"));
        }
        let (sandbox, approval) = policy_for(spec.access);
        let model = spec.model.clone().filter(|m| !m.is_empty());
        let effort = spec.effort.clone().filter(|e| !e.is_empty());
        let mut params = json!({"cwd": spec.project_path, "approvalPolicy": approval,
                                "sandbox": sandbox, "approvalsReviewer": "user"});
        if let Some(m) = &model {
            params["model"] = json!(m);
        }
        let scope = crate::adapter::host(&spec)?;
        if let Some(servers) = scope.get("servers") {
            params["config"] = json!({"mcp_servers": servers});
        }
        // who and where this thread is (Stavell orchestration gaps B); codex takes it as
        // developer instructions on start, resume and fork alike
        if let Some(p) = scope["appendPrompt"]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            params["developerInstructions"] = json!(p);
        }
        let opener = match session {
            // a fork's first turn: codex branches the source thread in this child, then runs it
            Some(s) if resume && parse_fork_session(s).is_some() => {
                let (from, turn) = parse_fork_session(s).unwrap_or_default();
                params["threadId"] = json!(from);
                if let Some(t) = turn {
                    params["lastTurnId"] = json!(t);
                }
                ("thread/fork".to_string(), params)
            }
            Some(s) if resume => {
                params["threadId"] = json!(s);
                ("thread/resume".to_string(), params)
            }
            _ => ("thread/start".to_string(), params),
        };
        let mut cmd = Command::new(&cfg.bin);
        cmd.arg("app-server");
        if let Some(w) = auto_compact_limit(cfg.compaction_file.as_deref(), &self.name) {
            cmd.arg("-c")
                .arg(format!("model_auto_compact_token_limit={w}"));
        }
        cmd.args(&cfg.extra_args)
            .current_dir(&spec.project_path)
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
            .envs(crate::adapter::host_env(scope))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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
            return Err(AdapterError::failed("codex started without pipes"));
        };
        let proc = Arc::new(Proc {
            pid: child.id(),
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            st: Mutex::new(ProcState::default()),
            stderr: Mutex::new(VecDeque::new()),
            exited: Flag::default(),
            first_turn: Flag::default(),
            summary: cfg.reasoning_summary.clone(),
        });
        {
            let mut st = lock(&proc.st);
            st.turn = true;
            st.emit = Some(emit);
            st.access = spec.access;
            st.plan_first = scope["planFirst"].as_bool();
            st.stavell_bound = scope["servers"]["stavell"].is_object();
            st.had_servers = scope.get("servers").is_some();
            st.expected_account = scope["account"].as_str().map(String::from);
            st.opener = Some(opener);
            st.queued = Some((spec.prompt.clone(), model, effort));
            let mut hello = json!({"clientInfo": {"name": "awaito", "title": "Awaito",
                                      "version": env!("CARGO_PKG_VERSION")}});
            if st.plan_first.is_some() {
                hello["capabilities"] = json!({"experimentalApi":true});
            }
            let init = st.rpc("initialize", hello, Call::Init);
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
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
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

/// The reader thread: one per child, until stdout closes.
fn read_stdout(p: Arc<Proc>, sh: Weak<Shared>, tid: String, stdout: std::process::ChildStdout) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue; // not a protocol line
        };
        let Some(sh) = sh.upgrade() else { break };
        let (emit, events) = on_line(&p, &sh, &v);
        if let Some(emit) = emit {
            for ev in events {
                emit(ev);
            }
        }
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
        let mut closed: Vec<String> = st.asks.drain().map(|(rid, _)| rid).collect();
        closed.sort();
        let mut evs: Vec<Value> = closed
            .into_iter()
            .map(|rid| json!({"kind": "request_closed", "id": rid, "state": "cancelled"}))
            .collect();
        if st.turn {
            if st.stopping || st.interrupting {
                evs.push(json!({"kind": "finished", "ok": false, "stopped": true,
                                "stop_reason": if st.stopping { "stopped" } else { "interrupted" }}));
            } else {
                let code = code.map_or_else(|| "?".to_string(), |c| c.to_string());
                let mut msg = st
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("codex exited (code {code}) before the turn ended"));
                let tail = p.stderr_tail();
                if st.error.is_none() && !tail.is_empty() {
                    msg.push_str(": ");
                    msg.push_str(&tail);
                }
                let info = health::error_info(&health::Failure {
                    code: st.error_code.as_deref(),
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
    p.first_turn.set();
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

/// A short label for a server request, for the Inbox.
fn approval_summary(method: &str, params: &Value) -> String {
    let reason = str_of(params, "reason").filter(|r| !r.is_empty());
    let what = if method.contains("commandExecution") {
        let cmd = str_of(params, "command").unwrap_or("a command");
        format!("Run: {}", unwrap_shell(cmd))
    } else if method.contains("fileChange") {
        "Edit files".to_string()
    } else {
        "Allow access".to_string()
    };
    match reason {
        Some(r) => cut(&format!("{what} ({r})"), 160),
        None => cut(&what, 160),
    }
}

/// `/bin/zsh -lc 'touch x'` to `touch x`: the shell wrapper says nothing to a person.
fn unwrap_shell(cmd: &str) -> String {
    for pre in [
        "/bin/zsh -lc ",
        "/bin/bash -lc ",
        "bash -lc ",
        "zsh -lc ",
        "/bin/sh -c ",
    ] {
        if let Some(rest) = cmd.strip_prefix(pre) {
            let rest = rest.trim();
            if rest.len() >= 2 && rest.starts_with('\'') && rest.ends_with('\'') {
                return rest[1..rest.len() - 1].to_string();
            }
            return rest.to_string();
        }
    }
    cmd.to_string()
}

fn scoped_action(name: &str) -> Option<&'static str> {
    match name {
        "workflow" => Some("Start this workflow?"),
        "delegate" => Some("Start delegated workers?"),
        "steer" => Some("Send this clarification to the running worker?"),
        "schedule" => Some("Change this thread's schedule?"),
        "snooze" => Some("Snooze this thread?"),
        "restore" => Some("Restore this thread?"),
        _ => None,
    }
}

/// The `request` event for a server request, and what to keep to answer it. None for a request
/// Awaito does not answer.
fn request_event(method: &str, params: &Value, rpc_id: &Value) -> Option<(String, Ask, Value)> {
    let rid = match rpc_id {
        Value::String(s) => format!("codex_{s}"),
        other => format!("codex_{other}"),
    };
    match method {
        // Only the empty confirmation form for Stavell's scoped tool. Never
        // infer consent for other MCP requests, URL challenges or data forms.
        "mcpServer/elicitation/request"
            if params["serverName"] == "stavell"
                && params["mode"] == "form"
                && params["requestedSchema"] == json!({"type":"object","properties":{}})
                && params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                && params["_meta"]["tool_name"]
                    .as_str()
                    .and_then(scoped_action)
                    .is_some()
                && params["_meta"]["tool_params"].is_object() =>
        {
            let name = params["_meta"]["tool_name"].as_str()?;
            let ev = json!({"kind":"request","id":rid,"type":"permission",
                "response_capability":"live","summary":scoped_action(name)? ,
                "payload":{"method":method,"tool":format!("mcp__stavell__{name}"),"onceOnly":true,
                    "input":params["_meta"]["tool_params"]},"options":[]});
            Some((
                rid,
                Ask {
                    rpc_id: rpc_id.clone(),
                    stavell_once: true,
                    question: false,
                    qids: vec![],
                },
                ev,
            ))
        }
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            let mut payload = Map::new();
            payload.insert("method".into(), json!(method));
            for k in ["command", "cwd", "reason", "itemId", "grantRoot"] {
                if let Some(x) = params.get(k).filter(|x| !x.is_null()) {
                    payload.insert(k.into(), x.clone());
                }
            }
            let ev = json!({"kind": "request", "id": rid, "type": "permission",
                            "response_capability": "live",
                            "summary": approval_summary(method, params),
                            "payload": payload, "options": []});
            let ask = Ask {
                rpc_id: rpc_id.clone(),
                stavell_once: false,
                question: false,
                qids: vec![],
            };
            Some((rid, ask, ev))
        }
        "item/tool/requestUserInput" => {
            let questions = params.get("questions").cloned().unwrap_or(json!([]));
            let list = questions.as_array().cloned().unwrap_or_default();
            let first = list.first().cloned().unwrap_or(json!({}));
            let qtext = str_of(&first, "question").unwrap_or("Question").to_string();
            let summary = if list.len() > 1 {
                format!("{qtext} (+{} more)", list.len() - 1)
            } else {
                qtext.clone()
            };
            let options: Vec<Value> = first
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|o| {
                    let label = str_of(o, "label")?;
                    let mut opt = json!({"id": label, "label": label});
                    if let Some(d) = str_of(o, "description") {
                        opt["description"] = json!(d);
                    }
                    Some(opt)
                })
                .collect();
            let qids = list
                .iter()
                .filter_map(|q| str_of(q, "id").map(String::from))
                .collect();
            let ev = json!({"kind": "request", "id": rid, "type": "question",
                            "response_capability": "live", "summary": summary,
                            "payload": {"method": method, "question": qtext,
                                        "questions": questions},
                            "options": options});
            let ask = Ask {
                rpc_id: rpc_id.clone(),
                stavell_once: false,
                question: true,
                qids,
            };
            Some((rid, ask, ev))
        }
        _ => None,
    }
}

/// The JSON-RPC result that answers `ask` with `d`.
fn answer_result(ask: &Ask, d: &Answer) -> Value {
    if ask.stavell_once {
        return match d.decision {
            Decision::Accept => json!({"action":"accept","content":{}}),
            Decision::Cancel => json!({"action":"cancel"}),
            _ => json!({"action":"decline"}),
        };
    }
    if ask.question {
        let text = match d.decision {
            Decision::ChooseOption => d.option.clone(),
            Decision::Answer => d.text.clone(),
            _ => None,
        };
        let answers: Map<String, Value> = match text {
            Some(t) => ask
                .qids
                .iter()
                .map(|q| (q.clone(), json!({"answers": [t]})))
                .collect(),
            None => Map::new(),
        };
        return json!({"answers": answers});
    }
    let decision = match d.decision {
        Decision::Accept => "accept",
        Decision::AcceptForSession => "acceptForSession",
        Decision::Cancel => "cancel",
        _ => "decline",
    };
    json!({"decision": decision})
}

// Codex can start a web item with an empty query and supply the action only at completion.
// Keep every query for identity, even when the transcript label is clipped.
fn web_input(item: &Value) -> Option<(String, String)> {
    let action = &item["action"];
    let mut queries: Vec<_> = action["queries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .collect();
    if queries.is_empty() {
        let query = [action, item]
            .into_iter()
            .filter_map(|v| str_of(v, "query"))
            .map(str::trim)
            .find(|q| !q.is_empty());
        queries.extend(query);
    }
    if !queries.is_empty() {
        return Some((
            queries.join(" · "),
            health::signature("WebSearch", &json!(queries)),
        ));
    }
    let url = str_of(action, "url")?.trim();
    if url.is_empty() {
        return None;
    }
    let label = match str_of(action, "pattern") {
        Some(pattern) => format!("{pattern} in {url}"),
        None => url.to_owned(),
    };
    Some((label, health::signature("WebSearch", action)))
}

fn tool_failed(item: &Value) -> bool {
    matches!(str_of(item, "status"), Some("failed" | "cancelled" | "canceled"))
        || !item["error"].is_null()
        || item["result"]["isError"] == true
        || item["exitCode"].as_i64().is_some_and(|c| c != 0)
}

/// A `tool` event for an item that starts running, if it is one.
fn tool_event(item: &Value) -> Option<Value> {
    match str_of(item, "type")? {
        "commandExecution" => {
            let cmd = unwrap_shell(str_of(item, "command").unwrap_or(""));
            Some(
                json!({"kind": "tool", "name": "Bash", "summary": cut(&cmd, 160),
                        "command": clip_tool_text(&cmd).0}),
            )
        }
        "fileChange" => {
            let paths: Vec<&str> = item
                .get("changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|c| str_of(c, "path"))
                .collect();
            let summary = if paths.is_empty() {
                "files".to_string()
            } else {
                paths.join(", ")
            };
            Some(json!({"kind": "tool", "name": "Edit", "summary": cut(&summary, 160)}))
        }
        "mcpToolCall" => {
            let server = str_of(item, "server").unwrap_or("mcp");
            let tool = str_of(item, "tool").unwrap_or("tool");
            let mut ev = json!({"kind": "tool", "name": format!("mcp__{server}__{tool}"), "summary": tool});
            if crate::viewed_media::is_read(tool) {
                crate::viewed_media::paths(&mut ev, &item["arguments"], &Value::Null);
            }
            Some(ev)
        }
        "imageView" => {
            let path = str_of(item, "path")?;
            let mut ev = json!({"kind":"tool","name":"ViewImage","summary":path});
            crate::viewed_media::paths(&mut ev, item, &Value::Null);
            Some(ev)
        }
        "webSearch" => {
            let mut ev = json!({"kind": "tool", "name": "WebSearch", "summary": ""});
            if let Some((label, sig)) = web_input(item) {
                ev["summary"] = json!(cut(&label, 2048));
                ev["sig"] = json!(sig);
            } else if let Some(id) = str_of(item, "id") {
                // Unknown actions occupy their place in the window but never match one another.
                ev["sig"] = json!(format!("WebSearch:pending:{id}"));
            }
            Some(ev)
        }
        _ => None,
    }
}

// Codex can report delegation through a parent activity item, a collaboration
// call, or both. Keep a child thread mapped to one row per invocation. Ended
// rows are immutable in the engine, so a follow-up gets its own row.
#[derive(Default)]
struct ChildRun {
    row: String,
    ended: bool,
}

fn child_update(
    st: &mut ProcState,
    id: &str,
    name: Option<&str>,
    state: &str,
    detail: Option<&str>,
    restart: bool,
) -> Vec<Value> {
    if id.is_empty() || st.thread.as_deref() == Some(id) {
        return vec![];
    }
    let child = st.children.entry(id.to_owned()).or_default();
    if child.ended && restart {
        *child = ChildRun::default();
    }
    let mut events = Vec::new();
    if child.row.is_empty() {
        child.row = format!("codex-child-{}", uuid::Uuid::new_v4());
        let label = name.and_then(|s| s.rsplit('/').find(|v| !v.is_empty())).unwrap_or("Codex agent");
        events.push(json!({"kind":"subagent","id":child.row,"state":"running","name":label}));
    }
    if state != "running" || detail.is_some() {
        child.ended |= state != "running";
        let mut update = json!({"kind":"subagent","id":child.row,"state":state});
        if let Some(text) = detail {
            update[if state == "running" { "prompt" } else { "result" }] = json!(cut(text, 4000));
        }
        events.push(update);
    }
    events
}

fn child_activity(st: &mut ProcState, item: &Value) -> Vec<Value> {
    let mut events = Vec::new();
    match str_of(item, "type") {
        Some("subAgentActivity") => {
            let kind = str_of(item, "kind");
            let state = match kind {
                Some("started" | "interacted") => "running",
                Some("interrupted") => "stopped",
                Some("completed") => "done",
                _ => return events,
            };
            if let Some(id) = str_of(item, "agentThreadId") {
                events.extend(child_update(st, id, str_of(item, "agentPath"), state, None, kind == Some("started")));
            }
        }
        Some("collabAgentToolCall") => {
            let tool = str_of(item, "tool");
            let spawn = matches!(tool, Some("spawnAgent" | "followupTask" | "resumeAgent" | "sendInput"));
            let receivers = item.get("receiverThreadIds").and_then(Value::as_array);
            let states = item.get("agentsStates").and_then(Value::as_object);
            let mut ids: Vec<&str> = receivers.into_iter().flatten().filter_map(Value::as_str).collect();
            if let Some(map) = states {
                for k in map.keys() {
                    if !ids.contains(&k.as_str()) {
                        ids.push(k);
                    }
                }
            }
            for id in ids {
                let info = states.and_then(|s| s.get(id));
                let state = match info.and_then(|s| str_of(s,"status")) {
                    Some("completed") => "done",
                    Some("errored" | "notFound") => "failed",
                    Some("interrupted" | "shutdown") => "stopped",
                    Some("pendingInit" | "running") => "running",
                    _ if spawn && str_of(item,"status") == Some("completed") => "running",
                    _ if matches!(tool,Some("closeAgent" | "interruptAgent")) => "stopped",
                    _ => continue,
                };
                let detail = if state == "running" {
                    str_of(item, "prompt")
                } else {
                    info.and_then(|s| str_of(s, "message"))
                };
                events.extend(child_update(st, id, None, state, detail, spawn && state=="running"));
            }
        }
        _ => {}
    }
    events
}

/// Map one stdout line to engine events. Returns the emitter to use and the events, so they are
/// sent after the state lock is released.
fn on_line(p: &Proc, sh: &Shared, v: &Value) -> (Option<Emit>, Vec<Value>) {
    let mut st = lock(&p.st);
    let mut out = vec![];
    let method = str_of(v, "method");
    let id = v.get("id").filter(|i| !i.is_null());
    match (method, id) {
        // a reply to one of our requests
        (None, Some(id)) => {
            let call = id
                .as_u64()
                .and_then(|n| st.calls.remove(&n))
                .unwrap_or(Call::Other);
            let err = v.get("error").filter(|e| !e.is_null());
            match call {
                Call::Init if st.expected_account.is_some() => {
                    let check =
                        st.rpc("account/read", json!({"refreshToken":false}), Call::Account);
                    if p.write(&json!({"method":"initialized"}).to_string())
                        .is_err()
                        || p.write(&check).is_err()
                    {
                        p.close_stdin();
                    }
                }
                Call::Init | Call::Account => {
                    let mut lines = vec![];
                    if call == Call::Account {
                        let verified = st.expected_account.as_deref().is_some_and(|expected| {
                            crate::adapter::PROVIDER_POLICY.get().is_some_and(|policy| {
                                (policy.matches_account)(expected, &v["result"]["account"])
                            })
                        });
                        if !verified {
                            st.error =
                                Some("Codex account mismatch. Check the desktop grant.".into());
                            st.queued = None;
                            st.opener = None;
                            p.close_stdin();
                            return (st.emit.clone(), out);
                        }
                    } else {
                        lines.push(json!({"method":"initialized"}).to_string());
                    }
                    st.ready = true;
                    if let Some((m, params)) = st.opener.take() {
                        lines.push(st.rpc(&m, params, Call::Thread));
                    }
                    lines.append(&mut st.outbox);
                    for l in lines {
                        if p.write(&l).is_err() {
                            break; // the reader sees stdout close next
                        }
                    }
                }
                Call::Thread => {
                    if let Some(e) = err {
                        let msg = str_of(e, "message").unwrap_or("thread/start failed");
                        st.error = Some(format!("codex could not open the thread: {msg}"));
                        if st.turn {
                            st.turn = false;
                            st.queued = None;
                            out.push(json!({"kind": "error",
                                            "message": st.error.clone().unwrap_or_default()}));
                        }
                    } else {
                        let r = v.get("result").cloned().unwrap_or(json!({}));
                        let th = r.get("thread").cloned().unwrap_or(json!({}));
                        let sid = str_of(&th, "id").unwrap_or("").to_string();
                        st.thread = Some(sid.clone());
                        let model = str_of(&r, "model").map(String::from);
                        let mut ev =
                            json!({"kind": "session", "session": sid, "provider": "codex"});
                        if let Some(m) = &model {
                            ev["model"] = json!(m);
                        }
                        if let Some(e) = str_of(&r, "reasoningEffort") {
                            ev["effort"] = json!(e);
                        }
                        if let Some(ver) = str_of(&th, "cliVersion") {
                            ev["provider_version"] = json!(format!("codex-cli {ver}"));
                        }
                        if let Some(path) = str_of(&th, "path").filter(|x| !x.is_empty()) {
                            ev["session_file"] = json!(path);
                        }
                        out.push(ev);
                        if st.plan_first.is_some() {
                            st.model = model;
                            st.effort = str_of(&r, "reasoningEffort").map(String::from);
                            // Reset a resumed planning thread before execution. Other
                            // normal turns retain the provider's existing defaults.
                            if st.plan_first == Some(false) && r["collaborationMode"]["mode"] != "plan" {
                                st.plan_first = None;
                            }
                        }
                        if let Some((prompt, m, e)) = st.queued.take()
                            && let Err(e) = p.start_turn(&mut st, &prompt, m, e, None)
                        {
                            st.turn = false;
                            out.push(json!({"kind": "error", "message": e.to_string()}));
                        }
                    }
                }
                Call::Turn => {
                    p.first_turn.set();
                    if let Some(e) = err {
                        let msg = str_of(e, "message").unwrap_or("turn/start failed");
                        if st.turn {
                            st.error = Some(format!("codex refused the turn: {msg}"));
                            let ev = st.finished("failed", None);
                            out.push(ev);
                        }
                    } else if let Some(turn) = v
                        .get("result")
                        .and_then(|r| r.get("turn"))
                        .and_then(|t| str_of(t, "id"))
                    {
                        st.turn_id = Some(turn.to_string());
                        if st.interrupting {
                            let _ = p.interrupt(&mut st);
                        }
                    }
                }
                Call::Other => {}
            }
        }
        // a request from the server
        (Some(m), Some(id)) => match request_event(m, v.get("params").unwrap_or(&json!({})), id)
            .filter(|(_, ask, _)| !ask.stavell_once || st.stavell_bound)
        {
            Some((rid, ask, mut ev)) => {
                if ask.stavell_once {
                    // Elicitation does not include itemId. Correlate the tool and
                    // decision using the same argument signature as item/started.
                    let sig = health::signature(
                        ev["payload"]["tool"].as_str().unwrap_or_default(),
                        &ev["payload"]["input"],
                    );
                    if let Some(id) = st.stavell_items.remove(&sig) {
                        ev["payload"]["itemId"] = json!(id);
                    }
                }
                st.clock.pause(&rid);
                st.asks.insert(rid, ask);
                out.push(ev);
            }
            None => {
                let line = json!({"id": id, "error": {"code": -32601,
                                  "message": format!("{m} is not supported by Awaito")}});
                let _ = p.write(&line.to_string());
            }
        },
        // a notification
        (Some(m), None) => {
            // A single Codex process emits events for delegated threads too.
            // Only the parent owns this clock, stream, usage and finish signal.
            if let (Some(source), Some(parent)) = (
                v.pointer("/params/threadId").and_then(Value::as_str),
                st.thread.as_deref(),
            ) && source != parent
                && m != "account/rateLimits/updated"
            {
                if let Some(child) = st.children.get_mut(source) {
                    let item = &v["params"]["item"];
                    if m == "turn/completed" {
                        let state = match v.pointer("/params/turn/status").and_then(Value::as_str) {
                            Some("interrupted") => "stopped",
                            Some("failed") => "failed",
                            _ => "done",
                        };
                        child.ended = true;
                        out.push(json!({"kind":"subagent","id":child.row,"state":state}));
                    } else if m == "item/completed" {
                        if str_of(item, "type") == Some("agentMessage") {
                            if let Some(text) = str_of(item, "text") {
                                out.push(json!({"kind":"step","parent":child.row,"text":text}));
                            }
                        } else if let Some(mut step) = tool_event(item) {
                            step["parent"] = json!(child.row);
                            if step["mediaPaths"].is_array() && !tool_failed(item) {
                                step["viewed"] = json!(true);
                            }
                            out.push(step);
                        }
                    }
                }
                return (st.emit.clone(), out);
            }
            let params = v.get("params").cloned().unwrap_or(json!({}));
            match m {
                "turn/plan/updated" => {
                    if let Some(tasks) = crate::task_plan::snapshot(&params["plan"]) {
                        out.push(json!({"kind":"plan","tasks":tasks}));
                    }
                }
                "turn/started" => {
                    if let Some(t) = params.get("turn").and_then(|t| str_of(t, "id")) {
                        st.turn_id = Some(t.to_string());
                        p.first_turn.set();
                    }
                    st.clock.start();
                }
                "item/started" => {
                    if let Some(item) = params.get("item") {
                        out.extend(codex_compaction_item(&mut st, item));
                        if let (Some(ty), Some(id)) = (str_of(item, "type"), str_of(item, "id"))
                            && TOOL_ITEMS.contains(&ty)
                        {
                            st.clock.pause(id);
                        }
                    }
                    if let Some(item) = params.get("item")
                        && let Some(mut ev) = tool_event(item)
                    {
                        if let Some(id) = str_of(item, "id") {
                            ev["id"] = json!(id);
                            if ev["name"] == "ViewImage" {
                                st.viewing.insert(id.to_owned());
                            }
                        }
                        let input = ["command", "changes", "arguments", "query", "path"]
                            .iter()
                            .find_map(|k| item.get(*k))
                            .unwrap_or(&Value::Null);
                        let name = str_of(&ev, "name").unwrap_or("tool").to_string();
                        let sig = health::signature(&name, input);
                        if name
                            .strip_prefix("mcp__stavell__")
                            .and_then(scoped_action)
                            .is_some()
                            && st.stavell_bound
                            && let Some(id) = str_of(item, "id")
                        {
                            st.stavell_items.insert(sig.clone(), id.into());
                        }
                        if name != "WebSearch" {ev["sig"] = json!(sig);}
                        out.push(ev);
                    }
                }
                "thread/compacted" | "contextCompacted" | "thread/contextCompacted" => {
                    out.extend(codex_compacted(&mut st));
                }
                "item/agentMessage/delta" => {
                    out.extend(stream_delta(&mut st, &params, "text", false, 0));
                }
                "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                    let summary = m == "item/reasoning/summaryTextDelta";
                    let key = if summary {
                        "summaryIndex"
                    } else {
                        "contentIndex"
                    };
                    let idx = params.get(key).and_then(Value::as_u64).unwrap_or(0) as usize;
                    out.extend(stream_delta(&mut st, &params, "thinking", summary, idx));
                }
                "item/completed" => {
                    out.extend(child_activity(&mut st, &params["item"]));
                    let item = params.get("item").cloned().unwrap_or(json!({}));
                    if let Some(id) = str_of(&item, "id") {
                        st.clock.resume(id);
                        st.stavell_items.retain(|_, item| item != id);
                        if st.partial.as_ref().is_some_and(|p| p.item == id) {
                            st.partial = None; // the final event below takes over
                        }
                    }
                    if let Some(tool) = tool_event(&item)
                        && let Some(id) = str_of(&item, "id")
                    {
                        // Some versions emit only item/completed for an instantaneous image view.
                        if tool["name"] == "ViewImage" && !st.viewing.remove(id) {
                            let mut viewed = tool.clone();
                            viewed["id"] = json!(id);
                            viewed["sig"] = json!(health::signature("ViewImage", &item["path"]));
                            out.push(viewed);
                        }
                        // what the tool gave back, for the loop detector: output and exit code
                        let failed = tool_failed(&item);
                        // MCP and other tool items carry their output in `result` / `error`
                        let body = format!(
                            "{}|{}|{}|{}|{}",
                            str_of(&item, "aggregatedOutput").unwrap_or(""),
                            item.get("exitCode").unwrap_or(&Value::Null),
                            str_of(&item, "status").unwrap_or(""),
                            item.get("result").unwrap_or(&Value::Null),
                            item.get("error").unwrap_or(&Value::Null),
                        );
                        let mut res = json!({"kind": "tool_result", "id": id, "error": failed,
                                             "digest": format!("{:016x}", health::fnv(&body))});
                        if tool["name"] == "WebSearch" {
                            if tool["summary"] != "" {
                                res["summary"] = tool["summary"].clone();
                                res["sig"] = tool["sig"].clone();
                            }
                            if let Some(results) = item.get("results").filter(|v| !v.is_null()) {
                                if !failed && let Some(hits) = results.as_array() {
                                    let n = hits.len();
                                    res["text"] = json!(format!(
                                        "{n} result{}",
                                        if n == 1 { "" } else { "s" }
                                    ));
                                }
                                res["digest"] = json!(format!(
                                    "{:016x}",
                                    health::fnv(&format!("{body}|{results}"))
                                ));
                            }
                        }
                        // the output itself, for the step's expanded card
                        let shown = str_of(&item, "aggregatedOutput")
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| str_of(&item["error"], "message"))
                            .or_else(|| str_of(&item, "result"))
                            .map(String::from)
                            .or_else(|| str_of(&item, "error").map(String::from))
                            .or_else(|| {
                                item.get("result")
                                    .and_then(|r| r.get("content"))
                                    .and_then(Value::as_array)
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|b| str_of(b, "text"))
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    })
                            })
                            .unwrap_or_default();
                        if shown.trim().is_empty() && item["type"] == "fileChange" {
                            let changes = item["changes"].as_array().into_iter().flatten()
                                .filter_map(|change| str_of(change, "diff").map(|diff| {
                                    format!("{}\n{diff}", str_of(change, "path").unwrap_or_default())
                                })).collect::<Vec<_>>().join("\n");
                            tool_result_fields(&mut res, &changes);
                        } else {
                            tool_result_fields(&mut res, &shown);
                        }
                        out.push(res);
                    }
                    out.extend(codex_compaction_item(&mut st, &item));
                    out.extend(reasoning_event(&item));
                    // Deltas may differ from the final version. Never offer an
                    // executable card for partial text or an ordinary task list.
                    if item["type"] == "plan"
                        && st.plan_first == Some(true)
                        && st.access == Access::ReadOnly
                        && let Some(id) = str_of(&item, "id").filter(|id| !id.trim().is_empty())
                        && let Some(text) = str_of(&item, "text").filter(|t| !t.trim().is_empty())
                    {
                        out.push(json!({"kind":"text","text":text,"proposedPlan":true,"planId":id}));
                        st.text = Some(text.to_string());
                    }
                    if str_of(&item, "type") == Some("agentMessage")
                        && let Some(t) = str_of(&item, "text").filter(|t| !t.is_empty())
                    {
                        out.push(json!({"kind": "text", "text": t}));
                        let final_answer = str_of(&item, "phase") != Some("commentary");
                        if final_answer || st.text.is_none() {
                            st.text = Some(t.to_string());
                        }
                    }
                }
                "thread/tokenUsage/updated" => {
                    let usage = params.get("tokenUsage");
                    if let Some(used) = usage
                        .and_then(|u| u.get("last"))
                        .and_then(|l| l.get("totalTokens"))
                        .and_then(Value::as_u64)
                    {
                        let window = usage
                            .and_then(|u| u.get("modelContextWindow"))
                            .and_then(Value::as_u64);
                        if std::mem::take(&mut st.compacting) {
                            out.push(json!({"kind": "compaction", "state": "done", "after": used}));
                        }
                        if used != st.ctx_used || window != st.ctx_window {
                            st.ctx_used = used;
                            st.ctx_window = window;
                            out.push(health::context_event(used, window, None));
                        }
                    }
                    // `last` is one model call: the turn's usage adds up its calls
                    let total = usage
                        .and_then(|u| u.get("total"))
                        .and_then(|t| t.get("totalTokens"))
                        .and_then(Value::as_u64);
                    let repeat = total.is_some() && total == st.seen_total;
                    if let Some(last) = usage.and_then(|u| u.get("last")).filter(|_| !repeat) {
                        st.seen_total = total.or(st.seen_total);
                        let n = |k: &str| last.get(k).and_then(Value::as_u64).unwrap_or(0);
                        let was = |k: &str, u: &Option<Value>| {
                            u.as_ref()
                                .and_then(|u| u.get(k))
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                        };
                        let prev = st.usage.take();
                        st.usage = Some(json!({
                            "input_tokens": was("input_tokens", &prev)
                                + n("inputTokens").saturating_sub(n("cachedInputTokens")),
                            "cache_read_input_tokens": was("cache_read_input_tokens", &prev)
                                + n("cachedInputTokens"),
                            "output_tokens": was("output_tokens", &prev) + n("outputTokens"),
                        }));
                    }
                }
                "account/rateLimits/updated" => {
                    if let Some(rl) = params.get("rateLimits").filter(|r| r.is_object()) {
                        sh.set_limits(rl.clone(), crate::time::now());
                    }
                }
                "error" => {
                    let err = params.get("error").cloned().unwrap_or(json!({}));
                    let retry = params
                        .get("willRetry")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let msg = str_of(&err, "message").unwrap_or("").to_string();
                    if retry {
                        // codex retries the request itself: the turn waits on the API
                        let kind = error_kind(&err);
                        out.push(json!({"kind": "retry",
                        "errorInfo": health::error_info(&health::Failure {
                            code: kind.as_deref(),
                            status: http_status(&err),
                            message: &msg,
                            ..health::Failure::default()
                        })}));
                    } else {
                        st.error_code = error_kind(&err);
                        st.error_status = http_status(&err);
                    }
                    if !retry {
                        if !msg.is_empty() {
                            st.error = Some(msg.clone());
                        }
                        if error_kind(&err).as_deref() == Some(USAGE_LIMIT) {
                            st.blocked = true;
                            if !st.limit_told {
                                st.limit_told = true;
                                out.push(usage_limit_event(&lock(&sh.limits), &msg));
                            }
                        }
                    }
                }
                "serverRequest/resolved" => {
                    let rid = match params.get("requestId") {
                        Some(Value::String(s)) => Some(format!("codex_{s}")),
                        Some(x) if !x.is_null() => Some(format!("codex_{x}")),
                        _ => None,
                    };
                    if let Some(rid) = rid
                        && st.asks.remove(&rid).is_some()
                    {
                        st.clock.resume(&rid);
                        out.push(json!({"kind": "request_closed", "id": rid, "state": "resolved"}));
                    }
                }
                "turn/completed" => {
                    st.viewing.clear();
                    st.partial = None;
                    let turn = params.get("turn").cloned().unwrap_or(json!({}));
                    let status = str_of(&turn, "status").unwrap_or("completed").to_string();
                    let err = turn.get("error").filter(|e| !e.is_null()).cloned();
                    if err.as_ref().and_then(error_kind).as_deref() == Some(USAGE_LIMIT)
                        && !st.limit_told
                    {
                        let msg = err
                            .as_ref()
                            .and_then(|e| str_of(e, "message"))
                            .unwrap_or("");
                        out.push(usage_limit_event(&lock(&sh.limits), msg));
                    }
                    if st.turn {
                        // asks of the ended turn: Codex no longer waits on them
                        let mut closed: Vec<String> = st.asks.drain().map(|(r, _)| r).collect();
                        closed.sort();
                        for rid in closed {
                            out.push(json!({"kind": "request_closed", "id": rid,
                                            "state": "cancelled"}));
                        }
                        if std::mem::take(&mut st.compacting) {
                            out.push(json!({"kind": "compaction", "state": "done"}));
                        }
                        let ev = st.finished(&status, err.as_ref());
                        out.push(ev);
                    }
                }
                _ => {} // status changes, deltas, MCP startup, hooks: nothing for the record
            }
        }
        (None, None) => {}
    }
    (st.emit.clone(), out)
}

impl Adapter for CodexAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> Value {
        json!({
            "version": 1,
            "send_modes": ["steer"],
            "interrupt": ["soft", "hard"],
            "fork": "checkpoint",
            "resume": "cold",
            "approvals": "protocol",
            "questions": "protocol",
            "usage_events": "structured",
            "status_authority": "protocol",
            "deterministic_turn_end": true,
            "sessions": true,
            "preset_session": false,
            "thinking": true,
            "partial": true,
            "models": MODELS,
            "efforts": EFFORTS,
            "options": [],
            "access": ["read-only", "supervised", "accept-edits", "full"],
        })
    }

    /// `codex --version`, cached for 30 s. No model call.
    fn available(&self) -> Result<Availability, AdapterError> {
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
                // `codex-cli 0.172.0`
                let s = String::from_utf8_lossy(&o.stdout);
                Availability::ok(s.split_whitespace().last().unwrap_or(""))
            }
            Ok(o) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("codex --version failed ({})", o.status),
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
        if let Some(old) = self.proc(&spec.thread_id) {
            self.reap(&old);
        }
        self.spawn(&spec, emit, false)
    }

    /// The next turn: `turn/start` on the live child (model and effort may change per turn), or a
    /// new child that reopens the thread with `thread/resume`.
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        if let Some(p) = self.proc(&spec.thread_id) {
            if p.alive() {
                let mut st = lock(&p.st);
                if st.turn {
                    return Err(AdapterError::failed("codex is still running a turn"));
                }
                // Reopen scoped sessions so account/read runs before each new turn.
                if st.reopen_workspace
                    || !crate::adapter::host(&spec)?.is_null()
                    || st.had_servers
                    || st.expected_account.is_some()
                {
                    drop(st);
                    self.reap(&p);
                    return self.spawn(&spec, emit, true);
                }
                st.turn = true;
                st.emit = Some(emit);
                // the thread moved to another access ceiling: this turn and the next ones run under it
                let access = (st.access != spec.access).then_some(spec.access);
                st.access = spec.access;
                let model = spec.model.clone().filter(|m| !m.is_empty());
                let effort = spec.effort.clone().filter(|e| !e.is_empty());
                if let Err(e) = p.start_turn(&mut st, &spec.prompt, model, effort, access) {
                    st.turn = false;
                    return Err(e);
                }
                return Ok(());
            }
            self.reap(&p); // on its way out; one writer per rollout file
        }
        self.spawn(&spec, emit, true)
    }

    fn stop(&self, thread_id: &str, _session: Option<&str>) -> Result<bool, AdapterError> {
        let Some(p) = self.proc(thread_id) else {
            return Ok(false);
        };
        let was_turn = {
            let mut st = lock(&p.st);
            st.stopping = true;
            if st.turn {
                let _ = p.interrupt(&mut st); // best effort: ends the turn at once
            }
            st.turn
        };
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

    /// The models `model/list` reports for this login (hidden ones left out). No model call.
    fn models(&self) -> Vec<Value> {
        let cfg = self.inner.cfg.clone();
        self.inner.models.get(move || codex_models(&cfg))
    }

    /// The last rate-limit windows Codex reported or `account/rateLimits/read` returned. Never
    /// waits: when they are missing or older than a minute, a background read refreshes them
    /// for the next call.
    fn usage(&self) -> Value {
        let cfg = self.inner.cfg.clone();
        refresh_limits(&self.inner, crate::time::now(), move || {
            codex_rate_limits(&cfg)
        });
        let limits = lock(&self.inner.limits).clone();
        let at = lock(&self.inner.limits_st).at.map(iso);
        let ws: Vec<Value> = windows(&limits)
            .into_iter()
            .map(|(scope, used, reset)| {
                json!({"scope": scope, "used": used / 100.0, "resetAt": reset.map(iso),
                       "status": if used >= 100.0 { "rejected" } else { "allowed" },
                       "at": at})
            })
            .collect();
        if ws.is_empty() {
            json!({})
        } else {
            json!({"windows": ws})
        }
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
    }

    fn steerer(&self) -> Option<&dyn Steer> {
        Some(self)
    }

    fn interrupter(&self) -> Option<&dyn Interrupt> {
        Some(self)
    }

    fn responder(&self) -> Option<&dyn Respond> {
        Some(self)
    }

    fn lister(&self) -> Option<&dyn Sessions> {
        Some(self)
    }

    fn forker(&self) -> Option<&dyn Fork> {
        Some(self)
    }

    /// A rollout in one of `dirs` whose first prompt (its title) matches `first_prompt`, newest
    /// first.
    fn find_session(&self, dirs: &[String], first_prompt: &str) -> Option<String> {
        let want: Vec<String> = dirs.iter().map(|d| realpath(d)).collect();
        let mut files = vec![];
        rollouts(&self.inner.codex_home().join("sessions"), &mut files, 0);
        files
            .iter()
            .filter_map(|p| self.inner.read_cached(p))
            .filter(|i| want.contains(&realpath(&i.project_path)))
            .filter(|i| {
                i.title
                    .as_deref()
                    .is_some_and(|t| title_matches(t, first_prompt))
            })
            .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
            .map(|i| i.session)
    }
}

/// A rollout's title (its first prompt, cut to 80 characters) matches the prompt Awaito sent.
pub fn title_matches(title: &str, want: &str) -> bool {
    let (t, w) = (title.trim(), want.trim());
    if w.is_empty() || t.is_empty() {
        return false;
    }
    if t == cut(w, 80) || t.contains(w) {
        return true;
    }
    let stem = t.trim_end_matches('…');
    t.ends_with('…') && !stem.is_empty() && w.starts_with(stem)
}

/// The session a fork holds until its first turn: `fork:<source thread>` for the tip, or
/// `fork:<source thread>@<last kept turn id>`. The first turn runs `thread/fork` with it (and
/// `lastTurnId`), and the `session` event then carries codex's id for the new thread. It lives
/// in the record, so a fork survives a daemon restart before its first turn.
pub fn fork_session(from: &str, turn: Option<&str>) -> String {
    match turn {
        Some(t) => format!("fork:{from}@{t}"),
        None => format!("fork:{from}"),
    }
}

/// `fork_session` read back: (source thread, last kept turn id).
pub fn parse_fork_session(s: &str) -> Option<(String, Option<String>)> {
    let rest = s.strip_prefix("fork:")?.trim();
    let (from, turn) = match rest.split_once('@') {
        Some((f, t)) => (f, Some(t.to_string()).filter(|t| !t.is_empty())),
        None => (rest, None),
    };
    (!from.is_empty()).then(|| (from.to_string(), turn))
}

/// The id of the last turn a fork at `at` keeps, from the source thread's turns (`thread/read`
/// with `includeTurns`). A turn's prompt is its first `userMessage` (a steer adds a second one).
pub fn codex_fork_turn(turns: &[Value], at: &ForkPoint) -> Option<String> {
    let prompts: Vec<String> = turns
        .iter()
        .map(|t| {
            t["items"]
                .as_array()
                .and_then(|items| items.iter().find(|i| i["type"] == "userMessage"))
                .and_then(|i| i["content"].as_array())
                .map(|c| {
                    c.iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        })
        .collect();
    let k = fork_cut(&prompts, at)?;
    str_of(&turns[k - 1], "id").map(String::from)
}

/// The turns of a codex thread, read by a short-lived `codex app-server` (`thread/read` with
/// `includeTurns`; no model call). None when it fails or times out.
fn codex_thread_turns(cfg: &CodexConfig, thread: &str) -> Option<Vec<Value>> {
    let mut cmd = Command::new(&cfg.bin);
    cmd.arg("app-server")
        .args(&cfg.extra_args)
        .envs(cfg.env.iter().map(|(k, v)| (k, v)))
        .current_dir(std::env::temp_dir());
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"clientInfo": {"name": "awaito", "title": "Awaito",
                                         "version": env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc": "2.0", "method": "initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "thread/read",
               "params": {"threadId": thread, "includeTurns": true}}),
    ];
    let got = probe_json(cmd, &lines, Duration::from_secs(20), |v| {
        (v["id"] == 2).then(|| v.get("result").cloned().unwrap_or(Value::Null))
    })?;
    got["thread"]["turns"].as_array().cloned()
}

impl Fork for CodexAdapter {
    /// A new thread that branches from `session` (`fork: checkpoint`). Nothing runs now: the
    /// returned session is `fork_session(source, last kept turn)`, and the fork's first turn opens
    /// it with `thread/fork` (with `lastTurnId` when the fork drops later turns). A fork at a point
    /// reads the source's turns first and finds the cut by the first dropped prompt (`fork_cut`).
    fn fork(
        &self,
        thread_id: &str,
        session: &str,
        at: Option<&ForkPoint>,
    ) -> Result<String, AdapterError> {
        if session.is_empty() {
            return Err(AdapterError::failed("no codex thread to fork"));
        }
        if at.is_none()
            && self
                .proc(thread_id)
                .is_some_and(|p| p.alive() && lock(&p.st).turn)
        {
            return Err(AdapterError::failed("cannot fork while a turn runs"));
        }
        // a fork of a fork that has not run yet branches from the same thread
        let (from, parent_turn) =
            parse_fork_session(session).unwrap_or_else(|| (session.to_string(), None));
        let Some(at) = at else {
            return Ok(fork_session(&from, parent_turn.as_deref()));
        };
        let turns = codex_thread_turns(&self.inner.cfg, &from)
            .ok_or_else(|| AdapterError::failed(format!("cannot read codex thread {from}")))?;
        let turn = codex_fork_turn(&turns, at)
            .ok_or_else(|| AdapterError::failed("cannot find that message in the codex thread"))?;
        Ok(fork_session(&from, Some(&turn)))
    }
}

impl Steer for CodexAdapter {
    fn can_steer_during_startup(&self) -> bool {
        true
    }

    /// `turn/steer` folds the text into the running turn (no new turn, no extra `finished`).
    fn steer(&self, spec: RunSpec, _emit: Emit) -> Result<(), AdapterError> {
        let p = self
            .proc(&spec.thread_id)
            .filter(|p| p.alive())
            .ok_or_else(|| AdapterError::failed("no running codex turn to steer"))?;
        let mut st = lock(&p.st);
        // The worker can still be verifying its account. Wait on this child,
        // then check that its turn is still active before sending anything.
        if st.turn && st.turn_id.is_none() && !p.first_turn.is_set() {
            drop(st);
            p.first_turn.wait(10.0);
            st = lock(&p.st);
        }
        let (Some(tid), Some(turn), true) = (st.thread.clone(), st.turn_id.clone(), st.turn) else {
            return Err(AdapterError::failed("no running codex turn to steer"));
        };
        let line = st.rpc(
            "turn/steer",
            json!({"threadId": tid, "expectedTurnId": turn,
                   "input": [{"type": "text", "text": spec.prompt}]}),
            Call::Other,
        );
        p.send(&mut st, line)
    }
}

impl Interrupt for CodexAdapter {
    fn interrupt(&self, thread_id: &str, level: InterruptLevel) -> Result<bool, AdapterError> {
        if level == InterruptLevel::Hard {
            return self.stop(thread_id, None);
        }
        let Some(p) = self.proc(thread_id).filter(|p| p.alive()) else {
            return Ok(false);
        };
        let mut st = lock(&p.st);
        if !st.turn {
            return Ok(false);
        }
        if !st.interrupting {
            p.interrupt(&mut st)?;
        }
        Ok(true)
    }
}

impl Respond for CodexAdapter {
    /// Answer an open server request. False when Codex no longer waits on it.
    fn respond(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &Answer,
    ) -> Result<bool, AdapterError> {
        let Some(p) = self.proc(thread_id) else {
            return Ok(false);
        };
        let st = lock(&p.st);
        let Some(ask) = st.asks.get(request_id).cloned() else {
            return Ok(false);
        };
        let line = json!({"id": ask.rpc_id, "result": answer_result(&ask, decision)});
        p.write(&line.to_string())?;
        drop(st);
        let mut st = lock(&p.st);
        st.asks.remove(request_id);
        st.clock.resume(request_id);
        Ok(true)
    }
}

/// Text of a rollout `content` array (`input_text` / `output_text` blocks).
fn content_text(content: Option<&Value>) -> Option<String> {
    let parts: Vec<&str> = content?
        .as_array()?
        .iter()
        .filter_map(|b| str_of(b, "text"))
        .collect();
    let t = parts.join("\n");
    (!t.trim().is_empty()).then_some(t)
}

/// User text Codex adds itself (AGENTS.md, environment context), not typed by a person.
fn injected(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('<') || t.starts_with("# AGENTS.md")
}

/// One rollout file (`rollout-<time>-<id>.jsonl`) to a session item. None when it has no
/// `session_meta` line with an id and a folder.
pub fn read_rollout(path: &Path) -> Option<SessionInfo> {
    let f = fs::File::open(path).ok()?;
    let mut info = SessionInfo {
        status_source: Some("files".into()),
        ..SessionInfo::default()
    };
    let mut last_at: Option<String> = None;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(t) = str_of(&v, "timestamp") {
            last_at = Some(t.to_string());
        }
        let payload = v.get("payload").cloned().unwrap_or(json!({}));
        match str_of(&v, "type") {
            Some("session_meta") => {
                info.session = str_of(&payload, "id").unwrap_or("").to_string();
                info.project_path = str_of(&payload, "cwd").unwrap_or("").to_string();
                info.created_at = str_of(&payload, "timestamp")
                    .and_then(parse_iso)
                    .map(iso)
                    .or_else(|| str_of(&v, "timestamp").and_then(parse_iso).map(iso));
            }
            Some("event_msg") => match str_of(&payload, "type") {
                Some("thread_settings_applied") => {
                    if let Some(m) = payload
                        .get("thread_settings")
                        .and_then(|s| str_of(s, "model"))
                    {
                        info.model = Some(m.to_string());
                    }
                }
                Some("item_completed") => {
                    let item = payload.get("item").cloned().unwrap_or(json!({}));
                    let text = content_text(item.get("content"))
                        .or_else(|| str_of(&item, "text").map(String::from));
                    match (str_of(&item, "type"), text) {
                        (Some("UserMessage"), Some(t)) if !injected(&t) => {
                            if info.title.is_none() {
                                info.title = Some(cut(t.trim(), 80));
                            }
                            info.last_user = Some(cut(&t, 500));
                        }
                        (Some("AgentMessage"), Some(t)) => info.last_agent = Some(cut(&t, 500)),
                        _ => {}
                    }
                }
                Some("task_complete") => {
                    if let Some(t) = str_of(&payload, "last_agent_message") {
                        info.last_agent = Some(cut(t, 500));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    info.updated_at = last_at.as_deref().and_then(parse_iso).map(iso);
    if info.updated_at.is_none()
        && let Ok(t) = fs::metadata(path).and_then(|m| m.modified())
        && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
    {
        info.updated_at = Some(iso(d.as_secs_f64()));
    }
    (!info.session.is_empty() && !info.project_path.is_empty()).then_some(info)
}

/// Every `rollout-*.jsonl` under `dir` (Codex files them by `YYYY/MM/DD`).
fn rollouts(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.filter_map(Result::ok) {
        let path = e.path();
        if path.is_dir() {
            if depth < 4 {
                rollouts(&path, out, depth + 1);
            }
        } else if path.extension().and_then(|x| x.to_str()) == Some("jsonl")
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-"))
        {
            out.push(path);
        }
    }
}

impl Sessions for CodexAdapter {
    /// Codex threads from the rollout files, started anywhere (terminal, IDE, Awaito). `running`
    /// is known only for threads this adapter runs; others are left unknown.
    fn sessions(&self, project_path: Option<&str>) -> Vec<SessionInfo> {
        let mut files = vec![];
        rollouts(&self.inner.codex_home().join("sessions"), &mut files, 0);
        let want = project_path.map(realpath);
        let ours: HashMap<String, bool> = lock(&self.inner.procs)
            .values()
            .filter_map(|p| {
                let st = lock(&p.st);
                st.thread.clone().map(|t| (t, st.turn))
            })
            .collect();
        let mut out = vec![];
        for path in files {
            if let Some(mut info) = self.inner.read_cached(&path)
                && want
                    .as_ref()
                    .is_none_or(|w| realpath(&info.project_path) == *w)
            {
                if let Some(turn) = ours.get(&info.session) {
                    info.running = Some(*turn);
                }
                out.push(info);
            }
        }
        out
    }
}

/// Ask a short-lived `codex app-server` for `model/list` (the picker's list, hidden ones left
/// out). No model call, no thread.
fn codex_models(cfg: &CodexConfig) -> Vec<Value> {
    let mut cmd = Command::new(&cfg.bin);
    cmd.arg("app-server")
        .args(&cfg.extra_args)
        .envs(cfg.env.iter().map(|(k, v)| (k, v)))
        .current_dir(std::env::temp_dir());
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"clientInfo": {"name": "awaito", "title": "Awaito",
                                         "version": env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc": "2.0", "method": "initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "model/list", "params": {"limit": 200}}),
    ];
    let got = probe_json(cmd, &lines, Duration::from_secs(20), |v| {
        (v["id"] == 2).then(|| v["result"]["data"].clone())
    });
    codex_model_list(
        got.as_ref()
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    )
}

/// Ask a short-lived `codex app-server` for `account/rateLimits/read` (no model call, no
/// thread). None when it fails or times out.
fn codex_rate_limits(cfg: &CodexConfig) -> Option<Value> {
    let mut cmd = Command::new(&cfg.bin);
    cmd.arg("app-server")
        .args(&cfg.extra_args)
        .envs(cfg.env.iter().map(|(k, v)| (k, v)))
        .current_dir(std::env::temp_dir());
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"clientInfo": {"name": "awaito", "title": "Awaito",
                                         "version": env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc": "2.0", "method": "initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "account/rateLimits/read",
               "params": {"excludeResetCreditDetails": true}}),
    ];
    let got = probe_json(cmd, &lines, Duration::from_secs(20), |v| {
        // an error answer ends the wait too (as null)
        (v["id"] == 2).then(|| v.get("result").cloned().unwrap_or(Value::Null))
    })?;
    limits_from_read(&got)
}

/// The `rateLimits` of an `account/rateLimits/read` result (same shape as the
/// `account/rateLimits/updated` notification), else its `codex` bucket.
fn limits_from_read(result: &Value) -> Option<Value> {
    result
        .get("rateLimits")
        .filter(|r| r.is_object())
        .or_else(|| {
            result
                .get("rateLimitsByLimitId")
                .and_then(|m| m.get("codex"))
                .filter(|r| r.is_object())
        })
        .cloned()
}

/// `model/list` data in the engine's shape (see `Adapter::models`).
fn codex_model_list(raw: &[Value]) -> Vec<Value> {
    raw.iter()
        .filter(|m| !m["hidden"].as_bool().unwrap_or(false))
        .filter_map(|m| {
            let id = m["model"]
                .as_str()
                .or(m["id"].as_str())
                .filter(|v| !v.is_empty())?;
            let efforts: Vec<Value> = m["supportedReasoningEfforts"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|e| e["reasoningEffort"].clone())
                        .filter(|e| e.is_string())
                        .collect()
                })
                .unwrap_or_default();
            let fast = m["serviceTiers"].as_array().is_some_and(|t| !t.is_empty());
            Some(json!({
                "id": id,
                "name": m["displayName"].as_str().unwrap_or(id),
                "description": m["description"].as_str().unwrap_or(""),
                "efforts": efforts,
                "defaultEffort": m["defaultReasoningEffort"],
                "fast": fast,
                "more": false,
                "default": m["isDefault"].as_bool().unwrap_or(false),
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as M;

    const FIX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex/0.172.0");

    fn lines(name: &str) -> Vec<Value> {
        fs::read_to_string(format!("{FIX}/{name}.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    #[test]
    fn plan_first_only_on_read_only_and_only_final_proposals() {
        let (p, sh) = bare();
        let event = json!({"method":"item/completed","params":{
            "item":{"type":"plan","id":"p1","text":"Write tests"}}});
        assert!(on_line(&p, &sh, &event).1.is_empty());
        {
            let mut st = lock(&p.st);
            st.ready = false;
            st.plan_first = Some(true);
            st.access = Access::Full;
            assert!(p.start_turn(&mut st, "plan", None, None, None).is_err());
            st.access = Access::ReadOnly;
            assert!(p.start_turn(&mut st, "plan", None, None, None).is_err());
            st.model = Some("default-model".into());
            p.start_turn(&mut st, "plan", None, Some("low".into()), None).unwrap();
            let msg: Value = serde_json::from_str(st.outbox.last().unwrap()).unwrap();
            let mode = &msg["params"]["collaborationMode"];
            assert_eq!(mode["mode"], "plan");
            assert_eq!(mode["settings"]["model"], "default-model");
            assert_eq!(mode["settings"]["reasoning_effort"], "low");
        }
        let mut incomplete = event.clone();
        incomplete["method"] = json!("item/started");
        assert!(on_line(&p, &sh, &incomplete).1.is_empty());
        incomplete["method"] = json!("item/completed");
        incomplete["params"]["item"]["text"] = json!(" ");
        assert!(on_line(&p, &sh, &incomplete).1.is_empty());
        assert_eq!(on_line(&p, &sh, &event).1,
            vec![json!({"kind":"text","text":"Write tests","proposedPlan":true,"planId":"p1"})]);
        let mut st = lock(&p.st);
        st.plan_first = Some(false);
        p.start_turn(&mut st, "go", Some("selected".into()), None, None).unwrap();
        let msg: Value = serde_json::from_str(st.outbox.last().unwrap()).unwrap();
        assert_eq!(msg["params"]["collaborationMode"]["mode"], "default");
        assert_eq!(msg["params"]["collaborationMode"]["settings"]["model"], "selected");
    }

    #[test]
    fn plan_notifications_and_edit_output() {
        let (p, sh) = bare();
        let plan = on_line(&p, &sh, &json!({"method":"turn/plan/updated",
            "params":{"plan":[{"step":"Check changes","status":"inProgress"}]}})).1;
        assert_eq!(plan[0]["tasks"][0]["status"], "running");
        let events = on_line(&p, &sh, &json!({"method":"item/completed","params":{
            "item":{"type":"fileChange","id":"c","changes":[{"path":"test","diff":"+hello"}]}}})).1;
        assert_eq!(events[0]["text"], "test\n+hello");
    }

    /// A proc with no child: writes go nowhere (stdin None), so only events are checked.
    fn bare() -> (Proc, Shared) {
        let p = Proc {
            pid: 0,
            child: M::new(None),
            stdin: M::new(None),
            st: M::new(ProcState {
                turn: true,
                ready: true,
                thread: Some("01a22f66-0bc7-75e0-b180-7482547e584d".into()),
                ..ProcState::default()
            }),
            stderr: M::new(VecDeque::new()),
            exited: Flag::default(),
            first_turn: Flag::default(),
            summary: CodexConfig::default().reasoning_summary,
        };
        let sh = Shared {
            cfg: CodexConfig::default(),
            procs: M::new(HashMap::new()),
            avail: M::new(None),
            limits: M::new(json!({})),
            limits_st: M::default(),
            seen: M::new(HashMap::new()),
            models: Arc::default(),
        };
        (p, sh)
    }

    #[test]
    fn scoped_turn_ready_only_when_the_provider_answers() {
        let (p, sh) = bare();
        assert!(!p.first_turn.is_set());
        on_line(
            &p,
            &sh,
            &json!({"method":"turn/started","params":{"turn":{"id":"new"}}}),
        );
        assert!(p.first_turn.is_set());
        assert_eq!(lock(&p.st).turn_id.as_deref(), Some("new"));
    }

    #[test]
    fn unverified_account_drops_the_pending_prompt() {
        let (p, sh) = bare();
        {
            let mut st = lock(&p.st);
            st.expected_account = Some("pinned".into());
            st.calls.insert(1, Call::Account);
            st.queued = Some(("private".into(), None, None));
            st.opener = Some(("thread/start".into(), json!({})));
        }
        on_line(&p, &sh, &json!({"id":1,"result":{"account":null}}));
        let st = lock(&p.st);
        assert!(st.queued.is_none() && st.opener.is_none());
        assert!(st.error.as_deref().unwrap().contains("account mismatch"));
    }

    fn replay(name: &str) -> (Vec<Value>, Shared) {
        let (p, sh) = bare();
        let mut evs = vec![];
        for v in lines(name) {
            evs.extend(on_line(&p, &sh, &v).1);
        }
        (evs, sh)
    }

    #[test]
    fn image_view_pairs_started_and_completed_and_handles_completed_only() {
        let (p, sh) = bare();
        let emit = |method: &str, id: &str| {
            on_line(&p, &sh, &json!({"method":method,"params":{"item":{
                "type":"imageView","id":id,"path":"file:///tmp/A%20B.png"
            }}})).1
        };
        let start = emit("item/started", "v");
        assert_eq!(kinds(&start), ["tool"]);
        assert_eq!(start[0]["mediaPaths"][0], "file:///tmp/A%20B.png");
        assert_eq!(kinds(&emit("item/completed", "v")), ["tool_result"]);
        let pair = emit("item/completed", "w");
        assert_eq!(kinds(&pair), ["tool", "tool_result"]);
        assert_eq!(pair[0]["name"], "ViewImage");
        assert_eq!(pair[0]["id"], pair[1]["id"]);
        assert_eq!(pair[1]["error"], false);
    }

    fn kinds(evs: &[Value]) -> Vec<&str> {
        evs.iter().filter_map(|e| str_of(e, "kind")).collect()
    }

    #[test]
    fn ok_turn_is_text_then_finished() {
        let (evs, sh) = replay("app_ok");
        assert_eq!(kinds(&evs), ["text", "context", "finished"]);
        assert_eq!(evs[1]["window"], 475000);
        let f = &evs[2];
        assert_eq!(f["ok"], true);
        assert_eq!(f["stop_reason"], "end_turn");
        assert_eq!(f["text"], "OK");
        assert!(f["usage"]["output_tokens"].as_u64().is_some());
        assert_eq!(lock(&sh.limits)["primary"]["usedPercent"], 4);
    }

    #[test]
    fn reasoning_summaries_are_thinking_in_stream_order() {
        // recorded on 0.173.0 with `turn/start` `summary: "auto"`
        let (p, sh) = bare();
        lock(&p.st).thread = Some("01a260d8-63fd-74f2-b46a-695d62405d70".into());
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/codex/0.173.0/app_reasoning.jsonl"
        );
        let mut evs = vec![];
        for l in fs::read_to_string(path).unwrap().lines() {
            evs.extend(on_line(&p, &sh, &serde_json::from_str(l).unwrap()).1);
        }
        let k: Vec<&str> = kinds(&evs)
            .into_iter()
            .filter(|k| *k != "context")
            .collect();
        assert_eq!(
            k,
            [
                "thinking",
                "text",
                "tool",
                "tool_result",
                "thinking",
                "text",
                "finished"
            ]
        );
        let th: Vec<&Value> = evs.iter().filter(|e| e["kind"] == "thinking").collect();
        assert_eq!(th[0]["text"], "**Clarifying prime interpretation**");
        assert_eq!(
            th[1]["text"],
            "**Checking the prime subset**\n\n**Resolving the factor interpretation**"
        );
        assert!(th.iter().all(|e| e.get("parent").is_none()));
    }

    #[test]
    fn reasoning_falls_back_to_content_and_skips_empty() {
        let item = |v: Value| reasoning_event(&v);
        assert_eq!(
            item(json!({"type": "reasoning", "summary": [], "content": ["a ", "", " b"]})).unwrap()
                ["text"],
            "a\n\nb"
        );
        assert!(item(json!({"type": "reasoning", "summary": [" "], "content": []})).is_none());
        assert!(item(json!({"type": "reasoning", "id": "rs_1"})).is_none());
        assert!(item(json!({"type": "agentMessage", "summary": ["x"]})).is_none());
    }

    #[test]
    fn turn_start_asks_for_reasoning_summaries() {
        let (p, _) = bare();
        let mut st = lock(&p.st);
        st.ready = false; // the line waits in the outbox
        p.start_turn(&mut st, "hi", None, None, None).unwrap();
        let line: Value = serde_json::from_str(st.outbox.last().unwrap()).unwrap();
        assert_eq!(line["method"], "turn/start");
        assert_eq!(line["params"]["summary"], "detailed");
        assert_eq!(
            CodexConfig::default().reasoning_summary.as_deref(),
            Some("detailed")
        );
    }

    /// An `account/rateLimits/read` result as codex 0.173.0 answers it.
    fn read_result() -> Value {
        let rl = json!({"limitId": "codex", "planType": "pro",
            "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1796107831},
            "secondary": {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 1796500000}});
        json!({"rateLimits": rl, "rateLimitsByLimitId": {"codex": rl}, "accountId": null})
    }

    #[test]
    fn rate_limits_read_is_parsed_like_the_notification() {
        let rl = limits_from_read(&read_result()).unwrap();
        let ws = windows(&rl);
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0], ("five_hour".into(), 12.0, Some(1796107831.0)));
        assert_eq!(ws[1].0, "seven_day");
        let only_bucket = json!({"rateLimitsByLimitId": {"codex": rl.clone()}});
        assert_eq!(limits_from_read(&only_bucket), Some(rl));
        assert_eq!(limits_from_read(&Value::Null), None);
        assert_eq!(limits_from_read(&json!({"rateLimits": null})), None);
    }

    #[test]
    fn limits_are_read_when_missing_or_stale_and_not_after_a_recent_failure() {
        let mut st = LimitsState::default();
        assert!(st.wants_read(1000.0), "nothing stored yet");
        st.reading = true;
        assert!(!st.wants_read(1000.0), "one read at a time");
        st.reading = false;
        st.at = Some(1000.0);
        assert!(!st.wants_read(1059.0));
        assert!(st.wants_read(1060.0), "older than a minute");
        st.failed_at = Some(1050.0);
        assert!(!st.wants_read(1100.0), "failed 50 s ago");
        assert!(st.wants_read(1110.0));
    }

    #[test]
    fn a_notification_newer_than_the_read_wins() {
        let (_, sh) = bare();
        let rl = limits_from_read(&read_result()).unwrap();
        // a notification lands while a read sent at 100 is out
        lock(&sh.limits_st).reading = true;
        sh.set_limits(json!({"primary": {"usedPercent": 99}}), 105.0);
        sh.finish_read(Some(rl.clone()), 100.0, 110.0);
        assert_eq!(lock(&sh.limits)["primary"]["usedPercent"], 99);
        assert!(!lock(&sh.limits_st).reading);
        // a read sent after the notification replaces it, stamped when it came back
        sh.finish_read(Some(rl.clone()), 106.0, 108.0);
        assert_eq!(*lock(&sh.limits), rl);
        assert_eq!(lock(&sh.limits_st).at, Some(108.0));
        // a failure keeps the limits and holds off the next read
        sh.finish_read(None, 200.0, 201.0);
        assert_eq!(*lock(&sh.limits), rl);
        assert_eq!(lock(&sh.limits_st).failed_at, Some(201.0));
    }

    #[test]
    fn refresh_runs_in_the_background_one_at_a_time() {
        let (_, sh) = bare();
        let sh = Arc::new(sh);
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let t0 = crate::time::now();
        assert!(refresh_limits(&sh, t0, move || {
            go_rx.recv().unwrap();
            limits_from_read(&read_result())
        }));
        // the caller was not blocked, and a second call does not start another read
        assert!(lock(&sh.limits_st).reading);
        assert!(!refresh_limits(&sh, t0, || panic!("second read")));
        go_tx.send(()).unwrap();
        let wait = Instant::now();
        while lock(&sh.limits_st).reading && wait.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        let a = CodexAdapter {
            name: "codex".into(),
            inner: sh,
        };
        let u = a.usage(); // fresh now: no read (the default bin is never spawned)
        assert_eq!(u["windows"][0]["scope"], "five_hour");
        assert_eq!(u["windows"][0]["used"], 0.12);
        assert_eq!(u["windows"][1]["scope"], "seven_day");
        assert!(u["windows"][0]["at"].is_string());
        assert!(!lock(&a.inner.limits_st).reading);
        // a failed read waits a minute
        let sh = &a.inner;
        assert!(refresh_limits(sh, t0 + 120.0, move || {
            done_tx.send(()).unwrap();
            None
        }));
        done_rx.recv().unwrap();
        let wait = Instant::now();
        while lock(&sh.limits_st).reading && wait.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        assert!(!refresh_limits(sh, crate::time::now() + 30.0, || panic!(
            "too soon"
        )));
    }

    /// Live: reads the real Codex rate limits without a turn. Run with
    /// `cargo test --lib live_usage_without_a_turn -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_usage_without_a_turn() {
        let a = CodexAdapter::new(CodexConfig::default());
        println!("first:  {}", a.usage());
        let end = Instant::now() + Duration::from_secs(20);
        while lock(&a.inner.limits_st).reading && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(200));
        }
        let u = a.usage();
        println!("second: {u:#}");
        assert!(u["windows"].is_array());
    }

    #[test]
    fn approval_is_a_permission_request_then_resolved() {
        let (evs, _) = replay("app_approval");
        let k = kinds(&evs);
        assert_eq!(
            k,
            [
                "text",
                "tool",
                "request",
                "request_closed",
                "tool_result",
                "context",
                "text",
                "context",
                "finished"
            ]
        );
        let r = &evs[2];
        assert_eq!(r["type"], "permission");
        assert_eq!(r["id"], "codex_0");
        assert_eq!(r["summary"], "Run: touch spike.txt");
        assert_eq!(r["payload"]["cwd"], "/tmp/awaito-codex-proj");
        assert_eq!(evs[1]["name"], "Bash");
        assert_eq!(evs[4]["id"], evs[1]["id"]);
        assert_eq!(evs[6]["text"], "DONE");
    }

    #[test]
    fn interrupted_turn_ends_interrupted() {
        let (evs, _) = replay("app_interrupt");
        let f = evs.last().unwrap();
        assert_eq!(f["kind"], "finished");
        assert_eq!(f["stop_reason"], "interrupted");
        assert_eq!(f["stopped"], true);
    }

    #[test]
    fn token_usage_is_context_and_compaction_takes_the_next_one_as_after() {
        let (p, sh) = bare();
        lock(&p.st).thread = Some("x".into());
        let usage = |n: u64| {
            json!({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {
            "last": {"totalTokens": n, "inputTokens": n, "cachedInputTokens": 0, "outputTokens": 0},
            "modelContextWindow": 272000}}})
        };
        let evs = on_line(&p, &sh, &usage(200_000)).1;
        assert_eq!(kinds(&evs), ["context"]);
        assert_eq!(
            (evs[0]["used"].as_u64(), evs[0]["window"].as_u64()),
            (Some(200_000), Some(272_000))
        );
        let note =
            json!({"method": "thread/compacted", "params": {"threadId": "x", "turnId": "t"}});
        let evs = on_line(&p, &sh, &note).1;
        assert_eq!(
            (evs[0]["state"].as_str(), evs[0]["before"].as_u64()),
            (Some("running"), Some(200_000))
        );
        assert!(
            on_line(&p, &sh, &note).1.is_empty(),
            "one compaction, one event"
        );
        let evs = on_line(&p, &sh, &usage(30_000)).1;
        assert_eq!(kinds(&evs), ["compaction", "context"]);
        assert_eq!(
            (evs[0]["state"].as_str(), evs[0]["after"].as_u64()),
            (Some("done"), Some(30_000))
        );
    }

    #[test]
    fn codex_subagent_activity_routes_child_steps_and_finishes_only_its_row() {
        let (p, sh) = bare();
        let parent = lock(&p.st).thread.clone().unwrap();
        let item = |thread: &str, item: Value| {
            on_line(&p,&sh,&json!({"method":"item/completed","params":{"threadId":thread,"item":item}})).1
        };
        let ev = item(&parent,json!({"type":"subAgentActivity","kind":"started",
            "agentPath":"/root/reviewer","agentThreadId":"c","id":"s"}));
        let row = ev[0]["id"].clone();
        assert_eq!(ev[0]["name"],"reviewer");
        let ev = item(&parent,json!({"type":"collabAgentToolCall","id":"spawn","tool":"spawnAgent",
            "receiverThreadIds":["c"],"status":"completed","agentsStates":{},"prompt":"Review"}));
        assert_eq!(ev[0]["id"],row);
        assert_eq!(ev[0]["prompt"],"Review");
        let msg = json!({"type":"agentMessage","text":"Reviewed","id":"x"});
        assert!(item("stranger",msg.clone()).is_empty());
        let step = item("c",msg);
        assert_eq!(step[0]["parent"],row);
        assert_eq!(step[0]["kind"],"step");
        let end = on_line(&p,&sh,&json!({"method":"turn/completed","params":{
            "threadId":"c","turn":{"status":"completed"}}})).1;
        assert_eq!(end[0]["state"],"done");
        assert_eq!(end[0]["id"],row);
        assert!(lock(&p.st).turn);
        let follow = item(&parent,json!({"type":"subAgentActivity","kind":"started",
            "agentPath":"/root/reviewer","agentThreadId":"c","id":"s2"}));
        assert_ne!(follow[0]["id"],row);
    }

    #[test]
    fn child_completion_cannot_finish_parent_turn() {
        let (p, sh) = bare();
        let parent = lock(&p.st).thread.clone().unwrap();
        let send = |method: &str, id: &str, turn: &str| {
            on_line(&p, &sh, &json!({"method":method, "params":{
                "threadId":id, "turn":{"id":turn,"status":"completed"}
            }})).1
        };
        send("turn/started", &parent, "main");
        send("turn/started", "child", "sub");
        assert!(send("turn/completed", "child", "sub").is_empty());
        assert!(lock(&p.st).turn);
        assert_eq!(lock(&p.st).turn_id.as_deref(), Some("main"));
        let done = send("turn/completed", &parent, "main");
        assert_eq!(done.iter().filter(|e| e["kind"] == "finished").count(), 1);
        assert!(!lock(&p.st).turn);
    }

    #[test]
    fn turn_usage_adds_up_its_calls_and_times_the_model_without_tools() {
        let (p, sh) = bare();
        let usage = |total: u64, inp: u64, cached: u64, out: u64| {
            json!({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {
            "total": {"totalTokens": total},
            "last": {"totalTokens": inp + out, "inputTokens": inp, "cachedInputTokens": cached,
                     "outputTokens": out},
            "modelContextWindow": 272000}}})
        };
        let item = |m: &str| {
            json!({"method": m, "params": {"item": {"id": "c1", "type": "commandExecution",
                   "command": "sleep 1", "status": "inProgress"}}})
        };
        on_line(
            &p,
            &sh,
            &json!({"method": "turn/started", "params": {"turn": {"id": "t"}}}),
        );
        thread::sleep(Duration::from_millis(30));
        on_line(&p, &sh, &usage(1_100, 1_000, 400, 100));
        on_line(&p, &sh, &item("item/started"));
        thread::sleep(Duration::from_millis(300));
        on_line(&p, &sh, &item("item/completed"));
        // a repeat of the same call (same total) is not counted twice
        on_line(&p, &sh, &usage(1_100, 1_000, 400, 100));
        thread::sleep(Duration::from_millis(30));
        on_line(&p, &sh, &usage(2_350, 1_200, 1_000, 50));
        let done = json!({"method": "turn/completed", "params": {"turn": {"id": "t", "status": "completed"}}});
        let evs = on_line(&p, &sh, &done).1;
        let f = evs
            .iter()
            .find(|e| e["kind"] == "finished")
            .expect("finished");
        let u = &f["usage"];
        assert_eq!(
            (
                u["input_tokens"].as_u64(),
                u["cache_read_input_tokens"].as_u64(),
                u["output_tokens"].as_u64()
            ),
            (Some(800), Some(1_400), Some(150))
        );
        let ms = u["api_ms"].as_u64().expect("api_ms");
        assert!((50..250).contains(&ms), "the tool run is left out: {ms}ms");
    }

    #[test]
    fn compaction_item_started_then_usage_then_completed_is_one_compaction() {
        // the order a real codex 0.173 app-server sent for thread/compact/start (9 Dec 2026)
        let (p, sh) = bare();
        lock(&p.st).thread = Some("x".into());
        let usage = |n: u64| {
            json!({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {
            "last": {"totalTokens": n, "inputTokens": n, "cachedInputTokens": 0, "outputTokens": 0},
            "modelContextWindow": 272000}}})
        };
        let item = |m: &str| {
            json!({"method": m, "params": {"threadId": "x", "turnId": "t",
            "item": {"type": "contextCompaction", "id": "c1"}}})
        };
        on_line(&p, &sh, &usage(150_000));
        let evs = on_line(&p, &sh, &item("item/started")).1;
        assert_eq!(
            (evs[0]["state"].as_str(), evs[0]["before"].as_u64()),
            (Some("running"), Some(150_000))
        );
        let evs = on_line(&p, &sh, &usage(20_000)).1;
        assert_eq!(kinds(&evs), ["compaction", "context"]);
        assert_eq!(evs[0]["after"].as_u64(), Some(20_000));
        assert!(
            on_line(&p, &sh, &item("item/completed")).1.is_empty(),
            "item/completed of the same compaction adds nothing"
        );
    }

    #[test]
    fn usage_limit_finish_has_an_error_kind() {
        let (evs, _) = replay("app_usage_limit");
        assert_eq!(evs[1]["errorInfo"]["kind"], "usage_limit");
    }

    #[test]
    fn retried_errors_are_retry_events_and_final_ones_have_a_kind() {
        let (p, sh) = bare();
        let retry = json!({"method": "error", "params": {"willRetry": true, "error": {
            "message": "stream disconnected before completion",
            "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 502}}}}});
        let evs = on_line(&p, &sh, &retry).1;
        assert_eq!(kinds(&evs), ["retry"]);
        assert_eq!(evs[0]["errorInfo"]["kind"], "network");
        assert_eq!(evs[0]["errorInfo"]["status"], 502);
        let fail = json!({"method": "error", "params": {"willRetry": false, "error": {
            "message": "Context window exceeded", "codexErrorInfo": "contextWindowExceeded"}}});
        assert!(on_line(&p, &sh, &fail).1.is_empty());
        let done = json!({"method": "turn/completed", "params": {"turn": {"id": "t", "status": "failed"}}});
        let evs = on_line(&p, &sh, &done).1;
        let fin = evs.iter().find(|e| e["kind"] == "finished").unwrap();
        assert_eq!(fin["errorInfo"]["kind"], "context_overflow");
        assert_eq!(fin["error"], "Context window exceeded");
    }

    #[test]
    fn usage_limit_blocks_with_reason() {
        let (evs, sh) = replay("app_usage_limit");
        assert_eq!(kinds(&evs), ["limit", "finished"]);
        let l = &evs[0];
        assert_eq!(l["state"], "blocked");
        assert_eq!(l["scope"], "five_hour");
        assert_eq!(l["verified"], true);
        assert_eq!(l["info"]["reason"], "usage_limit");
        assert_eq!(l["info"]["type"], "rate_limit_reached");
        assert_eq!(l["reset_at"], iso(1796107831.0));
        assert_eq!(evs[1]["stop_reason"], "limit");
        assert_eq!(evs[1]["ok"], false);
        let a = CodexAdapter {
            name: "codex".into(),
            inner: Arc::new(sh),
        };
        assert_eq!(a.usage()["windows"][0]["status"], "rejected");
    }

    #[test]
    fn delegation_requires_a_one_time_decision() {
        let method = "mcpServer/elicitation/request";
        let mut form = json!({"serverName":"stavell","mode":"form",
          "requestedSchema":{"properties":{},"type":"object"},
          "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"delegate",
          "tool_params":{"request":"test","workers":[{"project":"demo"}]}}});
        let (_, ask, ev) = request_event(method, &form, &json!(9)).unwrap();
        assert_eq!(ev["type"], "permission");
        assert_eq!(ev["payload"]["onceOnly"], true);
        assert_eq!(ev["payload"]["input"], form["_meta"]["tool_params"]);
        assert_eq!(
            answer_result(&ask, &Answer::new(Decision::Accept)),
            json!({"action":"accept","content":{}})
        );
        for d in [Decision::Decline, Decision::AcceptForSession] {
            assert_eq!(
                answer_result(&ask, &Answer::new(d)),
                json!({"action":"decline"})
            );
        }
        for (key, val) in [
            ("mode", json!("url")),
            ("serverName", json!("other")),
            ("requestedSchema", json!({"properties":{"input":{}}})),
        ] {
            let mut invalid = form.clone();
            invalid[key] = val;
            assert!(request_event(method, &invalid, &json!(9)).is_none());
        }
        for action in ["schedule", "snooze", "restore", "steer", "workflow"] {
            form["_meta"]["tool_name"] = json!(action);
            let (_, ask, ev) = request_event(method, &form, &json!(9)).unwrap();
            assert_eq!(ev["payload"]["tool"], format!("mcp__stavell__{action}"));
            assert_eq!(ev["payload"]["onceOnly"], true);
            assert_eq!(
                answer_result(&ask, &Answer::new(Decision::AcceptForSession)),
                json!({"action":"decline"})
            );
        }
        form["_meta"]["tool_name"] = json!("other");
        assert!(request_event(method, &form, &json!(9)).is_none());
    }

    #[test]
    fn answers_have_the_wire_shape() {
        let perm = Ask {
            rpc_id: json!(0),
            stavell_once: false,
            question: false,
            qids: vec![],
        };
        assert_eq!(
            answer_result(&perm, &Answer::new(Decision::AcceptForSession)),
            json!({"decision": "acceptForSession"})
        );
        assert_eq!(
            answer_result(&perm, &Answer::new(Decision::Decline)),
            json!({"decision": "decline"})
        );
        let q = Ask {
            rpc_id: json!(7),
            stavell_once: false,
            question: true,
            qids: vec!["q1".into()],
        };
        assert_eq!(
            answer_result(&q, &Answer::option("Yes")),
            json!({"answers": {"q1": {"answers": ["Yes"]}}})
        );
        assert_eq!(
            answer_result(&q, &Answer::new(Decision::Cancel)),
            json!({"answers": {}})
        );
    }

    #[test]
    fn question_request_lists_first_options() {
        let params = json!({"questions": [{"id": "q1", "header": "Pick", "question": "Which?",
                            "options": [{"label": "A", "description": "first"}, {"label": "B"}]},
                           {"id": "q2", "question": "And?"}]});
        let (rid, ask, ev) =
            request_event("item/tool/requestUserInput", &params, &json!("r9")).unwrap();
        assert_eq!(rid, "codex_r9");
        assert_eq!(ask.qids, ["q1", "q2"]);
        assert_eq!(ev["type"], "question");
        assert_eq!(ev["summary"], "Which? (+1 more)");
        assert_eq!(
            ev["options"][0],
            json!({"id": "A", "label": "A", "description": "first"})
        );
        assert!(request_event("mcpServer/elicitation/request", &params, &json!(1)).is_none());
    }

    #[test]
    fn reads_a_rollout_file() {
        let path = Path::new(FIX).join(
            "sessions/2026/12/01/rollout-2026-12-01T07-47-41-01a22f64-bfa9-7941-a4a7-a9bce18c161c.jsonl",
        );
        let info = read_rollout(&path).unwrap();
        assert_eq!(info.session, "01a22f64-bfa9-7941-a4a7-a9bce18c161c");
        assert_eq!(info.project_path, "/tmp/awaito-codex-proj");
        assert_eq!(info.title.as_deref(), Some("Reply with OK only."));
        assert_eq!(info.last_user.as_deref(), Some("Now reply with TWO only."));
        assert_eq!(info.last_agent.as_deref(), Some("TWO"));
        assert_eq!(info.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(info.created_at.as_deref(), Some("2026-12-01T02:17:41Z"));
        assert_eq!(info.status_source.as_deref(), Some("files"));
    }

    #[test]
    fn access_maps_to_sandbox_and_policy() {
        assert_eq!(policy_for(Access::ReadOnly), ("read-only", "never"));
        assert_eq!(
            policy_for(Access::Supervised),
            ("workspace-write", "untrusted")
        );
        assert_eq!(
            policy_for(Access::AcceptEdits),
            ("workspace-write", "on-request")
        );
        assert_eq!(policy_for(Access::Full), ("danger-full-access", "never"));
    }

    #[test]
    fn shell_wrapper_is_dropped() {
        assert_eq!(
            unwrap_shell("/bin/zsh -lc 'touch spike.txt'"),
            "touch spike.txt"
        );
        assert_eq!(unwrap_shell("ls -la"), "ls -la");
    }

    #[test]
    fn error_kind_reads_string_and_object() {
        assert_eq!(
            error_kind(&json!({"codexErrorInfo": "usageLimitExceeded"})).as_deref(),
            Some("usageLimitExceeded")
        );
        assert_eq!(
            error_kind(&json!({"codexErrorInfo": {"httpConnectionFailed": {}}})).as_deref(),
            Some("httpConnectionFailed")
        );
        assert_eq!(error_kind(&json!({"codexErrorInfo": null})), None);
    }

    #[test]
    fn model_list_skips_hidden_and_reads_efforts() {
        let raw = vec![
            json!({"id": "gpt-a", "model": "gpt-a", "displayName": "GPT A", "isDefault": true,
                   "defaultReasoningEffort": "medium", "serviceTiers": ["fast"],
                   "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "ultra"}]}),
            json!({"id": "gpt-h", "model": "gpt-h", "hidden": true}),
            json!({"id": "gpt-b", "model": "gpt-b"}),
        ];
        let l = codex_model_list(&raw);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0]["default"], true);
        assert_eq!(l[0]["fast"], true);
        assert_eq!(l[0]["efforts"], json!(["low", "ultra"]));
        assert_eq!(l[0]["defaultEffort"], "medium");
        assert_eq!(l[1]["name"], "gpt-b");
        assert_eq!(l[1]["fast"], false);
    }

    /// Runs the real `codex` on PATH: `cargo test -- --ignored live_codex_models`.
    #[test]
    #[ignore]
    fn live_codex_models() {
        let l = codex_models(&CodexConfig::default());
        eprintln!("{}", serde_json::to_string_pretty(&l).unwrap());
        assert!(l.len() > 2);
    }

    #[test]
    fn web_search_late_queries_drive_labels_and_repeat_detection() {
        let (p, sh) = bare();
        let mut calls = health::Loops::default();
        let mut run = |id: &str, action: Value, results: Value| {
            let mut item = json!({"type":"webSearch","id":id,"query":""});
            let event = |method: &str, item: &Value| {
                let v = json!({"method":method,"params":{"threadId":"01a22f66-0bc7-75e0-b180-7482547e584d","item":item}});
                on_line(&p, &sh, &v).1.remove(0)
            };
            let start = event("item/started", &item);
            calls.call(id, "WebSearch", start["sig"].as_str().unwrap());
            item["action"] = action;
            item["results"] = results;
            let res = event("item/completed", &item);
            if let Some(sig) = res["sig"].as_str() {
                calls.refine(id, sig);
            }
            let hit = calls.result(id, res["digest"].as_str().unwrap());
            (res, hit)
        };
        for i in 0..5 {
            let q = format!("{} {i}", "q".repeat(180));
            let (res, hit) = run(
                &format!("q{i}"),
                json!({"type":"search","query":q}),
                Value::Null,
            );
            assert_eq!(res["summary"], q);
            assert!(hit.is_none());
        }
        for i in 0..5 {
            assert!(
                run(&format!("u{i}"), json!({"type":"other"}), Value::Null)
                    .1
                    .is_none()
            );
        }
        let batch = json!({"queries":["alpha","beta"]});
        for i in 0..3 {
            let (res, hit) = run(&format!("b{i}"), batch.clone(), json!([i]));
            assert_eq!(res["summary"], "alpha · beta");
            assert_eq!(res["text"], "1 result");
            assert!(hit.is_none());
        }
        assert!(run("x", batch.clone(), json!([2])).1.is_none());
        assert_eq!(run("y", batch, json!([2])).1.unwrap()["rule"], "repeat");
        assert_eq!(
            tool_event(&json!({"type":"webSearch","query":"early"})).unwrap()["summary"],
            "early"
        );
    }

    #[test]
    fn deltas_stream_as_partial_and_clear_on_item_completed() {
        let (p, sh) = bare();
        let me = "01a22f66-0bc7-75e0-b180-7482547e584d";
        let note = |method: &str, params: Value| json!({"method": method, "params": params});
        let lines = [
            note(
                "item/reasoning/summaryPartAdded",
                json!({"threadId": me, "itemId": "rs_1", "summaryIndex": 0}),
            ),
            note(
                "item/reasoning/summaryTextDelta",
                json!({"threadId": me, "itemId": "rs_1", "summaryIndex": 0, "delta": "**Plan**"}),
            ),
            note(
                "item/reasoning/summaryTextDelta",
                json!({"threadId": me, "itemId": "rs_1", "summaryIndex": 1, "delta": "Check it."}),
            ),
            // another thread's delta is not ours
            note(
                "item/agentMessage/delta",
                json!({"threadId": "other", "itemId": "msg_x", "delta": "nope"}),
            ),
            note(
                "item/completed",
                json!({"threadId": me, "item": {
                "type": "reasoning", "id": "rs_1", "summary": ["**Plan**", "Check it."]}}),
            ),
            note(
                "item/agentMessage/delta",
                json!({"threadId": me, "itemId": "msg_1", "delta": "Hello"}),
            ),
            note(
                "item/agentMessage/delta",
                json!({"threadId": me, "itemId": "msg_1", "delta": " there."}),
            ),
            note(
                "item/completed",
                json!({"threadId": me, "item": {
                "type": "agentMessage", "id": "msg_1", "text": "Hello there."}}),
            ),
        ];
        let mut evs = vec![];
        for v in &lines {
            evs.extend(on_line(&p, &sh, v).1);
        }
        let seen: Vec<String> = evs
            .iter()
            .filter(|e| ["partial", "thinking", "text"].contains(&e["kind"].as_str().unwrap()))
            .map(|e| {
                let k = if e["kind"] == "partial" {
                    format!("partial {}", e["block"].as_str().unwrap())
                } else {
                    e["kind"].as_str().unwrap().to_string()
                };
                format!("{k}:{}", e["text"].as_str().unwrap())
            })
            .collect();
        assert_eq!(
            seen,
            [
                "partial thinking:**Plan**",
                "partial thinking:**Plan**\n\nCheck it.",
                "thinking:**Plan**\n\nCheck it.",
                "partial text:Hello",
                "partial text:Hello there.",
                "text:Hello there.",
            ],
            "{evs:?}"
        );
        assert!(lock(&p.st).partial.is_none(), "cleared on item/completed");
    }
}

#[cfg(test)]
mod find_tests {
    use super::*;

    #[test]
    fn rollout_titles_match_the_first_prompt() {
        assert!(title_matches(
            "fix the pricing page",
            "fix the pricing page"
        ));
        assert!(title_matches("<ctx> fix it", "fix it"));
        let long = "word ".repeat(40);
        assert!(title_matches(&cut(long.trim(), 80), long.trim()));
        assert!(title_matches("fix the pri…", "fix the pricing page"));
        assert!(!title_matches("fix the pricing page", "something else"));
        assert!(!title_matches("anything", " "));
        assert!(!title_matches("…", "x"));
    }
}
