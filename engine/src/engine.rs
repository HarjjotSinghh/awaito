//! The engine (port of core/engine.py): owns the thread records and keeps the store in step with what
//! the adapters report. Contract notes: engine/ENGINE.md (contract v1).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::adapter::{
    Adapter, AdapterError, Answer, Availability, Branch, Emit, ForkPoint, Rehome, RunSpec,
    SessionInfo, Sessions,
};
use crate::caps::{Capabilities, CapsError, ENGINE_OPTIONS, check_caps, refine_caps};
use crate::health;
use crate::items;
use crate::json::{py_list, py_tuple, pystr, truthy};
use crate::store::{Limit, Patch, Record, Request, StoreError, ThreadStore, is_agent_name};
use crate::sync::{Flag, RLock, lock};
use crate::time::{iso, now as wall_now, parse_iso};
use crate::types::{
    Access, AnswerPolicy, Channel, Decision, ErrorCode, ForkMode, InterruptLevel, LimitState,
    RequestType, ResponseCapability, SendMode, Source, Stall, Status,
};

/// Start or send options: the adapter's share and the engine's share.
type Options = Map<String, Value>;

#[path = "provider_switch.rs"]
mod provider_switch;

/// Event kinds an adapter may emit. Anything else is kept in the event log but changes no record field.
pub const KINDS: [&str; 9] = [
    "session",
    "text",
    "tool",
    "activity",
    "limit",
    "request",
    "request_closed",
    "finished",
    "error",
];
/// Events that count as progress.
pub const PROGRESS: [&str; 6] = [
    "session",
    "text",
    "tool",
    "request",
    "request_closed",
    "limit",
];
/// Options reserved for a later milestone, in Python's order.
pub const RESERVED_OPTIONS: [(&str, &str); 3] =
    [("delegation", "M2"), ("worktree", "M2"), ("handoff", "M2")];

/// At most one change notification per thread for each such window while the agent streams a
/// block (`partial` events). The block's final event and its clearing are never delayed.
pub const PARTIAL_EVERY: Duration = Duration::from_millis(100);

/// Seconds an open request waits before it is declined (per thread).
pub const REQUEST_TIMEOUT: i64 = 3600;
/// Seconds after stop/interrupt before the engine closes the turn as cancelled.
pub const STOP_GRACE: f64 = 10.0;
pub const QUIET_AFTER: f64 = 90.0;
pub const STALLED_AFTER: f64 = 300.0;
pub const RESUME_TEXT: &str = "Continue.";
/// Auto-resume waits this long past the reset time.
pub const RESUME_DELAY: f64 = 30.0;
/// A reset further away than this is not trusted for auto-resume.
pub const RESUME_MAX_AHEAD: f64 = 24.0 * 3600.0;
pub const RESTART_NOTE: &str = "interrupted: Awaito restarted while this turn ran";
pub const CRASH_NOTE: &str = "interrupted: Awaito stopped unexpectedly while this turn ran";
/// The message an interrupted turn gets when the engine continues it on its own after a restart
///. A thread whose last message is this one is never continued again: one try.
pub const AUTO_CONTINUE_TEXT: &str = "Awaito restarted, continue the step you were on.";
/// Only turns cut off this recently continue on their own; older ones wait for Retry.
pub const AUTO_CONTINUE_WITHIN: f64 = 30.0 * 60.0;

/// The engine's clock in seconds since the Unix epoch (injected so tests can move time).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// `EngineError`: a refused or failed action. `code` says which kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub code: ErrorCode,
    pub message: String,
}

impl EngineError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        EngineError {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EngineError {}

fn err(code: ErrorCode, message: impl Into<String>) -> EngineError {
    EngineError::new(code, message)
}

fn bad_request(message: impl Into<String>) -> EngineError {
    err(ErrorCode::BadRequest, message)
}

fn store_err(e: StoreError) -> EngineError {
    bad_request(e.to_string())
}

fn adapter_err(e: AdapterError) -> EngineError {
    err(ErrorCode::Adapter, e.to_string())
}

impl FromStr for SendMode {
    type Err = EngineError;
    /// A send mode by name; anything else is the Python engine's bad_request.
    fn from_str(s: &str) -> Result<Self, EngineError> {
        SendMode::parse(s).ok_or_else(|| {
            bad_request(format!(
                "send mode must be one of {}",
                py_tuple(&SendMode::names())
            ))
        })
    }
}

impl FromStr for InterruptLevel {
    type Err = EngineError;
    fn from_str(s: &str) -> Result<Self, EngineError> {
        InterruptLevel::parse(s).ok_or_else(|| {
            bad_request(format!(
                "level must be one of {}",
                py_tuple(&InterruptLevel::names())
            ))
        })
    }
}

impl FromStr for Source {
    type Err = EngineError;
    fn from_str(s: &str) -> Result<Self, EngineError> {
        Source::parse(s).ok_or_else(|| bad_request("source must be human or parent"))
    }
}

/// Engine settings beyond the store and adapters.
#[derive(Clone)]
pub struct EngineConfig {
    /// Run `reconcile` at start when any adapter is registered.
    pub reconcile: bool,
    pub stop_grace: f64,
    /// None means the wall clock.
    pub clock: Option<Clock>,
    /// `$AWAITO_HOME/items`: open awaito_ask items for this engine's threads become message requests
    /// (src/items.rs). None turns that off.
    pub items_dir: Option<PathBuf>,
    /// After `reconcile`, continue each turn it cut off once (`AUTO_CONTINUE_TEXT`), when the turn
    /// stopped within `AUTO_CONTINUE_WITHIN`, had no open request and has a session to resume. The
    /// daemon turns it on; off by default so tests see the bare reconcile.
    pub auto_continue: bool,
    /// `compaction.json` the desktop writes: per agent `{idle: "cache"|"off", autoCompactWindow?}`,
    /// plus `noIdle: [thread id]` for threads the desktop archived.
    /// With `idle: "cache"` (the default for Claude agents) an idle thread over
    /// `IDLE_COMPACT_MIN` tokens is sent `/compact` just before its prompt cache expires. None
    /// turns idle compaction off.
    pub compaction_file: Option<PathBuf>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            reconcile: true,
            stop_grace: STOP_GRACE,
            clock: None,
            items_dir: None,
            auto_continue: false,
            compaction_file: None,
        }
    }
}

/// `start` arguments past agent, project and prompt.
#[derive(Debug, Clone, Default)]
pub struct StartArgs {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub title: Option<String>,
    pub options: Option<Map<String, Value>>,
    pub access: Option<Access>,
    pub auto_resume: bool,
    pub request_timeout: Option<i64>,
    pub command_id: Option<String>,
}

impl StartArgs {
    pub fn model(mut self, m: &str) -> Self {
        self.model = Some(m.into());
        self
    }
    pub fn effort(mut self, e: &str) -> Self {
        self.effort = Some(e.into());
        self
    }
    pub fn title(mut self, t: &str) -> Self {
        self.title = Some(t.into());
        self
    }
    /// Options as a JSON object (engine options and the adapter's allow-listed keys).
    pub fn options(mut self, o: Value) -> Self {
        self.options = o.as_object().cloned();
        self
    }
    pub fn access(mut self, a: Access) -> Self {
        self.access = Some(a);
        self
    }
    pub fn auto_resume(mut self, on: bool) -> Self {
        self.auto_resume = on;
        self
    }
    pub fn request_timeout(mut self, secs: i64) -> Self {
        self.request_timeout = Some(secs);
        self
    }
    pub fn command_id(mut self, c: &str) -> Self {
        self.command_id = Some(c.into());
        self
    }
}

/// `send` arguments past thread and text.
#[derive(Debug, Clone, Default)]
pub struct SendArgs {
    pub options: Option<Map<String, Value>>,
    pub mode: Option<SendMode>,
    pub command_id: Option<String>,
    /// A new model for the thread from this message on. None or empty: keep the record's.
    pub model: Option<String>,
    /// A new reasoning effort for the thread from this message on. None or empty: keep the record's.
    pub effort: Option<String>,
    /// A new access ceiling for the thread from this message on. None or equal: keep the record's.
    pub access: Option<Access>,
    /// The engine sent this `/compact` itself because the thread sat idle with its prompt cache
    /// about to expire (`Engine::idle_compact_due`). Marks the `user` event `idleCompact`.
    pub idle_compact: bool,
}

impl SendArgs {
    pub fn access(mut self, a: Access) -> Self {
        self.access = Some(a);
        self
    }
    pub fn model(mut self, m: &str) -> Self {
        self.model = Some(m.into());
        self
    }
    pub fn effort(mut self, e: &str) -> Self {
        self.effort = Some(e.into());
        self
    }
    pub fn options(mut self, o: Value) -> Self {
        self.options = o.as_object().cloned();
        self
    }
    pub fn mode(mut self, m: SendMode) -> Self {
        self.mode = Some(m);
        self
    }
    pub fn command_id(mut self, c: &str) -> Self {
        self.command_id = Some(c.into());
        self
    }
}

/// One item of `agents()`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentInfo {
    pub name: String,
    pub available: Availability,
    pub capabilities: Capabilities,
}

/// Counts per agent from `sync`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SyncCount {
    pub added: usize,
    pub updated: usize,
}

/// `tick()`: request ids expired and thread ids resumed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TickResult {
    pub expired: Vec<String>,
    pub resumed: Vec<String>,
}

/// `view()`: the record plus fields derived on read and never stored.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct View {
    #[serde(flatten)]
    pub record: Record,
    #[serde(rename = "lastEventAt")]
    pub last_event_at: String,
    #[serde(rename = "lastProgressAt")]
    pub last_progress_at: String,
    /// Seconds without progress, rounded to 0.1.
    #[serde(rename = "quietFor")]
    pub quiet_for: f64,
    /// Busy threads only, never while waiting.
    pub stalled: Option<Stall>,
    /// What a quiet or stalled thread waits on: `tool` (its last tool call has no result yet; the
    /// tool thresholds apply) or `model`. Absent when not quiet.
    #[serde(rename = "stalledOn", skip_serializing_if = "Option::is_none")]
    pub stalled_on: Option<&'static str>,
    /// The block the agent is writing right now, `{kind: "text" | "thinking", text}` with the text
    /// so far. Main thread only, never logged or stored; absent between blocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<Value>,
}

#[derive(Default)]
struct Registry {
    adapters: BTreeMap<String, Arc<dyn Adapter>>,
    caps: BTreeMap<String, Capabilities>,
}

#[derive(Default, Clone)]
struct Seen {
    event: Option<f64>,
    progress: Option<f64>,
    /// Main-thread tool calls with no result yet: a quiet thread waits on its tools. Parallel
    /// calls each hold an id, so a quick read finishing never ends a long build's wait.
    open_tools: HashSet<String>,
}

#[derive(Default)]
struct Turns {
    /// Turns sent and not yet finished, per thread.
    pending: HashMap<String, usize>,
    /// Bumps on every new turn, so an old grace timer stands down.
    generation: HashMap<String, u64>,
    // A detached adapter can still emit while its old process exits.
    route: HashMap<String, u64>,
    /// Set when a thread has no pending turn.
    done: HashMap<String, Arc<Flag>>,
    stopping: HashSet<String>,
    /// Thread id to last event and last progress time, in memory only.
    seen: HashMap<String, Seen>,
    /// Loop detection over each thread's main tool calls in the current turn, in memory only.
    loops: HashMap<String, health::Loops>,
    /// The block each thread's agent is writing now (`View.partial`), in memory only.
    partial: HashMap<String, Partial>,
}

/// A main-thread block in progress (`partial` events), and the throttle of its notifications.
#[derive(Default)]
struct Partial {
    /// Check the record once when a stream resumes after a retry or warning.
    check_recovery: bool,
    /// `(kind, text so far)`, kind `text` or `thinking`; None between blocks.
    block: Option<(String, String)>,
    /// When the last change notification for it went out.
    sent: Option<Instant>,
    /// Changed since `sent`; a timer sends the notification when the window ends.
    dirty: bool,
}

enum ToolOutcome {
    Suspected(Value),
    Progress,
}

fn advisory(rec: &Record) -> Option<&str> {
    let warning = rec.looping.as_ref()?;
    if warning["rule"] == "breaker" {
        return None;
    }
    warning["kind"].as_str()
}

/// Main-thread output, streamed or final. A tool loop needs an actual answer
/// or a changed result, since the next call may just repeat the same work.
fn recover(rec: &Record, kind: &str, text: &str, patch: &mut Patch) {
    let words = matches!(kind, "text" | "thinking") && !text.trim().is_empty();
    if rec.retry.is_some() && (words || matches!(kind, "tool" | "session")) {
        patch.retry = Some(None);
    }
    let resumed = match advisory(rec) {
        Some("compact") => words || kind == "tool",
        Some("tool") => words && kind == "text",
        _ => false,
    };
    if resumed {
        patch.looping = Some(None);
    }
}

struct Inner {
    /// See `EngineConfig::compaction_file`.
    compaction_file: Option<PathBuf>,
    store: Arc<ThreadStore>,
    epoch: String,
    clean_start: bool,
    /// When the last engine shut down cleanly (from its marker); None after a crash.
    down_at: Option<f64>,
    /// Threads `reconcile` found fit to continue on their own (see `EngineConfig::auto_continue`).
    to_continue: Mutex<Vec<String>>,
    stop_grace: f64,
    clock: Clock,
    reg: RwLock<Registry>,
    mu: Mutex<Turns>,
    /// One record change at a time, so counts and request lists never race.
    ev_mu: RLock,
    tick_stop: Flag,
    ticker: Mutex<Option<JoinHandle<()>>>,
    items_dir: Option<PathBuf>,
    /// Item files last seen with nothing for the engine, by modification time, so a tick reads only
    /// new or changed files. The second field is when an item for an unknown thread gets cancelled.
    items_skip: Mutex<HashMap<String, (SystemTime, Option<f64>)>>,
    /// Items the engine closed. Never asked again, even when writing the close to disk failed.
    items_settled: Mutex<HashSet<String>>,
}

/// The engine. Cheap to clone: clones share one engine.
#[derive(Clone)]
pub struct Engine(Arc<Inner>);

fn is_true(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

fn text_of(v: Option<&Value>) -> Option<String> {
    v.filter(|v| truthy(v)).map(pystr)
}

fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// One fork in the making: the source, its log, where it is cut.
struct Fork<'a> {
    rec: &'a Record,
    events: &'a [Value],
    cut: &'a ForkCut,
    at: Option<i64>,
    cid: Option<&'a str>,
}

/// How much of a transcript fork's conversation its first turn gets, in characters.
pub const FORK_CONTEXT_CHARS: usize = 60_000;

/// A transcript fork waiting for its first turn: `forkedFrom.mode` (or `rehomed.mode`, after a
/// folder change the session could not follow) is `transcript` and no agent session exists yet.
/// That turn starts a fresh session with `fork_preamble` before the message.
pub fn transcript_pending(rec: &Record) -> bool {
    let mode = |v: &Option<Value>| {
        v.as_ref()
            .and_then(|f| f.get("mode"))
            .and_then(Value::as_str)
            == Some("transcript")
    };
    rec.session.as_deref().is_none_or(str::is_empty)
        && (mode(&rec.forked_from) || mode(&rec.rehomed))
}

/// The first lines of `fork_preamble`.
const FORK_INTRO: &str = "This thread is a fork of an earlier conversation, which this session has \
not seen. Here it is for context. Do not redo the work it describes; carry on from where it ends.\n\n";

/// In place of `FORK_INTRO` when the thread changed folders and its session could not follow.
const MOVE_INTRO: &str = "This conversation moved to another folder and its earlier session could \
not come with it. Here it is for context. Do not redo the work it describes; carry on from where \
it ends. Files it mentions may now be in this folder.\n\n";

