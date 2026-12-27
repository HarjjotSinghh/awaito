//! `awaito-engined`: the engine as its own long-lived process (engine/ENGINE.md, "Engine daemon").
//!
//! One daemon per Awaito home. It owns an [`Engine`] with the Claude adapter (and the fake adapter
//! with `--fake`, for tests), runs the ticker, and answers JSON lines on a local socket:
//!
//! - request: `{"id": any, "method": "...", "params": {...}}`, one per line
//! - reply: `{"id": same, "result": ...}` or `{"id": same, "error": {"code": "...", "message": "..."}}`
//!
//! On Unix the socket is `$AWAITO_HOME/engine.sock` (mode 0600, the folder 0700). The transport sits
//! behind [`Transport`] so a Windows named pipe can slot in later; there is no Windows code yet.
//!
//! Single instance: `engine.lock` in the home folder is held for the daemon's life. A second daemon
//! that finds it held by a live daemon exits with status 0. SIGTERM, SIGINT and the `shutdown` method
//! stop it gracefully: the listener closes, the ticker stops, adapters shut down (stop grace), the
//! socket file is removed.
//!
//! Lifecycle: the daemon also exits, the same way, once it has been idle for `--idle-exit` seconds
//! (default 600, 0 = never): no live thread ([`Engine::live`]), no open connection, no request in
//! flight. With `--parent-pid`, a gone parent never stops running agents; it only shortens the idle
//! window to `--parent-grace` seconds (default 30). Every exit logs its reason on stderr.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::adapter::{Adapter, Answer};
use crate::adapter_agy::{AgyAdapter, AgyConfig};
use crate::adapter_claude::{AskTool, ClaudeAdapter, ClaudeConfig, appended_prompt};
use crate::adapter_codex::{CodexAdapter, CodexConfig};
use crate::adapter_t3::{T3Adapter, T3Config};
use crate::engine::{Engine, EngineConfig, EngineError, SendArgs, StartArgs};
use crate::fake::FakeAdapter;
use crate::store::{Filter, Record, ThreadStore, awaito_home};
use crate::sync::lock;
use crate::time::{iso, now};
use crate::types::{Access, Decision, InterruptLevel, Origin, SendMode, Source, Status};

/// Bumped when a method changes shape.
pub const PROTOCOL: u32 = 1;
/// A request line longer than this is refused and the connection closed.
pub const MAX_LINE: usize = 4 << 20;
/// Connections served at once; more are refused with `busy`.
pub const MAX_CONNS: usize = 64;
/// Longest `changes` long-poll, in seconds.
pub const MAX_WAIT: f64 = 60.0;
/// `subscribe` sends a (possibly empty) update at least this often, so a gone client is noticed.
pub const HEARTBEAT: f64 = 15.0;
pub const SOCKET_NAME: &str = "engine.sock";
pub const LOCK_NAME: &str = "engine.lock";
/// Default `--idle-exit`, seconds.
pub const IDLE_EXIT: f64 = 600.0;
/// Default `--parent-grace`: the idle window once the `--parent-pid` process is gone, seconds.
pub const PARENT_GRACE: f64 = 30.0;

/// One line on stderr (the client points it at `$AWAITO_HOME/engine.log`), stamped with UTC time.
pub fn log(msg: &str) {
    eprintln!(
        "{} awaito-engined[{}]: {msg}",
        iso(now()),
        std::process::id()
    );
}

// --- errors ----------------------------------------------------------------------------------------

/// A refused request. `code` is an engine `ErrorCode` string or one of the protocol codes:
/// `parse_error`, `unknown_method`, `bad_request`, `too_large`, `busy`, `shutting_down`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl RpcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        RpcError {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<EngineError> for RpcError {
    fn from(e: EngineError) -> Self {
        RpcError::new(e.code.as_str(), e.message)
    }
}

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::new("bad_request", message)
}

fn reply(id: &Value, res: Result<Value, RpcError>) -> Value {
    match res {
        Ok(result) => json!({"id": id, "result": result}),
        Err(e) => json!({"id": id, "error": {"code": e.code, "message": e.message}}),
    }
}

// --- params ----------------------------------------------------------------------------------------

fn opt_str<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(bad(format!("{key} must be a string"))),
    }
}

fn req_str<'a>(p: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    opt_str(p, key)?.ok_or_else(|| bad(format!("{key} is required")))
}

fn opt_f64(p: &Value, key: &str) -> Result<Option<f64>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(Some)
            .ok_or_else(|| bad(format!("{key} must be a number"))),
    }
}

fn opt_i64(p: &Value, key: &str) -> Result<Option<i64>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| bad(format!("{key} must be an integer"))),
    }
}

fn opt_bool(p: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(bad(format!("{key} must be true or false"))),
    }
}

fn opt_obj(p: &Value, key: &str) -> Result<Option<Map<String, Value>>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m.clone())),
        Some(_) => Err(bad(format!("{key} must be an object"))),
    }
}

fn parse_named<T>(
    p: &Value,
    key: &str,
    parse: fn(&str) -> Option<T>,
    names: Vec<&str>,
) -> Result<Option<T>, RpcError> {
    match opt_str(p, key)? {
        None => Ok(None),
        Some(s) => parse(s)
            .map(Some)
            .ok_or_else(|| bad(format!("{key} must be one of {}", names.join(", ")))),
    }
}

// --- the change feed -------------------------------------------------------------------------------

#[derive(Default)]
struct FeedState {
    /// Bumps on every record write or event append, daemon wide.
    rev: u64,
    /// Thread id to the rev of its last change.
    last: HashMap<String, u64>,
    closed: bool,
}

/// Which threads changed since a cursor. Fed by the store's change hook; long-polls wait on it.
#[derive(Default)]
pub struct Feed {
    st: Mutex<FeedState>,
    cv: Condvar,
}

impl Feed {
    pub fn bump(&self, tid: &str) {
        let mut st = lock(&self.st);
        st.rev += 1;
        let rev = st.rev;
        st.last.insert(tid.to_string(), rev);
        drop(st);
        self.cv.notify_all();
    }

    pub fn close(&self) {
        lock(&self.st).closed = true;
        self.cv.notify_all();
    }

    pub fn rev(&self) -> u64 {
        lock(&self.st).rev
    }

    /// Wait up to `timeout` for a change after `rev`. Returns the current rev and the threads changed
    /// after `rev` (sorted). Returns at once when the feed is closed.
    pub fn wait_after(&self, rev: u64, timeout: Duration) -> (u64, Vec<String>) {
        let end = Instant::now() + timeout;
        let mut st = lock(&self.st);
        while st.rev <= rev && !st.closed {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            st = self
                .cv
                .wait_timeout(st, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        let mut ids: Vec<String> = st
            .last
            .iter()
            .filter(|(_, r)| **r > rev)
            .map(|(t, _)| t.clone())
            .collect();
        ids.sort();
        (st.rev, ids)
    }
}

// --- the daemon ------------------------------------------------------------------------------------

/// When the daemon exits on its own (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lifecycle {
    /// Idle seconds before exiting; 0 never exits for idleness (unless the parent is gone).
    pub idle_exit: f64,
    /// Watch this process; once it is gone the idle window becomes `parent_grace`.
    pub parent_pid: Option<u32>,
    pub parent_grace: f64,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Lifecycle {
            idle_exit: IDLE_EXIT,
            parent_pid: None,
            parent_grace: PARENT_GRACE,
        }
    }
}

