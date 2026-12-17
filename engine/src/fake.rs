//! A fake agent for tests and fixture mode (port of core/adapter_fake.py). No command line, no model
//! call.
//!
//! The prompt is a tiny script:
//! - anything: session, text "echo: <prompt>", finished ok
//! - `sleep:<s> ...`: works `<s>` seconds first (stop or a soft interrupt ends it early)
//! - `hang:<s> ...`: like sleep, but ignores stop for `<s>` seconds (tests the engine's grace window)
//! - `tool:<name> ...`: emits a thinking event, then a tool event, first
//! - `bashout`, `bashfail`, `bashlong`: a thinking event, then a Bash tool and its result
//! - `fail ...`: finished with ok false
//! - `overloaded ...`: one API retry (529), then finished with ok false and an `errorInfo`
//! - `crash ...`: start or send fails before the turn begins
//! - `limit ...`: emits a usage-limit warning first
//! - `limitblock ...`: emits a blocked limit with a verified reset (`reset_at`), ends with stop_reason limit
//! - `ask:<type> ...`: emits a live request (permission, question or auth) and waits for respond or stop
//! - `askmsg ...`: asks a question in plain text (response_capability message) and ends the turn
//! - `pwd ...`: text "cwd: <project folder>", the folder the turn runs in
//! - `bigctx:<1h|5m> ...`: a 250,000-token context, then finished ok with usage that wrote the
//!   prompt cache for that lifetime (idle compaction tests)
//!
//! Turns run on a background thread unless the adapter is built with `sync: true`.
//!
//! Fork (`fork: checkpoint`) returns a new `fake-fork-<hex>` session and records the call; it
//! refuses while a turn of the thread runs.
//!
//! Rehome (`set_project`) records the call; with `rehome_lost` set it reports the session lost.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::adapter::{
    Adapter, AdapterError, Answer, Availability, Emit, Fork, ForkPoint, Interrupt, Rehome, Respond,
    RunSpec, SessionInfo, Sessions, Steer,
};
use crate::store::realpath;
use crate::sync::{Flag, lock};
use crate::types::{Access, Decision, InterruptLevel};

/// Build options (Python keyword arguments).
#[derive(Debug, Clone)]
pub struct FakeOptions {
    pub sync: bool,
    pub ok: bool,
    pub send_modes: Vec<&'static str>,
    pub preset_session: bool,
    pub approvals: bool,
    pub options: Vec<&'static str>,
    pub access: Vec<&'static str>,
}

impl Default for FakeOptions {
    fn default() -> Self {
        FakeOptions {
            sync: false,
            ok: true,
            send_modes: vec![],
            preset_session: false,
            approvals: true,
            options: vec!["mode"],
            access: Access::ALL.iter().map(|a| a.as_str()).collect(),
        }
    }
}

/// One call the engine made (Python's call tuples).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Start {
        thread: String,
        prompt: String,
        model: Option<String>,
        effort: Option<String>,
    },
    Send {
        thread: String,
        prompt: String,
        session: Option<String>,
    },
    Steer {
        thread: String,
        prompt: String,
    },
    Stop {
        thread: String,
    },
    Interrupt {
        thread: String,
        level: InterruptLevel,
    },
    Respond {
        thread: String,
        request: String,
        decision: Decision,
    },
    Fork {
        thread: String,
        session: String,
        /// The engine's cut point, when the fork is not at the tip.
        at: Option<ForkPoint>,
    },
    Rehome {
        thread: String,
        session: String,
        from: String,
        to: String,
    },
}

impl Call {
    /// The call's name: start, send, steer, stop, interrupt, respond, fork, rehome.
    pub fn kind(&self) -> &'static str {
        match self {
            Call::Start { .. } => "start",
            Call::Send { .. } => "send",
            Call::Steer { .. } => "steer",
            Call::Stop { .. } => "stop",
            Call::Interrupt { .. } => "interrupt",
            Call::Respond { .. } => "respond",
            Call::Fork { .. } => "fork",
            Call::Rehome { .. } => "rehome",
        }
    }
}

struct Ask {
    flag: Flag,
    decision: Mutex<Option<Answer>>,
}