/// The context a transcript fork's first turn opens with: the conversation in `events` as plain
/// text (user and agent messages, one line per tool call), newest turns kept within `cap`
/// characters. Empty when there is no conversation.
pub fn fork_preamble(events: &[Value], cap: usize) -> String {
    let one_line =
        |s: &str, n: usize| chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), n);
    let mut turns: Vec<String> = vec![];
    for e in events {
        if e.get("parent").is_some_and(|p| !p.is_null()) {
            continue; // a subagent's work; its result reaches the main agent's reply
        }
        let line = match e.get("kind").and_then(Value::as_str) {
            Some("user") => {
                let Some(t) = text_of(e.get("text")) else {
                    continue;
                };
                if starts_turn(e) {
                    turns.push(String::new());
                    format!("User: {}", t.trim())
                } else {
                    format!("User (while the agent worked): {}", t.trim())
                }
            }
            Some("text") => match text_of(e.get("text")) {
                Some(t) => format!("Agent: {}", t.trim()),
                None => continue,
            },
            Some("tool") => {
                let name = e.get("name").and_then(Value::as_str).unwrap_or("tool");
                match e
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(sm) => format!("[tool {name}: {}]", one_line(sm, 200)),
                    None => format!("[tool {name}]"),
                }
            }
            _ => continue,
        };
        if turns.is_empty() {
            turns.push(String::new());
        }
        let cur = turns.last_mut().expect("a turn");
        cur.push_str(&line);
        cur.push('\n');
    }
    if turns.is_empty() {
        return String::new();
    }
    let mut kept: Vec<String> = vec![];
    let mut size = 0;
    for t in turns.iter().rev() {
        let n = t.chars().count() + 1;
        if size + n > cap {
            break;
        }
        size += n;
        kept.push(t.clone());
    }
    if kept.is_empty() {
        // the newest turn alone is over the cap: keep its end
        let t = turns.last().expect("a turn");
        let skip = t.chars().count().saturating_sub(cap);
        kept.push(format!(
            "[...] {}",
            t.chars().skip(skip).collect::<String>()
        ));
    }
    let dropped = turns.len() - kept.len();
    kept.reverse();
    let mut out = format!("{FORK_INTRO}<conversation>\n");
    if dropped > 0 {
        out.push_str(&format!(
            "[{dropped} older turn{} cut to keep this short]\n\n",
            if dropped == 1 { " was" } else { "s were" }
        ));
    }
    out.push_str(&kept.join("\n"));
    out.push_str("</conversation>\n\nNew message:\n");
    out
}

/// A `user` event that starts a turn (a steer folds into the running one).
fn starts_turn(ev: &Value) -> bool {
    ev.get("kind").and_then(Value::as_str) == Some("user")
        && ev.get("mode").and_then(Value::as_str) != Some("steer")
}

/// What `Engine::fork` keeps of a thread's log: `events[..end]`, `kept` turns, and the point to
/// hand the adapter (None for a tip fork).
#[derive(Debug, PartialEq)]
struct ForkCut {
    end: usize,
    kept: usize,
    point: Option<ForkPoint>,
}

/// Where a fork at the agent message `at` (a `text` event's seq) cuts `events`: after the last
/// event of that message's turn, which ends where the next turn's `user` event starts. A cut in the
/// last turn keeps everything and is a tip fork. None keeps everything too.
fn fork_cut_of(events: &[Value], at: Option<i64>, busy: bool) -> Result<ForkCut, EngineError> {
    let unfinished = || {
        err(
            ErrorCode::Busy,
            "fork from a finished reply while a turn runs",
        )
    };
    let starts: Vec<usize> = (0..events.len())
        .filter(|&i| starts_turn(&events[i]))
        .collect();
    let Some(seq) = at else {
        if busy {
            return Err(unfinished());
        }
        return Ok(ForkCut {
            end: events.len(),
            kept: starts.len(),
            point: None,
        });
    };
    let i = events
        .iter()
        .position(|e| {
            e.get("seq").and_then(Value::as_i64) == Some(seq)
                && e.get("kind").and_then(Value::as_str) == Some("text")
        })
        .ok_or_else(|| bad_request(format!("no agent message with seq {seq} in this thread")))?;
    let kept = starts.iter().filter(|&&s| s < i).count();
    let next = starts.iter().copied().find(|&s| s > i);
    // A later queued prompt alone doesn't prove that the selected reply is complete.
    if busy && !next.is_some_and(|end| events[i + 1..end].iter().any(|e| e["kind"] == "finished")) {
        return Err(unfinished());
    }
    let Some(mut end) = next else {
        return Ok(ForkCut {
            end: events.len(),
            kept,
            point: None,
        });
    };
    let next_prompt = text_of(events[end].get("text"));
    // an auto-resume note belongs to the turn it starts, not the one before
    while end > i + 1 && events[end - 1].get("kind").and_then(Value::as_str) == Some("auto_resume")
    {
        end -= 1;
    }
    Ok(ForkCut {
        end,
        kept,
        point: Some(ForkPoint {
            seq,
            kept,
            dropped: starts.len() - kept,
            next_prompt,
        }),
    })
}

fn round_to(x: f64, places: i32) -> f64 {
    let p = 10f64.powi(places);
    (x * p).round() / p
}

/// Whether a process with this pid exists, including one owned by another user.
#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    if unsafe { kill(pid, 0) } == 0 {
        return true;
    }
    const EPERM: i32 = 1;
    std::io::Error::last_os_error().raw_os_error() == Some(EPERM) // it exists, it is just not ours
}

/// Whether a process with this pid exists and has not exited, including one owned by another user.
#[cfg(windows)]
fn pid_alive(pid: i32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    // SAFETY: the handle is checked before use and closed once; the exit code is only read.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED; // it exists, it is just not ours
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code == STILL_ACTIVE
    }
}

/// An outside session another live process still drives: a pid that exists, or a lease not yet over.
pub fn owned_elsewhere(owner: Option<&Value>) -> bool {
    let Some(owner) = owner.and_then(Value::as_object) else {
        return false;
    };
    if let Some(pid) = owner.get("pid").and_then(Value::as_i64)
        && pid > 0
        && pid != i64::from(std::process::id())
        && let Ok(pid) = i32::try_from(pid)
        && pid_alive(pid)
    {
        return true;
    }
    owner
        .get("lease_until")
        .and_then(Value::as_str)
        .and_then(parse_iso)
        .is_some_and(|until| until > wall_now())
}

impl Engine {
    pub fn new(
        store: Arc<ThreadStore>,
        adapters: Vec<Arc<dyn Adapter>>,
    ) -> Result<Engine, CapsError> {
        Engine::with_config(store, adapters, EngineConfig::default())
    }

    pub fn with_config(
        store: Arc<ThreadStore>,
        adapters: Vec<Arc<dyn Adapter>>,
        config: EngineConfig,
    ) -> Result<Engine, CapsError> {
        // A cursor from another engine process carries another epoch.
        let epoch = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        store.set_epoch(&epoch);
        let down_at = store.shutdown_at();
        let clean_start = store.take_shutdown_marker();
        let eng = Engine(Arc::new(Inner {
            store,
            epoch,
            clean_start,
            down_at: if clean_start { down_at } else { None },
            to_continue: Mutex::new(vec![]),
            stop_grace: config.stop_grace,
            clock: config.clock.unwrap_or_else(|| Arc::new(wall_now)),
            reg: RwLock::new(Registry::default()),
            mu: Mutex::new(Turns::default()),
            ev_mu: RLock::default(),
            tick_stop: Flag::default(),
            ticker: Mutex::new(None),
            items_dir: config.items_dir,
            items_skip: Mutex::new(HashMap::new()),
            items_settled: Mutex::new(HashSet::new()),
            compaction_file: config.compaction_file,
        }));
        let any = !adapters.is_empty();
        for a in adapters {
            eng.register(a)?;
        }
        if config.reconcile && any {
            eng.reconcile();
            if config.auto_continue {
                eng.continue_interrupted();
            }
        }
        Ok(eng)
    }

    pub fn store(&self) -> &Arc<ThreadStore> {
        &self.0.store
    }

    pub fn epoch(&self) -> &str {
        &self.0.epoch
    }

    /// True when the last engine on this store shut down cleanly.
    pub fn clean_start(&self) -> bool {
        self.0.clean_start
    }

    /// The engine's clock (the injected one in tests), seconds since the Unix epoch.
    pub fn now(&self) -> f64 {
        (self.0.clock)()
    }

    fn reg(&self) -> std::sync::RwLockReadGuard<'_, Registry> {
        self.0.reg.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Check the adapter's capabilities and add it. Refuses a bad name, a bad declaration, or a declared
    /// capability the adapter does not implement.
    pub fn register(&self, adapter: Arc<dyn Adapter>) -> Result<(), CapsError> {
        let name = adapter.name().to_string();
        if !is_agent_name(&name) {
            return Err(CapsError(format!("bad adapter name: '{name}'")));
        }
        let caps = check_caps(&adapter.capabilities(), Some(adapter.as_ref()))?;
        let mut reg = self.0.reg.write().unwrap_or_else(|e| e.into_inner());
        reg.caps.insert(name.clone(), caps);
        reg.adapters.insert(name, adapter);
        Ok(())
    }

    /// Health and profile reload must never wait for external CLI version probes.
    pub(crate) fn adapter_names(&self) -> Vec<String> {
        self.reg().adapters.keys().cloned().collect()
    }

    pub(crate) fn remove_idle_profile(&self, name: &str) -> bool {
        if !name.starts_with("acp-")
            || self.store().all().iter().any(|r| {
                r.agent == name
                    && (r.status.is_busy()
                        || r.background_pending
                        || r.requests.iter().any(|q| q.state == "open"))
            })
        {
            return false;
        }
        let old = {
            let mut reg = self.0.reg.write().unwrap_or_else(|e| e.into_inner());
            reg.caps.remove(name);
            reg.adapters.remove(name)
        };
        if let Some(adapter) = old {
            adapter.shutdown();
        }
        true
    }

    /// The registered adapter by name.
    pub fn adapter(&self, name: &str) -> Option<Arc<dyn Adapter>> {
        self.reg().adapters.get(name).cloned()
    }

    /// Each adapter's account usage windows, as the agent last reported them (`{}` when none yet).
    pub fn usage(&self) -> Value {
        let list: Vec<(String, Arc<dyn Adapter>)> = self
            .reg()
            .adapters
            .iter()
            .map(|(n, a)| (n.clone(), a.clone()))
            .collect();
        let mut out = serde_json::Map::new();
        for (name, a) in list {
            out.insert(name, a.usage());
        }
        Value::Object(out)
    }

    /// The models an agent can run, for a picker: the list the agent CLI reports (see
    /// `Adapter::models`), or its capability list as bare `{id, name}` when it reports none.
    pub fn models(&self, agent: &str) -> Result<Vec<Value>, EngineError> {
        let (a, caps) = {
            let reg = self.reg();
            match (reg.adapters.get(agent), reg.caps.get(agent)) {
                (Some(a), Some(c)) => (a.clone(), c.clone()),
                _ => return Err(bad_request(format!("unknown agent: {agent}"))),
            }
        };
        let list = a.models();
        if !list.is_empty() {
            return Ok(list);
        }
        Ok(caps
            .models
            .iter()
            .map(|m| json!({"id": m, "name": m, "efforts": caps.efforts}))
            .collect())
    }

    pub fn agents(&self) -> Vec<AgentInfo> {
        let list: Vec<(String, Arc<dyn Adapter>, Capabilities)> = {
            let reg = self.reg();
            reg.adapters
                .iter()
                .map(|(n, a)| (n.clone(), a.clone(), reg.caps[n].clone()))
                .collect()
        };
        list.into_iter()
            .map(|(name, a, capabilities)| {
                // an adapter that cannot even report is not available
                let available = a.available().unwrap_or_else(|e| Availability {
                    ok: false,
                    version: String::new(),
                    reason: format!("AdapterError: {e}"),
                });
                AgentInfo {
                    name,
                    available,
                    capabilities,
                }
            })
            .collect()
    }

    /// After a restart: a busy record whose adapter has no live turn becomes "interrupted". The send is
    /// never replayed. Open requests are closed as stale. Outside sessions are left to `sync`. Returns
    /// the thread ids fixed.
    pub fn reconcile(&self) -> Vec<String> {
        self.reconcile_records(None)
    }

    /// A saved profile missed startup recovery. Its old process is gone.
    /// Reload never queues a continuation or sends a decision.
    pub(crate) fn reconcile_returning_profile(&self, adapter: &Arc<dyn Adapter>) {
        self.reconcile_records(Some(adapter));
    }

    fn reconcile_records(&self, returning: Option<&Arc<dyn Adapter>>) -> Vec<String> {
        let note = if self.0.clean_start {
            RESTART_NOTE
        } else {
            CRASH_NOTE
        };
        let mut fixed = vec![];
        let now = self.now();
        for rec in self.0.store.all() {
            if rec.read_only || !rec.status.is_busy() {
                continue;
            }
            let adapter = match returning {
                Some(a) => (a.name() == rec.agent).then(|| a.clone()),
                None => self.adapter(&rec.agent),
            };
            let Some(a) = adapter else { continue };
            let pending = lock(&self.0.mu).pending.get(&rec.id).copied().unwrap_or(0);
            if pending > 0 || a.is_running(&rec.id) {
                continue;
            }
            let _g = self.0.ev_mu.guard();
            // A timeout or stop may have settled an ask during the scan.
            let Ok(rec) = self.thread(&rec.id) else {
                continue;
            };
            if rec.read_only || !rec.status.is_busy() || rec.agent != a.name() {
                continue;
            }
            let fit = returning.is_none() && self.fit_to_continue(&rec, now);
            // Persist the closed requests with the status, even if the daemon
            // exits before it appends the audit events.
            let (keep, stale): (Vec<_>, Vec<_>) = rec
                .requests
                .iter()
                .cloned()
                .partition(|r| r.response_capability == ResponseCapability::Message);
            let patch = Patch {
                status: Some(Status::Interrupted),
                requests: Some(keep),
                activity: Some(String::new()),
                error: Some(note.into()),
                last_error: Some(Some(json!({"kind": "session_ended", "message": note,
                                            "retryable": false, "at": iso(now)}))),
                retry: Some(None),
                ..Patch::default()
            };
            if self
                .0
                .store
                .transition(&rec.id, Status::BUSY, &[], None, "", patch)
                .is_err()
            {
                continue; // changed under us: someone else owns it now
            }
            for r in stale {
                let _ = self.0.store.append(
                    &rec.id,
                    json!({"kind": "request_stale", "id": r.id, "reason": "restart"}),
                );
            }
            let _ = self
                .0
                .store
                .append(&rec.id, json!({"kind": "reconcile", "note": note}));
            if fit {
                lock(&self.0.to_continue).push(rec.id.clone());
            }
            fixed.push(rec.id.clone());
        }
        fixed
    }

    /// A turn `reconcile` cuts off may continue on its own: it has a session to resume, no
    /// open request (an approval stays the person's call), it is not itself an auto-continue, and it
    /// stopped within `AUTO_CONTINUE_WITHIN`. The stop time is the clean shutdown's marker, else the
    /// record's last update.
    fn fit_to_continue(&self, rec: &Record, now: f64) -> bool {
        let stopped = self
            .0
            .down_at
            .or_else(|| parse_iso(&rec.updated_at))
            .unwrap_or(0.0);
        rec.session.as_deref().is_some_and(|s| !s.is_empty())
            && !rec.requests.iter().any(|q| q.state == "open")
            && rec.last_user.trim() != AUTO_CONTINUE_TEXT
            && now - stopped <= AUTO_CONTINUE_WITHIN
    }

    /// Send `AUTO_CONTINUE_TEXT` to each thread `reconcile` found fit. A thread the person touched in
    /// between (no longer interrupted) is left alone. Returns the threads continued.
    pub fn continue_interrupted(&self) -> Vec<String> {
        let ids: Vec<String> = std::mem::take(&mut *lock(&self.0.to_continue));
        let mut done = vec![];
        for id in ids {
            if !self
                .thread(&id)
                .is_ok_and(|r| r.status == Status::Interrupted)
            {
                continue;
            }
            match self.send(&id, AUTO_CONTINUE_TEXT, SendArgs::default()) {
                Ok(_) => {
                    let _ = self.0.store.append(
                        &id,
                        json!({"kind": "auto_continue", "text": AUTO_CONTINUE_TEXT}),
                    );
                    eprintln!(
                        "{} awaito-engined[{}]: {id}: continued after restart",
                        iso(wall_now()),
                        std::process::id()
                    );
                    done.push(id);
                }
                Err(e) => eprintln!(
                    "{} awaito-engined[{}]: {id}: could not continue after restart: {e}",
                    iso(wall_now()),
                    std::process::id()
                ),
            }
        }
        done
    }

    pub fn shutdown(&self) {
        self.0.tick_stop.set();
        let all: Vec<Arc<dyn Adapter>> = self.reg().adapters.values().cloned().collect();
        for a in all {
            a.shutdown();
        }
        // the agent processes are gone with the daemon: nothing runs in the background any more
        for rec in self.0.store.all() {
            if rec.background_pending {
                self.clear_background(&rec.id);
            }
        }
        let _ = self.0.store.mark_shutdown();
    }

    // --- helpers -------------------------------------------------------------------------------

    fn adapter_named(&self, name: &str) -> Result<Arc<dyn Adapter>, EngineError> {
        self.adapter(name).ok_or_else(|| {
            err(
                ErrorCode::UnknownAgent,
                format!("no adapter named '{name}'"),
            )
        })
    }

    fn caps_of(&self, agent: &str) -> Capabilities {
        self.reg().caps.get(agent).cloned().unwrap_or_default()
    }

    fn thread(&self, tid: &str) -> Result<Record, EngineError> {
        self.0
            .store
            .get(tid)
            .map_err(store_err)?
            .ok_or_else(|| err(ErrorCode::NotFound, format!("no thread {tid}")))
    }