struct LifeState {
    conns: usize,
    inflight: usize,
    /// Engine clock time of the last activity: a connection, a request, a store change, live work.
    last_active: f64,
    /// The feed rev at the last idle check; a change means the store was written.
    seen_rev: u64,
    parent_gone: bool,
    /// The watched pid was our parent at start, so a changed getppid() also means it is gone.
    parent_was_ppid: bool,
}

/// What the daemon answers with. Cheap to share between connection threads.
pub struct Daemon {
    pub engine: Engine,
    pub feed: Arc<Feed>,
    pub home: PathBuf,
    pub socket: PathBuf,
    profiles: Mutex<Option<PathBuf>>,
    pub life: Lifecycle,
    stop: AtomicBool,
    stop_reason: Mutex<Option<String>>,
    lst: Mutex<LifeState>,
    started: f64,
}

fn rec_json(d: &Daemon, rec: Record) -> Value {
    match d.engine.view(&rec.id) {
        Ok(v) => json!(v),
        Err(_) => json!(rec),
    }
}

impl Daemon {
    /// Select the host-owned ACP file for reloads before serving requests.
    /// A client cannot change this path through the RPC interface.
    pub fn set_profiles(&self, path: Option<PathBuf>) {
        *self.profiles.lock().unwrap_or_else(|e| e.into_inner()) = path;
    }

    /// A daemon over `engine`, whose store is already hooked to `feed`, with the default lifecycle.
    pub fn new(engine: Engine, feed: Arc<Feed>, home: PathBuf) -> Daemon {
        Daemon::with_lifecycle(engine, feed, home, Lifecycle::default())
    }

    pub fn with_lifecycle(
        engine: Engine,
        feed: Arc<Feed>,
        home: PathBuf,
        life: Lifecycle,
    ) -> Daemon {
        let socket = home.join(SOCKET_NAME);
        let st = LifeState {
            conns: 0,
            inflight: 0,
            last_active: engine.now(),
            seen_rev: feed.rev(),
            parent_gone: false,
            parent_was_ppid: life.parent_pid.is_some_and(|p| Some(p) == parent_of_self()),
        };
        Daemon {
            engine,
            feed,
            home,
            socket,
            profiles: Mutex::new(None),
            life,
            stop: AtomicBool::new(false),
            stop_reason: Mutex::new(None),
            lst: Mutex::new(st),
            started: now(),
        }
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || STOP_SIGNAL.load(Ordering::SeqCst) != 0
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.feed.close();
    }

    /// Stop, remembering why (the first reason wins; it is logged on exit).
    pub fn stop_for(&self, reason: impl Into<String>) {
        lock(&self.stop_reason).get_or_insert_with(|| reason.into());
        self.request_stop();
    }

    /// Why the daemon is stopping, once it is.
    pub fn stop_reason(&self) -> Option<String> {
        if let Some(r) = lock(&self.stop_reason).clone() {
            return Some(r);
        }
        match STOP_SIGNAL.load(Ordering::SeqCst) {
            0 => None,
            1 => Some("SIGHUP".into()),
            2 => Some("SIGINT".into()),
            15 => Some("SIGTERM".into()),
            n => Some(format!("signal {n}")),
        }
    }

    /// Count a new connection; false (not counted) when MAX_CONNS are already open.
    pub fn conn_open(&self) -> bool {
        let now = self.engine.now();
        let mut st = lock(&self.lst);
        if st.conns >= MAX_CONNS {
            return false;
        }
        st.conns += 1;
        st.last_active = now;
        true
    }

    /// A connection closed: the idle window starts again from now.
    pub fn conn_close(&self) {
        let now = self.engine.now();
        let mut st = lock(&self.lst);
        st.conns = st.conns.saturating_sub(1);
        st.last_active = now;
    }

    /// Open connections.
    pub fn conns(&self) -> usize {
        lock(&self.lst).conns
    }