#[derive(Default)]
struct State {
    /// Stop flags of the live turns per thread.
    stops: HashMap<String, Vec<Arc<Flag>>>,
    /// Live turns per thread.
    running: HashMap<String, usize>,
    /// (thread, request id) to the open ask.
    asks: HashMap<(String, String), Arc<Ask>>,
}

/// The shared part of a fake adapter; tests reach it through `Deref`.
pub struct Fake {
    pub reset_at: String,
    /// The capability declaration; tests may change it before register.
    pub caps: Mutex<Value>,
    pub calls: Mutex<Vec<Call>>,
    /// What `sessions()` returns, as JSON objects; tests fill it.
    pub outside: Mutex<Vec<Value>>,
    /// Echoed in the session event when set.
    pub reported_caps: Mutex<Option<Value>>,
    /// `rehome` reports the session lost (it cannot follow the thread to a new folder).
    pub rehome_lost: Mutex<bool>,
    st: Mutex<State>,
}

pub struct FakeAdapter {
    name: String,
    sync: bool,
    ok: bool,
    inner: Arc<Fake>,
}

impl Deref for FakeAdapter {
    type Target = Fake;
    fn deref(&self) -> &Fake {
        &self.inner
    }
}

fn short_hex(n: usize) -> String {
    uuid::Uuid::new_v4().simple().to_string()[..n].to_string()
}

