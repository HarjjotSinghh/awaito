//! The T3 Code adapter (engine/ENGINE.md, "The T3 Code adapter").
//!
//! T3 Code runs its own agents (Claude Code, Codex, ...) behind its own server. This adapter drives a
//! T3 thread only through the `t3` command line, always with `--json`; it never reads T3's files.
//!
//! - `start`: `t3 thread start <project folder> - --json` (prompt on stdin, plus `--provider` and
//!   `--model` when both are given, and `--title` from the `title` option). The T3 thread id it
//!   prints is the thread's `session`, so every later send goes back to T3 (ENGINE.md rule 6). That
//!   id is also the join key the panel's T3 sweep uses to skip threads the engine owns.
//! - `send`: `t3 thread send <session> - --json`. A busy T3 thread queues the message as its next
//!   turn, so the adapter declares `send_modes: ["queue"]`. A send that arrives before the start has
//!   printed the T3 id waits in an outbox.
//! - Status: one poller per running thread reads `t3 thread show <id> --messages 2 --json` every
//!   `poll` seconds. A busy T3 status keeps the turn open; a terminal one ends every pending turn with
//!   one `finished` each. A T3 thread that waits on its own approvals or questions shows here as one
//!   `not_resumable` request: it is answered in T3 Code, and closes when T3 stops waiting.
//! - No stop and no interrupt: the CLI has no verb for them, so `stop` is refused and the turn goes on.
//!   T3 Code stops it.
//! - No session list: T3's own threads stay on the watcher's sweep (`core/t3_adapter.py`).
//! - Fork (`fork: transcript`): `branch` reads the thread's `providerInstanceId` from `thread show`.
//!   A thread on Claude Code or Codex forks that agent's session (the engine finds it by the first
//!   prompt); any other provider forks from the transcript, on the same provider.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::adapter::{Adapter, AdapterError, Answer, Availability, Branch, Emit, Respond, RunSpec};
use crate::sync::lock;
use crate::time::{now, parse_iso};

/// How to run `t3`. The binary path is a field so tests can point it at a fake.
#[derive(Debug, Clone)]
pub struct T3Config {
    /// The `t3` executable (a bare name is looked up on PATH).
    pub bin: PathBuf,
    /// Extra environment for every call (tests point the fake at its state folder).
    pub env: Vec<(String, String)>,
    /// Seconds between `thread show` polls of a running thread.
    pub poll: f64,
    /// Seconds one `t3` call may take before it is killed.
    pub call_timeout: f64,
    /// A terminal T3 status this many seconds after a send ends the turn even when the poller never
    /// saw the new run (it was quicker than one poll).
    pub settle: f64,
    /// Consecutive failed polls before the turn ends in `error` (the T3 server went away).
    pub max_poll_failures: u32,
}

impl Default for T3Config {
    fn default() -> Self {
        T3Config {
            bin: PathBuf::from("t3"),
            env: vec![],
            poll: 3.0,
            call_timeout: 60.0,
            settle: 20.0,
            max_poll_failures: 20,
        }
    }
}

/// Option keys allowed in `RunSpec.options`: the T3 provider instance id (passed with the model) and
/// the title T3 Code shows for the new thread.
const OPTIONS: [&str; 2] = ["provider", "title"];

/// T3 thread statuses that mean a run is still going (`waiting` is a run blocked on a person).
/// Seconds of clock slack when a failed start looks for the T3 thread it may have made.
const START_SLACK: f64 = 5.0;
const BUSY: [&str; 5] = ["preparing", "queued", "starting", "running", "waiting"];

/// The text T3 prints on stdout as one JSON value; a stray line before it is skipped.
fn parse_json(out: &str) -> Option<Value> {
    serde_json::from_str(out.trim()).ok().or_else(|| {
        out.lines()
            .rev()
            .find_map(|l| serde_json::from_str(l.trim()).ok())
    })
}

