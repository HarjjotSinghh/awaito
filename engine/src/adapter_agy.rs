//! The Antigravity adapter: `agy acp`, the Agent Client Protocol (JSON-RPC 2.0 over stdio, one
//! JSON object per line). Wire traffic recorded from agy 1.5.28 is in
//! `tests/fixtures/agy/1.5.28`.
//!
//! One `agy acp` child per running thread. The child gets `initialize`, then `session/new` (a first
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
    buf: String,
    /// The thought being streamed: consecutive `agent_thought_chunk` text, one `thinking` event
    /// when anything else (message, tool call, plan, turn end) arrives.
    thought: String,
    /// The last message text of this turn.
    text: Option<String>,
    /// Tool calls already reported, and the ones whose result was sent.
    tools: HashSet<String>,
    tools_done: HashSet<String>,
    ctx_used: u64,
    ctx_window: Option<u64>,
    error: Option<String>,
    clock: ModelClock,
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
        if t.is_empty() {
            return None;
        }
        self.text = Some(t.to_string());
        Some(json!({"kind": "text", "text": t}))
    }

    /// Read agy's `configOptions` (from a session reply or a `config_option_update`).
    fn take_config(&mut self, opts: &Value) {
        for o in opts.as_array().into_iter().flatten() {
            let cur = str_of(o, "currentValue").map(String::from);
            match str_of(o, "id") {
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
        // the model first: a model change can reset the thinking level
        let (model, effort, mode) = (t.model.clone(), t.effort.clone(), t.mode.map(String::from));
        let (cm, ce, cmo) = (
            self.cur_model.clone(),
            self.cur_effort.clone(),
            self.cur_mode.clone(),
        );
        set("model", &model, &cm);
        set("thought_level", &effort, &ce);
        set("mode", &mode, &cmo);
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
            (None, Some("end_turn" | "max_tokens") | None) if err.is_none() => {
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
                    .and_then(|e| str_of(e, "message"))
                    .map(String::from)
                    .or_else(|| self.error.clone())
                    .unwrap_or_else(|| match reason {
                        Some("refusal") => "agy refused to continue the turn".to_string(),
                        Some(r) => format!("agy turn ended {r}"),
                        None => "agy turn failed".to_string(),
                    });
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
                ev["errorInfo"] = health::error_info(&health::Failure {
                    code: code.as_deref(),
                    message: &msg,
                    blocked,
                    ..health::Failure::default()
                });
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
        self.tools.clear();
        self.tools_done.clear();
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
}

impl Proc {
    /// Write one line. The caller holds `st` when order matters (lock order: `st`, then `stdin`).
    fn write(&self, line: &str) -> Result<(), AdapterError> {
        let mut g = lock(&self.stdin);
        let Some(w) = g.as_mut() else {
            return Err(AdapterError::failed("agy's stdin is closed"));
        };
        let res = w
            .write_all(line.as_bytes())
            .and_then(|_| w.write_all(b"\n"))
            .and_then(|_| w.flush());
        res.map_err(|e| AdapterError::failed(format!("cannot write to agy: {e}")))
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

/// The Antigravity adapter. Cheap to share: clones of the inner state go to reader threads.
pub struct AgyAdapter {
    name: String,
    inner: Arc<Shared>,
}

impl AgyAdapter {
    pub fn new(cfg: AgyConfig) -> Self {
        AgyAdapter::named("agy", cfg)
    }

    /// The same adapter under another name (tests register several).
    pub fn named(name: &str, cfg: AgyConfig) -> Self {
        AgyAdapter {
            name: name.into(),
            inner: Arc::new(Shared {
                cfg,
                procs: Mutex::new(HashMap::new()),
                avail: Mutex::new(None),
                models: Arc::default(),
            }),
        }
    }

    fn proc(&self, tid: &str) -> Option<Arc<Proc>> {
        lock(&self.inner.procs).get(tid).cloned()
    }

    /// The turn `spec` asks for: model split from its effort, and the mode for its access.
    fn turn_of(spec: &RunSpec) -> Turn {
        let effort = spec.effort.as_deref().filter(|e| !e.is_empty());
        let (model, effort) = match spec.model.as_deref().filter(|m| !m.is_empty()) {
            Some(m) => {
                let (m, e) = split_model(m, effort);
                (Some(m), e)
            }
            None => (None, effort.map(String::from)),
        };
        Turn {
            prompt: spec.prompt.clone(),
            model,
            effort,
            mode: mode_for(spec.access),
        }
    }

    /// Start a child for `spec` and register it, with a turn in flight for `spec.prompt`. With
    /// `resume`, the child reopens `spec.session`.
    fn spawn(&self, spec: &RunSpec, emit: Emit, resume: bool) -> Result<(), AdapterError> {
        let cfg = &self.inner.cfg;
        let session = spec.session.as_deref().filter(|s| !s.is_empty());
        if resume && session.is_none() {
            return Err(AdapterError::failed("no agy session to resume"));
        }
        let mut params = json!({"cwd": spec.project_path, "mcpServers": []});
        let opener = match session {
            Some(s) if resume => {
                params["sessionId"] = json!(s);
                ("session/resume".to_string(), params)
            }
            _ => ("session/new".to_string(), params),
        };
        let full = spec.access == Access::Full;
        let mut cmd = Command::new(&cfg.bin);
        cmd.arg("acp");
        if full {
            cmd.arg("--dangerously-skip-permissions");
        }
        cmd.args(&cfg.extra_args)
            .current_dir(&spec.project_path)
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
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
            return Err(AdapterError::failed("agy started without pipes"));
        };
        let proc = Arc::new(Proc {
            pid: child.id(),
            full,
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            st: Mutex::new(ProcState::default()),
            stderr: Mutex::new(VecDeque::new()),
            exited: Flag::default(),
        });
        {
            let mut st = lock(&proc.st);
            st.turn = true;
            st.emit = Some(emit);
            st.cwd = spec.project_path.clone();
            st.opener = Some(opener);
            st.queued = Some(Self::turn_of(spec));
            let init = st.rpc(
                "initialize",
                json!({"protocolVersion": 1,
                       "clientCapabilities": {"fs": {"readTextFile": false,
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
        let (emit, events) = on_line(&p, &v);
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
                let mut msg = st
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("agy exited (code {code}) before the turn ended"));
                let tail = p.stderr_tail();
                if st.error.is_none() && !tail.is_empty() {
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
    let input = tc.get("rawInput").unwrap_or(&Value::Null);
    ev["sig"] = json!(health::signature(&name, input));
    ev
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
    let shown: String = tc
        .get("content")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|c| c.get("content").and_then(|b| str_of(b, "text")))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|s| !s.is_empty())
        .or_else(|| str_of(raw, "output").map(String::from))
        .unwrap_or_default();
    let body = format!("{shown}|{raw}|{}", str_of(tc, "status").unwrap_or(""));
    let mut ev = json!({"kind": "tool_result", "id": id, "error": failed,
                        "digest": format!("{:016x}", health::fnv(&body))});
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
fn request_event(params: &Value, rpc_id: &Value) -> (String, Ask, Value) {
    let rid = match rpc_id {
        Value::String(s) => format!("agy_{s}"),
        other => format!("agy_{other}"),
    };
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
                        let msg = str_of(e, "message").unwrap_or("no reply").to_string();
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
                            st.error = Some(format!("agy could not open the session: {msg}"));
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
                        if let Some(sid) = str_of(&r, "sessionId") {
                            st.session = Some(sid.to_string());
                        }
                        if let Some(o) = r.get("configOptions") {
                            st.take_config(o);
                        }
                        let sid = st.session.clone().unwrap_or_default();
                        let mut ev = json!({"kind": "session", "session": sid, "provider": "agy"});
                        if let Some(ver) = &st.version {
                            ev["provider_version"] = json!(format!("agy {ver}"));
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
                        let msg = str_of(e, "message").unwrap_or("refused");
                        if st.turn {
                            st.error = Some(format!("agy refused {key} {value}: {msg}"));
                            out.extend(st.finished(None, None));
                        }
                    } else {
                        match result.and_then(|r| r.get("configOptions")) {
                            Some(o) => st.take_config(o),
                            None => match key.as_str() {
                                "model" => st.cur_model = Some(value),
                                "thought_level" => st.cur_effort = Some(value),
                                "mode" => st.cur_mode = Some(value),
                                _ => {}
                            },
                        }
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
                    if st.turn {
                        out.extend(st.finished(result, err));
                    }
                }
                Call::Other => {}
            }
        }
        // a request from the agent
        (Some(m), Some(id)) => {
            if m == "session/request_permission" {
                let params = v.get("params").cloned().unwrap_or(json!({}));
                out.extend(st.flush_text());
                let mut tool = params.get("toolCall").and_then(|tc| {
                    let tcid = str_of(tc, "toolCallId")?;
                    st.tools.insert(tcid.to_string()).then(|| tool_event(tc))
                });
                let (rid, ask, ev) = request_event(&params, id);
                // Full access: agy still asks for some tools (search_web in 1.5.28) even with
                // --dangerously-skip-permissions, so the engine says yes itself and notes it.
                if p.full
                    && let Some(line) = full_access_answer(&ask)
                    && p.write(&line.to_string()).is_ok()
                {
                    if let Some(t) = tool.as_mut() {
                        t["autoAllowed"] = json!(true);
                    }
                    out.extend(tool);
                    return (st.emit.clone(), out);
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
                "agent_thought_chunk" => {
                    out.extend(st.flush_message());
                    if let Some(t) = u.get("content").and_then(|c| str_of(c, "text")) {
                        st.thought.push_str(t);
                        out.extend(partial("thinking", &st.thought));
                    }
                }
                "agent_message_chunk" => {
                    let mid = str_of(&u, "messageId").map(String::from);
                    if mid.is_some() && st.msg_id.is_some() && mid != st.msg_id {
                        out.extend(st.flush_text());
                    }
                    if mid.is_some() {
                        st.msg_id = mid;
                    }
                    if let Some(t) = u.get("content").and_then(|c| str_of(c, "text")) {
                        st.buf.push_str(t);
                        out.extend(partial("text", &st.buf));
                    }
                }
                "tool_call" | "tool_call_update" => {
                    let Some(tcid) = str_of(&u, "toolCallId").map(String::from) else {
                        return (st.emit.clone(), out);
                    };
                    let status = str_of(&u, "status").unwrap_or("");
                    if st.tools.insert(tcid.clone()) {
                        out.extend(st.flush_text());
                        out.push(tool_event(&u));
                    }
                    match status {
                        "completed" | "failed" => {
                            st.clock.resume(&tcid);
                            if st.tools_done.insert(tcid) {
                                out.push(tool_result(&u));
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
                _ => {} // plans, titles, commands: nothing for the record
            }
        }
        _ => {}
    }
    (st.emit.clone(), out)
}

impl Adapter for AgyAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> Value {
        json!({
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
        })
    }

    /// `agy --version`, cached for 30 s. No model call.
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
                // `1.5.28`
                let s = String::from_utf8_lossy(&o.stdout);
                Availability::ok(s.split_whitespace().last().unwrap_or(""))
            }
            Ok(o) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("agy --version failed ({})", o.status),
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

    /// The next turn on the live child (model, effort and mode may change per turn), or a new
    /// child that reopens the session. A move into or out of `full` needs a new child.
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        if let Some(p) = self.proc(&spec.thread_id) {
            if p.alive() && p.full == (spec.access == Access::Full) {
                let mut st = lock(&p.st);
                if st.turn {
                    return Err(AdapterError::failed("agy is still running a turn"));
                }
                st.turn = true;
                st.emit = Some(emit);
                st.plan(Self::turn_of(&spec));
                if let Err(e) = p.next_step(&mut st) {
                    st.turn = false;
                    st.steps.clear();
                    return Err(e);
                }
                return Ok(());
            }
            self.reap(&p); // on its way out; one writer per session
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
    }

    fn interrupter(&self) -> Option<&dyn Interrupt> {
        Some(self)
    }

    fn responder(&self) -> Option<&dyn Respond> {
        Some(self)
    }
}

impl Interrupt for AgyAdapter {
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

impl Respond for AgyAdapter {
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
        }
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
            evs.extend(logged(on_line(&p, &v).1));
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
        assert_eq!(req["id"], "agy_1");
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
        assert_eq!(evs[6]["id"], "agy_1");
        assert_eq!(evs[7]["text"], "done");
        assert_eq!(evs[7]["usage"]["cache_read_input_tokens"], 29333);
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
        assert!(lock(&p.st).asks.contains_key("agy_7"));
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
        assert!(
            evs.iter()
                .any(|e| e["kind"] == "request_closed" && e["id"] == "agy_2")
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