    /// The adapter's declared capabilities, narrowed by what this thread's agent reported.
    pub fn caps_for(&self, rec: &Record) -> Capabilities {
        let base = self.caps_of(&rec.agent);
        match &rec.capabilities {
            Some(reported) if truthy(reported) => refine_caps(&base, reported),
            _ => base,
        }
    }

    /// Split options into (engine options, adapter options). Unknown keys are refused.
    fn options(
        &self,
        agent: &str,
        options: Option<&Map<String, Value>>,
    ) -> Result<(Options, Options), EngineError> {
        let mut options = options.cloned().unwrap_or_default();
        for (k, when) in RESERVED_OPTIONS {
            if options.contains_key(k) {
                return Err(bad_request(format!("option '{k}' is reserved for {when}")));
            }
        }
        let mut eng = Map::new();
        for k in ENGINE_OPTIONS {
            if let Some(v) = options.remove(k) {
                eng.insert(k.into(), v);
            }
        }
        let allowed = self.caps_of(agent).options;
        let mut bad: Vec<&String> = options.keys().filter(|k| !allowed.contains(k)).collect();
        if !bad.is_empty() {
            bad.sort();
            return Err(bad_request(format!(
                "{agent} does not take options {}",
                py_list(&bad)
            )));
        }
        Ok((eng, options))
    }

    fn access(
        &self,
        agent: &str,
        want: Option<Access>,
        parent: Option<&Record>,
    ) -> Result<Access, EngineError> {
        let want = want.unwrap_or(Access::Supervised);
        if !self.caps_of(agent).access.contains(&want) {
            return Err(bad_request(format!(
                "{agent} cannot enforce access '{want}'"
            )));
        }
        if let Some(p) = parent
            && want > p.access
        {
            return Err(bad_request(
                "a child thread may not have wider access than its parent",
            ));
        }
        Ok(want)
    }

    fn arm(&self, tid: &str) {
        {
            let mut t = lock(&self.0.mu);
            *t.pending.entry(tid.into()).or_default() += 1;
            *t.generation.entry(tid.into()).or_default() += 1;
            if t.done.get(tid).is_none_or(|f| f.is_set()) {
                t.done.insert(tid.into(), Arc::new(Flag::default()));
            }
        }
        self.touch(tid, true);
    }

    /// One turn ended. Returns how many are still pending.
    fn disarm(&self, tid: &str) -> usize {
        let mut t = lock(&self.0.mu);
        let left = t.pending.get(tid).copied().unwrap_or(0).saturating_sub(1);
        t.pending.insert(tid.into(), left);
        if left == 0 {
            t.stopping.remove(tid);
        }
        left
    }

    /// The status of a waiting thread whose last open request just closed: running while a turn is in
    /// flight, idle when the requests came from background work after the turn ended.
    fn drained(&self, tid: &str) -> Status {
        if lock(&self.0.mu).pending.get(tid).copied().unwrap_or(0) > 0 {
            Status::Running
        } else {
            Status::Idle
        }
    }

    /// Called after the record is written, so a waiter always reads the final status.
    fn wake(&self, tid: &str) {
        let t = lock(&self.0.mu);
        if let Some(f) = t.done.get(tid)
            && t.pending.get(tid).copied().unwrap_or(0) == 0
        {
            f.set();
        }
    }

    /// Loop and tool-wait bookkeeping for one event of `tid`: main-thread tool calls open the
    /// tool clock and feed the loop detector, results close it; a turn's end resets both. Returns
    /// whether a main-thread result repeats a pattern or makes progress.
    fn watch(&self, tid: &str, kind: &str, ev: &Map<String, Value>) -> Option<ToolOutcome> {
        let main = ev.get("parent").is_none_or(Value::is_null);
        // Only adapters that report tool results (an `id` to close) open the tool clock, so a
        // tool event with no result to wait for keeps the model thresholds.
        let closable = ev.get("id").is_some_and(Value::is_string);
        let mut turns = lock(&self.0.mu);
        let s = turns.seen.entry(tid.into()).or_default();
        let mut completed = false;
        match kind {
            "tool" if main && closable => {
                if let Some(id) = ev.get("id").and_then(Value::as_str) {
                    s.open_tools.insert(id.into());
                }
            }
            "tool_result" => match ev.get("id").and_then(Value::as_str) {
                Some(id) => {
                    completed = s.open_tools.remove(id);
                }
                None => s.open_tools.clear(),
            },
            "text" | "finished" | "error" => s.open_tools.clear(),
            _ => {}
        }
        let id = ev.get("id").and_then(Value::as_str);
        match kind {
            "tool" if main => {
                let sig = ev.get("sig").and_then(Value::as_str)?;
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("tool");
                turns
                    .loops
                    .entry(tid.into())
                    .or_default()
                    .call(id?, name, sig);
                None
            }
            "tool_result" => {
                let digest = ev.get("digest").and_then(Value::as_str)?;
                let calls = turns.loops.get_mut(tid)?;
                let id = id?;
                if let Some(sig) = ev.get("sig").and_then(Value::as_str) {
                    calls.refine(id, sig);
                }
                match calls.result(id, digest) {
                    Some(hit) => Some(ToolOutcome::Suspected(hit)),
                    None if main && completed && !is_true(ev.get("error")) => {
                        Some(ToolOutcome::Progress)
                    }
                    None => None,
                }
            }
            "finished" | "error" => {
                turns.loops.remove(tid);
                None
            }
            _ => None,
        }
    }

    /// A suspected loop: logged as a `loop_suspected` event and returned with its time for
    /// `record.looping`. Never stops the agent; the user decides.
    fn suspect(&self, tid: &str, mut hit: Value) -> Value {
        hit["at"] = json!(iso(self.now()));
        let mut ev = hit.clone();
        ev["kind"] = json!("loop_suspected");
        if let Value::Object(m) = &mut ev {
            m.remove("at");
        }
        ev["loop"] = hit["kind"].clone();
        let _ = self.0.store.append(tid, ev);
        hit
    }

    fn touch(&self, tid: &str, progress: bool) {
        let t = self.now();
        let mut turns = lock(&self.0.mu);
        let s = turns.seen.entry(tid.into()).or_default();
        s.event = Some(t);
        if progress {
            s.progress = Some(t);
        }
    }

    fn emitter(&self, tid: &str) -> Emit {
        let weak: Weak<Inner> = Arc::downgrade(&self.0);
        let tid = tid.to_string();
        let route = lock(&self.0.mu).route.get(&tid).copied();
        Arc::new(move |event: Value| {
            if let Some(inner) = weak.upgrade() {
                // An old process can be exiting while its replacement is starting.
                // Never wait for the engine lock just to discard its events.
                if lock(&inner.mu).route.get(&tid).copied() != route {
                    return;
                }
                let _g = inner.ev_mu.guard();
                if lock(&inner.mu).route.get(&tid).copied() == route {
                    Engine(inner.clone()).handle_locked(&tid, event);
                }
            }
        })
    }

    fn run(
        &self,
        call: impl FnOnce(RunSpec, Emit) -> Result<(), AdapterError>,
        spec: RunSpec,
    ) -> Result<(), EngineError> {
        let tid = spec.thread_id.clone();
        if let Err(e) = call(spec, self.emitter(&tid)) {
            // the adapter could not even begin the turn
            self.handle(&tid, json!({"kind": "error", "message": e.to_string()}));
            return Err(adapter_err(e));
        }
        Ok(())
    }

    fn spec(&self, rec: &Record, prompt: &str, mut options: Map<String, Value>) -> RunSpec {
        options.remove(crate::adapter::HOST);
        if let Some(host) = crate::adapter::PROVIDER_POLICY.get()
            && let Some(scope) = (host.scope)(rec)
        {
            options.insert(crate::adapter::HOST.into(), scope);
        }
        RunSpec {
            thread_id: rec.id.clone(),
            project_path: rec.project.path.clone(),
            prompt: prompt.into(),
            session: rec.session.clone(),
            model: rec.model.clone(),
            effort: rec.effort.clone(),
            options,
            access: rec.access,
            parent_thread_id: rec.parent_thread_id.clone(),
        }
    }