/// Python's `{x:g}` for the plain numbers the fake prints.
fn g(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

impl FakeAdapter {
    pub fn new(name: &str) -> Self {
        FakeAdapter::with(name, FakeOptions::default())
    }

    pub fn with(name: &str, o: FakeOptions) -> Self {
        let channel = if o.approvals { "protocol" } else { "none" };
        let caps = json!({
            "version": 1, "send_modes": o.send_modes, "interrupt": ["soft", "hard"],
            "approvals": channel, "questions": channel,
            "usage_events": "structured", "status_authority": "protocol", "deterministic_turn_end": true,
            "resume": "cold", "sessions": true, "preset_session": o.preset_session, "thinking": true,
            "partial": true, "fork": "checkpoint",
            "models": ["fake-small", "fake-large"], "efforts": ["low", "high"],
            "options": o.options, "access": o.access,
        });
        FakeAdapter {
            name: name.into(),
            sync: o.sync,
            ok: o.ok,
            inner: Arc::new(Fake {
                reset_at: "2026-11-15T00:00:00Z".into(),
                caps: Mutex::new(caps),
                calls: Mutex::new(vec![]),
                outside: Mutex::new(vec![]),
                reported_caps: Mutex::new(None),
                rehome_lost: Mutex::new(false),
                st: Mutex::new(State::default()),
            }),
        }
    }

    /// The calls so far (a copy).
    pub fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }

    fn call(&self, c: Call) {
        lock(&self.calls).push(c);
    }

    /// Stop every live turn of `tid` (Python `_halt`). True when one was running.
    pub fn halt(&self, tid: &str) -> bool {
        let (flags, running, asks) = {
            let st = lock(&self.st);
            let flags = st.stops.get(tid).cloned().unwrap_or_default();
            let running = st.running.get(tid).copied().unwrap_or(0) > 0;
            let asks: Vec<Arc<Ask>> = st
                .asks
                .iter()
                .filter(|((t, _), _)| t == tid)
                .map(|(_, a)| a.clone())
                .collect();
            (flags, running, asks)
        };
        if !flags.is_empty() && running {
            for f in flags {
                f.set();
            }
            for a in asks {
                a.flag.set();
            }
            return true;
        }
        false
    }

    /// Wait until no turn runs. True when that happened within `timeout` seconds.
    pub fn wait_idle(&self, timeout: f64) -> bool {
        let end = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < end {
            if lock(&self.st).running.values().all(|n| *n == 0) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn begin(&self, spec: RunSpec, emit: Emit, session: String) -> Result<(), AdapterError> {
        if spec.prompt.starts_with("crash") {
            return Err(AdapterError::failed("fake crash before the turn"));
        }
        let stop = Arc::new(Flag::default());
        {
            let mut st = lock(&self.st);
            st.stops
                .entry(spec.thread_id.clone())
                .or_default()
                .push(stop.clone());
            *st.running.entry(spec.thread_id.clone()).or_default() += 1;
        }
        let inner = self.inner.clone();
        if self.sync {
            inner.turn(&spec, &emit, &session, &stop);
        } else {
            thread::spawn(move || inner.turn(&spec, &emit, &session, &stop));
        }
        Ok(())
    }
}

impl Fake {
    fn turn(&self, spec: &RunSpec, emit: &Emit, session: &str, stop: &Arc<Flag>) {
        self.script(spec, emit, session, stop);
        let mut st = lock(&self.st);
        if let Some(n) = st.running.get_mut(&spec.thread_id) {
            *n = n.saturating_sub(1);
        }
        if let Some(v) = st.stops.get_mut(&spec.thread_id) {
            v.retain(|f| !Arc::ptr_eq(f, stop));
        }
    }

    fn script(&self, spec: &RunSpec, emit: &Emit, session: &str, stop: &Flag) {
        let p = spec.prompt.as_str();
        let word = p.split_whitespace().next().unwrap_or("");
        let mut ev = json!({"kind": "session", "session": session,
                            "model": spec.model.as_deref().unwrap_or("fake-small"),
                            "provider": "fake", "provider_version": "fake 1.0"});
        if let Some(c) = lock(&self.reported_caps).clone() {
            ev["capabilities"] = c;
        }
        emit(ev);
        if let Some(ttl) = word.strip_prefix("bigctx:") {
            emit(json!({"kind": "context", "used": 250_000, "window": 1_000_000, "source": "wire"}));
            let made = if ttl == "5m" {
                json!({"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 900})
            } else {
                json!({"ephemeral_1h_input_tokens": 900, "ephemeral_5m_input_tokens": 0})
            };
            emit(json!({"kind": "finished", "ok": true, "text": "done", "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "cache_creation": made}}));
            return;
        }
        if p.starts_with("limitblock") {
            emit(
                json!({"kind": "limit", "scope": "session", "reset_at": self.reset_at, "verified": true,
                        "source": "structured", "state": "blocked", "info": {"status": "rejected"}}),
            );
            emit(
                json!({"kind": "finished", "ok": false, "stop_reason": "limit", "error": "usage limit"}),
            );
            return;
        }
        if p.starts_with("limit") {
            emit(
                json!({"kind": "limit", "info": {"status": "allowed_warning", "resetsAt": self.reset_at}}),
            );
        }
        if let Some(name) = word.strip_prefix("tool:")
            && p.starts_with("tool:")
        {
            emit(json!({"kind": "thinking", "text": format!("I'll run {name} for this.")}));
            emit(json!({"kind": "tool", "name": name, "summary": format!("Running {name}")}));
        }
        // `bashout`, `bashfail`, `bashlong`: a Bash step with its command and the output it gave
        // back (ANSI colours included), so the UI's tool cards have a result to show
        if p.starts_with("bashout") || p.starts_with("bashfail") || p.starts_with("bashlong") {
            let fail = p.starts_with("bashfail");
            let (cmd, out) = if p.starts_with("bashlong") {
                let lines: Vec<String> = (1..=45).map(|i| format!("line {i}")).collect();
                ("seq 1 45".to_string(), lines.join("\n"))
            } else if fail {
                (
                    "cat missing.txt".to_string(),
                    "\u{1b}[31mcat: missing.txt: No such file or directory\u{1b}[0m".to_string(),
                )
            } else {
                (
                    "echo hello && ls -la".to_string(),
                    "hello\n\u{1b}[32mgreen\u{1b}[0m   done\ttab\n  indented".to_string(),
                )
            };
            emit(json!({"kind": "thinking", "text": format!("Let me run `{cmd}`.")}));
            emit(json!({"kind": "tool", "name": "Bash", "id": "fk-bash-1",
                        "summary": format!("Bash: {cmd}"), "command": cmd}));
            emit(json!({"kind": "tool_result", "id": "fk-bash-1", "error": fail, "text": out}));
        }
        if p.starts_with("askmsg") {
            emit(
                json!({"kind": "request", "id": format!("q-{}", short_hex(6)), "type": "question",
                        "response_capability": "message", "summary": "Which file?",
                        "options": [{"id": "a", "label": "a.py"}, {"id": "b", "label": "b.py"}]}),
            );
            emit(json!({"kind": "text", "text": "Which file?"}));
            emit(
                json!({"kind": "finished", "ok": true, "text": "Which file?", "stop_reason": "end_turn"}),
            );
            return;
        }
        if p.starts_with("ask:") {
            let rid = format!("r-{}", short_hex(6));
            let ask = Arc::new(Ask {
                flag: Flag::default(),
                decision: Mutex::new(None),
            });
            let key = (spec.thread_id.clone(), rid.clone());
            lock(&self.st).asks.insert(key.clone(), ask.clone());
            let rtype = match &word[4..] {
                "" => "permission",
                t => t,
            };
            let (payload, options) = if rtype == "question" {
                (
                    json!({"question": "Go on?"}),
                    json!([{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}]),
                )
            } else {
                (
                    json!({"tool": "Bash", "input": {"command": "ls"}}),
                    json!([]),
                )
            };
            emit(
                json!({"kind": "request", "id": rid, "type": rtype, "response_capability": "live",
                        "payload": payload, "options": options}),
            );
            ask.flag.wait(30.0);
            lock(&self.st).asks.remove(&key);
            if stop.is_set() {
                emit(
                    json!({"kind": "finished", "ok": false, "stopped": true, "stop_reason": "stopped"}),
                );
                return;
            }
            let decision = lock(&ask.decision).clone();
            let text = match decision.as_ref().map(|d| d.decision) {
                Some(Decision::Accept | Decision::AcceptForSession) => "allowed".to_string(),
                Some(Decision::ChooseOption | Decision::Answer) => {
                    let d = decision.as_ref().expect("decision is set");
                    let got = d
                        .option
                        .clone()
                        .filter(|o| !o.is_empty())
                        .or_else(|| d.text.clone());
                    format!("answer: {}", got.unwrap_or_else(|| "None".into()))
                }
                _ => "denied".to_string(),
            };
            emit(json!({"kind": "text", "text": text}));
            emit(json!({"kind": "finished", "ok": true, "text": text, "stop_reason": "end_turn"}));
            return;
        }
        if let Some(secs) = word
            .strip_prefix("hang:")
            .and_then(|s| s.parse::<f64>().ok())
        {
            emit(json!({"kind": "tool", "name": "Bash", "summary": format!("hang {}", g(secs))}));
            thread::sleep(Duration::from_secs_f64(secs.max(0.0))); // deaf to stop
            emit(
                json!({"kind": "finished", "ok": false, "stopped": stop.is_set(), "stop_reason": "stopped"}),
            );
            return;
        }
        if let Some(secs) = word
            .strip_prefix("sleep:")
            .and_then(|s| s.parse::<f64>().ok())
        {
            emit(json!({"kind": "tool", "name": "Bash", "summary": format!("sleep {}", g(secs))}));
            if stop.wait(secs) {
                emit(
                    json!({"kind": "finished", "ok": false, "stopped": true, "costUsd": 0.0005,
                            "stop_reason": "stopped"}),
                );
                return;
            }
        }
        if p.starts_with("overloaded") {
            let info = json!({"kind": "overloaded", "message": "API Error: 529 Overloaded",
                              "retryable": true, "status": 529});
            emit(
                json!({"kind": "retry", "attempt": 1, "maxAttempts": 10, "delayMs": 500,
                        "errorInfo": info}),
            );
            emit(
                json!({"kind": "finished", "ok": false, "error": "API Error: 529 Overloaded",
                        "stop_reason": "error", "errorInfo": info}),
            );
            return;
        }
        if p.starts_with("fail") {
            emit(
                json!({"kind": "finished", "ok": false, "error": "fake failure", "costUsd": 0.0005,
                        "stop_reason": "error"}),
            );
            return;
        }
        let text = if word == "pwd" {
            format!("cwd: {}", realpath(&spec.project_path))
        } else {
            format!("echo: {p}")
        };
        emit(json!({"kind": "text", "text": text}));
        emit(
            json!({"kind": "finished", "ok": true, "text": text, "costUsd": 0.001, "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 5}, "result_line": text}),
        );
    }
}

impl Adapter for FakeAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> Value {
        lock(&self.caps).clone()
    }

    fn available(&self) -> Result<Availability, AdapterError> {
        let reason = if self.ok { "" } else { "fake is switched off" };
        Ok(Availability {
            ok: self.ok,
            version: "fake 1.0".into(),
            reason: reason.into(),
        })
    }

    fn start(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.call(Call::Start {
            thread: spec.thread_id.clone(),
            prompt: spec.prompt.clone(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
        });
        let session = spec
            .session
            .clone()
            .unwrap_or_else(|| format!("fake-{}", short_hex(8)));
        self.begin(spec, emit, session)
    }

    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.call(Call::Send {
            thread: spec.thread_id.clone(),
            prompt: spec.prompt.clone(),
            session: spec.session.clone(),
        });
        let session = spec.session.clone().unwrap_or_default();
        self.begin(spec, emit, session)
    }

    fn stop(&self, thread_id: &str, _session: Option<&str>) -> Result<bool, AdapterError> {
        self.call(Call::Stop {
            thread: thread_id.into(),
        });
        Ok(self.halt(thread_id))
    }

    fn is_running(&self, thread_id: &str) -> bool {
        lock(&self.st).running.get(thread_id).copied().unwrap_or(0) > 0
    }

    fn usage(&self) -> Value {
        json!({"windows": [{"scope": "session", "used": 0.1, "resetAt": self.reset_at}]})
    }

    fn health(&self) -> Value {
        let turns: usize = lock(&self.st).running.values().sum();
        json!({"ok": true, "turns": turns})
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

    fn rehome(
        &self,
        thread_id: &str,
        session: &str,
        from: &str,
        to: &str,
    ) -> Result<Rehome, AdapterError> {
        self.call(Call::Rehome {
            thread: thread_id.into(),
            session: session.into(),
            from: from.into(),
            to: to.into(),
        });
        Ok(Rehome {
            session_file: None,
            lost: *lock(&self.rehome_lost),
        })
    }
}

impl Fork for FakeAdapter {
    fn fork(
        &self,
        thread_id: &str,
        session: &str,
        at: Option<&ForkPoint>,
    ) -> Result<String, AdapterError> {
        self.call(Call::Fork {
            thread: thread_id.into(),
            session: session.into(),
            at: at.cloned(),
        });
        if at.is_none() && self.is_running(thread_id) {
            return Err(AdapterError::failed("cannot fork while a turn runs"));
        }
        Ok(format!("fake-fork-{}", short_hex(8)))
    }
}

impl Steer for FakeAdapter {
    fn steer(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.call(Call::Steer {
            thread: spec.thread_id.clone(),
            prompt: spec.prompt.clone(),
        });
        emit(json!({"kind": "text", "text": format!("steered: {}", spec.prompt)}));
        Ok(())
    }
}

impl Interrupt for FakeAdapter {
    fn interrupt(&self, thread_id: &str, level: InterruptLevel) -> Result<bool, AdapterError> {
        self.call(Call::Interrupt {
            thread: thread_id.into(),
            level,
        });
        Ok(self.halt(thread_id))
    }
}

impl Respond for FakeAdapter {
    fn respond(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &Answer,
    ) -> Result<bool, AdapterError> {
        self.call(Call::Respond {
            thread: thread_id.into(),
            request: request_id.into(),
            decision: decision.decision,
        });
        let ask = lock(&self.st)
            .asks
            .get(&(thread_id.to_string(), request_id.to_string()))
            .cloned();
        let Some(ask) = ask else { return Ok(false) };
        if ask.flag.is_set() {
            return Ok(false);
        }
        *lock(&ask.decision) = Some(decision.clone());
        ask.flag.set();
        Ok(true)
    }
}

impl Sessions for FakeAdapter {
    fn sessions(&self, project_path: Option<&str>) -> Vec<SessionInfo> {
        let real = project_path.map(realpath);
        lock(&self.outside)
            .iter()
            .filter_map(|v| serde_json::from_value::<SessionInfo>(v.clone()).ok())
            .filter(|s| {
                real.as_ref()
                    .is_none_or(|r| realpath(&s.project_path) == *r)
            })
            .collect()
    }
}