    /// A request is being answered; the guard ends it.
    pub fn request_begin(&self) -> InFlight<'_> {
        lock(&self.lst).inflight += 1;
        InFlight(self)
    }

    /// True once the `--parent-pid` process was seen gone.
    pub fn parent_gone(&self) -> bool {
        lock(&self.lst).parent_gone
    }

    /// The exit reason when the daemon should exit for idleness now, else None. Called by the accept
    /// loop a few times a second; reads the store only once the idle window has run out.
    pub fn idle_check(&self) -> Option<String> {
        let now = self.engine.now();
        let mut st = lock(&self.lst);
        if let Some(pid) = self.life.parent_pid
            && !st.parent_gone
            && (!pid_alive(pid) || (st.parent_was_ppid && parent_of_self() != Some(pid)))
        {
            st.parent_gone = true;
            // A dead parent's outstanding changes() request otherwise keeps an idle
            // daemon alive for the entire long poll. Advance the cursor once without
            // claiming a thread changed. Other clients can continue watching.
            lock(&self.feed.st).rev += 1;
            self.feed.cv.notify_all();
            st.last_active = now; // a restarted server gets the whole grace window to reconnect
            log(&format!(
                "parent {pid} is gone; agents keep running, exit once idle for {} s",
                self.life.parent_grace
            ));
        }
        let window = if st.parent_gone {
            self.life.parent_grace
        } else {
            self.life.idle_exit
        };
        if window <= 0.0 {
            return None;
        }
        let rev = self.feed.rev();
        if st.conns > 0 || st.inflight > 0 || rev != st.seen_rev {
            st.seen_rev = rev;
            st.last_active = now;
            return None;
        }
        if now - st.last_active < window {
            return None;
        }
        drop(st); // the store read below may be slow; nothing above needs the lock any more
        if !self.engine.live().is_empty() {
            lock(&self.lst).last_active = now;
            return None;
        }
        let st = lock(&self.lst);
        if st.conns > 0 || st.inflight > 0 || self.feed.rev() != st.seen_rev {
            return None; // something started while the store was read
        }
        Some(match (st.parent_gone, self.life.parent_pid) {
            (true, Some(pid)) => format!("parent {pid} gone and idle for {window} s"),
            _ => format!("idle for {window} s (no live thread, connection or request)"),
        })
    }

    fn cursor(&self, rev: u64) -> String {
        format!("{}:{rev}", self.engine.epoch())
    }

    /// The rev a cursor names, or None when it is missing or from another daemon (epoch).
    fn parse_cursor(&self, cursor: Option<&str>) -> Option<u64> {
        let (epoch, rev) = cursor?.split_once(':')?;
        (epoch == self.engine.epoch()).then(|| rev.parse().ok())?
    }

    fn summary(&self, tid: &str) -> Option<Value> {
        let rec = self.engine.store().get(tid).ok().flatten()?;
        let seq = self.engine.store().last_seq(tid).unwrap_or(0);
        Some(json!({
            "id": rec.id, "status": rec.status, "updatedAt": rec.updated_at, "seq": seq,
            "requests": rec.requests.len(), "agent": rec.agent, "title": rec.title,
        }))
    }

    /// `changes`: threads changed after the cursor. A missing cursor, or one from another daemon,
    /// returns every thread with `reset: true` (the client reloads what it shows).
    pub fn changes(&self, cursor: Option<&str>, wait: f64) -> Value {
        let (rev, ids, reset) = match self.parse_cursor(cursor) {
            Some(rev) => {
                let wait = if wait.is_finite() {
                    wait.clamp(0.0, MAX_WAIT)
                } else {
                    0.0
                };
                let (cur, ids) = self.feed.wait_after(rev, Duration::from_secs_f64(wait));
                (cur, ids, false)
            }
            None => {
                let rev = self.feed.rev();
                let mut ids: Vec<String> = self
                    .engine
                    .store()
                    .all()
                    .into_iter()
                    .map(|r| r.id)
                    .collect();
                ids.sort();
                (rev, ids, true)
            }
        };
        let threads: Vec<Value> = ids.iter().filter_map(|t| self.summary(t)).collect();
        json!({"cursor": self.cursor(rev), "epoch": self.engine.epoch(), "reset": reset,
               "threads": threads})
    }

    /// Answer one method. `subscribe` streams, so the connection loop handles it.
    pub fn call(&self, method: &str, p: &Value) -> Result<Value, RpcError> {
        if self.stopping() && method != "health" {
            return Err(RpcError::new(
                "shutting_down",
                "the engine is shutting down",
            ));
        }
        let eng = &self.engine;
        match method {
            "health" => Ok(json!({
                "ok": !self.stopping(), "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(), "epoch": eng.epoch(), "home": self.home.display().to_string(),
                "socket": self.socket.display().to_string(), "cleanStart": eng.clean_start(),
                "uptime": ((now() - self.started) * 10.0).round() / 10.0,
                "adapters": eng.adapter_names(),
                "providerPolicy": crate::adapter::PROVIDER_POLICY.get().is_some(),
                "agyWorkerPolicy": crate::adapter::PROVIDER_POLICY.get().is_some(),
            })),
            // Same definition of live as idle_check, including pending approvals,
            // background work and scheduled resumes. Never stop a turn for an update.
            "update_status" => {
                let threads: Vec<Value> = eng
                    .live_reasons()
                    .into_iter()
                    .map(|(rec, why)| json!({"id": rec.id, "title": rec.title, "reason": why}))
                    .collect();
                Ok(json!({"live": threads.len(), "threads": threads}))
            }
            "profiles_reload" => {
                let guard = self.profiles.lock().unwrap_or_else(|e| e.into_inner());
                let file = guard
                    .as_ref()
                    .ok_or_else(|| RpcError::new("disabled", "No profile file configured"))?;
                let adapters = saved_profiles(file)?;
                let names: Vec<_> = adapters.iter().map(|a| a.name().to_owned()).collect();
                for a in adapters {
                    if eng.adapter(a.name()).is_none() {
                        // Reloads are serialized. Recover this profile before a new
                        // send can see it, leaving already registered peers alone.
                        eng.reconcile_returning_profile(&a);
                        eng.register(a)
                            .map_err(|_| RpcError::new("profile", "Invalid agent capabilities"))?;
                    }
                }
                for name in eng.adapter_names() {
                    if name.starts_with("acp-") && !names.contains(&name) {
                        eng.remove_idle_profile(&name);
                    }
                }
                Ok(json!({"names": names}))
            }
            "orchestration_route" => {
                let adapter = eng.adapter(req_str(p,"agent")?).ok_or_else(|| RpcError::new("unsupported","Unknown adapter"))?;
                Ok(adapter.orchestration_route().unwrap_or(Value::Null))
            }
            "agents" => Ok(json!({"agents": eng.agents()})),
            "usage" => Ok(json!({"agents": eng.usage()})),
            // the models one agent can run (the CLI's own list), for the app's model picker
            "models" => {
                let agent = req_str(p, "agent")?;
                Ok(json!({"agent": agent, "models": eng.models(agent)?}))
            }
            // the text appended to the system prompt of a thread this engine starts, so the app's
            // first-run check (core/blockcheck.py) asks for the report with the same words
            "prompts" => Ok(json!({"claude": appended_prompt()})),
            "threads" => {
                let f = Filter {
                    agent: opt_str(p, "agent")?.map(String::from),
                    project_path: opt_str(p, "project")?.map(String::from),
                    status: parse_named(p, "status", Status::parse, Status::names())?,
                    origin: parse_named(p, "origin", Origin::parse, Origin::names())?,
                };
                let list: Vec<Value> = eng
                    .store()
                    .list(&f)
                    .into_iter()
                    .filter(|r| r.hidden.is_none()) // hidden, never deleted (hide_run_elsewhere)
                    .map(|r| rec_json(self, r))
                    .collect();
                Ok(json!({"threads": list}))
            }
            "thread" => Ok(json!(eng.view(req_str(p, "id")?)?)),
            "viewed_media" => {
                let events = eng.events(req_str(p, "id")?, None, None)?;
                Ok(json!({"views":crate::viewed_media::history(&events)}))
            }
            "events" => {
                let tid = req_str(p, "id")?;
                let after = opt_i64(p, "after")?;
                let limit = opt_i64(p, "limit")?.map(|n| n.max(0) as usize);
                let events = eng.events(tid, after, limit)?;
                let last = events
                    .iter()
                    .filter_map(|e| e.get("seq").and_then(Value::as_i64))
                    .max()
                    .or(after)
                    .unwrap_or(0);
                Ok(json!({"events": events, "last": last, "epoch": eng.epoch()}))
            }
            "start" => {
                let args = StartArgs {
                    model: opt_str(p, "model")?.map(String::from),
                    effort: opt_str(p, "effort")?.map(String::from),
                    title: opt_str(p, "title")?.map(String::from),
                    options: opt_obj(p, "options")?,
                    access: parse_named(p, "access", Access::parse, Access::names())?,
                    auto_resume: opt_bool(p, "autoResume")?.unwrap_or(false),
                    request_timeout: opt_i64(p, "requestTimeout")?,
                    command_id: opt_str(p, "commandId")?.map(String::from),
                };
                let rec = eng.start(
                    req_str(p, "agent")?,
                    req_str(p, "project")?,
                    req_str(p, "prompt")?,
                    args,
                )?;
                Ok(rec_json(self, rec))
            }
            "switch_provider" => {
                let rec = eng.switch_provider(
                    req_str(p, "id")?,
                    req_str(p, "from")?,
                    req_str(p, "agent")?,
                    req_str(p, "text")?,
                    req_str(p, "updatedAt")?,
                    SendArgs {
                        model: opt_str(p, "model")?.map(String::from),
                        effort: opt_str(p, "effort")?.map(String::from),
                        ..SendArgs::default()
                    },
                )?;
                Ok(rec_json(self, rec))
            }
            "send" | "steer" => {
                let mode = if method == "steer" {
                    Some(SendMode::Steer)
                } else {
                    opt_str(p, "mode")?.map(SendMode::from_str).transpose()?
                };
                let args = SendArgs {
                    options: opt_obj(p, "options")?,
                    mode,
                    command_id: opt_str(p, "commandId")?.map(String::from),
                    model: opt_str(p, "model")?.map(String::from),
                    effort: opt_str(p, "effort")?.map(String::from),
                    access: parse_named(p, "access", Access::parse, Access::names())?,
                    idle_compact: false,
                };
                let rec = eng.send(req_str(p, "id")?, req_str(p, "text")?, args)?;
                Ok(rec_json(self, rec))
            }
            "stop" => {
                let rec = eng.stop(req_str(p, "id")?, opt_str(p, "commandId")?)?;
                Ok(rec_json(self, rec))
            }
            "interrupt" => {
                let level = InterruptLevel::from_str(opt_str(p, "level")?.unwrap_or("soft"))?;
                let rec = eng.interrupt(req_str(p, "id")?, level, opt_str(p, "commandId")?)?;
                Ok(rec_json(self, rec))
            }
            "respond" => {
                let decision = parse_named(p, "decision", Decision::parse, Decision::names())?
                    .ok_or_else(|| bad("decision is required"))?;
                let answer = Answer {
                    decision,
                    option: opt_str(p, "option")?.map(String::from),
                    text: opt_str(p, "text")?.map(String::from),
                    reason: None,
                };
                let source = Source::from_str(opt_str(p, "source")?.unwrap_or("human"))?;
                let rec = eng.respond(
                    req_str(p, "id")?,
                    req_str(p, "requestId")?,
                    &answer,
                    source,
                    opt_str(p, "commandId")?,
                )?;
                Ok(rec_json(self, rec))
            }
            "take_over" => {
                let force = opt_bool(p, "force")?.unwrap_or(false);
                let rec = eng.take_over(req_str(p, "id")?, force, opt_str(p, "commandId")?)?;
                Ok(rec_json(self, rec))
            }
            "auto_resume" => {
                let on = opt_bool(p, "on")?.ok_or_else(|| bad("on is required"))?;
                let rec = eng.set_auto_resume(req_str(p, "id")?, on)?;
                Ok(rec_json(self, rec))
            }
            // ROADMAP M2: the thread goes on in another agent; replies {old, new} with both records
            "move" => {
                let (old, new) = eng.move_to(
                    req_str(p, "id")?,
                    req_str(p, "agent")?,
                    opt_str(p, "summary")?,
                    opt_str(p, "commandId")?,
                )?;
                Ok(json!({"old": rec_json(self, old), "new": rec_json(self, new)}))
            }
            // a new thread that carries the conversation up to the turn holding agent text event
            // `at` (the tip without it); the agent's session is forked to match
            "fork" => {
                let rec = eng.fork(
                    req_str(p, "threadId")?,
                    opt_i64(p, "at")?,
                    opt_str(p, "commandId")?,
                )?;
                Ok(json!({"threadId": rec.id}))
            }
            // the thread goes on in another project folder; between turns only (`busy` otherwise)
            "set_project" => {
                let rec = eng.set_project(
                    req_str(p, "id")?,
                    req_str(p, "path")?,
                    opt_str(p, "title")?,
                    opt_str(p, "commandId")?,
                )?;
                Ok(rec_json(self, rec))
            }
            "sync" => {
                let counts = eng.sync(opt_str(p, "agent")?, opt_str(p, "project")?)?;
                Ok(json!({"counts": counts}))
            }
            // its own method, not a flag on `sync`: an older daemon answers unknown_method, where a
            // flag it does not know would make it walk every project folder
            "sync_live" => {
                let counts = eng.sync_live(opt_str(p, "agent")?)?;
                Ok(json!({"counts": counts}))
            }
            "changes" => {
                // A replacement UI may attach after the original parent died. It
                // cannot trigger the one-time wake again, so bound subsequent
                // polls on short-grace daemons. Do not change stream heartbeats.
                let mut wait = opt_f64(p, "wait")?.unwrap_or(0.0);
                if self.life.parent_grace <= 1.0 && self.parent_gone() {
                    wait = wait.min(0.5);
                }
                Ok(self.changes(opt_str(p, "cursor")?, wait))
            }
            "shutdown" => Ok(json!({"ok": true})),
            "subscribe" => Err(bad(
                "subscribe streams; send it as the only request on a connection",
            )),
            _ => Err(RpcError::new(
                "unknown_method",
                format!(
                    "no method {}",
                    serde_json::to_string(method).unwrap_or_default()
                ),
            )),
        }
    }

    /// `subscribe`: one reply line per batch of changes (or an empty one every HEARTBEAT seconds),
    /// each shaped like `changes`, until the client goes away or the daemon stops.
    fn subscribe(&self, id: &Value, p: &Value, w: &mut dyn Write) {
        let mut cursor = match opt_str(p, "cursor") {
            Ok(c) => c.map(String::from),
            Err(e) => {
                let _ = write_line(w, &reply(id, Err(e)));
                return;
            }
        };
        let mut first = true;
        while !self.stopping() {
            let res = self.changes(cursor.as_deref(), if first { 0.0 } else { HEARTBEAT });
            let has = res["reset"] == json!(true)
                || res["threads"].as_array().is_some_and(|a| !a.is_empty());
            cursor = res["cursor"].as_str().map(String::from);
            if (has || !first) && write_line(w, &reply(id, Ok(res))).is_err() {
                return;
            }
            first = false;
        }
    }
}