/// Run `t3 <args> --json`, with `input` on stdin. Ok(parsed stdout) on exit 0.
fn call(cfg: &T3Config, args: &[&str], input: Option<&str>) -> Result<Value, String> {
    let mut cmd = Command::new(&cfg.bin);
    cmd.args(args)
        .arg("--json")
        .envs(cfg.env.iter().map(|(k, v)| (k, v)))
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", cfg.bin.display()))?;
    // stdin from its own thread, so a t3 that never reads it still meets the deadline below
    if let (Some(text), Some(mut si)) = (input, child.stdin.take()) {
        let text = text.to_string();
        thread::spawn(move || {
            let _ = si.write_all(text.as_bytes());
        });
    }
    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let out = thread::spawn(move || {
        let mut s = String::new();
        if let Some(p) = so.as_mut() {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let err = thread::spawn(move || {
        let mut s = String::new();
        if let Some(p) = se.as_mut() {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let deadline = Instant::now() + Duration::from_secs_f64(cfg.call_timeout.max(0.1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("t3 {} timed out", args.join(" ")));
            }
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    if !status.success() {
        let why = err.trim();
        let why = if why.is_empty() { "no message" } else { why };
        return Err(format!(
            "t3 {} failed ({status}): {}",
            args.first().copied().unwrap_or(""),
            why.chars().take(300).collect::<String>()
        ));
    }
    parse_json(&out).ok_or_else(|| format!("t3 {} printed no JSON", args.join(" ")))
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// One engine thread this adapter runs.
struct Entry {
    emit: Emit,
    /// The T3 thread id, once `thread start` printed it.
    t3: Option<String>,
    /// Turns sent and not yet ended.
    pending: usize,
    /// Of those, turns T3 has not taken yet (the send call has not returned). A turn cannot end
    /// before T3 has it.
    inflight: usize,
    /// Texts sent before the T3 id was known.
    outbox: Vec<String>,
    /// The run id of the newest turn, when T3 gave one.
    expect_run: Option<String>,
    /// A busy T3 status was seen since the newest turn was sent.
    seen_busy: bool,
    /// When the newest turn was sent.
    sent_at: Instant,
    /// The open `not_resumable` request while T3 waits on a person.
    request: Option<String>,
    requests_made: u64,
    last_text: String,
    polling: bool,
    failures: u32,
    /// The now line last sent while T3 runs a background task or waits on another thread, "" when
    /// none. T3 reports those as `waiting` after the run's reply, so the record stays busy.
    bg_note: &'static str,
}

impl Entry {
    fn new(emit: Emit) -> Self {
        Entry {
            emit,
            t3: None,
            pending: 0,
            inflight: 0,
            outbox: vec![],
            expect_run: None,
            seen_busy: false,
            sent_at: Instant::now(),
            request: None,
            requests_made: 0,
            last_text: String::new(),
            polling: false,
            failures: 0,
            bg_note: "",
        }
    }
}

struct Inner {
    cfg: T3Config,
    threads: Mutex<HashMap<String, Entry>>,
    avail: Mutex<Option<(Instant, Availability)>>,
    down: AtomicBool,
    calls: AtomicU64,
}

/// The T3 Code adapter.
pub struct T3Adapter {
    name: String,
    inner: Arc<Inner>,
}

impl T3Adapter {
    pub fn new(cfg: T3Config) -> Self {
        T3Adapter::named("t3", cfg)
    }

    pub fn named(name: &str, cfg: T3Config) -> Self {
        T3Adapter {
            name: name.into(),
            inner: Arc::new(Inner {
                cfg,
                threads: Mutex::new(HashMap::new()),
                avail: Mutex::new(None),
                down: AtomicBool::new(false),
                calls: AtomicU64::new(0),
            }),
        }
    }
}

impl Inner {
    fn call(&self, args: &[&str], input: Option<&str>) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        call(&self.cfg, args, input)
    }

    /// End one pending turn that T3 never took, with `ev` (an `error` after a failed call).
    fn end_one(&self, tid: &str, ev: Value) {
        let emit = {
            let mut m = lock(&self.threads);
            let Some(e) = m.get_mut(tid) else { return };
            e.pending = e.pending.saturating_sub(1);
            e.inflight = e.inflight.saturating_sub(1);
            e.emit.clone()
        };
        emit(ev);
    }

    /// Start the poller for `tid` unless one runs.
    fn ensure_poller(self: &Arc<Self>, tid: &str) {
        {
            let mut m = lock(&self.threads);
            let Some(e) = m.get_mut(tid) else { return };
            if e.polling {
                return;
            }
            e.polling = true;
        }
        let me = self.clone();
        let tid = tid.to_string();
        thread::spawn(move || me.poll_loop(&tid));
    }

    /// Send `text` to the T3 thread and record the run it started.
    fn deliver(&self, tid: &str, t3: &str, text: &str) -> Result<(), String> {
        let v = self.call(&["thread", "send", t3, "-"], Some(text))?;
        let mut m = lock(&self.threads);
        if let Some(e) = m.get_mut(tid) {
            e.inflight = e.inflight.saturating_sub(1);
            e.expect_run = str_of(&v, "runId").map(String::from);
            e.seen_busy = false;
            e.sent_at = Instant::now();
        }
        Ok(())
    }

    /// The first turn: launch the T3 thread, report its id, then send anything queued meanwhile.
    fn launch(self: &Arc<Self>, spec: RunSpec) {
        let mut args: Vec<String> = vec![
            "thread".into(),
            "start".into(),
            spec.project_path.clone(),
            "-".into(),
        ];
        let provider = spec.options.get("provider").and_then(Value::as_str);
        if let (Some(p), Some(m)) = (provider, spec.model.as_deref()) {
            args.extend(["--provider".into(), p.into(), "--model".into(), m.into()]);
        }
        let title: Option<String> = spec
            .options
            .get("title")
            .and_then(Value::as_str)
            .map(|t| t.trim().chars().take(120).collect())
            .filter(|t: &String| !t.is_empty());
        if let Some(t) = &title {
            args.extend(["--title".into(), t.clone()]);
        }
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let tid = spec.thread_id.as_str();
        let started = now();
        let v = match self.call(&argv, Some(&spec.prompt)) {
            Ok(v) => v,
            // a start that failed or timed out after T3 made the thread: find it, so one T3 thread
            // never ends up as an error row here and a second row on the sweep
            Err(_)
                if let Some(found) = title
                    .as_deref()
                    .and_then(|t| self.find_started(&spec.project_path, t, started)) =>
            {
                json!({"threadId": found})
            }
            Err(msg) => {
                // the start failed: this turn and any queued behind it end here
                let (emit, n) = {
                    let mut m = lock(&self.threads);
                    let Some(e) = m.get_mut(tid) else { return };
                    let n = e.pending;
                    e.pending = 0;
                    e.inflight = 0;
                    e.outbox.clear();
                    (e.emit.clone(), n)
                };
                for _ in 0..n.max(1) {
                    emit(json!({"kind": "error", "message": msg}));
                }
                return;
            }
        };
        let Some(t3) = str_of(&v, "threadId")
            .or_else(|| v.get("thread").and_then(|t| str_of(t, "threadId")))
            .map(String::from)
        else {
            self.end_one(
                tid,
                json!({"kind": "error", "message": "t3 thread start printed no thread id"}),
            );
            return;
        };
        let (emit, outbox) = {
            let mut m = lock(&self.threads);
            let Some(e) = m.get_mut(tid) else { return };
            e.t3 = Some(t3.clone());
            e.inflight = e.inflight.saturating_sub(1);
            e.expect_run = str_of(&v, "runId").map(String::from);
            e.seen_busy = false;
            e.sent_at = Instant::now();
            (e.emit.clone(), std::mem::take(&mut e.outbox))
        };
        let mut session = json!({"kind": "session", "session": t3});
        if let Some(m) = spec.model.as_deref() {
            session["model"] = json!(m);
        }
        emit(session);
        for text in outbox {
            if let Err(msg) = self.deliver(tid, &t3, &text) {
                self.end_one(tid, json!({"kind": "error", "message": msg}));
            }
        }
        self.ensure_poller(tid);
    }

    /// After a failed `thread start`: the T3 thread with this title created since `started` (a few
    /// seconds of clock slack either side), newest first. `t3 thread list` is read only.
    /// `--project` is required: without it `t3 thread list` lists the daemon's own folder.
    fn find_started(&self, project: &str, title: &str, started: f64) -> Option<String> {
        let v = self
            .call(&["thread", "list", "--project", project], None)
            .ok()?;
        let rows = v
            .as_array()
            .or_else(|| v.get("threads").and_then(Value::as_array))?;
        let until = now() + START_SLACK;
        rows.iter()
            .filter(|r| str_of(r, "title").map(str::trim) == Some(title))
            .filter_map(|r| {
                let at = str_of(r, "createdAt").and_then(parse_iso)?;
                let id = str_of(r, "threadId")?;
                (at >= started - START_SLACK && at <= until).then(|| (at, id.to_string()))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| id)
    }

    fn poll_loop(self: Arc<Self>, tid: &str) {
        let pause = Duration::from_secs_f64(self.cfg.poll.max(0.01));
        loop {
            thread::sleep(pause);
            let t3 = {
                let mut m = lock(&self.threads);
                let Some(e) = m.get_mut(tid) else { return };
                if e.pending == 0 || self.down.load(Ordering::SeqCst) {
                    e.polling = false;
                    return;
                }
                e.t3.clone()
            };
            let Some(t3) = t3 else { continue };
            match self.call(&["thread", "show", &t3, "--messages", "2"], None) {
                Ok(v) => {
                    if self.step(tid, &v) {
                        return;
                    }
                }
                Err(msg) => {
                    let gone = {
                        let mut m = lock(&self.threads);
                        let Some(e) = m.get_mut(tid) else { return };
                        e.failures += 1;
                        e.failures >= self.cfg.max_poll_failures
                    };
                    if gone {
                        self.finish(tid, |_| json!({"kind": "error", "message": msg.clone()}));
                        return;
                    }
                }
            }
        }
    }

    /// One `thread show` reading. True when every pending turn has ended.
    fn step(&self, tid: &str, v: &Value) -> bool {
        let th = v.get("thread").cloned().unwrap_or(Value::Null);
        let status = str_of(&th, "status").unwrap_or("").to_string();
        let waiting_on = th
            .get("pendingRequestCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let msgs = v
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // T3 also runs background tasks and thread waits after a run says completed
        let bg_tasks = th.get("pendingBackgroundTasks").is_some_and(|b| {
            b.as_u64().is_some_and(|n| n > 0) || b.as_array().is_some_and(|a| !a.is_empty())
        });
        let thread_wait = th.get("blockedOnThreadWait").and_then(Value::as_bool) == Some(true);
        let background = bg_tasks || thread_wait;
        let bg_note = if bg_tasks {
            "Waiting on a background task"
        } else if thread_wait {
            "Waiting on another thread"
        } else {
            ""
        };
        let last_run = th
            .get("latestRunId")
            .and_then(Value::as_str)
            .or_else(|| msgs.last().and_then(|m| str_of(m, "runId")));
        let mut out = vec![];
        let (emit, ended, text) = {
            let mut m = lock(&self.threads);
            let Some(e) = m.get_mut(tid) else {
                return true;
            };
            e.failures = 0;
            // only a reply to the run this adapter sent counts: after a restart the last reply on
            // show is the previous turn's
            let expect = e.expect_run.clone();
            let last_agent = msgs.iter().rev().find(|m| {
                str_of(m, "role") == Some("assistant")
                    && match (expect.as_deref(), str_of(m, "runId")) {
                        (Some(want), Some(got)) => want == got,
                        _ => true,
                    }
            });
            let text = last_agent.and_then(|m| str_of(m, "text")).map(String::from);
            if let Some(text) = text.as_deref()
                && text != e.last_text
            {
                e.last_text = text.into();
                out.push(json!({"kind": "text", "text": text}));
            }
            match (&e.request, waiting_on) {
                (None, n) if n > 0 => {
                    e.requests_made += 1;
                    let rid = format!("t3-wait-{}", e.requests_made);
                    out.push(json!({
                        "kind": "request", "id": rid, "type": "permission",
                        "response_capability": "not_resumable",
                        "summary": format!("Waiting in T3 Code for {n} answer(s)"),
                        "payload": {"source": "t3", "pendingRequestCount": n},
                    }));
                    e.request = Some(rid);
                }
                (Some(rid), 0) => {
                    out.push(json!({"kind": "request_closed", "id": rid, "state": "answered"}));
                    e.request = None;
                }
                _ => {}
            }
            let busy = BUSY.contains(&status.as_str()) || waiting_on > 0 || background;
            if busy {
                e.seen_busy = true;
            }
            // the now line: what T3 still waits on after the reply (cleared when that ends)
            if bg_note != e.bg_note {
                out.push(json!({"kind": "activity", "text": bg_note}));
                e.bg_note = bg_note;
            }
            let ours = match e.expect_run.as_deref() {
                Some(r) => last_run == Some(r),
                None => false,
            };
            let done = !busy
                && !status.is_empty()
                && e.inflight == 0
                && (e.seen_busy || ours || e.sent_at.elapsed().as_secs_f64() >= self.cfg.settle);
            let mut ended = 0;
            if done {
                // the turns end here, in the same lock that saw them, so a send made meanwhile waits
                ended = e.pending;
                e.pending = 0;
                e.polling = false;
                if let Some(rid) = e.request.take() {
                    out.push(json!({"kind": "request_closed", "id": rid, "state": "ended"}));
                }
            }
            (e.emit.clone(), ended, text)
        };
        for ev in out {
            emit(ev);
        }
        if ended == 0 {
            return false;
        }
        for _ in 0..ended {
            let mut ev = match status.as_str() {
                "failed" => json!({"kind": "finished", "ok": false, "stop_reason": "error",
                                   "error": "the T3 Code run failed"}),
                "interrupted" | "cancelled" | "rolled_back" => {
                    json!({"kind": "finished", "ok": false, "stopped": true,
                           "stop_reason": "interrupted"})
                }
                _ => json!({"kind": "finished", "ok": true, "stop_reason": "end_turn"}),
            };
            if let Some(t) = &text {
                ev["text"] = json!(t);
            }
            ev["result_line"] = json!(format!("t3 status {status}"));
            emit(ev);
        }
        true
    }

    /// End every pending turn: one event per turn from `make`. Closes an open T3 request first.
    fn finish(&self, tid: &str, make: impl Fn(usize) -> Value) {
        let (emit, n, req) = {
            let mut m = lock(&self.threads);
            let Some(e) = m.get_mut(tid) else { return };
            let n = e.pending;
            e.pending = 0;
            e.inflight = 0;
            e.polling = false;
            (e.emit.clone(), n, e.request.take())
        };
        if let Some(rid) = req {
            emit(json!({"kind": "request_closed", "id": rid, "state": "ended"}));
        }
        for i in 0..n {
            emit(make(i));
        }
    }
}

/// The agent whose session backs a T3 thread on provider instance `pid`. T3 names instances after
/// their provider (`claudeAgent`, `claudeAgent_work`, `codex`, ...).
pub fn t3_backing_agent(pid: &str) -> Option<&'static str> {
    let p = pid.to_ascii_lowercase();
    if p.starts_with("claude") {
        Some("claude")
    } else if p.starts_with("codex") {
        Some("codex")
    } else {
        None
    }
}

/// How to fork a T3 thread, from its `thread show --json`: natively on the backing agent (in the
/// project folder or the thread's worktree), else from the transcript on the same provider.
pub fn t3_branch(show: &Value, project_path: &str) -> Branch {
    let th = show.get("thread").cloned().unwrap_or(Value::Null);
    let pid = str_of(&th, "providerInstanceId").unwrap_or("");
    if let Some(agent) = t3_backing_agent(pid) {
        let mut dirs = vec![project_path.to_string()];
        if let Some(w) = str_of(&th, "worktreePath").filter(|w| !w.is_empty() && *w != project_path)
        {
            dirs.push(w.to_string());
        }
        return Branch::Native {
            agent: agent.into(),
            dirs,
        };
    }
    let mut options = serde_json::Map::new();
    if !pid.is_empty() {
        options.insert("provider".into(), json!(pid));
    }
    Branch::Transcript { options }
}

impl Adapter for T3Adapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn branch(&self, _thread_id: &str, session: &str, project_path: &str) -> Option<Branch> {
        let v = self
            .inner
            .call(
                &["thread", "show", session, "--messages", "1", "--json"],
                None,
            )
            .ok()?;
        Some(t3_branch(&v, project_path))
    }

    fn capabilities(&self) -> Value {
        json!({
            "version": 1,
            "send_modes": ["queue"],
            "interrupt": [],
            // a thread on Claude Code or Codex forks their session; others fork from the transcript
            "fork": "transcript",
            "resume": "warm",
            // T3's own approvals and questions show as not_resumable requests: answered in T3 Code
            "approvals": "hook",
            "questions": "none",
            "usage_events": "none",
            "status_authority": "protocol",
            "deterministic_turn_end": false,
            "sessions": false,
            "preset_session": false,
            "models": [],
            "efforts": [],
            "options": OPTIONS,
            // T3 applies its own runtime mode per project; the command line cannot narrow it
            "access": ["supervised"],
        })
    }

    /// `t3 --version`, cached for 30 s. No model call.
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
                let s = String::from_utf8_lossy(&o.stdout);
                let v = s
                    .split_whitespace()
                    .find(|w| {
                        w.starts_with('v') || w.chars().next().is_some_and(|c| c.is_ascii_digit())
                    })
                    .unwrap_or("");
                Availability::ok(v.trim_start_matches('v'))
            }
            Ok(o) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("t3 --version failed ({})", o.status),
            },
            Err(e) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("cannot run {}: {e}", cfg.bin.display()),
            },
        };
        if a.ok {
            *lock(&self.inner.avail) = Some((Instant::now(), a.clone()));
        }
        Ok(a)
    }

    fn start(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        {
            let mut m = lock(&self.inner.threads);
            if m.get(&spec.thread_id).is_some_and(|e| e.pending > 0) {
                return Err(AdapterError::failed(
                    "this thread already has a turn running",
                ));
            }
            let mut e = Entry::new(emit);
            e.pending = 1;
            e.inflight = 1;
            m.insert(spec.thread_id.clone(), e);
        }
        let inner = self.inner.clone();
        thread::spawn(move || inner.launch(spec));
        Ok(())
    }

    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        let tid = spec.thread_id.clone();
        let t3 = {
            let mut m = lock(&self.inner.threads);
            let e = m
                .entry(tid.clone())
                .or_insert_with(|| Entry::new(emit.clone()));
            e.emit = emit;
            if e.t3.is_none() {
                e.t3 = spec.session.clone().filter(|s| !s.is_empty());
            }
            e.pending += 1;
            e.inflight += 1;
            match e.t3.clone() {
                Some(t3) => t3,
                None if e.inflight > 1 => {
                    // the start has not printed the T3 id yet: send once it has
                    e.outbox.push(spec.prompt);
                    return Ok(());
                }
                None => {
                    e.pending -= 1;
                    e.inflight -= 1;
                    return Err(AdapterError::failed("thread has no T3 thread id"));
                }
            }
        };
        let inner = self.inner.clone();
        thread::spawn(move || match inner.deliver(&tid, &t3, &spec.prompt) {
            Ok(()) => inner.ensure_poller(&tid),
            Err(msg) => inner.end_one(&tid, json!({"kind": "error", "message": msg})),
        });
        Ok(())
    }

    /// The `t3` command line has no stop verb, so a T3 turn is stopped in T3 Code.
    fn stop(&self, _thread_id: &str, _session: Option<&str>) -> Result<bool, AdapterError> {
        Err(AdapterError::Unsupported("stop"))
    }

    fn is_running(&self, thread_id: &str) -> bool {
        lock(&self.inner.threads)
            .get(thread_id)
            .is_some_and(|e| e.pending > 0)
    }

    fn health(&self) -> Value {
        let m = lock(&self.inner.threads);
        let running = m.values().filter(|e| e.pending > 0).count();
        json!({"ok": true, "running": running, "calls": self.inner.calls.load(Ordering::Relaxed)})
    }

    /// Pollers stop; the T3 runs themselves belong to T3 Code and go on.
    fn shutdown(&self) {
        self.inner.down.store(true, Ordering::SeqCst);
    }

    fn responder(&self) -> Option<&dyn Respond> {
        Some(self)
    }
}