    /// The model and effort a send switches the thread to: only values that differ from the
    /// record's. Empty means no change. An agent that lists no models (or no efforts) cannot switch.
    fn switch(
        &self,
        rec: &Record,
        args: &SendArgs,
    ) -> Result<(Option<String>, Option<String>), EngineError> {
        let caps = self.caps_of(&rec.agent);
        let pick = |v: &Option<String>, cur: &Option<String>, what: &str, list: &[String]| {
            let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
                return Ok(None);
            };
            if v.starts_with('-')
                || v.len() > 100
                || v.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(bad_request(format!("{what} {v:?} is not a valid name")));
            }
            if list.is_empty() {
                return Err(bad_request(format!(
                    "{} cannot change the {what} of a thread",
                    rec.agent
                )));
            }
            if what == "effort" && !list.iter().any(|x| x == v) {
                return Err(bad_request(format!(
                    "effort must be one of {}",
                    py_list(list)
                )));
            }
            Ok((cur.as_deref() != Some(v)).then(|| v.to_string()))
        };
        Ok((
            pick(&args.model, &rec.model, "model", &caps.models)?,
            pick(&args.effort, &rec.effort, "effort", &caps.efforts)?,
        ))
    }

    /// The access ceiling a send moves the thread to: only one that differs from the record's.
    /// The agent must enforce it, and a child thread never goes wider than its parent.
    fn access_switch(&self, rec: &Record, args: &SendArgs) -> Result<Option<Access>, EngineError> {
        let Some(want) = args.access.filter(|a| *a != rec.access) else {
            return Ok(None);
        };
        let parent = match rec.parent_thread_id.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => self.0.store.get(p).ok().flatten(),
            None => None,
        };
        self.access(&rec.agent, Some(want), parent.as_ref())
            .map(Some)
    }

    fn reload(&self, tid: &str) -> Result<Record, EngineError> {
        self.thread(tid)
    }

    // --- actions -------------------------------------------------------------------------------

    pub fn start(
        &self,
        agent: &str,
        project_path: &str,
        prompt: &str,
        args: StartArgs,
    ) -> Result<Record, EngineError> {
        let a = self.adapter_named(agent)?;
        if prompt.trim().is_empty() {
            return Err(bad_request("prompt is empty"));
        }
        let (eng_opts, opts) = self.options(agent, args.options.as_ref())?;
        let parent = match eng_opts.get("parent_thread_id").filter(|v| truthy(v)) {
            Some(p) => Some(self.thread(&pystr(p))?),
            None => None,
        };
        let want = match (args.access, eng_opts.get("access").filter(|v| truthy(v))) {
            (Some(a), _) => Some(a),
            (None, Some(v)) => Some(v.as_str().and_then(Access::parse).ok_or_else(|| {
                bad_request(format!(
                    "access must be one of {}",
                    py_tuple(&Access::names())
                ))
            })?),
            (None, None) => None,
        };
        let access = self.access(agent, want, parent.as_ref())?;
        let timeout = args.request_timeout.unwrap_or(REQUEST_TIMEOUT);
        if !(60..=7 * 86400).contains(&timeout) {
            return Err(bad_request("request_timeout must be 60 seconds to 7 days"));
        }
        let av = a
            .available()
            .map_err(|e| err(ErrorCode::Unavailable, e.to_string()))?;
        if !av.ok {
            let reason = if av.reason.is_empty() {
                format!("{agent} is not available")
            } else {
                av.reason
            };
            return Err(err(ErrorCode::Unavailable, reason));
        }
        // A session id fixed before the agent starts means sync() can never mistake this thread for an
        // outside session in the gap before the agent's first "session" event.
        let session = self
            .caps_of(agent)
            .preset_session
            .then(|| uuid::Uuid::new_v4().to_string());
        let rec = {
            let _g = self.0.store.locked();
            if let Some(c) = args.command_id.as_deref().filter(|c| !c.is_empty())
                && let Some(seen) = self.0.store.find_receipt(c)
            {
                return Ok(seen);
            }
            let receipts = match args.command_id.as_deref().filter(|c| !c.is_empty()) {
                Some(c) => crate::store::Receipts::default().with(c, "start"),
                None => crate::store::Receipts::default(),
            };
            let new = crate::store::NewThread {
                prompt: Some(prompt.into()),
                title: args.title.clone(),
                model: args.model.clone(),
                effort: args.effort.clone(),
                session,
                fields: Patch {
                    access: Some(access),
                    parent_thread_id: Some(parent.as_ref().map(|p| p.id.clone())),
                    auto_resume: Some(args.auto_resume),
                    request_timeout: Some(timeout),
                    receipts: Some(receipts),
                    turn_started_at: Some(Some(iso(wall_now()))),
                    ..Patch::default()
                },
                ..crate::store::NewThread::default()
            };
            self.0
                .store
                .create(agent, project_path, new)
                .map_err(store_err)?
        };
        self.arm(&rec.id);
        let _ = self
            .0
            .store
            .append(&rec.id, json!({"kind": "user", "text": prompt}));
        let spec = self.spec(&rec, prompt, opts);
        self.run(|s, e| a.start(s, e), spec)?;
        self.reload(&rec.id)
    }

    pub fn send(&self, tid: &str, text: &str, args: SendArgs) -> Result<Record, EngineError> {
        let rec = self.thread(tid)?;
        let a = self.adapter_named(&rec.agent)?; // rule 6: the adapter that started the thread, never a guess
        if text.trim().is_empty() {
            return Err(bad_request("message is empty"));
        }
        if rec.read_only {
            return Err(err(
                ErrorCode::ReadOnly,
                "this session was started outside Awaito; take it over first",
            ));
        }
        let (eng_opts, opts) = self.options(&rec.agent, args.options.as_ref())?;
        if !eng_opts.is_empty() {
            let mut keys: Vec<&String> = eng_opts.keys().collect();
            keys.sort();
            return Err(bad_request(format!(
                "options {} are set when the thread starts",
                py_list(&keys)
            )));
        }
        let caps = self.caps_for(&rec);
        let (model, effort) = self.switch(&rec, &args)?;
        let access = self.access_switch(&rec, &args)?;
        // Waiting with no turn in flight: the requests come from background work after the turn
        // ended (a Claude subagent run in the background). A message starts the next turn.
        let between = rec.status == Status::Waiting
            && lock(&self.0.mu).pending.get(tid).copied().unwrap_or(0) == 0;
        let busy = rec.status.is_busy() && !between;
        // A late clarification is never permission to start another turn.
        if args.mode == Some(SendMode::Steer) && !busy {
            return Err(bad_request("no active turn to steer"));
        }
        let mode = if busy {
            args.mode.or(caps.default_send_mode)
        } else {
            None
        };
        if busy && !mode.is_some_and(|m| caps.send_modes.contains(&m)) {
            return Err(err(
                ErrorCode::Busy,
                format!("{} is still working on this thread", rec.agent),
            ));
        }
        if mode == Some(SendMode::Restart) {
            return Err(bad_request("send mode restart is reserved for M4"));
        }
        // a transcript fork's first turn starts a fresh session; the conversation goes with it
        let fresh = !busy && transcript_pending(&rec);
        let starting = rec.status == Status::Starting
            && match mode {
                Some(SendMode::Queue) => true,
                Some(SendMode::Steer) => a.steerer().is_some_and(|s| s.can_steer_during_startup()),
                _ => false,
            };
        if rec.session.as_deref().is_none_or(str::is_empty) && !fresh && !starting {
            return Err(bad_request("thread has no agent session to continue"));
        }
        let mut free = vec![
            Status::Idle,
            Status::Stopped,
            Status::Error,
            Status::Interrupted,
            Status::Paused,
        ];
        if mode.is_some() {
            free.extend_from_slice(Status::BUSY);
        } else if between {
            free.push(Status::Waiting);
        }
        if mode == Some(SendMode::Steer) {
            let sw = (model, effort);
            return self.steer(
                &rec,
                a.as_ref(),
                text,
                opts,
                args.command_id.as_deref(),
                sw,
                access,
            );
        }
        // Check and set in one locked step, so two quick sends never start two turns.
        let rec = {
            let _g = self.0.ev_mu.guard();
            let cur = self
                .0
                .store
                .get(tid)
                .ok()
                .flatten()
                .unwrap_or_else(|| rec.clone());
            if cur.agent != rec.agent {
                return Err(bad_request("The provider changed. Reopen the thread before sending."));
            }
            let (answered, kept): (Vec<Request>, Vec<Request>) = cur
                .requests
                .iter()
                .cloned()
                .partition(|r| r.response_capability == ResponseCapability::Message);
            let patch = Patch {
                status: Some(Status::Running),
                last_user: Some(text.into()),
                error: Some(String::new()),
                resume_at: Some(None),
                limit: Some(cur.limit.clone().map(unblocked)),
                requests: Some(kept),
                // a new turn starts the now line's clock; a message queued into a busy turn does not
                turn_started_at: (!cur.status.is_busy()).then(|| Some(iso(wall_now()))),
                last_error: cur.last_error.is_some().then_some(None),
                retry: cur.retry.is_some().then_some(None),
                looping: cur.looping.is_some().then_some(None),
                model: model.clone().map(Some),
                effort: effort.clone().map(Some),
                access,
                ..Patch::default()
            };
            let cid = args.command_id.as_deref();
            match self
                .0
                .store
                .transition(tid, &free, &[Status::Waiting], cid, "send", patch)
            {
                Ok(r) => {
                    for r in &answered {
                        let ev = json!({"kind": "request_answered", "id": r.id, "source": "human",
                                        "decision": "answer", "via": "message"});
                        let _ = self.0.store.append(tid, ev);
                        self.settle_item(tid, r, "answered", Some(text));
                    }
                    r
                }
                Err(StoreError::Duplicate(d)) => return Ok(*d),
                Err(_) => {
                    return Err(err(
                        ErrorCode::Busy,
                        format!("{} is still working on this thread", rec.agent),
                    ));
                }
            }
        };
        self.arm(tid);
        let preamble = if fresh {
            let events = self.0.store.events(tid, None, None).unwrap_or_default();
            let p = if events.iter().any(|e| e["kind"] == "provider_switch") {
                provider_switch::context(events)
            } else {
                fork_preamble(&events, FORK_CONTEXT_CHARS)
            };
            let forked = rec
                .forked_from
                .as_ref()
                .and_then(|f| f.get("mode"))
                .and_then(Value::as_str)
                == Some("transcript");
            if forked {
                p
            } else {
                p.replacen(FORK_INTRO, MOVE_INTRO, 1)
            }
        } else {
            String::new()
        };
        let mut ev = json!({"kind": "user", "text": text});
        // The transcript may arrive before the desktop's worker snapshot.
        // Keep the run ID for display only. Never expose other command IDs.
        if let Some(run) = args
            .command_id
            .as_deref()
            .and_then(|id| id.strip_prefix("wake-"))
            .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            ev["workerRun"] = json!(run);
        }
        if let Some(m) = mode {
            ev["mode"] = json!(m);
        }
        if args.idle_compact {
            ev["idleCompact"] = json!(true);
        }
        if let Some(m) = &model {
            ev["model"] = json!(m);
        }
        if let Some(e) = &effort {
            ev["effort"] = json!(e);
        }
        if let Some(x) = access {
            ev["access"] = json!(x);
        }
        let _ = self.0.store.append(tid, ev);
        if fresh {
            // start options the source thread had (a T3 provider) and the send did not override
            let mut opts = opts;
            let from = rec.forked_from.as_ref().and_then(|f| f.get("options"));
            for (k, v) in from.and_then(Value::as_object).into_iter().flatten() {
                opts.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let spec = self.spec(&rec, &format!("{preamble}{text}"), opts);
            self.run(|s, e| a.start(s, e), spec)?;
            return self.reload(tid);
        }
        let spec = self.spec(&rec, text, opts);
        self.run(|s, e| a.send(s, e), spec)?;
        self.reload(tid)
    }

    fn steer(
        &self,
        rec: &Record,
        a: &dyn Adapter,
        text: &str,
        opts: Map<String, Value>,
        command_id: Option<&str>,
        (model, effort): (Option<String>, Option<String>),
        access: Option<Access>,
    ) -> Result<Record, EngineError> {
        let tid = &rec.id;
        if !self
            .0
            .store
            .receipt(tid, command_id, "steer")
            .map_err(store_err)?
        {
            return self.reload(tid);
        }
        self.0
            .store
            .update(
                tid,
                Patch {
                    last_user: Some(text.into()),
                    // the running turn keeps its model and access; the next turn starts on the new ones
                    model: model.clone().map(Some),
                    effort: effort.clone().map(Some),
                    access,
                    ..Patch::default()
                },
            )
            .map_err(store_err)?;
        let mut ev = json!({"kind": "user", "text": text, "mode": "steer"});
        if let Some(m) = &model {
            ev["model"] = json!(m);
        }
        if let Some(e) = &effort {
            ev["effort"] = json!(e);
        }
        if let Some(x) = access {
            ev["access"] = json!(x);
        }
        let _ = self.0.store.append(tid, ev);
        let mut spec = self.spec(rec, text, opts);
        if model.is_some() {
            spec.model = model;
        }
        if effort.is_some() {
            spec.effort = effort;
        }
        let res = match a.steerer() {
            Some(s) => s.steer(spec, self.emitter(tid)),
            None => Err(AdapterError::Unsupported("steer")),
        };
        if let Err(e) = res {
            let _ = self.0.store.append(
                tid,
                json!({"kind": "steer_failed", "message": e.to_string()}),
            );
            return Err(adapter_err(e));
        }
        self.reload(tid)
    }

    /// The hard stop.
    pub fn stop(&self, tid: &str, command_id: Option<&str>) -> Result<Record, EngineError> {
        let rec = self.thread(tid)?;
        if !rec.read_only
            && !rec.status.is_busy()
            && rec.background_pending
            && self.agent_alive(&rec)
        {
            // no turn, but background work still runs in the agent's process: stop that process.
            // Its exit says `background_pending: false` (adapter_claude).
            if !self
                .0
                .store
                .receipt(tid, command_id, "stop")
                .map_err(store_err)?
            {
                return self.reload(tid);
            }
            let a = self.adapter_named(&rec.agent)?;
            a.stop(tid, rec.session.as_deref()).map_err(adapter_err)?;
            let _ = self.0.store.append(tid, json!({"kind": "stop_background"}));
            return self.reload(tid);
        }
        if rec.read_only || !rec.status.is_busy() {
            return Ok(rec);
        }
        if !self
            .0
            .store
            .receipt(tid, command_id, "stop")
            .map_err(store_err)?
        {
            return self.reload(tid);
        }
        let session = rec.session.clone();
        self.halt(&rec, |a| a.stop(tid, session.as_deref()))
    }

    /// End the running turn. `Hard` is the same as `stop`.
    pub fn interrupt(
        &self,
        tid: &str,
        level: InterruptLevel,
        command_id: Option<&str>,
    ) -> Result<Record, EngineError> {
        let rec = self.thread(tid)?;
        if level == InterruptLevel::Hard {
            return self.stop(tid, command_id);
        }
        if !self.caps_for(&rec).interrupt.contains(&level) {
            return Err(bad_request(format!(
                "{} has no {level} interrupt; use stop",
                rec.agent
            )));
        }
        if rec.read_only || !rec.status.is_busy() {
            return Ok(rec);
        }
        if !self
            .0
            .store
            .receipt(tid, command_id, "interrupt")
            .map_err(store_err)?
        {
            return self.reload(tid);
        }
        self.halt(&rec, |a| match a.interrupter() {
            Some(i) => i.interrupt(tid, level),
            None => Err(AdapterError::Unsupported("interrupt")),
        })
    }

    fn halt(
        &self,
        rec: &Record,
        call: impl FnOnce(&dyn Adapter) -> Result<bool, AdapterError>,
    ) -> Result<Record, EngineError> {
        let tid = rec.id.as_str();
        let (pending, generation) = {
            let mut t = lock(&self.0.mu);
            t.stopping.insert(tid.into());
            (
                t.pending.get(tid).copied().unwrap_or(0),
                t.generation.get(tid).copied().unwrap_or(0),
            )
        };
        let asked = match self
            .adapter_named(&rec.agent)
            .and_then(|a| call(a.as_ref()).map_err(adapter_err))
        {
            Ok(asked) => asked,
            Err(e) => {
                // refused (no stop verb, say): nothing is stopping, so the turn's end counts as usual
                lock(&self.0.mu).stopping.remove(tid);
                return Err(e);
            }
        };
        if pending > 0 {
            // The turn's "finished" should come; if it does not within the grace window, close it here.
            let weak = Arc::downgrade(&self.0);
            let grace = self.0.stop_grace;
            let tid = tid.to_string();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs_f64(grace.max(0.0)));
                if let Some(inner) = weak.upgrade() {
                    Engine(inner).cancel(&tid, generation);
                }
            });
        }
        if asked {
            return self.reload(tid);
        }
        // The adapter has nothing running. If a turn is still pending, its "finished" is on the way;
        // otherwise the record is stale (an old run) and is closed here.
        if pending == 0 {
            {
                let _g = self.0.ev_mu.guard();
                let patch = Patch {
                    status: Some(Status::Stopped),
                    activity: Some(String::new()),
                    ..Patch::default()
                };
                if let Ok(cur) = self
                    .0
                    .store
                    .transition(tid, Status::BUSY, &[], None, "", patch)
                {
                    if let Some(keep) = self.close_requests(tid, &cur, "stopped") {
                        let _ = self.0.store.update(
                            tid,
                            Patch {
                                requests: Some(keep),
                                ..Patch::default()
                            },
                        );
                    }
                    let _ = self.0.store.append(tid, json!({"kind": "stop_stale"}));
                }
            }
            lock(&self.0.mu).stopping.remove(tid);
        }
        self.reload(tid)
    }

    /// Grace window over after a stop: close every pending turn as cancelled.
    fn cancel(&self, tid: &str, generation: u64) {
        {
            let _g = self.0.ev_mu.guard();
            {
                let mut t = lock(&self.0.mu);
                let stale = t.generation.get(tid).copied().unwrap_or(0) != generation
                    || t.pending.get(tid).copied().unwrap_or(0) == 0
                    || !t.stopping.contains(tid);
                if stale {
                    return;
                }
                t.pending.insert(tid.into(), 0);
                t.stopping.remove(tid);
                t.partial.remove(tid); // the block in progress never gets its final event
            }
            let Ok(Some(rec)) = self.0.store.get(tid) else {
                return;
            };
            let note = format!(
                "no finished event within {}s of the stop",
                self.0.stop_grace
            );
            let _ = self.0.store.append(
                tid,
                json!({"kind": "cancelled", "stop_reason": "cancelled", "note": note}),
            );
            let mut patch = Patch {
                activity: Some(String::new()),
                turns: Some(rec.turns + 1),
                ..Patch::default()
            };
            patch.requests = self.close_requests(tid, &rec, "turn_cancelled");
            if rec.status.can_become(Status::Stopped) {
                patch.status = Some(Status::Stopped);
            }
            let _ = self.0.store.update(tid, patch);
        }
        self.wake(tid);
    }

    /// Answer an open request. Approvals (permission, auth) take a human answer only; a question takes a
    /// parent's answer only when the thread's answerPolicy is "parent".
    pub fn respond(
        &self,
        tid: &str,
        request_id: &str,
        decision: &Answer,
        source: Source,
        command_id: Option<&str>,
    ) -> Result<Record, EngineError> {
        let rec = self.thread(tid)?;
        if let Some(c) = command_id.filter(|c| !c.is_empty())
            && rec.receipts.contains(c)
        {
            return Ok(rec);
        }
        self.tick(None, Some(tid)); // an expired request is declined first, never answered late
        let rec = self.thread(tid)?;
        let Some(req) = rec.requests.iter().find(|r| r.id == request_id).cloned() else {
            return Err(err(
                ErrorCode::Stale,
                format!("request {request_id} is not open"),
            ));
        };
        let allowed = req.kind.decisions();
        let d = decision.decision;
        if !allowed.contains(&d) {
            let names: Vec<&str> = allowed.iter().map(|d| d.as_str()).collect();
            return Err(bad_request(format!(
                "a {} takes one of {}",
                req.kind,
                py_tuple(&names)
            )));
        }
        let offered = |id: Option<&str>| {
            req.options
                .iter()
                .any(|o| id.is_some() && o.get("id").and_then(Value::as_str) == id)
        };
        if d == Decision::ChooseOption && !offered(decision.option.as_deref()) {
            return Err(bad_request("option is not one the request offers"));
        }
        if d == Decision::Answer && decision.text.as_deref().unwrap_or("").trim().is_empty() {
            return Err(bad_request("answer text is empty"));
        }
        if source == Source::Parent
            && (req.kind != RequestType::Question || rec.answer_policy != AnswerPolicy::Parent)
        {
            return Err(err(
                ErrorCode::Forbidden,
                "approvals are answered from a human device only",
            ));
        }
        match req.response_capability {
            ResponseCapability::NotResumable => {
                return Err(bad_request(
                    "this request can only be answered where the agent runs",
                ));
            }
            ResponseCapability::Message => {
                // the answer goes to the agent as the next user message, which closes the request
                if matches!(d, Decision::Decline | Decision::Cancel) {
                    {
                        let _g = self.0.ev_mu.guard();
                        let cur = self.thread(tid)?;
                        let left = cur
                            .requests
                            .into_iter()
                            .filter(|r| r.id != request_id)
                            .collect();
                        self.0
                            .store
                            .update(
                                tid,
                                Patch {
                                    requests: Some(left),
                                    ..Patch::default()
                                },
                            )
                            .map_err(store_err)?;
                        let ev = json!({"kind": "request_answered", "id": request_id, "source": source, "decision": d});
                        let _ = self.0.store.append(tid, ev);
                        self.settle_item(tid, &req, "cancelled", None);
                    }
                    self.tell_unanswered(tid, &req, "the user declined it");
                    return self.reload(tid);
                }
                let text = match decision.text.as_deref().filter(|t| !t.is_empty()) {
                    Some(t) => t.to_string(),
                    None => req
                        .options
                        .iter()
                        .find(|o| o.get("id").and_then(Value::as_str) == decision.option.as_deref())
                        .map(|o| text_of(o.get("label")).unwrap_or_else(|| pystr(&o["id"])))
                        .unwrap_or_else(|| d.to_string()),
                };
                let args = SendArgs {
                    command_id: command_id.map(String::from),
                    ..SendArgs::default()
                };
                let out = self.send(tid, &text, args)?;
                if items::item_of(&req).is_none() {
                    return Ok(out);
                }
                // A busy thread took the answer as a steer, which leaves the request open: the answer
                // is in, so close it and its item here.
                {
                    let _g = self.0.ev_mu.guard();
                    let cur = self.thread(tid)?;
                    if cur.requests.iter().any(|r| r.id == request_id) {
                        let left: Vec<Request> = cur
                            .requests
                            .iter()
                            .filter(|r| r.id != request_id)
                            .cloned()
                            .collect();
                        let mut patch = Patch::default();
                        if left.is_empty() && cur.status == Status::Waiting {
                            patch.status = Some(self.drained(tid));
                        }
                        patch.requests = Some(left);
                        self.0.store.update(tid, patch).map_err(store_err)?;
                        let ev = json!({"kind": "request_answered", "id": request_id, "source": source,
                                        "decision": d, "via": "message"});
                        let _ = self.0.store.append(tid, ev);
                    }
                    self.settle_item(tid, &req, "answered", Some(&text));
                }
                return self.reload(tid);
            }
            ResponseCapability::Live => {}
        }
        let a = self.adapter_named(&rec.agent)?;
        let ok = match a.responder() {
            Some(r) => r.respond(tid, request_id, decision).map_err(adapter_err)?,
            None => return Err(adapter_err(AdapterError::Unsupported("respond"))),
        };
        // The adapter took the answer, so it reached the agent, even when the turn's end closed the
        // request in the meantime (the agent finished right after reading it).
        {
            let _g = self.0.ev_mu.guard();
            let cur = self.thread(tid)?;
            let left: Vec<Request> = cur
                .requests
                .iter()
                .filter(|r| r.id != request_id)
                .cloned()
                .collect();
            let mut patch = Patch::default();
            if let Some(c) = command_id.filter(|c| !c.is_empty()) {
                patch.receipts = Some(cur.receipts.with(c, "respond"));
            }
            if left.is_empty() && cur.status == Status::Waiting {
                patch.status = Some(self.drained(tid));
            }
            patch.requests = Some(left);
            self.0.store.update(tid, patch).map_err(store_err)?;
            let mut ev = json!({"kind": if ok { "request_answered" } else { "request_stale" },
                                "id": request_id, "source": source, "decision": d});
            if let Some(o) = &decision.option {
                ev["option"] = json!(o);
            }
            let _ = self.0.store.append(tid, ev);
        }
        self.touch(tid, true);
        if !ok {
            return Err(err(
                ErrorCode::Stale,
                format!("the agent no longer waits on request {request_id}"),
            ));
        }
        self.reload(tid)
    }

    pub fn take_over(
        &self,
        tid: &str,
        force: bool,
        command_id: Option<&str>,
    ) -> Result<Record, EngineError> {
        let rec = self.thread(tid)?;
        if !force && rec.read_only && owned_elsewhere(rec.owner.as_ref()) {
            return Err(err(
                ErrorCode::Busy,
                "another process still drives this session; close it there first",
            ));
        }
        if !self
            .0
            .store
            .receipt(tid, command_id, "take_over")
            .map_err(store_err)?
        {
            return self.reload(tid);
        }
        let rec = self.0.store.take_over(tid).map_err(store_err)?;
        let mut ev = json!({"kind": "take_over"});
        if force {
            ev["force"] = json!(true);
        }
        let _ = self.0.store.append(tid, ev);
        Ok(rec)
    }

    pub fn set_auto_resume(&self, tid: &str, on: bool) -> Result<Record, EngineError> {
        self.thread(tid)?;
        self.0
            .store
            .update(
                tid,
                Patch {
                    auto_resume: Some(on),
                    ..Patch::default()
                },
            )
            .map_err(store_err)
    }

    /// Copy sessions the agents list into the store. Returns counts per agent.
    /// Move a thread to another agent (ROADMAP M2): stop it if a turn runs, start a new thread on
    /// `agent` in the same project with `summary` as its first message, and link the two records
    /// (`movedTo` on the old one, `movedFrom` on the new one). Refused for a read-only outside session,
    /// for the thread's own agent, for a thread that already moved, and when `agent` is not available.
    /// No summary: a short one from the record. Returns (old, new). A repeated `command_id` returns the
    /// pair it made the first time.
    pub fn move_to(
        &self,
        tid: &str,
        agent: &str,
        summary: Option<&str>,
        command_id: Option<&str>,
    ) -> Result<(Record, Record), EngineError> {
        let cid = command_id.filter(|c| !c.is_empty());
        if let Some(seen) = cid.and_then(|c| self.0.store.find_receipt(c))
            && seen
                .moved_from
                .as_ref()
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                == Some(tid)
        {
            return Ok((self.thread(tid)?, seen));
        }
        let rec = self.thread(tid)?;
        if rec.read_only {
            return Err(err(
                ErrorCode::ReadOnly,
                "this session runs outside Awaito; take it over first",
            ));
        }
        if rec.moved_to.is_some() {
            return Err(bad_request("this thread already moved"));
        }
        if rec.agent == agent {
            return Err(bad_request(format!("the thread already runs on {agent}")));
        }
        let a = self.adapter_named(agent)?;
        let av = a
            .available()
            .map_err(|e| err(ErrorCode::Unavailable, e.to_string()))?;
        if !av.ok {
            let reason = if av.reason.is_empty() {
                format!("{agent} is not available")
            } else {
                av.reason
            };
            return Err(err(ErrorCode::Unavailable, reason));
        }
        let text = match summary.map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => t.to_string(),
            None => move_summary(&rec),
        };
        if rec.status.is_busy() {
            self.stop(tid, None)?;
        }
        let access = self
            .caps_of(agent)
            .access
            .contains(&rec.access)
            .then_some(rec.access);
        let args = StartArgs {
            title: Some(rec.title.clone()).filter(|t| !t.is_empty()),
            access,
            auto_resume: rec.auto_resume,
            request_timeout: Some(rec.request_timeout),
            command_id: cid.map(String::from),
            ..StartArgs::default()
        };
        let new = self.start(agent, &rec.project.path, &text, args)?;
        let at = iso(self.now());
        let new = self
            .0
            .store
            .update(
                &new.id,
                Patch {
                    moved_from: Some(Some(json!({"id": rec.id, "agent": rec.agent, "at": at}))),
                    ..Patch::default()
                },
            )
            .map_err(store_err)?;
        let cur = self.thread(tid)?;
        let old = self
            .0
            .store
            .update(
                tid,
                Patch {
                    moved_to: Some(Some(json!({"id": new.id, "agent": agent, "at": at}))),
                    // the work goes on elsewhere: a paused thread never resumes on its own
                    auto_resume: Some(false),
                    resume_at: Some(None),
                    status: (cur.status == Status::Paused).then_some(Status::Idle),
                    ..Patch::default()
                },
            )
            .map_err(store_err)?;
        let _ = self
            .0
            .store
            .append(tid, json!({"kind": "moved", "to": new.id, "agent": agent}));
        Ok((old, new))
    }

    /// Point thread `tid` at another project folder: `path` (absolute, an existing folder) and
    /// `title` (default: the folder name). Only between turns: refused with `busy` while a turn
    /// or background work runs, and for a read-only outside session. An idle agent process is
    /// stopped, and the adapter makes the session resumable from the new folder
    /// (`Adapter::rehome`), so the next turn runs there. When the session cannot follow, the next
    /// turn starts a new session that opens with the conversation as text (`rehomed.mode`
    /// `transcript`). The record gets the new `project` and `rehomed: {from, to, at, mode}`, the
    /// log a `project_set` event. The folder it already has is a no-op that changes nothing; a
    /// repeated `command_id` returns the thread as it is. The engine never touches files in either
    /// folder.
    pub fn set_project(
        &self,
        tid: &str,
        path: &str,
        title: Option<&str>,
        command_id: Option<&str>,
    ) -> Result<Record, EngineError> {
        let rec = self.thread(tid)?;
        let cid = command_id.filter(|c| !c.is_empty());
        if cid.is_some_and(|c| rec.receipts.contains(c)) {
            return Ok(rec);
        }
        if rec.read_only {
            return Err(err(
                ErrorCode::ReadOnly,
                "this session runs outside Awaito; take it over first",
            ));
        }
        let title = title.filter(|t| !t.is_empty());
        let proj = crate::store::project_of(path, title).map_err(store_err)?;
        if !std::path::Path::new(&proj.path).is_dir() {
            return Err(bad_request(format!(
                "project folder not found: {}",
                proj.path
            )));
        }
        let a = self.adapter_named(&rec.agent)?;
        // one check-and-set with send, so a turn never starts halfway through a move
        let _g = self.0.ev_mu.guard();
        let cur = self.thread(tid)?;
        let busy = || {
            err(
                ErrorCode::Busy,
                format!(
                    "{} is still working on this thread; change its folder when the turn ends",
                    cur.agent
                ),
            )
        };
        if cur.status.is_busy() || cur.background_pending {
            return Err(busy());
        }
        if proj.path == cur.project.path && title.is_none_or(|t| t == cur.project.title) {
            return Ok(cur);
        }
        let free = [
            Status::Idle,
            Status::Stopped,
            Status::Error,
            Status::Interrupted,
            Status::Paused,
        ];
        let set =
            |patch: Patch| match self
                .0
                .store
                .transition(tid, &free, &[], cid, "set_project", patch)
            {
                Ok(r) => Ok(r),
                Err(StoreError::Duplicate(d)) => Ok(*d),
                Err(_) => Err(busy()),
            };
        if proj.path == cur.project.path {
            // a new title for the same folder: the session stays where it is
            return set(Patch {
                project: Some(proj),
                ..Patch::default()
            });
        }
        let session = cur.session.clone().filter(|s| !s.is_empty());
        if a.is_running(tid) {
            // an idle process keeps its folder; the next turn starts one in the new folder
            a.stop(tid, session.as_deref()).map_err(adapter_err)?;
        }
        let moved = match &session {
            Some(s) => a
                .rehome(tid, s, &cur.project.path, &proj.path)
                .map_err(adapter_err)?,
            None => Rehome::default(),
        };
        // a session lost by an earlier move stays lost until a turn opens a new one
        let earlier = cur
            .rehomed
            .as_ref()
            .filter(|r| r.get("mode").and_then(Value::as_str) == Some("transcript"))
            .filter(|_| session.is_none())
            .map(|r| r.get("session").cloned().unwrap_or(Value::Null));
        let lost = moved.lost || earlier.is_some();
        let mode = if lost { "transcript" } else { "native" };
        let mut rehomed = json!({"from": cur.project.path, "to": proj.path,
                                 "at": iso(self.now()), "mode": mode});
        if lost {
            rehomed["session"] = earlier.unwrap_or_else(|| json!(session));
        }
        let to = proj.path.clone();
        let rec = set(Patch {
            project: Some(proj),
            rehomed: Some(Some(rehomed)),
            session_file: moved.session_file,
            session: moved.lost.then_some(None),
            ..Patch::default()
        })?;
        let _ = self.0.store.append(
            tid,
            json!({"kind": "project_set", "from": cur.project.path, "to": to, "mode": mode}),
        );
        Ok(rec)
    }

    /// Branch a new thread off `tid`: same agent, project, model, effort and access, title
    /// "Fork of <title>", `forkedFrom: {threadId, at}`, idle. Its log is a copy of the source log up
    /// to the end of the turn that holds the agent message `at` (a `text` event's seq), or all of it
    /// when `at` is None, then one `forked` event. The session comes from the adapter's `fork`, so
    /// the next `send` goes on from that point. While `tid` runs, only finished earlier turns can
    /// fork. Refused for unsupported agents, earlier cuts on tip-only agents, and for
    /// an `at` that names no agent message. A repeated `command_id` returns the thread it made.
    pub fn fork(
        &self,
        tid: &str,
        at: Option<i64>,
        command_id: Option<&str>,
    ) -> Result<Record, EngineError> {
        let cid = command_id.filter(|c| !c.is_empty());
        if let Some(seen) = cid.and_then(|c| self.0.store.find_receipt(c))
            && seen
                .forked_from
                .as_ref()
                .and_then(|m| m.get("threadId"))
                .and_then(Value::as_str)
                == Some(tid)
        {
            return Ok(seen);
        }
        let rec = self.thread(tid)?;
        if rec.read_only {
            return Err(err(
                ErrorCode::ReadOnly,
                "this session runs outside Awaito; take it over first",
            ));
        }
        let a = self.adapter_named(&rec.agent)?;
        // a record keeps the capabilities of its first turn; a transcript fork the adapter gained
        // since then still counts
        let mode = match self.caps_for(&rec).fork {
            ForkMode::None => self.caps_of(&rec.agent).fork,
            m => m,
        };
        if mode == ForkMode::None {
            return Err(bad_request(format!(
                "{} cannot fork a conversation",
                rec.agent
            )));
        }
        let session = rec.session.clone().filter(|s| !s.is_empty());
        let events = self.0.store.events(tid, None, None).map_err(store_err)?;
        let cut = fork_cut_of(&events, at, rec.status.is_busy())?;
        let fork = Fork {
            rec: &rec,
            events: &events,
            cut: &cut,
            at,
            cid,
        };
        // Native checkpoints only cover the current provider session.
        if events.iter().any(|e| e["kind"] == "provider_switch") {
            return self.fork_create(&fork, &rec.agent, None, Some(Map::new()));
        }
        if mode != ForkMode::Transcript {
            let forker = a
                .forker()
                .ok_or_else(|| bad_request(format!("{} cannot fork a conversation", rec.agent)))?;
            let Some(session) = session else {
                return Err(bad_request("this thread has no agent session to fork yet"));
            };
            if cut.point.is_some() && mode == ForkMode::Tip {
                return Err(bad_request(format!(
                    "{} can fork only from its latest message",
                    rec.agent
                )));
            }
            let new_session = forker
                .fork(tid, &session, cut.point.as_ref())
                .map_err(adapter_err)?;
            return self.fork_create(&fork, &rec.agent, Some(new_session), None);
        }
        let mut options = Map::new();
        if let Some(s) = &session {
            match a.branch(tid, s, &rec.project.path) {
                Some(Branch::Native { agent, dirs }) => {
                    if let Some((agent, new_session)) = self.fork_backing(&fork, &agent, &dirs) {
                        return self.fork_create(&fork, &agent, Some(new_session), None);
                    }
                }
                Some(Branch::Transcript { options: o }) => options = o,
                None => {}
            }
        }
        self.fork_create(&fork, &rec.agent, None, Some(options))
    }

    /// The session of `agent` that backs a thread of another agent (T3 Code runs Claude Code and
    /// Codex), forked at the same point. None when that agent is missing, cannot fork there, or
    /// has no session whose first prompt is the thread's: the caller forks from the transcript.
    fn fork_backing(&self, f: &Fork, agent: &str, dirs: &[String]) -> Option<(String, String)> {
        let target = self.adapter_named(agent).ok()?;
        let mode = self.caps_of(agent).fork;
        let ok = match mode {
            ForkMode::Checkpoint => true,
            ForkMode::Tip => f.cut.point.is_none(),
            _ => false,
        };
        let forker = target.forker().filter(|_| ok)?;
        let first = f
            .events
            .iter()
            .find(|e| starts_turn(e))
            .and_then(|e| text_of(e.get("text")))?;
        let native = target.find_session(dirs, &first)?;
        let new = forker.fork(&f.rec.id, &native, f.cut.point.as_ref()).ok()?;
        Some((agent.to_string(), new))
    }

    /// The new thread of a fork on `agent`: a native fork with `session`, or a transcript fork
    /// (`options` set) whose first turn gets the conversation as text.
    fn fork_create(
        &self,
        f: &Fork,
        agent: &str,
        session: Option<String>,
        options: Option<Map<String, Value>>,
    ) -> Result<Record, EngineError> {
        let (rec, tid, at) = (f.rec, f.rec.id.as_str(), f.at);
        let kept = &f.events[..f.cut.end];
        let last = |kind: &str| {
            kept.iter()
                .rev()
                .filter(|e| e.get("kind").and_then(Value::as_str) == Some(kind))
                .find_map(|e| text_of(e.get("text")))
        };
        let receipts = match f.cid {
            Some(c) => crate::store::Receipts::default().with(c, "fork"),
            None => crate::store::Receipts::default(),
        };
        let title = if rec.title.is_empty() {
            "Fork".to_string()
        } else {
            format!("Fork of {}", rec.title)
        };
        let mode = if options.is_some() {
            "transcript"
        } else {
            "native"
        };
        let mut from = json!({"threadId": tid, "at": at, "mode": mode});
        if let Some(o) = options.filter(|o| !o.is_empty()) {
            from["options"] = Value::Object(o);
        }
        // another agent's thread: the source's capabilities and version are not this agent's
        let same = agent == rec.agent;
        let new = crate::store::NewThread {
            title: Some(title),
            prompt: last("user"),
            model: rec.model.clone(),
            effort: rec.effort.clone(),
            session,
            fields: Patch {
                status: Some(Status::Idle),
                access: Some(rec.access),
                answer_policy: Some(rec.answer_policy),
                request_timeout: Some(rec.request_timeout),
                capabilities: same.then(|| rec.capabilities.clone()),
                agent_version: same.then(|| rec.agent_version.clone()),
                last_agent: last("text").map(|t| chars(&t, crate::store::LAST_AGENT_CHARS)),
                turns: Some(f.cut.kept as i64),
                forked_from: Some(Some(from)),
                receipts: Some(receipts),
                ..Patch::default()
            },
            ..crate::store::NewThread::default()
        };
        let new = self
            .0
            .store
            .create(agent, &rec.project.path, new)
            .map_err(store_err)?;
        for ev in kept {
            let Some(m) = ev.as_object() else { continue };
            if m.get("kind").and_then(Value::as_str) == Some("moved") {
                continue; // the source moved on; the fork did not
            }
            let mut m = m.clone();
            m.remove("seq");
            m.remove("epoch");
            let _ = self.0.store.append(&new.id, Value::Object(m));
        }
        let _ = self.0.store.append(
            &new.id,
            json!({"kind": "forked", "from": tid, "at": at, "agent": rec.agent, "mode": mode}),
        );
        self.reload(&new.id)
    }

    pub fn sync(
        &self,
        agent: Option<&str>,
        project_path: Option<&str>,
    ) -> Result<BTreeMap<String, SyncCount>, EngineError> {
        self.sync_with(agent, |_, lister| Some(lister.sessions(project_path)))
    }

    /// `sync` for only the sessions a person has open now (`Sessions::sessions_live`), plus the
    /// outside sessions the store still shows as busy, so one that ended goes quiet. An agent that
    /// cannot tell which sessions run is left out of the counts.
    pub fn sync_live(
        &self,
        agent: Option<&str>,
    ) -> Result<BTreeMap<String, SyncCount>, EngineError> {
        let tracked = self.0.store.all();
        self.sync_with(agent, |name, lister| {
            let also: Vec<(String, String)> = tracked
                .iter()
                .filter(|r| {
                    r.agent == name && r.read_only && (r.status.is_busy() || !r.requests.is_empty())
                })
                .filter_map(|r| Some((r.session.clone()?, r.project.path.clone())))
                .collect();
            lister.sessions_live(&also)
        })
    }

    fn sync_with(
        &self,
        agent: Option<&str>,
        list: impl Fn(&str, &dyn Sessions) -> Option<Vec<SessionInfo>>,
    ) -> Result<BTreeMap<String, SyncCount>, EngineError> {
        let mut out = BTreeMap::new();
        let names: Vec<String> = match agent {
            Some(a) => vec![a.to_string()],
            None => self.reg().adapters.keys().cloned().collect(),
        };
        for name in names {
            let a = self.adapter_named(&name)?;
            if !self.caps_of(&name).sessions {
                continue;
            }
            let Some(lister) = a.lister() else { continue };
            let Some(infos) = list(&name, lister) else {
                continue;
            };
            let mut count = SyncCount::default();
            let retired = self.0.store.all().into_iter()
                .filter_map(|mut r| r.extra.remove("previousSessions"))
                .flat_map(|v| match v {
                    Value::Array(rows) => rows,
                    _ => Vec::new(),
                })
                .filter(|v| v["agent"] == name)
                .filter_map(|v| v["session"].as_str().map(String::from))
                .collect::<HashSet<_>>();
            for info in infos {
                if retired.contains(&info.session) {
                    continue;
                }
                if info.session.is_empty() || info.project_path.is_empty() {
                    continue;
                }
                let before = self.0.store.find_session(&name, &info.session);
                let (rec, created) = self
                    .0
                    .store
                    .upsert_outside(&name, &info)
                    .map_err(store_err)?;
                if created {
                    count.added += 1;
                } else if before.as_ref().is_some_and(|b| *b != rec) {
                    count.updated += 1;
                }
            }
            out.insert(name, count);
        }
        Ok(out)
    }

    /// One-time cleanup for ENGINE.md rule 6. Outside sessions synced before the rule existed can be
    /// sessions another tool runs (T3 Code runs Claude Code sessions). Each such record, still read
    /// only and never taken over, gets `hidden: {why, at}` and leaves the thread lists. Nothing is
    /// deleted: the record and its event log stay on disk, and `thread(id)` still reads it. Safe to
    /// run again: hidden records are skipped, so a second run changes nothing. Returns the ids hidden
    /// and how many records were skipped on an error (no adapter of that name, or a failed write), so
    /// a caller can run it again later.
    pub fn hide_run_elsewhere(&self) -> (Vec<String>, usize) {
        let (mut out, mut skipped) = (vec![], 0);
        for rec in self.0.store.all() {
            if rec.origin != crate::types::Origin::Outside || !rec.read_only || rec.hidden.is_some()
            {
                continue;
            }
            let Some(session) = rec.session.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            let Ok(a) = self.adapter_named(&rec.agent) else {
                skipped += 1;
                continue;
            };
            let Some(why) = a
                .lister()
                .and_then(|l| l.run_elsewhere(session, &rec.project.path))
            else {
                continue;
            };
            let patch = Patch {
                hidden: Some(Some(json!({"why": why, "at": iso(wall_now())}))),
                updated_at: Some(rec.updated_at.clone()), // hiding is not activity
                ..Patch::default()
            };
            match self.0.store.update(&rec.id, patch) {
                Ok(_) => out.push(rec.id),
                Err(_) => skipped += 1,
            }
        }
        out.sort();
        (out, skipped)
    }

    /// Block until `tid` has no pending turn. True when that happened, false on timeout (seconds; a
    /// non-finite timeout waits forever).
    pub fn wait(&self, tid: &str, timeout: f64) -> bool {
        let flag = lock(&self.0.mu).done.get(tid).cloned();
        flag.is_none_or(|f| f.wait(timeout))
    }

    // --- reads ---------------------------------------------------------------------------------

    /// The thread's log after a cursor. Each event carries `seq` and the `epoch` of the engine that
    /// wrote it; a client whose cursor came from another epoch should reload the record too.
    pub fn events(
        &self,
        tid: &str,
        after_seq: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, EngineError> {
        self.thread(tid)?;
        self.0
            .store
            .events(tid, limit, after_seq)
            .map_err(store_err)
    }

    pub fn view(&self, tid: &str) -> Result<View, EngineError> {
        Ok(self.derive(self.thread(tid)?))
    }

    fn derive(&self, mut rec: Record) -> View {
        let now = self.now();
        if rec.background_pending && !self.agent_alive(&rec) {
            rec.background_pending = false; // the process is gone; the ticker fixes the record
        }
        let (seen, partial) = {
            let t = lock(&self.0.mu);
            let partial = t
                .partial
                .get(&rec.id)
                .and_then(|p| p.block.as_ref())
                .filter(|(_, text)| !text.trim().is_empty())
                .map(|(kind, text)| json!({"kind": kind, "text": text}));
            (t.seen.get(&rec.id).cloned().unwrap_or_default(), partial)
        };
        let upd = parse_iso(&rec.updated_at).unwrap_or(now);
        let last_event = seen.event.unwrap_or(upd);
        let last_progress = seen.progress.unwrap_or(last_event);
        let quiet = (now - last_progress).max(0.0);
        // a long build or test is not a stuck model: a tool gets three times as long
        let (quiet_after, stalled_after) = if !seen.open_tools.is_empty() {
            (health::TOOL_QUIET_AFTER, health::TOOL_STALLED_AFTER)
        } else {
            (QUIET_AFTER, STALLED_AFTER)
        };
        let stalled = match rec.status {
            Status::Starting | Status::Running if quiet >= stalled_after => Some(Stall::Stalled),
            Status::Starting | Status::Running if quiet >= quiet_after => Some(Stall::Quiet),
            _ => None,
        };
        let stalled_on = stalled.map(|_| {
            if !seen.open_tools.is_empty() {
                "tool"
            } else {
                "model"
            }
        });
        View {
            record: rec,
            last_event_at: iso(last_event),
            last_progress_at: iso(last_progress),
            quiet_for: round_to(quiet, 1),
            stalled,
            stalled_on,
            partial,
        }
    }

    // --- timers --------------------------------------------------------------------------------

    /// Expire open requests past their time (declined, never granted) and auto-resume paused threads
    /// whose verified reset has passed. The server calls this every few seconds (`run_ticker`).
    pub fn tick(&self, now: Option<f64>, only: Option<&str>) -> TickResult {
        let now = now.unwrap_or_else(|| self.now());
        let mut out = TickResult::default();
        self.scan_items(only);
        let recs = match only {
            Some(t) => self.0.store.get(t).ok().flatten().into_iter().collect(),
            None => self.0.store.all(),
        };
        for rec in recs {
            for req in &rec.requests {
                if parse_iso(&req.expires_at).is_some_and(|when| when <= now) {
                    if self.expire(&rec, req) {
                        self.tell_unanswered(&rec.id, req, "it expired");
                    }
                    out.expired.push(req.id.clone());
                }
            }
            if only.is_none() && self.resume_due(&rec, now) {
                out.resumed.push(rec.id.clone());
            } else if only.is_none() {
                self.idle_compact_due(&rec, now);
            }
            if rec.background_pending && !self.agent_alive(&rec) {
                self.clear_background(&rec.id);
            }
        }
        out
    }

    /// The thread's agent process still runs. With no adapter (or one that keeps no process) there is
    /// nothing that could still do background work.
    fn agent_alive(&self, rec: &Record) -> bool {
        self.adapter(&rec.agent)
            .is_some_and(|a| a.is_running(&rec.id))
    }

    /// Safety for `backgroundPending`: the agent process is gone, so nothing is pending. A stuck
    /// `true` would keep a finished thread "working" for ever.
    fn clear_background(&self, tid: &str) {
        let _g = self.0.ev_mu.guard();
        let Ok(Some(cur)) = self.0.store.get(tid) else {
            return;
        };
        if !cur.background_pending || self.agent_alive(&cur) {
            return;
        }
        let mut patch = Patch {
            background_pending: Some(false),
            ..Patch::default()
        };
        if !cur.status.is_busy() && !cur.activity.is_empty() {
            patch.activity = Some(String::new());
        }
        let _ = self.0.store.update(tid, patch);
    }

    /// Close an expired request. True when this call closed it.
    fn expire(&self, rec: &Record, req: &Request) -> bool {
        let tid = rec.id.as_str();
        let mut decision = Answer::new(req.kind.expire_decision());
        decision.reason = Some("expired".into());
        if req.response_capability == ResponseCapability::Live
            && let Some(a) = self.adapter(&rec.agent)
            && let Some(r) = a.responder()
        {
            let _ = r.respond(tid, &req.id, &decision); // the request is closed either way
        }
        let _g = self.0.ev_mu.guard();
        let Ok(Some(cur)) = self.0.store.get(tid) else {
            return false;
        };
        let left: Vec<Request> = cur
            .requests
            .iter()
            .filter(|r| r.id != req.id)
            .cloned()
            .collect();
        if left.len() == cur.requests.len() {
            return false; // already closed
        }
        let mut patch = Patch::default();
        if left.is_empty() && cur.status == Status::Waiting {
            patch.status = Some(self.drained(tid));
        }
        patch.requests = Some(left);
        let _ = self.0.store.update(tid, patch);
        let ev = json!({"kind": "request_expired", "id": req.id, "decision": decision.decision});
        let _ = self.0.store.append(tid, ev);
        self.settle_item(tid, req, "expired", None);
        true
    }

    /// Open awaito_ask items for this engine's threads become message requests (src/items.rs). Runs
    /// under the event lock, so an answer that closes an item and this scan never cross.
    fn scan_items(&self, only: Option<&str>) {
        let Some(dir) = self.0.items_dir.as_deref() else {
            return;
        };
        let now = self.now();
        for (id, path) in items::list(dir) {
            if lock(&self.0.items_settled).contains(&id) {
                continue; // closed by the engine, even if that write failed
            }
            let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            let cached = lock(&self.0.items_skip).get(&id).copied();
            if let (Some(m), Some((seen, cancel_at))) = (mtime, cached)
                && m == seen
            {
                if cancel_at.is_some_and(|at| at <= now) {
                    lock(&self.0.items_skip).remove(&id);
                    self.cancel_orphan(dir, &id);
                }
                continue;
            }
            let _g = self.0.ev_mu.guard();
            let item = items::read(dir, &id);
            let Some((tid, _)) = item.as_ref().and_then(items::engine_item) else {
                if let Some(m) = mtime {
                    lock(&self.0.items_skip).insert(id, (m, None)); // nothing for the engine until it changes
                }
                continue;
            };
            if only.is_some_and(|o| o != tid) {
                continue;
            }
            let rec = match self.0.store.get(tid) {
                Ok(Some(rec)) => rec,
                Ok(None) => {
                    // No thread of ours will ever ask it: cancel it once it is as old as a request
                    // may live, and read it again only if it changes.
                    let born = item
                        .as_ref()
                        .and_then(|i| i.get("createdAt"))
                        .and_then(Value::as_str)
                        .and_then(parse_iso)
                        .or_else(|| {
                            mtime
                                .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs_f64())
                        });
                    let cancel_at = born.map(|b| b + REQUEST_TIMEOUT as f64);
                    if cancel_at.is_some_and(|at| at <= now) {
                        self.cancel_orphan(dir, &id);
                    } else if let Some(m) = mtime {
                        lock(&self.0.items_skip).insert(id, (m, cancel_at));
                    }
                    continue;
                }
                Err(_) => continue,
            };
            if rec.read_only || rec.requests.iter().any(|r| r.id == id) {
                continue;
            }
            if let Some(item) = &item {
                self.handle_locked(tid, items::request_event(item));
            }
        }
    }

    /// Cancel an open engine item whose thread this engine does not know.
    fn cancel_orphan(&self, dir: &std::path::Path, id: &str) {
        lock(&self.0.items_settled).insert(id.to_string());
        if !items::settle(dir, id, "cancelled", None, &iso(wall_now())) && items::is_open(dir, id) {
            eprintln!("awaito-engine: could not cancel item {id} (no such thread)");
        }
    }

    /// Close the awaito_ask item behind a request, if there is one. The engine never asks it again,
    /// even when the write fails; a failure is logged on the thread.
    fn settle_item(&self, tid: &str, req: &Request, status: &str, answer: Option<&str>) {
        let (Some(dir), Some(id)) = (self.0.items_dir.as_deref(), items::item_of(req)) else {
            return;
        };
        lock(&self.0.items_settled).insert(id.to_string());
        if !items::settle(dir, id, status, answer, &iso(wall_now())) && items::is_open(dir, id) {
            eprintln!("awaito-engine: could not mark item {id} {status}");
            let ev = json!({"kind": "item_settle_failed", "id": id, "status": status});
            let _ = self.0.store.append(tid, ev);
        }
    }

    /// Tell the agent that an awaito_ask question got no answer, so it does not wait on it. Only an
    /// idle thread with no other message request: a send would start a turn and close those too.
    fn tell_unanswered(&self, tid: &str, req: &Request, why: &str) {
        if items::item_of(req).is_none() {
            return;
        }
        let Ok(Some(rec)) = self.0.store.get(tid) else {
            return;
        };
        if rec.read_only
            || rec.status != Status::Idle
            || rec
                .requests
                .iter()
                .any(|r| r.response_capability == ResponseCapability::Message)
        {
            return;
        }
        let text = format!("No answer to your question \"{}\": {why}.", req.summary);
        let _ = self.send(tid, &text, SendArgs::default());
    }

    /// The reset time of a paused thread the ticker will auto-resume once that time has passed.
    /// Guards: opt-in per thread, a verified reset not more than RESUME_MAX_AHEAD after the limit
    /// was seen, one try per reset, no open request, the adapter registered.
    fn resume_armed(&self, rec: &Record) -> Option<f64> {
        let limit = rec.limit.clone().unwrap_or_default();
        let reset = rec.resume_at.as_deref().and_then(parse_iso)?;
        if rec.status != Status::Paused
            || !rec.auto_resume
            || rec.read_only
            || !limit.verified
            || !rec.requests.is_empty()
            || rec.resume_tries >= 1
            || self.adapter(&rec.agent).is_none()
        {
            return None;
        }
        let seen_at = parse_iso(&limit.at).unwrap_or(reset);
        (reset - seen_at <= RESUME_MAX_AHEAD).then_some(reset)
    }

    /// Threads that still need this engine running: a turn in flight (starting, running, waiting),
    /// an open request the ticker will expire, a paused thread with a pending auto-resume, or
    /// background work its agent process still runs (exiting would kill that process).
    /// The daemon does not exit for idleness while this is non-empty.
    pub fn live(&self) -> Vec<String> {
        self.live_reasons()
            .into_iter()
            .map(|(rec, _)| rec.id)
            .collect()
    }

    /// `live` with the first reason each thread still needs the engine: "turn", "request",
    /// "resume" or "background". Background work outlives a turn that ended (even in error), so
    /// the thread can look finished while it still blocks an update; callers name it.
    pub fn live_reasons(&self) -> Vec<(Record, &'static str)> {
        self.0
            .store
            .all()
            .into_iter()
            .filter_map(|rec| {
                let why = if rec.status.is_busy() {
                    "turn"
                } else if rec
                    .requests
                    .iter()
                    .any(|r| parse_iso(&r.expires_at).is_some())
                {
                    "request"
                } else if self.resume_armed(&rec).is_some() {
                    "resume"
                } else if rec.background_pending
                    && self
                        .adapter(&rec.agent)
                        .is_some_and(|a| a.is_running(&rec.id))
                {
                    "background"
                } else {
                    return None;
                };
                Some((rec, why))
            })
            .collect()
    }

    /// The armed guards (see `resume_armed`) and a reset that has passed, plus RESUME_DELAY.
    fn resume_due(&self, rec: &Record, now: f64) -> bool {
        let Some(reset) = self.resume_armed(rec) else {
            return false;
        };
        if now < reset + RESUME_DELAY {
            return false;
        }
        let tries = Patch {
            resume_tries: Some(rec.resume_tries + 1),
            ..Patch::default()
        };
        let _ = self.0.store.update(&rec.id, tries);
        let _ = self.0.store.append(
            &rec.id,
            json!({"kind": "auto_resume", "resumeAt": rec.resume_at}),
        );
        if let Err(e) = self.send(&rec.id, RESUME_TEXT, SendArgs::default()) {
            let ev = json!({"kind": "auto_resume_failed", "code": e.code, "message": e.message});
            let _ = self.0.store.append(&rec.id, ev);
            return false;
        }
        true
    }

    /// Idle compaction is on for `tid` (an `agent` thread) in `compaction.json`: the agent's mode is
    /// "cache" (the default for the Claude agents, not "off") and the desktop did not list the
    /// thread under `noIdle` (archived threads). Other agents report no prompt-cache lifetime, so
    /// they stay off.
    fn idle_on(&self, agent: &str, tid: &str) -> bool {
        let Some(file) = &self.0.compaction_file else {
            return false;
        };
        if !supports_idle_compaction(agent) {
            return false;
        }
        let saved = std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let saved = saved.as_ref();
        let skipped = saved
            .and_then(|v| v.get("noIdle"))
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|x| x.as_str() == Some(tid)));
        let mode = saved
            .and_then(|v| v.get(agent))
            .and_then(|a| a.get("idle"))
            .and_then(Value::as_str)
            .unwrap_or("cache");
        mode == "cache" && !skipped
    }

    /// Send `/compact` to an idle Claude thread whose context is at least `IDLE_COMPACT_MIN` tokens
    /// once its prompt cache is about to expire (`IDLE_COMPACT_LEAD` before `cacheAt + cacheTtl`),
    /// so the summary is written from a warm cache and the next message does not pay to re-read
    /// the whole context. Once per idle spell: `context.idleTried` keeps the `cacheAt` tried.
    fn idle_compact_due(&self, rec: &Record, now: f64) -> bool {
        let Some(c) = rec.context.as_ref() else {
            return false;
        };
        let used = c.get("used").and_then(Value::as_u64).unwrap_or(0);
        let ttl = c.get("cacheTtl").and_then(Value::as_f64).unwrap_or(0.0);
        let Some(at_s) = c.get("cacheAt").and_then(Value::as_str) else {
            return false;
        };
        let Some(at) = parse_iso(at_s) else {
            return false;
        };
        let end = at + ttl;
        if used < IDLE_COMPACT_MIN
            || ttl <= 0.0
            || now < end - idle_compact_lead(ttl)
            || now > end - IDLE_COMPACT_LATEST
            || c.get("idleTried").and_then(Value::as_str) == Some(at_s)
            || rec.status != Status::Idle
            || !rec.requests.is_empty()
            || rec.background_pending
            || rec.parent_thread_id.is_some()
            || rec.hidden.is_some()
            || rec.moved_to.is_some()
            || rec.session.as_deref().is_none_or(str::is_empty)
            || rec.last_user.trim() == "/compact"
            || !self.idle_on(&rec.agent, &rec.id)
        {
            return false;
        }
        let mut tried = c.clone();
        tried["idleTried"] = json!(at_s);
        // the desktop reads this to keep the compaction turn quiet (no finished alert)
        tried["idleCompactAt"] = json!(iso(self.now()));
        let _ = self.0.store.update(
            &rec.id,
            Patch {
                context: Some(Some(tried)),
                ..Patch::default()
            },
        );
        let args = SendArgs {
            idle_compact: true,
            ..SendArgs::default()
        };
        if let Err(e) = self.send(&rec.id, "/compact", args) {
            let ev = json!({"kind": "idle_compact_failed", "code": e.code, "message": e.message});
            let _ = self.0.store.append(&rec.id, ev);
            return false;
        }
        true
    }

    /// Run `tick` every `interval` seconds on a background thread until `shutdown`.
    pub fn run_ticker(&self, interval: f64) {
        let mut slot = lock(&self.0.ticker);
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let weak = Arc::downgrade(&self.0);
        let handle = thread::Builder::new()
            .name("awaito-engine-tick".into())
            .spawn(move || {
                loop {
                    let Some(inner) = weak.upgrade() else { return };
                    let eng = Engine(inner);
                    if eng.0.tick_stop.wait(interval) {
                        return;
                    }
                    eng.tick(None, None);
                }
            })
            .ok();
        *slot = handle;
    }

    // --- events from adapters ------------------------------------------------------------------

    /// Take one event an adapter emitted for `tid`: log it and change the record to match.
    pub fn handle(&self, tid: &str, event: Value) {
        let _g = self.0.ev_mu.guard();
        self.handle_locked(tid, event);
    }

    /// A `partial` event: the main thread's block in progress (`block`: text or thinking, `text`:
    /// all of it so far) becomes `View.partial`. Kept in memory only. Change notifications are
    /// coalesced to one per `PARTIAL_EVERY`, the last one sent when the window ends.
    fn partial(&self, tid: &str, ev: &Map<String, Value>) {
        if ev.get("parent").is_some_and(|p| !p.is_null()) {
            return; // a subagent's words stay in its own steps
        }
        let Some(block @ ("text" | "thinking")) = ev.get("block").and_then(Value::as_str) else {
            return;
        };
        let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
        let visible = !text.trim().is_empty();
        if lock(&self.0.mu)
            .partial
            .get(tid)
            .is_none_or(|p| p.check_recovery && visible)
        {
            // Never read the record on every token. Whitespace alone is not progress.
            let Ok(Some(rec)) = self.0.store.get(tid) else {
                return;
            };
            let mut patch = Patch::default();
            recover(&rec, block, text, &mut patch);
            if !patch.is_empty() {
                let _ = self.0.store.update(tid, patch);
            }
        }
        self.touch(tid, true);
        let now = Instant::now();
        let later = {
            let mut t = lock(&self.0.mu);
            let p = t.partial.entry(tid.to_string()).or_default();
            p.check_recovery = !visible;
            p.block = Some((block.to_string(), text.to_string()));
            match p.sent {
                Some(at) if now.duration_since(at) < PARTIAL_EVERY => {
                    if p.dirty {
                        return; // a timer already waits for this window
                    }
                    p.dirty = true;
                    Some(at + PARTIAL_EVERY - now)
                }
                _ => {
                    p.sent = Some(now);
                    p.dirty = false;
                    None
                }
            }
        };
        match later {
            None => self.0.store.notify(tid),
            Some(wait) => {
                let weak: Weak<Inner> = Arc::downgrade(&self.0);
                let id = tid.to_string();
                let spawned =
                    thread::Builder::new()
                        .name("awaito-partial".into())
                        .spawn(move || {
                            thread::sleep(wait);
                            if let Some(inner) = weak.upgrade() {
                                Engine(inner).flush_partial(&id);
                            }
                        });
                if spawned.is_err() {
                    self.flush_partial(tid); // no timer: notify now rather than never
                }
            }
        }
    }

    /// The window of a coalesced `partial` change ended: notify once if the block changed since.
    fn flush_partial(&self, tid: &str) {
        let due = {
            let mut t = lock(&self.0.mu);
            match t.partial.get_mut(tid) {
                Some(p) if p.dirty => {
                    p.dirty = false;
                    p.sent = Some(Instant::now());
                    p.block.is_some()
                }
                _ => false,
            }
        };
        if due {
            self.0.store.notify(tid);
        }
    }

    /// The block in progress ended (its final event came); `gone`: the turn ended too, so the
    /// throttle state goes as well.
    fn end_partial(&self, tid: &str, gone: bool) {
        let mut t = lock(&self.0.mu);
        if gone {
            t.partial.remove(tid);
        } else if let Some(p) = t.partial.get_mut(tid) {
            p.block = None;
            p.dirty = false;
        }
    }

    /// Live requests are settled when their turn ends: logged as stale, removed from the record. A
    /// "message" request stays open: the next user message answers it. Some(kept) when any closed.
    fn close_requests(&self, tid: &str, rec: &Record, reason: &str) -> Option<Vec<Request>> {
        self.close_requests_but(tid, rec, reason, &[])
    }

    /// `close_requests`, except the live requests in `open`: the agent still waits on those after
    /// its turn ended (background work asks them).
    fn close_requests_but(
        &self,
        tid: &str,
        rec: &Record,
        reason: &str,
        open: &[&str],
    ) -> Option<Vec<Request>> {
        let (keep, close): (Vec<Request>, Vec<Request>) =
            rec.requests.iter().cloned().partition(|r| {
                r.response_capability == ResponseCapability::Message
                    || open.contains(&r.id.as_str())
            });
        for r in &close {
            let _ = self.0.store.append(
                tid,
                json!({"kind": "request_stale", "id": r.id, "reason": reason}),
            );
        }
        (!close.is_empty()).then_some(keep)
    }

    fn request(&self, tid: &str, rec: &Record, event: &Map<String, Value>) -> Patch {
        let rid = event
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let rtype = event
            .get("type")
            .and_then(Value::as_str)
            .and_then(RequestType::parse);
        let cap = match event.get("response_capability").filter(|v| truthy(v)) {
            None => Some(ResponseCapability::Live),
            Some(v) => v.as_str().and_then(ResponseCapability::parse),
        };
        let (Some(rid), Some(rtype), Some(cap)) = (rid, rtype, cap) else {
            let id = event.get("id").cloned().unwrap_or(Value::Null);
            let ev =
                json!({"kind": "request_rejected", "id": id, "why": "bad id, type or capability"});
            let _ = self.0.store.append(tid, ev);
            return Patch::default();
        };
        if rec.requests.iter().any(|r| r.id == rid) {
            return Patch::default();
        }
        let caps = self.caps_for(rec);
        let channel = if rtype == RequestType::Question {
            caps.questions
        } else {
            caps.approvals
        };
        let from_item = event
            .get("payload")
            .and_then(|p| p.get("source"))
            .and_then(Value::as_str)
            == Some(items::SOURCE)
            && cap == ResponseCapability::Message;
        if channel == Channel::None && !from_item {
            let ev =
                json!({"kind": "request_rejected", "id": rid, "why": "capability not declared"});
            let _ = self.0.store.append(tid, ev);
            return Patch::default();
        }
        let payload = event
            .get("payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let timeout = if rec.request_timeout != 0 {
            rec.request_timeout
        } else {
            REQUEST_TIMEOUT
        } as f64;
        let now = self.now();
        let latest = now + timeout;
        let expires = event
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_iso)
            .unwrap_or(latest)
            .min(latest);
        let options: Vec<Value> = event
            .get("options")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|o| o.is_object() && is_true(o.get("id")))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let summary = text_of(event.get("summary"))
            .or_else(|| text_of(payload.get("tool")))
            .or_else(|| text_of(payload.get("question")))
            .unwrap_or_else(|| rtype.to_string());
        let req = Request {
            id: rid.into(),
            kind: rtype,
            response_capability: cap,
            state: "open".into(),
            summary: chars(&summary, 200),
            payload,
            options,
            created_at: iso(now),
            expires_at: iso(expires),
        };
        let mut requests = rec.requests.clone();
        requests.push(req);
        let mut patch = Patch {
            requests: Some(requests),
            ..Patch::default()
        };
        // Idle: background work asks after the turn ended (claude keeps the process for it)
        let background = rec.status == Status::Idle && cap == ResponseCapability::Live;
        if matches!(rec.status, Status::Starting | Status::Running) || background {
            patch.status = Some(Status::Waiting);
        }
        patch
    }

    fn limit(&self, event: &Map<String, Value>) -> Limit {
        let rejected = event
            .get("info")
            .and_then(|i| i.get("status"))
            .and_then(Value::as_str)
            == Some("rejected");
        let state = text_of(event.get("state"))
            .unwrap_or_else(|| if rejected { "blocked" } else { "warning" }.into());
        let reset_at = event
            .get("reset_at")
            .and_then(Value::as_str)
            .map(String::from);
        let source = match event.get("source").and_then(Value::as_str) {
            Some(s @ ("structured" | "text")) => s.to_string(),
            _ => "structured".into(),
        };
        Limit {
            scope: text_of(event.get("scope")).unwrap_or_else(|| "unknown".into()),
            verified: is_true(event.get("verified"))
                && reset_at.as_deref().and_then(parse_iso).is_some(),
            reset_at,
            source,
            state: match state.as_str() {
                "blocked" => LimitState::Blocked,
                _ => LimitState::Warning,
            },
            info: event.get("info").filter(|v| !v.is_null()).cloned(),
            at: iso(self.now()),
        }
    }

    fn handle_locked(&self, tid: &str, event: Value) {
        let Value::Object(ev) = event else { return };
        let kind = ev
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if kind == "partial" {
            self.partial(tid, &ev); // ephemeral: never logged
            return;
        }
        // a main-thread block's final event (or the turn's end) clears the block in progress,
        // before the event is logged, so a reader never sees both
        if ev.get("parent").is_none_or(Value::is_null) {
            match kind.as_str() {
                "text" | "thinking" | "tool" => self.end_partial(tid, false),
                "finished" | "error" => self.end_partial(tid, true),
                _ => {}
            }
        }
        if self.0.store.append(tid, Value::Object(ev.clone())).is_err() {
            return; // no such thread: nothing to log against
        }
        let Ok(Some(rec)) = self.0.store.get(tid) else {
            return;
        };
        // a context number, a compaction or a thought is the model at work too
        let busy = matches!(
            kind.as_str(),
            "context" | "compaction" | "step" | "tool_result" | "thinking"
        );
        self.touch(tid, busy || PROGRESS.contains(&kind.as_str()));
        let mut f = Patch::default();
        let warning = advisory(&rec);
        match self.watch(tid, &kind, &ev) {
            Some(ToolOutcome::Suspected(hit))
                if rec.looping.is_none() || warning == Some("compact") =>
            {
                f.looping = Some(Some(self.suspect(tid, hit)));
            }
            Some(ToolOutcome::Progress) if warning.is_some() => f.looping = Some(None),
            _ if ev.get("parent").is_none_or(Value::is_null) => {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                recover(&rec, &kind, text, &mut f);
            }
            _ => {}
        }
        match kind.as_str() {
            "retry" => {
                let mut r = json!({"at": iso(self.now())});
                for k in ["attempt", "maxAttempts", "delayMs"] {
                    if let Some(n) = ev.get(k).and_then(Value::as_u64) {
                        r[k] = json!(n);
                    }
                }
                if let Some(info) = ev.get("errorInfo").filter(|i| i.is_object()) {
                    r["kind"] = info["kind"].clone();
                    r["message"] = info["message"].clone();
                }
                f.retry = Some(Some(r));
            }
            "context" => {
                if let Some(mut c) = context(&ev, &iso(self.now())) {
                    // the prompt-cache lifetime outlives one model call (see `cache_stamp`), and the
                    // idle-compaction marks outlive the compaction's own context events
                    for k in ["cacheTtl", "idleTried", "idleCompactAt"] {
                        if let Some(x) = rec.context.as_ref().and_then(|p| p.get(k)) {
                            c[k] = x.clone();
                        }
                    }
                    f.context = Some(Some(c));
                }
            }
            "compaction" => {
                let at = iso(self.now());
                if let Some(mut list) = health::compactions(rec.compactions.as_ref(), &ev, &at) {
                    // Adjacent turns can share the same second in the persisted timestamps.
                    if let Some(last) = list.as_array_mut().and_then(|a| a.last_mut()) {
                        last["turn"] = json!(rec.turns + 1);
                    }
                    let window = rec
                        .context
                        .as_ref()
                        .and_then(|c| c.get("window"))
                        .and_then(Value::as_u64)
                        .unwrap_or(health::WINDOW_ASSUMED);
                    let start = rec.turn_started_at.as_deref().and_then(parse_iso);
                    if rec.looping.is_none()
                        && let Some(hit) = health::compact_loop(&list, window, start, parse_iso)
                    {
                        f.looping = Some(Some(self.suspect(tid, hit)));
                    }
                    f.compactions = Some(Some(list));
                }
                // the context drops to the size after at once, before the next model call
                if let (Some(after), Some(cur)) = (
                    ev.get("after").and_then(Value::as_u64),
                    rec.context.as_ref(),
                ) {
                    let mut c = cur.clone();
                    c["used"] = json!(after);
                    c["at"] = json!(at);
                    f.context = Some(Some(c));
                }
            }
            "session" => {
                if let Some(s) = text_of(ev.get("session")) {
                    f.session = Some(Some(s));
                }
                if let Some(m) = text_of(ev.get("model")) {
                    f.model = Some(Some(m));
                }
                if let Some(v) = text_of(ev.get("provider_version")) {
                    f.agent_version = Some(chars(&v, 80));
                }
                if let Some(v) = text_of(ev.get("session_file")) {
                    f.session_file = Some(v);
                }
                if let Some(c) = ev.get("capabilities").filter(|c| c.is_object()) {
                    f.capabilities = Some(Some(c.clone()));
                }
                if rec.status == Status::Starting {
                    f.status = Some(Status::Running);
                }
            }
            "text" => {
                if let Some(t) = text_of(ev.get("text")) {
                    f.last_agent = Some(t);
                }
            }
            "tool" => {
                let s = text_of(ev.get("summary"))
                    .or_else(|| text_of(ev.get("name")))
                    .unwrap_or_default();
                f.activity = Some(chars(&s, 160));
                // a subagent's own tool call (adapter_claude marks sidechain frames with `parent`)
                if let Some(p) = ev.get("parent").and_then(Value::as_str) {
                    let up = json!({"id": p, "state": "running", "action": s});
                    let at = iso(self.now());
                    if let Some(list) =
                        subagents(rec.subagents.as_ref(), up.as_object().unwrap(), &at)
                    {
                        f.subagents = Some(Some(list));
                    }
                }
            }
            "subagent" => {
                // a Task or Agent call of the main thread started or ended (adapter_claude)
                if let Some(list) = subagents(rec.subagents.as_ref(), &ev, &iso(self.now())) {
                    f.subagents = Some(Some(list));
                }
            }
            "background" => {
                // background work began or ended with no turn of ours in flight (adapter_claude)
                let on = ev.get("background_pending").is_some_and(truthy);
                if on != rec.background_pending {
                    f.background_pending = Some(on);
                }
                if !on && !rec.status.is_busy() && !rec.activity.is_empty() {
                    f.activity = Some(String::new()); // the background now line is over
                }
            }
            "activity" => {
                // a now line that is not a tool; an empty `text` clears it
                let s = text_of(ev.get("text")).unwrap_or_default();
                f.activity = Some(chars(&s, 160));
            }
            "limit" => {
                let limit = self.limit(&ev);
                if limit.reset_at != rec.limit.as_ref().and_then(|l| l.reset_at.clone()) {
                    f.resume_tries = Some(0);
                }
                f.limit = Some(Some(limit));
            }
            "request" => f = self.request(tid, &rec, &ev),
            "request_closed" => {
                let id = ev.get("id").and_then(Value::as_str);
                let left: Vec<Request> = rec
                    .requests
                    .iter()
                    .filter(|r| Some(r.id.as_str()) != id)
                    .cloned()
                    .collect();
                if left.len() != rec.requests.len() {
                    if left.is_empty() && rec.status == Status::Waiting {
                        f.status = Some(self.drained(tid));
                    }
                    f.requests = Some(left);
                }
            }
            "finished" | "error" => {
                let (armed, stopping) = {
                    let t = lock(&self.0.mu);
                    (
                        t.pending.get(tid).copied().unwrap_or(0) > 0,
                        t.stopping.contains(tid),
                    )
                };
                if !armed {
                    // a duplicate or late end with no turn waiting (or a turn the agent ran by
                    // itself for background work): logged above; only background_pending is kept
                    if let Some(b) = ev.get("background_pending") {
                        let on = truthy(b);
                        let mut patch = Patch {
                            background_pending: Some(on),
                            ..Patch::default()
                        };
                        if !on && !rec.status.is_busy() && !rec.activity.is_empty() {
                            patch.activity = Some(String::new()); // the background now line is over
                        }
                        let _ = self.0.store.update(tid, patch);
                    }
                    return;
                }
                let left = self.disarm(tid);
                let reason = ev.get("stop_reason").and_then(Value::as_str).unwrap_or("");
                let limit = rec.limit.clone().unwrap_or_default();
                let ok = is_true(ev.get("ok"));
                let fin = if kind == "error" {
                    f.error = Some(chars(
                        &text_of(ev.get("message")).unwrap_or_else(|| "error".into()),
                        500,
                    ));
                    Status::Error
                } else if is_true(ev.get("stopped"))
                    || matches!(reason, "stopped" | "interrupted" | "cancelled")
                    || (stopping && !ok)
                {
                    Status::Stopped
                } else if reason == "limit" || limit.state == LimitState::Blocked {
                    f.resume_at = Some(if limit.verified {
                        limit.reset_at.clone()
                    } else {
                        None
                    });
                    Status::Paused
                } else if ok {
                    Status::Idle
                } else {
                    f.error = Some(chars(
                        &text_of(ev.get("error")).unwrap_or_else(|| "turn failed".into()),
                        500,
                    ));
                    Status::Error
                };
                let cur = f.context.clone().flatten().or_else(|| rec.context.clone());
                if let Some(c) = cache_stamp(cur, ev.get("usage"), &iso(self.now())) {
                    f.context = Some(Some(c));
                }
                if left == 0 {
                    let open: Vec<&str> = ev
                        .get("open_requests")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let kept = self.close_requests_but(tid, &rec, "turn_ended", &open);
                    let waits = kept.as_ref().unwrap_or(&rec.requests).iter().any(|r| {
                        r.response_capability == ResponseCapability::Live
                            && open.contains(&r.id.as_str())
                    });
                    // the turn is over, but background work still waits on an answer
                    f.status = Some(if waits && fin == Status::Idle {
                        Status::Waiting
                    } else {
                        fin
                    });
                    f.activity = Some(String::new());
                    if let Some(keep) = kept {
                        f.requests = Some(keep);
                    }
                }
                if let Some(t) = text_of(ev.get("text")) {
                    f.last_agent = Some(t);
                }
                f.last_error = last_error(&ev, fin, &f.error, &rec, &iso(self.now()));
                // claude's own breaker: the context refilled right after compacting, again and again
                let breaker = ev
                    .get("errorInfo")
                    .and_then(|i| i.get("code"))
                    .and_then(Value::as_str)
                    == Some("rapid_refill_breaker");
                if breaker && (rec.looping.is_none() || advisory(&rec).is_some()) {
                    let hit = json!({"kind": "compact", "rule": "breaker", "count": 0});
                    f.looping = Some(Some(self.suspect(tid, hit)));
                }
                if rec.retry.is_some() {
                    f.retry = Some(None);
                }
                if is_true(ev.get("costUsd"))
                    && let Some(c) = ev.get("costUsd").and_then(Value::as_f64)
                {
                    f.cost_usd = Some(round_to(rec.cost_usd + c, 6));
                }
                if let Some(u) = ev.get("usage").filter(|u| u.is_object()) {
                    f.usage = Some(Some(u.clone()));
                }
                if let Some(b) = ev.get("background_pending") {
                    f.background_pending = Some(truthy(b));
                }
                f.turns = Some(rec.turns + 1);
            }
            _ => {}
        }
        if !f.is_empty() {
            if (matches!(f.retry, Some(Some(_))) || matches!(f.looping, Some(Some(_))))
                && let Some(p) = lock(&self.0.mu).partial.get_mut(tid)
            {
                p.check_recovery = true;
            }
            if f.status.is_some_and(|s| !rec.status.can_become(s)) {
                f.status = None;
            }
            let _ = self.0.store.update(tid, f);
        }
        if kind == "finished" || kind == "error" {
            self.wake(tid);
        }
    }
}