/// Ends an in-flight request when dropped (see [`Daemon::request_begin`]).
pub struct InFlight<'a>(&'a Daemon);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let now = self.0.engine.now();
        let mut st = lock(&self.0.lst);
        st.inflight = st.inflight.saturating_sub(1);
        st.last_active = now;
    }
}

/// True unless `pid` is known to be gone (kill(pid, 0) fails with ESRCH).
#[cfg(unix)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(p) = i32::try_from(pid) else {
        return false;
    };
    if p <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    unsafe { kill(p, 0) == 0 || io::Error::last_os_error().raw_os_error() != Some(3) }
}

#[cfg(not(unix))]
pub(crate) fn pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(unix)]
fn parent_of_self() -> Option<u32> {
    unsafe extern "C" {
        fn getppid() -> i32;
    }
    // SAFETY: getppid has no preconditions and cannot fail.
    u32::try_from(unsafe { getppid() }).ok()
}

#[cfg(not(unix))]
fn parent_of_self() -> Option<u32> {
    None
}

fn write_line(w: &mut dyn Write, v: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(v).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// Serve one connection: requests in order, one reply each.
pub fn serve_conn(d: &Daemon, r: Box<dyn Read + Send>, mut w: Box<dyn Write + Send>) {
    let mut rd = BufReader::new(r);
    loop {
        let mut line = Vec::new();
        let n = match rd
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
        {
            Ok(n) => n,
            Err(_) => return,
        };
        if n == 0 {
            return; // the client closed
        }
        if line.len() > MAX_LINE {
            let e = RpcError::new(
                "too_large",
                format!("a request line is at most {MAX_LINE} bytes"),
            );
            let _ = write_line(w.as_mut(), &reply(&Value::Null, Err(e)));
            return;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let req: Value = match serde_json::from_slice(&line) {
            Ok(v @ Value::Object(_)) => v,
            Ok(_) | Err(_) => {
                let e = RpcError::new("parse_error", "a request is one JSON object per line");
                if write_line(w.as_mut(), &reply(&Value::Null, Err(e))).is_err() {
                    return;
                }
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let empty = json!({});
        let params = match req.get("params") {
            None | Some(Value::Null) => &empty,
            Some(v @ Value::Object(_)) => v,
            Some(_) => {
                let _ = write_line(
                    w.as_mut(),
                    &reply(&id, Err(bad("params must be an object"))),
                );
                continue;
            }
        };
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            let _ = write_line(w.as_mut(), &reply(&id, Err(bad("method is required"))));
            continue;
        };
        if method == "subscribe" {
            d.subscribe(&id, params, w.as_mut());
            return;
        }
        let busy = d.request_begin();
        let res = d.call(method, params);
        let ok = res.is_ok();
        let sent = write_line(w.as_mut(), &reply(&id, res));
        drop(busy);
        if sent.is_err() {
            return;
        }
        if method == "shutdown" && ok {
            d.stop_for("shutdown requested over the socket");
            return;
        }
    }
}

// --- transport -------------------------------------------------------------------------------------

/// A connection split into its reading and writing halves.
pub type Halves = (Box<dyn Read + Send>, Box<dyn Write + Send>);

/// Where connections come from. Unix: a domain socket. Windows (later): a named pipe such as
/// `\\.\pipe\awaito-engine-<user>`, with the same JSON lines on top.
pub trait Transport: Send {
    /// The next connection, or None when none is waiting yet (the accept loop polls the stop flag).
    fn accept(&self) -> io::Result<Option<Halves>>;
    /// Stop listening and remove whatever the transport left on disk.
    fn close(&mut self);
}

#[cfg(unix)]
pub use unix::UnixTransport;

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    pub struct UnixTransport {
        listener: Option<UnixListener>,
        path: PathBuf,
    }

    impl UnixTransport {
        /// Bind `path` (removing a stale socket file first) and make it owner only.
        pub fn bind(path: &Path) -> io::Result<UnixTransport> {
            if fs::symlink_metadata(path).is_ok() {
                fs::remove_file(path)?;
            }
            let listener = UnixListener::bind(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            Ok(UnixTransport {
                listener: Some(listener),
                path: path.to_path_buf(),
            })
        }
    }

    impl Transport for UnixTransport {
        fn accept(&self) -> io::Result<Option<Halves>> {
            let Some(l) = &self.listener else {
                return Ok(None);
            };
            match l.accept() {
                Ok((s, _)) => {
                    s.set_nonblocking(false)?;
                    let r = s.try_clone()?;
                    Ok(Some((Box::new(r), Box::new(s))))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            }
        }

        fn close(&mut self) {
            self.listener = None;
            let _ = fs::remove_file(&self.path);
        }
    }

    /// True when a daemon answers on `path`.
    pub fn probe(path: &Path) -> bool {
        UnixStream::connect(path).is_ok()
    }

    pub fn owner_only_dir(dir: &Path) -> io::Result<()> {
        fs::DirBuilder::new().recursive(true).create(dir)?;
        let mode = fs::metadata(dir)?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

// Windows: a `NamedPipeTransport` implementing `Transport` goes here (cfg(windows)). Not written yet.

// --- signals ---------------------------------------------------------------------------------------

/// The signal that asked the daemon to stop, 0 for none.
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
fn install_signals() {
    extern "C" fn on_signal(sig: i32) {
        STOP_SIGNAL.store(sig, Ordering::SeqCst);
    }
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    for sig in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
        unsafe {
            signal(sig, on_signal);
        }
    }
}

// --- main ------------------------------------------------------------------------------------------

/// Command line settings.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub home: Option<PathBuf>,
    pub claude: Option<PathBuf>,
    /// `core/mcp_server.py` for the ask tool.
    pub mcp_server: Option<PathBuf>,
    pub no_ask: bool,
    pub fake: bool,
    pub no_claude: bool,
    pub claude_accounts: bool,
    pub t3: Option<PathBuf>,
    pub no_t3: bool,
    pub codex: Option<PathBuf>,
    pub no_codex: bool,
    pub agy: Option<PathBuf>,
    pub no_agy: bool,
    pub opencode: Option<PathBuf>,
    pub profiles: Option<PathBuf>,
    /// Seconds between ticks.
    pub tick: f64,
    pub life: Lifecycle,
}

pub const USAGE: &str = "usage: awaito-engined [--home DIR] [--claude PATH] [--claude-accounts] [--no-claude] [--fake] [--tick SECS]
                      [--idle-exit SECS] [--parent-pid PID] [--parent-grace SECS]
                      [--mcp-server PATH] [--no-ask] [--t3 PATH] [--no-t3]
                      [--codex PATH] [--no-codex] [--agy PATH] [--no-agy] [--opencode PATH] [--acp-profiles FILE]

  --acp-profiles FILE  register tested local provider profiles from this file

  --home DIR           Awaito home (default: $AWAITO_HOME, else ~/.awaito); the socket is DIR/engine.sock
  --claude PATH        the claude executable (default: $AWAITO_CLAUDE, else \"claude\" in DIR/config.json, else PATH)
  --claude-accounts    also register installed Work and Personal launchers
  --no-claude          do not register the Claude adapter
  --mcp-server PATH    core/mcp_server.py, added to every Claude thread so it can ask through awaito_ask
                       (default: $AWAITO_MCP_SERVER, else core/mcp_server.py above this binary)
  --no-ask             leave the awaito MCP server out of Claude threads
  --t3 PATH            the t3 executable (default: $AWAITO_T3, else \"t3\" in DIR/config.json, else ~/.t3/bin/t3);
                       the T3 Code adapter is registered only when it is an executable file
  --no-t3              do not register the T3 Code adapter
  --codex PATH         the codex executable (default: $AWAITO_CODEX, else \"codex\" in DIR/config.json, else PATH);
                       the Codex adapter is registered only when it is an executable file
  --no-codex           do not register the Codex adapter
  --agy PATH           the Antigravity agy executable (default: $AWAITO_AGY, else \"agy\" in DIR/config.json, else
                       PATH); the Antigravity adapter is registered only when it is an executable file
  --no-agy             do not register the Antigravity adapter
  --opencode PATH      opt in to OpenCode ACP with an absolute executable path
  --fake               register the fake adapter as \"fake\" (tests)
  --tick SECS          seconds between engine ticks (default 2)
  --idle-exit SECS     exit after this long with no live thread, connection or request (default 600, 0 = never)
  --parent-pid PID     watch this process; once it is gone, exit after --parent-grace idle seconds instead
                       (running agents are never stopped for it)
  --parent-grace SECS  the idle window once the parent is gone (default 30)";

fn secs(name: &str, v: String, allow_zero: bool) -> Result<f64, String> {
    v.parse()
        .ok()
        .filter(|t: &f64| t.is_finite() && (*t > 0.0 || (allow_zero && *t == 0.0)))
        .ok_or_else(|| {
            let floor = if allow_zero { "0 or more" } else { "above 0" };
            format!("{name} takes a number of seconds {floor}")
        })
}

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        tick: 2.0,
        ..Options::default()
    };
    o.life = Lifecycle::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match a.as_str() {
            "--home" => o.home = Some(PathBuf::from(val("--home")?)),
            "--claude" => o.claude = Some(PathBuf::from(val("--claude")?)),
            "--mcp-server" => o.mcp_server = Some(PathBuf::from(val("--mcp-server")?)),
            "--no-ask" => o.no_ask = true,
            "--tick" => o.tick = secs("--tick", val("--tick")?, false)?,
            "--idle-exit" => o.life.idle_exit = secs("--idle-exit", val("--idle-exit")?, true)?,
            "--parent-grace" => {
                o.life.parent_grace = secs("--parent-grace", val("--parent-grace")?, false)?
            }
            "--parent-pid" => {
                let pid = val("--parent-pid")?
                    .parse::<u32>()
                    .ok()
                    .filter(|p| *p > 0 && i32::try_from(*p).is_ok())
                    .ok_or("--parent-pid takes a process id")?;
                o.life.parent_pid = Some(pid);
            }
            "--fake" => o.fake = true,
            "--no-claude" => o.no_claude = true,
            "--claude-accounts" => o.claude_accounts = true,
            "--t3" => o.t3 = Some(PathBuf::from(val("--t3")?)),
            "--no-t3" => o.no_t3 = true,
            "--codex" => o.codex = Some(PathBuf::from(val("--codex")?)),
            "--no-codex" => o.no_codex = true,
            "--agy" => o.agy = Some(PathBuf::from(val("--agy")?)),
            "--acp-profiles" => o.profiles = Some(PathBuf::from(val("--acp-profiles")?)),
            "--opencode" => o.opencode = Some(PathBuf::from(val("--opencode")?)),
            "--no-agy" => o.no_agy = true,
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(o)
}

/// Marker for the one-time rule-6 cleanup, in the thread store's folder.
pub const RULE6_MARKER: &str = ".rule6-hidden-v1";

/// Run `Engine::hide_run_elsewhere` once per store, off the start path: the marker file says it ran.
/// A second run would change nothing anyway; the marker only saves reading old session files again.
/// A run that skipped a record on an error writes no marker, so the next start tries again.
fn hide_run_elsewhere_once(engine: &Engine, home: &Path) {
    let marker = home.join("threads").join(RULE6_MARKER);
    if marker.exists() {
        return;
    }
    let eng = engine.clone();
    let _ = thread::Builder::new()
        .name("awaito-rule6-cleanup".into())
        .spawn(move || {
            let (hidden, skipped) = eng.hide_run_elsewhere();
            if !hidden.is_empty() {
                log(&format!(
                    "rule 6: hid {} outside session(s) run by another tool",
                    hidden.len()
                ));
            }
            if skipped > 0 {
                log(&format!(
                    "rule 6: skipped {skipped} record(s) on an error; trying again next start"
                ));
                return;
            }
            let _ = fs::write(&marker, format!("{}\n", iso(now())));
        });
}

/// The home folder: the flag, else $AWAITO_HOME, else ~/.awaito.
pub fn home_dir(flag: Option<&Path>) -> PathBuf {
    flag.map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("AWAITO_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(awaito_home)
}

/// The claude executable: the flag, else $AWAITO_CLAUDE, else "claude" in config.json, else PATH.
pub fn claude_bin(flag: Option<&Path>, home: &Path) -> PathBuf {
    if let Some(p) = flag {
        return p.to_path_buf();
    }
    if let Some(p) = std::env::var_os("AWAITO_CLAUDE").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let from_cfg = fs::read(home.join("config.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|c| c.get("claude").and_then(Value::as_str).map(String::from))
        .filter(|s| !s.is_empty());
    PathBuf::from(from_cfg.unwrap_or_else(|| "claude".into()))
}

/// The t3 executable: the flag, else $AWAITO_T3, else "t3" in config.json (the watcher's setting),
/// else ~/.t3/bin/t3. None when that is not an executable file: T3 Code is not installed, and the
/// T3 adapter is left out.
#[cfg(unix)]
pub fn t3_bin(flag: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let from_env = || {
        std::env::var_os("AWAITO_T3")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let from_cfg = || {
        fs::read(home.join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|c| c.get("t3").and_then(Value::as_str).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty())
    };
    let default = || {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".t3").join("bin").join("t3"))
    };
    let path = flag
        .map(Path::to_path_buf)
        .or_else(from_env)
        .or_else(from_cfg)
        .or_else(default)?;
    let meta = fs::metadata(&path).ok()?;
    use std::os::unix::fs::PermissionsExt;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(path)
}

/// The t3 executable off unix: same lookup, any existing file counts.
#[cfg(not(unix))]
pub fn t3_bin(flag: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let path = flag
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("AWAITO_T3")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            fs::read(home.join("config.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|c| c.get("t3").and_then(Value::as_str).map(PathBuf::from))
                .filter(|p| !p.as_os_str().is_empty())
        })?;
    fs::metadata(&path).ok()?.is_file().then_some(path)
}

/// The codex executable: the flag, else $AWAITO_CODEX, else "codex" in config.json, else `codex` on
/// PATH (plus the usual install folders, which an app's PATH often lacks). None when that is not an
/// executable file: Codex is not installed, and the Codex adapter is left out.
pub fn codex_bin(flag: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let from_env = || {
        std::env::var_os("AWAITO_CODEX")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let from_cfg = || {
        fs::read(home.join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|c| c.get("codex").and_then(Value::as_str).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty())
    };
    if let Some(p) = flag
        .map(Path::to_path_buf)
        .or_else(from_env)
        .or_else(from_cfg)
    {
        return runnable(&p).then_some(p);
    }
    let name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let h = PathBuf::from(h);
        dirs.push(h.join(".local").join("bin"));
        dirs.push(h.join(".npm-global").join("bin"));
    }
    dirs.extend(node_bin_dirs());
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    // Two installs are common (Homebrew and npm). An old one can reject the account's default model,
    // so take the newest `codex --version`; on a tie or no answer, the first one found.
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for p in dirs
        .into_iter()
        .map(|d| d.join(name))
        .filter(|p| runnable(p))
    {
        let real = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.contains(&real) {
            continue;
        }
        seen.push(real);
        let v = tool_version(&p).unwrap_or_default();
        if best.as_ref().is_none_or(|(bv, _)| v > *bv) {
            best = Some((v, p));
        }
    }
    best.map(|(_, p)| p)
}

/// The Antigravity executable: the flag, else $AWAITO_AGY, else "agy" in config.json, else `agy` on
/// PATH or in the usual install folders (an app's PATH often lacks them). None when that is not an
/// executable file: Antigravity's CLI is not installed, and the adapter is left out.
pub fn agy_bin(flag: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let from_env = || {
        std::env::var_os("AWAITO_AGY")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let from_cfg = || {
        fs::read(home.join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|c| c.get("agy").and_then(Value::as_str).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty())
    };
    if let Some(p) = flag
        .map(Path::to_path_buf)
        .or_else(from_env)
        .or_else(from_cfg)
    {
        return runnable(&p).then_some(p);
    }
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(h).join(".local").join("bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.into_iter().map(|d| d.join(name)).find(|p| runnable(p))
}

/// Bin folders of Node version managers (fnm, nvm, Volta, Bun), newest Node first. npm puts `codex`
/// there, and an app started from Finder has none of them on PATH.
fn node_bin_dirs() -> Vec<PathBuf> {
    let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    let h = PathBuf::from(h);
    let mut out = Vec::new();
    for (root, tail) in [
        (h.join(".local/share/fnm/node-versions"), "installation/bin"),
        (
            h.join("Library/Application Support/fnm/node-versions"),
            "installation/bin",
        ),
        (h.join(".nvm/versions/node"), "bin"),
    ] {
        let mut vers: Vec<PathBuf> = fs::read_dir(&root)
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        vers.sort_by_key(|p| {
            std::cmp::Reverse(version_parts(
                &p.file_name().unwrap_or_default().to_string_lossy(),
            ))
        });
        out.extend(vers.into_iter().map(|v| v.join(tail)));
    }
    out.push(h.join(".volta/bin"));
    out.push(h.join(".bun/bin"));
    out
}

/// "codex-cli 0.172.0" or "v24.21.0" as [0, 172, 0]; empty when there are no digits.
fn version_parts(s: &str) -> Vec<u64> {
    let word = s.split_whitespace().last().unwrap_or("");
    word.trim_start_matches('v')
        .split(['.', '-'])
        .map_while(|x| x.parse::<u64>().ok())
        .collect()
}

/// `<bin> --version` as version parts, with the binary's own folder first on PATH (an npm `codex` is a
/// Node script that needs `node` beside it). None when it does not answer within the run.
fn tool_version(bin: &Path) -> Option<Vec<u64>> {
    let out = std::process::Command::new(bin)
        .arg("--version")
        .env("PATH", path_with(bin))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(version_parts(String::from_utf8_lossy(&out.stdout).trim()))
}

/// PATH with `bin`'s folder in front.
pub fn path_with(bin: &Path) -> String {
    let mut parts: Vec<PathBuf> = bin
        .parent()
        .map(|d| vec![d.to_path_buf()])
        .unwrap_or_default();
    if let Some(p) = std::env::var_os("PATH") {
        parts.extend(std::env::split_paths(&p));
    }
    std::env::join_paths(parts)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// Account launchers validate the login and remove inherited credential overrides.
// Keep their original file names: both can be symlinks to the same dispatcher.
fn claude_accounts(home: &Path, cfg: &ClaudeConfig) -> Vec<Arc<dyn Adapter>> {
    let mut adapters: Vec<Arc<dyn Adapter>> = Vec::new();
    let Ok(data) = std::fs::read(home.join(".config/claude-accounts/accounts.json")) else {
        return adapters;
    };
    let Ok(registry) = serde_json::from_slice::<Value>(&data) else {
        return adapters;
    };
    let mut roots = std::collections::HashSet::new();
    for account in ["personal", "work"] {
        let Some(dir) = registry["accounts"][account]["dir"].as_str() else {
            continue;
        };
        let root = match dir.strip_prefix("~/") {
            Some(relative) => home.join(relative),
            None => PathBuf::from(dir),
        };
        let id = format!("claude-{account}");
        let bin = home.join(".local/bin").join(&id);
        if !root.is_absolute() || !root.is_dir() {
            continue;
        }
        let Ok(canonical) = root.canonicalize() else { continue };
        // Two labels for one login would make the billing identity ambiguous.
        if !roots.insert(canonical) {
            return Vec::new();
        }
        if !runnable(&bin) {
            continue;
        }
        adapters.push(Arc::new(ClaudeAdapter::named(&id, ClaudeConfig {
            bin,
            config_dir: Some(root),
            ..cfg.clone()
        })));
    }
    adapters
}

/// Load the tested profiles from the desktop host's configuration. Registration
/// and RPC reloads must enforce the same adapter and argument restrictions.
pub fn saved_profiles(file: &Path) -> Result<Vec<Arc<dyn Adapter>>, RpcError> {
    let bad = || RpcError::new("profile", "Cannot read saved ACP profiles");
    let bytes = match std::fs::read(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(|_| bad())?,
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    let mut out: Vec<Arc<dyn Adapter>> = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for p in doc["profiles"].as_array().ok_or_else(bad)? {
        let (Some(id), Some(path)) = (p["id"].as_str(), p["path"].as_str()) else {
            continue;
        };
        // Validate the full list before registration. Otherwise the picker can
        // display a different account from the first adapter registered for it.
        if !ids.insert(id) {
            return Err(RpcError::new("profile", "Duplicate ACP profile ID"));
        }
        let bin = PathBuf::from(path);
        if !id
            .strip_prefix("acp-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            || !crate::store::is_agent_name(id)
            || !bin.is_absolute()
            || !runnable(&bin)
        {
            continue;
        }
        let cfg = AgyConfig {
            env: vec![("PATH".to_string(), path_with(&bin))],
            bin,
            ..Default::default()
        };
        let adapter = match p["provider"].as_str() {
            Some("opencode") if p["args"] == json!(["acp", "--pure"]) => crate::AcpAdapter::named_opencode(id, cfg).lightweight(p["lightweight"] == true),
            Some("gemini") if p["args"] == json!(["--acp"]) && p["resume"] == true => {
                crate::AcpAdapter::gemini(id, cfg)
            }
            Some("grok-build")
                if p["args"] == json!(["--permission-mode", "default", "agent", "stdio"]) =>
            {
                crate::AcpAdapter::grok(id, cfg)
            }
            Some("amp-acp") if p["args"] == json!([]) => {
                crate::AcpAdapter::amp(id, cfg)
            }
            Some("fx")
                if p["args"] == json!(["acp", "--permission-mode", "ask"])
                    && p["resume"] == true =>
            {
                crate::AcpAdapter::fx(id, cfg)
            }
            Some("kiro")
                if p["args"]
                    == json!([
                        "acp",
                        "--agent-engine",
                        "v3",
                        "--workspace-trust",
                        "untrusted"
                    ])
                    && p["resume"] == true =>
            {
                crate::AcpAdapter::kiro(id, cfg)
            }
            Some("pi-acp") if p["args"] == json!([]) => {
                crate::AcpAdapter::pi(id, cfg)
            }
            Some("muse-code") if p["args"] == json!(["acp"]) => {
                crate::AcpAdapter::muse(id, cfg)
            }
            Some("antigravity-acp") if p["args"] == json!(["acp"]) => {
                AgyAdapter::named(id, cfg)
            }
            Some(provider) if p["portable"] == true && crate::adapter_agy::portable_provider(provider) => {
                let Some(args) = p["args"].as_array() else {continue};
                if args.len()>8 || !args.iter().all(|a|matches!(a.as_str(), Some("acp"|"--acp"|"serve"|"--stdio"|"stdio"|"--pure"|"--experimental-acp"|"agent"|"--no-color"))){continue}
                let mut cfg = cfg;
                cfg.extra_args = args.iter().filter_map(|x| x.as_str().map(String::from)).collect();
                crate::AcpAdapter::portable(id, cfg)
            }
            _ => continue,
        };
        out.push(Arc::new(adapter.saved(p)));
    }
    Ok(out)
}

fn runnable(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// `core/mcp_server.py`: the flag, else $AWAITO_MCP_SERVER, else the first folder above this binary
/// that holds it (engine/target/... and app/shell/Awaito.app/... both sit in the repo). None when
/// nothing is found: Claude threads then run without the ask tool.
pub fn mcp_server(flag: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = flag {
        return Some(p.to_path_buf());
    }
    if let Some(p) = std::env::var_os("AWAITO_MCP_SERVER").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .map(|d| d.join("core").join("mcp_server.py"))
        .find(|p| p.is_file())
}

/// The Python that runs the MCP server: $AWAITO_PYTHON, else /usr/bin/python3 when present (an app
/// started from Finder has a short PATH), else python3 on PATH.
pub fn python_bin() -> PathBuf {
    if let Some(p) = std::env::var_os("AWAITO_PYTHON").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let sys = PathBuf::from("/usr/bin/python3");
    if sys.is_file() {
        sys
    } else {
        PathBuf::from("python3")
    }
}

/// Take the single-instance lock. Ok(None) means a live daemon already serves this home.
#[cfg(unix)]
fn take_lock(home: &Path, socket: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let fh = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(home.join(LOCK_NAME))?;
    // An old daemon that is still shutting down holds the lock with its socket closed: wait for it.
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        match fh.try_lock() {
            Ok(()) => return Ok(Some(fh)),
            Err(fs::TryLockError::WouldBlock) => {
                if unix::probe(socket) || Instant::now() >= end {
                    return Ok(None);
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Run the daemon. Returns the process exit status.
#[cfg(unix)]
pub fn main(args: &[String]) -> i32 {
    let o = match parse_args(args) {
        Ok(o) => o,
        Err(msg) => {
            if msg.is_empty() {
                println!("{USAGE}");
                return 0;
            }
            eprintln!("awaito-engined: {msg}\n{USAGE}");
            return 2;
        }
    };
    let home = home_dir(o.home.as_deref());
    if let Err(e) = unix::owner_only_dir(&home) {
        log(&format!("exit: cannot use {}: {e}", home.display()));
        return 1;
    }
    let socket = home.join(SOCKET_NAME);
    let _lock = match take_lock(&home, &socket) {
        Ok(Some(fh)) => fh,
        Ok(None) => {
            log(&format!(
                "exit: already running for {} (socket {})",
                home.display(),
                socket.display()
            ));
            return 0;
        }
        Err(e) => {
            log(&format!(
                "exit: cannot take {}: {e}",
                home.join(LOCK_NAME).display()
            ));
            return 1;
        }
    };
    install_signals();

    let feed = Arc::new(Feed::default());
    let store = Arc::new(ThreadStore::new(Some(&home.join("threads"))));
    let hook = feed.clone();
    store.set_on_change(Some(Arc::new(move |tid: &str| hook.bump(tid))));
    let mut adapters: Vec<Arc<dyn Adapter>> = vec![];
    if !o.no_claude {
        let ask = (!o.no_ask)
            .then(|| mcp_server(o.mcp_server.as_deref()))
            .flatten()
            .map(|server| AskTool {
                python: python_bin(),
                server,
                home: home.clone(),
            });
        let cfg = ClaudeConfig {
            bin: claude_bin(o.claude.as_deref(), &home),
            ask,
            compaction_file: Some(home.join("compaction.json")),
            ..ClaudeConfig::default()
        };
        if o.claude_accounts {
            if let Some(home) = std::env::var_os("HOME") {
                adapters.extend(claude_accounts(Path::new(&home), &cfg));
            }
        }
        adapters.push(Arc::new(ClaudeAdapter::new(cfg)));
    }
    if !o.no_t3 {
        match t3_bin(o.t3.as_deref(), &home) {
            Some(bin) => {
                let cfg = T3Config {
                    bin,
                    ..T3Config::default()
                };
                adapters.push(Arc::new(T3Adapter::new(cfg)));
            }
            None => log("t3 not found: the T3 Code adapter is not registered"),
        }
    }
    if !o.no_codex {
        match codex_bin(o.codex.as_deref(), &home) {
            Some(bin) => {
                log(&format!("codex: {}", bin.display()));
                let cfg = CodexConfig {
                    env: vec![("PATH".to_string(), path_with(&bin))],
                    bin,
                    compaction_file: Some(home.join("compaction.json")),
                    ..CodexConfig::default()
                };
                adapters.push(Arc::new(CodexAdapter::new(cfg)));
            }
            None => log("codex not found: the Codex adapter is not registered"),
        }
    }
    if let Some(bin) = o.opencode {
        if !bin.is_absolute() || !runnable(&bin) {
            eprintln!("--opencode requires an absolute executable path");
            return 2;
        }
        let cfg = crate::AcpConfig {
            env: vec![("PATH".to_string(), path_with(&bin))],
            bin,
            ..Default::default()
        };
        adapters.push(Arc::new(crate::AcpAdapter::opencode(cfg)));
    }
    if !o.no_agy {
        match agy_bin(o.agy.as_deref(), &home) {
            Some(bin) => {
                log(&format!("agy: {}", bin.display()));
                let cfg = AgyConfig {
                    env: vec![("PATH".to_string(), path_with(&bin))],
                    bin,
                    ..AgyConfig::default()
                };
                adapters.push(Arc::new(AgyAdapter::new(cfg)));
            }
            None => log("agy not found: the Antigravity adapter is not registered"),
        }
    }
    if o.fake {
        adapters.push(Arc::new(FakeAdapter::new("fake")));
    }
    let config = EngineConfig {
        items_dir: Some(home.join("items")),
        auto_continue: true,
        compaction_file: Some(home.join("compaction.json")),
        ..EngineConfig::default()
    };
    if let Some(file) = &o.profiles {
        match saved_profiles(file) {
            Ok(saved) => adapters.extend(saved),
            Err(_) => log("Skipping unreadable ACP profiles"),
        }
    }
    let engine = match Engine::with_config(store, adapters, config) {
        Ok(e) => e,
        Err(e) => {
            log(&format!("exit: adapter refused: {e}"));
            return 1;
        }
    };
    engine.run_ticker(o.tick);
    hide_run_elsewhere_once(&engine, &home);

    let mut transport = match UnixTransport::bind(&socket) {
        Ok(t) => t,
        Err(e) => {
            log(&format!("exit: cannot listen on {}: {e}", socket.display()));
            engine.shutdown();
            return 1;
        }
    };
    let life = o.life;
    let d = Arc::new(Daemon::with_lifecycle(engine, feed, home, life));
    d.set_profiles(o.profiles);
    let parent = life
        .parent_pid
        .map_or("none".to_string(), |p| p.to_string());
    log(&format!(
        "listening on {} (protocol {PROTOCOL}, idle exit {} s, parent {parent})",
        socket.display(),
        life.idle_exit
    ));
    let mut next_check = Instant::now();
    while !d.stopping() {
        if Instant::now() >= next_check {
            next_check = Instant::now() + Duration::from_millis(250);
            if let Some(reason) = d.idle_check() {
                d.stop_for(reason);
                break;
            }
        }
        match transport.accept() {
            Ok(Some((r, mut w))) => {
                if !d.conn_open() {
                    let e = RpcError::new("busy", "too many connections");
                    let _ = write_line(w.as_mut(), &reply(&Value::Null, Err(e)));
                    continue;
                }
                let d2 = d.clone();
                let spawned = thread::Builder::new()
                    .name("awaito-engined-conn".into())
                    .spawn(move || {
                        serve_conn(&d2, r, w);
                        d2.conn_close();
                    });
                if spawned.is_err() {
                    d.conn_close();
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                log(&format!("accept failed: {e}"));
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
    let reason = d.stop_reason().unwrap_or_else(|| "stopped".into());
    d.request_stop();
    transport.close(); // new clients now see no daemon
    d.engine.shutdown();
    log(&format!("exit: {reason}"));
    0
}

#[cfg(not(unix))]
pub fn main(_args: &[String]) -> i32 {
    eprintln!(
        "awaito-engined: only Unix is supported so far (a Windows named pipe transport is planned)"
    );
    1
}

#[cfg(test)]
mod codex_pick_tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn portable_registration_requires_a_tested_profile_and_narrow_flags() {
        let file=tempfile::NamedTempFile::new().unwrap();
        let mut row=json!({"id":"acp-88","provider":"new-cli","path":"/bin/sh","args":["--stdio"]});
        let load=|row:&Value|{
            std::fs::write(file.path(),json!({"profiles":[row]}).to_string()).unwrap();
            saved_profiles(file.path()).unwrap()
        };
        assert!(load(&row).is_empty());
        row["portable"]=json!(true);
        let a=load(&row);
        assert_eq!(a[0].models()[0]["id"],"@default");
        assert_eq!(a[0].orchestration_route().unwrap()["args"],json!(["--stdio"]));
        row["args"]=json!(["--unsafe"]);
        assert!(load(&row).is_empty());
        row["args"]=json!([]);
        row["provider"]=json!("kiro");
        assert!(load(&row).is_empty());
    }

    #[test]
    fn version_parts_reads_cli_and_folder_names() {
        assert_eq!(version_parts("codex-cli 0.172.0"), vec![0, 172, 0]);
        assert_eq!(version_parts("v24.21.0"), vec![24, 21, 0]);
        assert_eq!(version_parts("codex-cli 0.154.0-alpha.1"), vec![0, 154, 0]);
        assert!(version_parts("codex-cli 0.172.0") > version_parts("codex-cli 0.154.0"));
        assert!(version_parts("").is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn kiro_requires_reload_and_untrusted_workspace() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut row = json!({"id":"acp-3", "provider":"kiro", "path":"/bin/sh",
            "args":["acp","--agent-engine","v3","--workspace-trust","untrusted"]});
        let count = |row: &Value| {
            std::fs::write(file.path(), json!({"profiles":[row]}).to_string()).unwrap();
            saved_profiles(file.path()).unwrap().len()
        };
        assert_eq!(count(&row), 0);
        row["resume"] = json!(true);
        assert_eq!(count(&row), 1);
        row["args"][4] = json!("trusted");
        assert_eq!(count(&row), 0);
    }

    #[test]
    fn path_with_puts_the_binary_folder_first() {
        let p = path_with(Path::new("/opt/x/bin/codex"));
        assert!(p.starts_with("/opt/x/bin"));
    }
}