impl Respond for T3Adapter {
    /// Never called: every request this adapter raises is `not_resumable` (answered in T3 Code).
    fn respond(&self, _: &str, _: &str, _: &Answer) -> Result<bool, AdapterError> {
        Err(AdapterError::Unsupported("respond"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_after_a_stray_line_is_read() {
        assert_eq!(
            parse_json("warning: x\n{\"threadId\": \"t\"}\n"),
            Some(json!({"threadId": "t"}))
        );
        assert_eq!(parse_json("nothing"), None);
    }
}

#[cfg(test)]
mod fork_tests {
    use super::*;

    #[test]
    fn t3_providers_map_to_the_agent_that_backs_them() {
        assert_eq!(t3_backing_agent("claudeAgent"), Some("claude"));
        assert_eq!(t3_backing_agent("claudeAgent_work"), Some("claude"));
        assert_eq!(t3_backing_agent("Codex"), Some("codex"));
        assert_eq!(t3_backing_agent("gemini"), None);
        assert_eq!(t3_backing_agent(""), None);
    }

    #[test]
    fn a_t3_thread_branches_natively_or_from_its_transcript() {
        let show = |pid: Value, wt: Value| json!({"thread": {"providerInstanceId": pid, "worktreePath": wt}, "messages": []});
        assert_eq!(
            t3_branch(&show(json!("claudeAgent"), json!(null)), "/p"),
            Branch::Native {
                agent: "claude".into(),
                dirs: vec!["/p".into()]
            }
        );
        assert_eq!(
            t3_branch(&show(json!("codex"), json!("/wt/a")), "/p"),
            Branch::Native {
                agent: "codex".into(),
                dirs: vec!["/p".into(), "/wt/a".into()]
            }
        );
        // a worktree that is the project folder is listed once
        assert_eq!(
            t3_branch(&show(json!("codex"), json!("/p")), "/p"),
            Branch::Native {
                agent: "codex".into(),
                dirs: vec!["/p".into()]
            }
        );
        let mut provider = serde_json::Map::new();
        provider.insert("provider".into(), json!("gemini"));
        assert_eq!(
            t3_branch(&show(json!("gemini"), json!(null)), "/p"),
            Branch::Transcript { options: provider }
        );
        assert_eq!(
            t3_branch(&json!({}), "/p"),
            Branch::Transcript {
                options: serde_json::Map::new()
            }
        );
    }
}