/// `record.context` from a `context` event: `{used, window, threshold?, source, at}`.
/// Idle threads below this many tokens are cheap to re-read cold, so they are not compacted
/// (Claude Code's own idle compaction uses the same line).
const IDLE_COMPACT_MIN: u64 = 200_000;
/// Do not start an idle compaction this close to the expiry: claude may not resume in time.
const IDLE_COMPACT_LATEST: f64 = 20.0;

/// How long before the prompt cache expires an idle compaction starts: 5 minutes of a 1 hour
/// cache, 90 seconds of a 5 minute one. The cache lifetime counts from the last model call, which
/// ends a little before the turn does.
fn idle_compact_lead(ttl: f64) -> f64 {
    (ttl * 0.3).min(300.0)
}

/// `record.context` after a turn ended: `cacheTtl`, the prompt-cache lifetime the turn's
/// `usage.cache_creation` shows (3600 or 300 seconds; a turn that only read the cache keeps the
/// last one), and `cacheAt`, when the turn ended. None when no lifetime is known.
fn cache_stamp(cur: Option<Value>, usage: Option<&Value>, at: &str) -> Option<Value> {
    let mut c = cur?;
    let made = |k: &str| {
        usage
            .and_then(|u| u.get("cache_creation"))
            .and_then(|x| x.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    };
    let ttl = if made("ephemeral_1h_input_tokens") {
        3600
    } else if made("ephemeral_5m_input_tokens") {
        300
    } else {
        c.get("cacheTtl").and_then(Value::as_u64)?
    };
    usage?;
    c["cacheTtl"] = json!(ttl);
    c["cacheAt"] = json!(at);
    Some(c)
}

fn context(ev: &Map<String, Value>, at: &str) -> Option<Value> {
    let used = ev.get("used").and_then(Value::as_u64)?;
    let window = ev
        .get("window")
        .and_then(Value::as_u64)
        .filter(|w| *w > 0)
        .unwrap_or(health::WINDOW_ASSUMED);
    let mut c = json!({"used": used, "window": window,
        "source": ev.get("source").and_then(Value::as_str).unwrap_or("wire"), "at": at});
    if let Some(t) = ev.get("threshold").and_then(Value::as_u64) {
        c["threshold"] = json!(t);
    }
    Some(c)
}

/// `record.lastError` after a turn ended with `fin`: the adapter's `errorInfo`, else a kind read
/// from the error text; cleared by a turn that ended well; left alone after a stop.
fn last_error(
    ev: &Map<String, Value>,
    fin: Status,
    error: &Option<String>,
    rec: &Record,
    at: &str,
) -> Option<Option<Value>> {
    match fin {
        Status::Error | Status::Paused => {
            let mut info = ev
                .get("errorInfo")
                .filter(|i| i.is_object())
                .cloned()
                .unwrap_or_else(|| {
                    let msg = error.clone().unwrap_or_default();
                    health::error_info(&health::Failure {
                        message: &msg,
                        blocked: fin == Status::Paused,
                        ..health::Failure::default()
                    })
                });
            if fin == Status::Paused {
                info["kind"] = json!("usage_limit"); // the engine paused it on a blocked window
            }
            info["at"] = json!(at);
            Some(Some(info))
        }
        Status::Idle | Status::Waiting if rec.last_error.is_some() => Some(None),
        _ => None,
    }
}

/// Subagents kept on a record; the oldest finished ones go first.
pub const SUBAGENTS_MAX: usize = 24;

/// `record.subagents` after one `subagent` event, or None when nothing changes. A start adds
/// `{id, name, type?, prompt?, action?, state: running, startedAt}`; an end sets `state` (done,
/// failed or stopped) and `endedAt` on the matching entry. `prompt`, `action` and `result` on any
/// event for a known id merge in. An ended state is sticky; an end for an unknown id or a repeated
/// bare start changes nothing.
pub fn subagents(cur: Option<&Value>, ev: &Map<String, Value>, at: &str) -> Option<Value> {
    let id = ev
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let state = ev.get("state").and_then(Value::as_str)?;
    if !matches!(state, "running" | "done" | "failed" | "stopped") {
        return None;
    }
    let mut list: Vec<Value> = cur.and_then(Value::as_array).cloned().unwrap_or_default();
    let pos = list
        .iter()
        .position(|s| s.get("id").and_then(Value::as_str) == Some(id));
    match (pos, state) {
        (None, "done" | "failed" | "stopped") => return None,
        // a detail (the model) for a subagent this thread never started (a subagent's own subagent)
        (None, _) if ev.get("name").is_none() && ev.get("type").is_none() && ev.get("model").is_some() => {
            return None;
        }
        (Some(i), _) => {
            // details (prompt, current action, result) merge in; an ended state never changes
            let before = list[i].clone();
            for (k, n) in [("prompt", 2000), ("action", 160), ("result", 4000), ("model", 60)] {
                if let Some(v) = ev.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()) {
                    list[i][k] = json!(chars(v, n));
                }
            }
            if state != "running" && before.get("state").and_then(Value::as_str) == Some("running")
            {
                list[i]["state"] = json!(state);
                list[i]["endedAt"] = json!(at);
            }
            if list[i] == before {
                return None;
            }
        }
        (None, _) => {
            let name = ev
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Subagent");
            let mut s =
                json!({"id": id, "name": chars(name, 80), "state": "running", "startedAt": at});
            if let Some(t) = ev
                .get("type")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                s["type"] = json!(chars(t, 60));
            }
            for (k, n) in [("prompt", 2000), ("action", 160), ("model", 60), ("requested", 60)] {
                if let Some(v) = ev.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()) {
                    s[k] = json!(chars(v, n));
                }
            }
            list.push(s);
            while list.len() > SUBAGENTS_MAX {
                let old = list
                    .iter()
                    .position(|s| s.get("state").and_then(Value::as_str) != Some("running"))
                    .unwrap_or(0);
                list.remove(old);
            }
        }
    }
    Some(Value::Array(list))
}

/// A new turn starts: an old blocked limit no longer pauses the thread when this turn ends.
fn unblocked(limit: Limit) -> Limit {
    if limit.state == LimitState::Blocked {
        Limit {
            state: LimitState::Cleared,
            ..limit
        }
    } else {
        limit
    }
}

#[cfg(test)]
mod subagent_tests {
    use super::*;

    fn ev(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn model_merges_in_and_never_starts_a_subagent() {
        let a = subagents(
            None,
            &ev(json!({"id": "t1", "name": "Scan", "state": "running", "requested": "haiku"})),
            "T0",
        );
        let b = subagents(a.as_ref(), &ev(json!({"id": "t1", "state": "running", "model": "claude-haiku-5-5"})), "T1")
            .unwrap();
        assert_eq!(b[0]["model"], "claude-haiku-5-5");
        assert_eq!(b[0]["requested"], "haiku");
        assert_eq!(b[0]["state"], "running");
        assert!(subagents(Some(&b), &ev(json!({"id": "t9", "state": "running", "model": "m"})), "T2").is_none());
    }

    #[test]
    fn start_then_end_sets_state_and_end_time() {
        let a = subagents(
            None,
            &ev(json!({"id": "t1", "name": "  ", "state": "running"})),
            "T0",
        )
        .unwrap();
        assert_eq!(
            a,
            json!([{"id": "t1", "name": "Subagent", "state": "running", "startedAt": "T0"}])
        );
        let b = subagents(Some(&a), &ev(json!({"id": "t1", "state": "done"})), "T1").unwrap();
        assert_eq!(b[0]["state"], "done");
        assert_eq!(b[0]["endedAt"], "T1");
        // a second end, an unknown id, a repeated start and a bad state change nothing
        assert!(subagents(Some(&b), &ev(json!({"id": "t1", "state": "failed"})), "T2").is_none());
        assert!(subagents(Some(&b), &ev(json!({"id": "t9", "state": "done"})), "T2").is_none());
        assert!(subagents(Some(&a), &ev(json!({"id": "t1", "state": "running"})), "T2").is_none());
        assert!(subagents(Some(&a), &ev(json!({"id": "t1", "state": "maybe"})), "T2").is_none());
    }

    #[test]
    fn details_merge_and_an_ended_state_is_sticky() {
        let a = subagents(
            None,
            &ev(json!({"id": "t1", "name": "x", "state": "running", "prompt": "Do it."})),
            "T0",
        )
        .unwrap();
        assert_eq!(a[0]["prompt"], "Do it.");
        let b = subagents(
            Some(&a),
            &ev(json!({"id": "t1", "state": "running", "action": "Read a.ts"})),
            "T1",
        )
        .unwrap();
        assert_eq!(
            (b[0]["action"].as_str(), b[0]["state"].as_str()),
            (Some("Read a.ts"), Some("running"))
        );
        let c = subagents(
            Some(&b),
            &ev(json!({"id": "t1", "state": "done", "result": "ok"})),
            "T2",
        )
        .unwrap();
        assert_eq!(
            (c[0]["state"].as_str(), c[0]["result"].as_str()),
            (Some("done"), Some("ok"))
        );
        // a later running or failed frame never reopens it
        assert!(subagents(Some(&c), &ev(json!({"id": "t1", "state": "failed"})), "T3").is_none());
        let d = subagents(
            Some(&c),
            &ev(json!({"id": "t1", "state": "running", "action": "late"})),
            "T3",
        )
        .unwrap();
        assert_eq!(d[0]["state"], "done");
    }

    #[test]
    fn the_list_drops_finished_ones_first() {
        let mut cur = subagents(
            None,
            &ev(json!({"id": "r0", "name": "keep", "state": "running"})),
            "T",
        )
        .unwrap();
        for i in 1..=SUBAGENTS_MAX {
            let id = format!("d{i}");
            cur = subagents(
                Some(&cur),
                &ev(json!({"id": id, "name": "x", "state": "running"})),
                "T",
            )
            .unwrap();
            cur = subagents(Some(&cur), &ev(json!({"id": id, "state": "done"})), "T").unwrap();
        }
        let a = cur.as_array().unwrap();
        assert_eq!(a.len(), SUBAGENTS_MAX);
        assert_eq!(a[0]["id"], "r0");
        assert_eq!(a[1]["id"], "d2");
    }
}

/// The context a moved thread starts on when the caller sends no summary: the title, the last
/// request and the end of the last reply, from the record alone. The panel sends a fuller one.
pub fn move_summary(rec: &Record) -> String {
    let from = crate::store::short(&rec.agent, 40, false);
    let mut out = format!(
        "You pick up a thread that started in {from}: \"{}\".\n",
        if rec.title.is_empty() {
            "Untitled"
        } else {
            rec.title.as_str()
        }
    );
    if !rec.last_user.trim().is_empty() {
        out.push_str(&format!("\nThe request: {}\n", rec.last_user.trim()));
    }
    if !rec.last_agent.trim().is_empty() {
        out.push_str(&format!("\nWhere it stood: {}\n", rec.last_agent.trim()));
    }
    out.push_str("\nContinue from there. First say in 3 lines what you pick up.");
    out
}

fn supports_idle_compaction(agent: &str) -> bool {
    matches!(agent, "claude" | "claude-work" | "claude-personal")
        || agent.strip_prefix("claude-x").is_some_and(|suffix| {
            suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

#[test]
fn idle_compaction_recognizes_only_claude_accounts() {
    for id in ["claude", "claude-personal", "claude-work", "claude-x1234abcd"] {
        assert!(supports_idle_compaction(id), "{id}");
    }
    for id in ["claude-other", "claude-x", "claude-x1234567z", "codex-x1234abcd", "acp-42"] {
        assert!(!supports_idle_compaction(id), "{id}");
    }
}
