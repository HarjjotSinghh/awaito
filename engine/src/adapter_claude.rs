//! The Claude Code adapter (engine/ENGINE.md, "How the Claude Code adapter will fit"; wire protocol in
//! docs/SPIKE-STDIO.md).
//!
//! One long-lived `claude -p --input-format stream-json --output-format stream-json --verbose
//! --permission-prompt-tool stdio` child per running thread. The first turn starts it with
//! `--session-id <preset id>`; a thread whose process has exited comes back with `--resume <id>`.
//!
//! - Every child gets an `initialize` control request first. User lines written before its reply
//!   wait in an outbox. The account data in the reply (email, organization) is never kept.
//! - A reader thread per child turns stdout lines into engine events: `system/init` to `session`,
//!   assistant text and `tool_use` to `text` and `tool`, `rate_limit_event` to `limit`,
//!   `can_use_tool` to `request`, `control_cancel_request` to `request_closed`, `result` to
//!   `finished`. A `thinking` content block with text becomes a `thinking` event (in stream
//!   order, `parent` set for a subagent's); hook and `thinking_tokens` lines are skipped; task
//!   lines only track running tasks. With `--include-partial-messages`, the main thread's
//!   `stream_event` text and thinking deltas become `partial` events (the block so far).
//! - Asks outlive the turn's `result`: background tasks (subagents with `run_in_background`) keep
//!   asking after it, so `finished` lists them in `open_requests` and they stay answerable. Idle
//!   exit never closes stdin while an ask is open or a task runs.
//! - Steer writes a user line into the running turn; claude folds it in (spike: no extra `result`).
//! - Soft interrupt is the stdio `interrupt` control request. The turn ends `error_during_execution`,
//!   reported as `finished` with `stop_reason: interrupted`; the process stays warm.
//! - Stop closes stdin, waits the grace window, then kills the process group.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::adapter::{
    Adapter, AdapterError, Answer, Availability, Emit, Fork, ForkPoint, Interrupt, ModelCache,
    Rehome, Respond, RunSpec, SessionInfo, Sessions, Steer, Waiting, clip_tool_text, fork_cut,
    probe_json, tool_result_fields,
};
use crate::health;
use crate::store::realpath;
use crate::sync::{Flag, lock};
use crate::time::{iso, now};
use crate::types::{Access, Decision, InterruptLevel, RequestType};

/// How to run `claude`. The binary path is a field so tests can point it at a fake.
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    /// The `claude` executable (a bare name is looked up on PATH).
    pub bin: PathBuf,
    /// Extra environment for every child.
    pub env: Vec<(String, String)>,
    /// Extra arguments for every turn process, after the adapter's own.
    pub extra_args: Vec<String>,
    /// Seconds between closing stdin and killing the process group on stop.
    pub stop_grace: f64,
    /// Close a child that has been idle this many seconds; None keeps it until stop or shutdown.
    pub idle_exit: Option<f64>,
    /// Claude's config folder (session files live in `<dir>/projects`). None reads
    /// `CLAUDE_CONFIG_DIR` from `env` or the process, then falls back to `~/.claude`.
    pub config_dir: Option<PathBuf>,
    /// The awaito MCP server for every thread this adapter runs (questions without the footer).
    /// None leaves it out.
    pub ask: Option<AskTool>,
    /// Seconds to wait for claude to answer a `set_model` or `apply_flag_settings` request. With no
    /// answer by then (a CLI that predates them) the switch falls back to a new child.
    pub control_timeout: f64,
    /// Ask claude for its thinking as text (`showThinkingSummaries`, passed with `--settings`), so
    /// thinking blocks reach the transcript as `thinking` events. Off, claude 2.1 sends thinking
    /// blocks with empty text and the adapter has nothing to show.
    pub thinking_summaries: bool,
    /// The desktop's `compaction.json`: `{<adapter name>: {autoCompactWindow: tokens}}` sets
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` for each new child. Read at every launch, so a change
    /// applies from the thread's next process. None leaves claude's own default.
    pub compaction_file: Option<PathBuf>,
}

/// The awaito MCP server (`core/mcp_server.py`) added to each Claude thread Awaito starts, so the agent
/// can ask the user through `awaito_ask`. The engine turns the item into an Inbox question
/// (src/items.rs) and sends the answer as the thread's next user message.
///
/// It goes in with a plain `--mcp-config` next to the user's own servers; `--strict-mcp-config` is
/// never passed (docs/SPIKE-M1.md, gotcha 4). The server's `env` block carries `AWAITO_HOME` and
/// `AWAITO_THREAD_ID`, so every item it writes belongs to this thread whatever the agent passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskTool {
    /// The Python that runs the server (`-I`, standard library only).
    pub python: PathBuf,
    /// `core/mcp_server.py`.
    pub server: PathBuf,
    /// `$AWAITO_HOME`: items go to `<home>/items`.
    pub home: PathBuf,
}

/// The inline server's name. Not plain `awaito`, which a user-level MCP entry may already use: the
/// config is not strict, so a clash would be ambiguous. Claude keeps the dash in tool names
/// (`mcp__awaito-engine__awaito_ask`, like `mcp__chrome-devtools__click`).
pub const SERVER_NAME: &str = "awaito-engine";

/// Appended to the system prompt of every thread that has the ask tool.
pub const ASK_PROMPT: &str = "This session runs inside Awaito. When you need the user to answer a \
question or make a decision, call the awaito_ask tool (MCP server \"awaito-engine\") with one short \
ask and up to 5 options (put links, codes and amounts the user needs to act in its kit, links as full https URLs, \
and the absolute paths of images, videos, PDFs or pages the user should look at in its files), \
then end your turn right away. Do not call awaito_reply or wait in a loop: the user's \
answer arrives as your next message.";

/// Appended after ASK_PROMPT: the turn report Awaito shows instead of the final reply (docs/OUTCOMES.md).
/// core/report.py reads the block; kept short because every word is output the user's plan pays for.
pub const REPORT_PROMPT: &str = "End every final reply with one fenced block tagged awaito-report \
holding one JSON object, fields left out when empty: {\"state\":\"needs_you|blocked|working|done\",\
\"headline\":\"first outcome, max 140 chars\",\"outcome\":[\"max 3 short bullets\"],\
\"needs_you\":[{\"n\":1,\"kind\":\"approve|choose|chore|answer\",\"q\":\"\",\"options\":[],\"default\":\"\",\
\"kit\":[{\"label\":\"\",\"value\":\"full https link, code or amount\"}],\"files\":[\"absolute paths to look at\"]}],\
\"blockers\":[{\"text\":\"\",\"action\":\"login|payment|credential|other\"}],\
\"next\":{\"text\":\"\",\"est\":\"2 min\"},\"decisions\":0,\"changed\":[\"absolute paths\"],\"links\":[],\
\"proof\":{\"tests\":\"\",\"qa\":\"\",\"not_checked\":[]}}. needs_you repeats what you asked with awaito_ask. \
decisions is the count of your own calls. Short strings only: the user reads this block, not the reply.";

/// The text passed with `--append-system-prompt`.
pub fn appended_prompt() -> String {
    format!("{ASK_PROMPT} {REPORT_PROMPT}")
}

impl AskTool {
    /// The `--mcp-config` JSON for one thread.
    pub fn mcp_config(&self, thread_id: &str) -> Value {
        json!({"mcpServers": {(SERVER_NAME): {
            "type": "stdio",
            "command": self.python.to_string_lossy(),
            "args": ["-I", self.server.to_string_lossy()],
            "env": {"AWAITO_HOME": self.home.to_string_lossy(), "AWAITO_THREAD_ID": thread_id},
        }}})
    }

    /// The claude arguments for one thread. Each takes its value after `=`, so no value list can
    /// swallow a later argument (SPIKE-M1 gotcha 1).
    pub fn args(&self, thread_id: &str) -> Vec<String> {
        vec![
            format!("--mcp-config={}", self.mcp_config(thread_id)),
            // the server's own tools only write Awaito items, so they never need an approval
            format!("--allowedTools=mcp__{SERVER_NAME}"),
            format!("--append-system-prompt={}", appended_prompt()),
        ]
    }
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        ClaudeConfig {
            bin: PathBuf::from("claude"),
            env: vec![],
            extra_args: vec![],
            stop_grace: 3.0,
            idle_exit: Some(900.0),
            config_dir: None,
            ask: None,
            control_timeout: 5.0,
            thinking_summaries: true,
            compaction_file: None,
        }
    }
}

/// Option keys allowed in `RunSpec.options`.
const OPTIONS: [&str; 1] = ["permission_mode"];

/// Claude permission modes, narrowest first, with the access ceiling each needs.
const MODES: [(&str, Access); 4] = [
    ("plan", Access::ReadOnly),
    ("default", Access::Supervised),
    ("acceptEdits", Access::AcceptEdits),
    ("bypassPermissions", Access::Full),
];

fn mode_for(access: Access) -> &'static str {
    match access {
        Access::ReadOnly => "plan",
        Access::Supervised => "default",
        Access::AcceptEdits | Access::Auto => "acceptEdits",
        Access::Full => "bypassPermissions",
    }
}

/// The `--permission-mode` for a turn: the access ceiling's mode, or a narrower `permission_mode`
/// option. A wider one is refused.
fn permission_mode(spec: &RunSpec) -> Result<String, AdapterError> {
    let Some(want) = spec.options.get("permission_mode").and_then(Value::as_str) else {
        return Ok(mode_for(spec.access).into());
    };
    match MODES.iter().find(|(m, _)| *m == want) {
        Some((m, need)) if *need <= spec.access => Ok((*m).into()),
        Some(_) => Err(AdapterError::failed(format!(
            "permission_mode {want} is wider than access {}",
            spec.access
        ))),
        None => Err(AdapterError::failed(format!(
            "permission_mode must be one of plan, default, acceptEdits, bypassPermissions, not {want}"
        ))),
    }
}

/// `realpath` of the cwd with every character that is not a letter or digit turned into `-`.
fn slug(project_path: &str) -> String {
    realpath(project_path)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// A one-line label for a tool call: `Bash: ls`, `Write /x/y.txt`, `Skill code-review`, or the tool name.
/// The result line (core/result.py) reads edited paths and review skills from it.
fn tool_summary(name: &str, input: &Value) -> String {
    let pick = |k: &str| str_of(input, k).filter(|s| !s.is_empty());
    if name == "WebSearch"
        && let Some(query) = pick("query")
    {
        return cut(query, 2048);
    }
    let s = if let Some(c) = pick("command") {
        format!("{name}: {c}")
    } else if let Some(p) = pick("file_path")
        .or_else(|| pick("notebook_path"))
        .or_else(|| pick("path"))
    {
        format!("{name} {p}")
    } else if let Some(p) = pick("pattern")
        .or_else(|| pick("url"))
        .or_else(|| pick("skill"))
    {
        format!("{name} {p}")
    } else if let Some(d) = pick("description") {
        format!("{name}: {d}")
    } else {
        name.to_string()
    };
    cut(&s, 160)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskKind {
    Permission,
    Question,
}

/// An open `can_use_tool` request.
struct Ask {
    kind: AskKind,
    tool: String,
    input: Value,
    suggestions: Option<Value>,
}

struct ProcState {
    /// `initialize` was answered; until then user lines wait in `outbox`.
    ready: bool,
    outbox: Vec<String>,
    /// A turn is in flight (a user line was sent and its `result` has not come).
    turn: bool,
    /// Claude started a turn of its own (a background task finished and claude went on), with no
    /// user line from us. Its `result` ends it.
    auto: bool,
    emit: Option<Emit>,
    /// Open `can_use_tool` requests. They outlive a `result`: a background task (a subagent run
    /// with `run_in_background`) keeps asking after its turn ended, and claude waits on the answer.
    asks: HashMap<String, Ask>,
    /// Tasks claude reported started (`system/task_started`) and not yet ended
    /// (`system/task_notification`).
    tasks: HashSet<String>,
    /// Subagents started by the main thread's Task or Agent tool and not yet reported done, by
    /// tool_use id; the value says it runs in the background (its tool_result comes at once and
    /// `system/task_notification` reports the end).
    subs: HashMap<String, bool>,
    /// The `background_pending` value the engine last heard (from `finished` or `background`).
    /// Outside a turn a change is sent as a `background` event, so the thread leaves "working"
    /// when the last background task ends, and never stays pending once claude is gone.
    bg_told: bool,
    /// The desktop tool binding this child started with (`binding`). None: no binding.
    binding: Option<String>,
    shared_revision: Value,
    /// When the last stdout line came.
    last_line: Instant,
    interrupting: bool,
    stopping: bool,
    /// A rejected rate limit was seen during this turn.
    blocked: bool,
    /// `result.total_cost_usd` is a running total for the process.
    last_total: f64,
    /// A subagent's tool calls by tool_use id, to its subagent (the parent tool_use id), so an
    /// ask for one of them names the subagent. Bounded; cleared when full.
    tool_parent: HashMap<String, String>,
    /// `result.duration_api_ms` is a running total for the process too.
    last_api_ms: u64,
    turns_done: u64,
    version: Option<String>,
    /// The access ceiling of the current turn; accept-for-session rules never widen it.
    access: Access,
    /// The model and effort the child runs: its `--model` and `--effort`, then whatever a
    /// `set_model` or `apply_flag_settings` request of ours switched it to.
    model: Option<String>,
    effort: Option<String>,
    /// The `--permission-mode` the child runs, then whatever a `set_permission_mode` request of
    /// ours switched it to. None until a child starts.
    mode: Option<String>,
    /// The model claude reported in its last `system/init` or `set_model` answer (the full id of
    /// an alias).
    seen_model: Option<String>,
    /// The thread moved to another model or effort that this child could not switch to in place
    /// (claude refused or never answered, and background work or a running turn kept it alive):
    /// its `system/init` no longer names the thread's model, and the next send starts a new child.
    switching: bool,
    /// Our own control requests (`set_model`, `apply_flag_settings`) waiting on claude's
    /// `control_response`, by request id. Dropped when the child ends, which wakes the waiter.
    controls: HashMap<String, Sender<Result<Value, String>>>,
    /// The API error of this turn's last failed assistant message (`error`, e.g. `rate_limit`) and
    /// the HTTP status of its last `api_retry`, for the turn's `errorInfo`.
    api_code: Option<String>,
    api_status: Option<u64>,
    /// The context window claude last reported (`result.modelUsage.<model>.contextWindow`) and the
    /// context in use the engine last heard.
    window: Option<u64>,
    ctx_used: u64,
    /// Every subagent tool_use id this child started (`subs` forgets ended ones), the subagent of
    /// each task id (`task_started.tool_use_id`), and sidechain frames that came before their
    /// subagent started, held until it does (at most `ORPHANS_MAX` parents x `ORPHAN_FRAMES_MAX`).
    known: HashSet<String>,
    task_sub: HashMap<String, String>,
    /// The model each subagent's own messages report (`message.model`), sent once per change.
    sub_model: HashMap<String, String>,
    orphans: HashMap<String, Vec<Value>>,
    /// A compaction started (`status: compacting`) and has not ended.
    compacting: bool,
    /// The main thread's text or thinking block being streamed (`stream_event` lines, from
    /// `--include-partial-messages`): its index, kind and text so far.
    partial: Option<(u64, &'static str, String)>,
}

impl ProcState {
    /// What a turn for `spec` needs changed on this child: the model, the effort, or neither
    /// (None, None). Only values that differ from what the child runs.
    fn wants(&self, spec: &RunSpec) -> (Option<String>, Option<String>) {
        let want = |v: &Option<String>| v.as_deref().filter(|s| !s.is_empty()).map(String::from);
        let model = want(&spec.model);
        let model_ok = model.is_none() || model == self.model || model == self.seen_model;
        let effort = want(&spec.effort);
        let effort_ok = effort.is_none() || effort == self.effort;
        (model.filter(|_| !model_ok), effort.filter(|_| !effort_ok))
    }

    /// The permission mode a turn for `spec` needs, when it differs from the one this child runs
    /// (the thread moved to another access ceiling, or a send narrowed it with `permission_mode`).
    fn wants_mode(&self, spec: &RunSpec) -> Option<String> {
        let want = permission_mode(spec).ok()?;
        (self.mode.as_deref() != Some(want.as_str())).then_some(want)
    }

    /// A turn for `spec` asks for another model, effort or permission mode than this child runs.
    fn runs_other(&self, spec: &RunSpec) -> bool {
        self.wants(spec) != (None, None) || self.wants_mode(spec).is_some()
    }
}

/// One control request of ours in flight: what it switches and where its answer arrives.
struct Pending {
    id: String,
    /// `model`, `effort` or `mode`.
    what: &'static str,
    value: String,
    rx: Receiver<Result<Value, String>>,
}

impl Default for ProcState {
    fn default() -> Self {
        ProcState {
            ready: false,
            outbox: vec![],
            turn: false,
            auto: false,
            emit: None,
            asks: HashMap::new(),
            tasks: HashSet::new(),
            subs: HashMap::new(),
            bg_told: false,
            binding: None,
            shared_revision: Value::Null,
            last_line: Instant::now(),
            interrupting: false,
            stopping: false,
            blocked: false,
            last_total: 0.0,
            last_api_ms: 0,
            tool_parent: HashMap::new(),
            turns_done: 0,
            version: None,
            access: Access::Supervised,
            model: None,
            effort: None,
            mode: None,
            seen_model: None,
            switching: false,
            controls: HashMap::new(),
            api_code: None,
            api_status: None,
            window: None,
            ctx_used: 0,
            known: HashSet::new(),
            sub_model: HashMap::new(),
            task_sub: HashMap::new(),
            orphans: HashMap::new(),
            compacting: false,
            partial: None,
        }
    }
}

/// One running `claude` child.
struct Proc {
    #[cfg_attr(not(unix), allow(dead_code))] // the process-group kill is unix only
    pid: u32,
    init_id: String,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    st: Mutex<ProcState>,
    stderr: Mutex<VecDeque<String>>,
    exited: Flag,
    session_file: Mutex<Option<String>>,
    /// Windows: the Job Object holding the child and everything it starts.
    #[cfg(windows)]
    job: Option<job::Job>,
}

fn user_line(text: &str) -> String {
    json!({"type": "user", "message": {"role": "user", "content": text},
           "parent_tool_use_id": null, "session_id": ""})
    .to_string()
}

impl Proc {
    /// Write one line to claude's stdin. The caller holds `st` when order matters (lock order is
    /// always `st`, then `stdin`).
    fn write(&self, line: &str) -> Result<(), AdapterError> {
        let mut g = lock(&self.stdin);
        let Some(w) = g.as_mut() else {
            return Err(AdapterError::failed("claude's stdin is closed"));
        };
        let res = w
            .write_all(line.as_bytes())
            .and_then(|_| w.write_all(b"\n"))
            .and_then(|_| w.flush());
        res.map_err(|e| AdapterError::failed(format!("cannot write to claude: {e}")))
    }

    /// Send a user line now, or hold it until `initialize` is answered.
    fn send_user(&self, st: &mut ProcState, text: &str) -> Result<(), AdapterError> {
        let line = user_line(text);
        if st.ready {
            self.write(&line)
        } else {
            st.outbox.push(line);
            Ok(())
        }
    }

    /// Send a control request of ours and register it, so its `control_response` reaches the
    /// returned receiver. Held in the outbox, in order, until `initialize` is answered.
    fn control(
        &self,
        st: &mut ProcState,
        id: String,
        request: Value,
    ) -> Result<Receiver<Result<Value, String>>, AdapterError> {
        let line =
            json!({"type": "control_request", "request_id": id, "request": request}).to_string();
        if st.ready {
            self.write(&line)?;
        } else {
            st.outbox.push(line);
        }
        let (tx, rx) = channel();
        st.controls.insert(id, tx);
        Ok(rx)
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
                // SAFETY: the child was spawned as the leader of its own process group, so -pid
                // names that group and nothing else.
                unsafe {
                    kill(-pid, SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        if let Some(j) = &self.job {
            j.kill(); // the whole tree: the child and every process it started
        }
        if let Some(c) = lock(&self.child).as_mut() {
            let _ = c.kill();
        }
    }
}

struct Shared {
    cfg: ClaudeConfig,
    procs: Mutex<HashMap<String, Arc<Proc>>>,
    /// Forks not run yet: new session id to the session it branches from and the message uuid to
    /// cut it at (None: the tip). The first turn on the new id starts claude with `--resume <parent>
    /// [--resume-session-at <uuid>] --fork-session --session-id <new>`.
    forks: Mutex<HashMap<String, (String, Option<String>)>>,
    avail: Mutex<Option<(Instant, Availability)>>,
    usage: Mutex<Value>,
    seq: AtomicU64,
    /// Session files already read, by path, with the size and change time they had: the live scan
    /// runs every few seconds and a long session file is many megabytes.
    seen: Mutex<HashMap<PathBuf, (SeenKey, SessionRead)>>,
    /// The model list `initialize` reported (`models`).
    models: Arc<ModelCache>,
}

/// What `read_session` gives for one file.
type SessionRead = Option<(SessionInfo, Option<String>)>;
/// A session file's change time and size.
type SeenKey = (Option<std::time::SystemTime>, u64);
/// Past this many cached files the cache starts over.
const SEEN_MAX: usize = 256;

/// The Claude Code adapter. Cheap to share: clones of the inner state go to reader threads.
pub struct ClaudeAdapter {
    name: String,
    inner: Arc<Shared>,
}

impl ClaudeAdapter {
    pub fn new(cfg: ClaudeConfig) -> Self {
        ClaudeAdapter::named("claude", cfg)
    }

    /// The same adapter under another name (tests register several).
    pub fn named(name: &str, cfg: ClaudeConfig) -> Self {
        ClaudeAdapter {
            name: name.into(),
            inner: Arc::new(Shared {
                cfg,
                procs: Mutex::new(HashMap::new()),
                forks: Mutex::new(HashMap::new()),
                avail: Mutex::new(None),
                usage: Mutex::new(json!({})),
                seq: AtomicU64::new(0),
                seen: Mutex::new(HashMap::new()),
                models: Arc::default(),
            }),
        }
    }

    fn proc(&self, tid: &str) -> Option<Arc<Proc>> {
        lock(&self.inner.procs).get(tid).cloned()
    }

    /// Start a child for `spec` and register it, with a turn in flight for `spec.prompt`.
    fn spawn(&self, spec: &RunSpec, emit: Emit, resume: bool) -> Result<(), AdapterError> {
        let sh = &self.inner;
        let cfg = &sh.cfg;
        let mode = permission_mode(spec)?;
        let mut cmd = Command::new(&cfg.bin);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            // the block being written as `stream_event` lines, for `partial` events
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
            &mode,
        ]);
        if let Some(m) = spec.model.as_deref().filter(|m| !m.is_empty()) {
            cmd.args(["--model", m]);
        }
        if let Some(e) = spec.effort.as_deref().filter(|e| !e.is_empty()) {
            cmd.args(["--effort", e]);
        }
        let session = spec.session.as_deref().filter(|s| !s.is_empty());
        let parent = session.and_then(|s| lock(&sh.forks).get(s).cloned());
        match (session, parent) {
            (Some(s), Some((from, at))) => {
                // a fork's first turn: claude copies `from` into the new id (SPIKE-STDIO, fork),
                // up to and including the message `at` when the fork is not at the tip
                cmd.args(fork_args(&from, at.as_deref(), s));
            }
            (Some(s), None) if resume => {
                cmd.args(["--resume", s]);
            }
            (Some(s), None) => {
                cmd.args(["--session-id", s]);
            }
            (None, _) if resume => {
                return Err(AdapterError::failed("no claude session to resume"));
            }
            (None, _) => {}
        }
        if cfg.thinking_summaries {
            // claude 2.1 leaves thinking text out of stream-json unless this setting is on
            cmd.arg(format!(
                "--settings={}",
                json!({"showThinkingSummaries": true})
            ));
        }
        let host = crate::adapter::host(spec)?;
        for key in ["claudeConfig", "sharedMcpConfig"] {
            if let Some(path) = host[key].as_str() {
                cmd.arg(format!("--mcp-config={path}"));
            }
        }
        cmd.args(prompt_args(cfg.ask.as_ref(), host, &spec.thread_id));
        cmd.args(&cfg.extra_args);
        cmd.current_dir(&spec.project_path);
        strip_session_markers(&mut cmd);
        cmd.envs(cfg.env.iter().map(|(k, v)| (k, v)));
        cmd.envs(crate::adapter::host_env(host));
        if let Some(w) = auto_compact_window(cfg.compaction_file.as_deref(), &self.name) {
            cmd.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", w.to_string());
        }
        cmd.stdin(Stdio::piped())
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
            return Err(AdapterError::failed("claude started without pipes"));
        };
        #[cfg(windows)]
        let job = job::Job::new(&child); // None: only the child itself can be killed
        let n = sh.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let proc = Arc::new(Proc {
            pid: child.id(),
            init_id: format!("awaito_init_{n}"),
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            st: Mutex::new(ProcState::default()),
            stderr: Mutex::new(VecDeque::new()),
            exited: Flag::default(),
            session_file: Mutex::new(None),
            #[cfg(windows)]
            job,
        });
        {
            let mut st = lock(&proc.st);
            st.turn = true;
            st.access = spec.access;
            st.emit = Some(emit);
            st.binding = binding(spec)?;
            st.shared_revision = host["sharedMcpRevision"].clone();
            st.model = spec.model.clone().filter(|m| !m.is_empty());
            st.effort = spec.effort.clone().filter(|e| !e.is_empty());
            st.mode = Some(mode.clone());
            let init = json!({"type": "control_request", "request_id": proc.init_id,
                              "request": {"subtype": "initialize", "hooks": null}});
            let res = proc
                .write(&init.to_string())
                .and_then(|_| proc.send_user(&mut st, &spec.prompt));
            if let Err(e) = res {
                st.turn = false; // the reader must not report a second end for this turn
                drop(st);
                proc.close_stdin();
                proc.kill();
                return Err(e);
            }
        }
        lock(&sh.procs).insert(spec.thread_id.clone(), proc.clone());
        let tid = spec.thread_id.clone();
        let project = spec.project_path.clone();
        let (p2, sh2) = (proc.clone(), Arc::downgrade(&self.inner));
        thread::spawn(move || read_stdout(p2, sh2, tid, project, stdout));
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

    /// Ask the live child to switch to the model and effort `spec` wants, in place, like `/model`
    /// and `/effort` in the CLI: `set_model` and `apply_flag_settings` control requests. They are
    /// written now (before any user line the caller writes next); `finish_switch` waits for the
    /// answers. A request that cannot be written is left out, so the switch falls back.
    fn begin_switch(&self, p: &Proc, st: &mut ProcState, spec: &RunSpec) -> Vec<Pending> {
        let (model, effort) = st.wants(spec);
        let mode = st.wants_mode(spec);
        let mut out = vec![];
        let mut send = |what: &'static str, value: String, request: Value| {
            let n = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("awaito_{what}_{n}");
            if let Ok(rx) = p.control(st, id.clone(), request) {
                out.push(Pending {
                    id,
                    what,
                    value,
                    rx,
                });
            }
        };
        if let Some(m) = model {
            let req = json!({"subtype": "set_model", "model": m});
            send("model", m, req);
        }
        if let Some(e) = effort {
            let req = json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": e}});
            send("effort", e, req);
        }
        if let Some(m) = mode {
            let req = json!({"subtype": "set_permission_mode", "mode": m});
            send("mode", m, req);
        }
        out
    }

    /// Wait (up to `control_timeout` in all) for the answers to `begin_switch`, then record what the
    /// child now runs. Call without holding `st`: the reader thread needs it to hand the answers
    /// over. Returns why a request failed, if one did; the caller then falls back.
    fn finish_switch(&self, p: &Proc, pending: Vec<Pending>) -> Option<String> {
        let end = Instant::now() + Duration::from_secs_f64(self.inner.cfg.control_timeout.max(0.0));
        let mut done = vec![];
        let mut why = None;
        for w in pending {
            let left = end.saturating_duration_since(Instant::now());
            let res = match w.rx.recv_timeout(left) {
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) => Err("no answer".into()),
                Err(RecvTimeoutError::Disconnected) => Err("claude exited".into()),
            };
            match res {
                Ok(v) => done.push((w.what, w.value, v)),
                Err(e) => {
                    lock(&p.st).controls.remove(&w.id); // a late answer finds nobody waiting
                    why.get_or_insert(format!("{} {:?}: {e}", w.what, w.value));
                }
            }
        }
        let mut st = lock(&p.st);
        for (what, value, v) in done {
            match what {
                "model" => {
                    st.seen_model = str_of(&v, "model").map(String::from);
                    st.model = Some(value);
                }
                "mode" => st.mode = Some(value),
                _ => st.effort = Some(value),
            }
        }
        why
    }

    /// Wait for a child that is on its way out; kill it after the grace window.
    fn reap(&self, p: &Proc) {
        p.close_stdin();
        if !p.exited.wait(self.inner.cfg.stop_grace) {
            p.kill();
            p.exited.wait(2.0);
        }
    }
}

impl Shared {
    /// `read_session`, skipped when the file has the size and change time of the last read.
    fn read_cached(&self, path: &Path) -> SessionRead {
        let meta = fs::metadata(path).ok()?;
        let key: SeenKey = (meta.modified().ok(), meta.len());
        if let Some((k, v)) = lock(&self.seen).get(path)
            && *k == key
        {
            return v.clone();
        }
        let v = read_session(path);
        let mut seen = lock(&self.seen);
        if seen.len() >= SEEN_MAX {
            seen.clear();
        }
        seen.insert(path.to_path_buf(), (key, v.clone()));
        v
    }

    fn config_dir(&self) -> PathBuf {
        if let Some(d) = &self.cfg.config_dir {
            return d.clone();
        }
        let from_env = self
            .cfg
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok())
            .filter(|v| !v.is_empty());
        match from_env {
            Some(d) => PathBuf::from(d),
            None => {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
                Path::new(&home).join(".claude")
            }
        }
    }
}

/// One engine log line for a model or effort switch: which path it took and why.
fn switch_log(spec: &RunSpec, path: &str, why: &str) {
    let pick = |v: &Option<String>| v.clone().filter(|s| !s.is_empty()).unwrap_or("-".into());
    crate::daemon::log(&format!(
        "claude {}: model {} effort {}: {path} ({why})",
        spec.thread_id,
        pick(&spec.model),
        pick(&spec.effort)
    ));
}

/// The reader thread: one per child, until stdout closes.
fn read_stdout(
    p: Arc<Proc>,
    sh: Weak<Shared>,
    tid: String,
    project: String,
    stdout: std::process::ChildStdout,
) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue; // not a protocol line
        };
        let Some(sh) = sh.upgrade() else { break };
        let (emit, events) = on_line(&p, &sh, &project, &v);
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
    let (emit, ev) = {
        let mut st = lock(&p.st);
        let ev = if st.turn {
            if st.stopping || st.interrupting {
                Some(json!({"kind": "finished", "ok": false, "stopped": true,
                            "stop_reason": if st.stopping { "stopped" } else { "interrupted" }}))
            } else {
                let code = code.map_or_else(|| "?".to_string(), |c| c.to_string());
                let tail = p.stderr_tail();
                let mut msg = format!("claude exited (code {code}) before the turn ended");
                if !tail.is_empty() {
                    msg.push_str(": ");
                    msg.push_str(&tail);
                }
                let info = health::error_info(&health::Failure {
                    message: &msg,
                    exited: true,
                    ..health::Failure::default()
                });
                Some(json!({"kind": "error", "message": msg, "errorInfo": info}))
            }
        } else {
            None
        };
        let told = st.bg_told || bg_pending(&st);
        st.turn = false;
        st.auto = false;
        st.tasks.clear();
        st.controls.clear(); // wakes a switch still waiting: claude will never answer it
        // subagents die with claude
        let mut subs: Vec<String> = st.subs.drain().map(|(id, _)| id).collect();
        subs.sort();
        // claude is gone, so nobody waits on these any more
        let mut closed: Vec<String> = st.asks.drain().map(|(rid, _)| rid).collect();
        closed.sort();
        let mut evs: Vec<Value> = closed
            .into_iter()
            .map(|rid| json!({"kind": "request_closed", "id": rid, "state": "cancelled"}))
            .collect();
        evs.extend(subs.iter().map(|id| subagent_end(id, "stopped")));
        evs.extend(ev);
        // no process, no background work
        if told {
            st.bg_told = false;
            evs.push(background_event(false));
        }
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
        for e in ev {
            emit(e);
        }
    }
}

/// Map one stdout line to engine events. Returns the emitter to use and the events, so they are
/// sent after the state lock is released.
fn on_line(
    p: &Arc<Proc>,
    sh: &Arc<Shared>,
    project: &str,
    v: &Value,
) -> (Option<Emit>, Vec<Value>) {
    let mut st = lock(&p.st);
    st.last_line = Instant::now();
    let mut out = vec![];
    match str_of(v, "type").unwrap_or("") {
        "control_response" => {
            let resp = v.get("response").unwrap_or(&Value::Null);
            if str_of(resp, "request_id") == Some(p.init_id.as_str()) && !st.ready {
                // The reply holds account data (email, organization, plan); only the version is kept.
                st.version = resp
                    .get("response")
                    .and_then(|r| str_of(r, "claude_code_version"))
                    .map(String::from);
                st.ready = true;
                for line in std::mem::take(&mut st.outbox) {
                    let _ = p.write(&line);
                }
            } else if let Some(tx) =
                str_of(resp, "request_id").and_then(|rid| st.controls.remove(rid))
            {
                // the answer to a set_model or apply_flag_settings of ours, never an ask
                let res = if str_of(resp, "subtype") == Some("success") {
                    Ok(resp.get("response").cloned().unwrap_or(Value::Null))
                } else {
                    Err(str_of(resp, "error")
                        .unwrap_or("claude refused the request")
                        .to_string())
                };
                let _ = tx.send(res);
            }
            // interrupt answers need nothing
        }
        "control_request" => {
            let rid = str_of(v, "request_id").unwrap_or("").to_string();
            let req = v.get("request").unwrap_or(&Value::Null);
            if str_of(req, "subtype") == Some("can_use_tool") && !rid.is_empty() {
                let (ask, mut ev) = request_event(&rid, req);
                // a subagent's ask names its subagent: `agent_id` is the task id (claude 2.x,
                // checked live 9 Dec 2026), else the subagent whose frame carried the tool call
                let sub = str_of(req, "agent_id")
                    .and_then(|a| st.task_sub.get(a).cloned())
                    .or_else(|| {
                        str_of(req, "tool_use_id").and_then(|t| st.tool_parent.get(t).cloned())
                    });
                if let Some(s) = sub {
                    ev["payload"]["subagent"] = json!(s);
                }
                st.asks.insert(rid, ask);
                out.push(ev);
            } else {
                // hooks and MCP callbacks are not offered in initialize; never leave claude waiting
                let sub = str_of(req, "subtype").unwrap_or("?");
                let line = json!({"type": "control_response", "response": {
                    "subtype": "error", "request_id": rid,
                    "error": format!("awaito does not handle {sub}")}});
                let _ = p.write(&line.to_string());
            }
        }
        "control_cancel_request" => {
            if let Some(rid) = str_of(v, "request_id")
                && st.asks.remove(rid).is_some()
            {
                out.push(json!({"kind": "request_closed", "id": rid, "state": "cancelled"}));
            }
        }
        "system" => {
            let task = str_of(v, "task_id").filter(|t| !t.is_empty());
            match (str_of(v, "subtype"), task) {
                (Some("task_started"), Some(t)) => {
                    st.tasks.insert(t.to_string());
                    // a background Bash (task_type local_bash) is a task, never a subagent
                    if str_of(v, "task_type") != Some("local_bash")
                        && let Some(id) = str_of(v, "tool_use_id")
                    {
                        st.task_sub.insert(t.to_string(), id.to_string());
                    }
                }
                (Some("task_progress"), Some(t)) => {
                    let action = str_of(v, "description").or_else(|| str_of(v, "last_tool_name"));
                    if let (Some(id), Some(a)) = (st.task_sub.get(t).cloned(), action)
                        && st.subs.contains_key(&id)
                    {
                        out.push(json!({"kind": "subagent", "id": id, "state": "running",
                                        "action": cut(a, 160)}));
                    }
                }
                (Some("task_notification"), Some(t)) => {
                    st.tasks.remove(t);
                }
                _ => {}
            }
            if str_of(v, "subtype") == Some("task_notification")
                && let Some(id) = str_of(v, "tool_use_id")
                && st.subs.remove(id).is_some()
            {
                // status names as Paseo maps them (packages/server, Apache-2.0): completed is
                // done, failed is failed, killed and stopped are stopped
                let state = match str_of(v, "status") {
                    Some("completed") | None => "done",
                    Some("failed") => "failed",
                    Some(_) => "stopped",
                };
                let mut ev = subagent_end(id, state);
                if let Some(sum) = str_of(v, "summary").filter(|x| !x.is_empty()) {
                    ev["result"] = json!(cut(sum, 4000));
                }
                out.push(ev);
            }
            if str_of(v, "subtype") == Some("api_retry") {
                out.push(retry_event(&mut st, v));
            }
            out.extend(compaction_events(&mut st, v));
            if str_of(v, "subtype") == Some("init") {
                if !st.turn {
                    st.auto = true; // claude went on by itself (a background task reported back)
                }
                let sid = str_of(v, "session_id").unwrap_or("").to_string();
                let version = str_of(v, "claude_code_version")
                    .map(String::from)
                    .or_else(|| st.version.clone());
                let mut ev = json!({"kind": "session", "session": sid, "provider": "claude"});
                if let Some(m) = str_of(v, "model") {
                    st.seen_model = Some(m.to_string());
                    if !st.switching {
                        ev["model"] = json!(m);
                    }
                }
                if let Some(ver) = version {
                    ev["provider_version"] = json!(format!("claude-code {ver}"));
                }
                lock(&sh.forks).remove(&sid); // the fork exists in claude now
                if !sid.is_empty() {
                    let file = sh
                        .config_dir()
                        .join("projects")
                        .join(slug(project))
                        .join(format!("{sid}.jsonl"));
                    let file = file.to_string_lossy().into_owned();
                    *lock(&p.session_file) = Some(file.clone());
                    ev["session_file"] = json!(file);
                }
                out.push(ev);
            }
            // hook_*, thinking_tokens, task_* and the rest say nothing about status
        }
        "rate_limit_event" => {
            let info = v.get("rate_limit_info").cloned().unwrap_or(json!({}));
            merge_usage(&mut lock(&sh.usage), &info);
            let status = str_of(&info, "status").unwrap_or("");
            if !status.is_empty() && status != "allowed" {
                let reset = info.get("resetsAt").and_then(Value::as_f64);
                let blocked = status == "rejected";
                st.blocked |= blocked;
                out.push(json!({
                    "kind": "limit",
                    "scope": str_of(&info, "rateLimitType").unwrap_or("unknown"),
                    "reset_at": reset.map(iso),
                    "verified": reset.is_some(),
                    "source": "structured",
                    "state": if blocked { "blocked" } else { "warning" },
                    "info": info,
                }));
            }
        }
        "stream_event" => {
            // only the main thread's blocks stream; a subagent's words stay in its steps
            if v.get("parent_tool_use_id").is_none_or(Value::is_null) {
                out.extend(stream_event(
                    &mut st,
                    v.get("event").unwrap_or(&Value::Null),
                ));
            }
        }
        "assistant" => {
            let main = v.get("parent_tool_use_id").is_none_or(Value::is_null);
            let parent = str_of(v, "parent_tool_use_id").map(String::from);
            // the model a subagent really runs on comes from its own messages, not the thread's
            if let (Some(p), Some(m)) = (
                &parent,
                v.get("message")
                    .and_then(|m| str_of(m, "model"))
                    .filter(|m| !m.is_empty() && !m.starts_with('<')),
            ) && st.sub_model.get(p).map(String::as_str) != Some(m)
            {
                if st.sub_model.len() >= ORPHANS_MAX * 4 {
                    st.sub_model.clear();
                }
                st.sub_model.insert(p.clone(), m.to_string());
                let ev =
                    json!({"kind": "subagent", "id": p, "state": "running", "model": cut(m, 60)});
                sidechain(&mut st, &mut out, p, ev);
            }
            if main {
                // claude sends the whole block before its `content_block_stop`: the final event
                // below takes over from the streamed one
                st.partial = None;
            }
            if main && let Some(code) = str_of(v, "error").filter(|e| !e.is_empty()) {
                st.api_code = Some(code.to_string()); // rate_limit, authentication_failed, ...
            }
            if main
                && let Some(used) = v.get("message").and_then(health::claude_used)
                && used != st.ctx_used
            {
                st.ctx_used = used;
                out.push(context_event(&st));
            }
            let content = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array);
            let mut texts = vec![];
            for block in content.into_iter().flatten() {
                match str_of(block, "type") {
                    Some("text") if main => {
                        if let Some(t) = str_of(block, "text").filter(|t| !t.trim().is_empty()) {
                            texts.push(t.to_string());
                        }
                    }
                    Some("text") => {
                        // a subagent's own words: a step of its transcript, not the thread's
                        if let (Some(p), Some(t)) = (
                            &parent,
                            str_of(block, "text").filter(|t| !t.trim().is_empty()),
                        ) {
                            let ev = json!({"kind": "step", "parent": p, "text": cut(t, 4000)});
                            sidechain(&mut st, &mut out, p, ev);
                        }
                    }
                    Some("thinking") => {
                        // signature-only blocks (thinking text omitted) and redacted_thinking
                        // carry nothing to show
                        if let Some(t) = str_of(block, "thinking")
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                        {
                            let mut ev = json!({"kind": "thinking", "text": t});
                            match &parent {
                                Some(p) => {
                                    ev["parent"] = json!(p);
                                    sidechain(&mut st, &mut out, p, ev);
                                }
                                None => out.push(ev),
                            }
                        }
                    }
                    Some("tool_use") => {
                        let name = str_of(block, "name").unwrap_or("tool");
                        let input = block.get("input").unwrap_or(&Value::Null);
                        let mut ev = json!({"kind": "tool", "name": name,
                                            "summary": tool_summary(name, input)});
                        if crate::task_plan::is_plan(name)
                            && let Some(tasks) = crate::task_plan::from_input(input)
                        {
                            ev["tasks"] = tasks;
                        }
                        if crate::viewed_media::is_read(name) {
                            crate::viewed_media::paths(&mut ev, input, &Value::Null);
                        }
                        // the whole command (the summary is cut at 160 characters)
                        if let Some(c) = str_of(input, "command").filter(|c| !c.is_empty()) {
                            ev["command"] = json!(clip_tool_text(c).0);
                        }
                        let id = str_of(block, "id").filter(|i| !i.is_empty());
                        if let Some(id) = id {
                            ev["id"] = json!(id);
                        }
                        if main {
                            ev["sig"] = json!(health::signature(name, input));
                        }
                        match &parent {
                            Some(p) => {
                                if let Some(id) = id {
                                    if st.tool_parent.len() >= 512 {
                                        st.tool_parent.clear();
                                    }
                                    st.tool_parent.insert(id.to_string(), p.clone());
                                }
                                ev["parent"] = json!(p);
                                sidechain(&mut st, &mut out, p, ev);
                                if let (true, Some(id)) = (SUBAGENT_TOOLS.contains(&name), id) {
                                    st.known.insert(id.to_string()); // a subagent's own subagent
                                }
                            }
                            None => out.push(ev),
                        }
                        if let (true, true, Some(id)) = (main, SUBAGENT_TOOLS.contains(&name), id)
                            && !st.subs.contains_key(id)
                        {
                            let bg = input
                                .get("run_in_background")
                                .is_some_and(|b| b == &json!(true));
                            st.subs.insert(id.to_string(), bg);
                            st.known.insert(id.to_string());
                            out.push(subagent_start(id, input));
                            // frames that came before the start
                            out.extend(st.orphans.remove(id).unwrap_or_default());
                        }
                    }
                    _ => {}
                }
            }
            if !texts.is_empty() {
                out.push(json!({"kind": "text", "text": texts.join("\n")}));
            }
        }
        "result" => {
            st.partial = None;
            if let Some(w) = context_window(v, st.seen_model.as_deref())
                && st.window != Some(w)
            {
                st.window = Some(w);
                if st.ctx_used > 0 {
                    out.push(context_event(&st));
                }
            }
            // frames whose subagent never started go out with the turn, marked with their parent
            let mut held: Vec<(String, Vec<Value>)> = st.orphans.drain().collect();
            held.sort_by(|a, b| a.0.cmp(&b.0));
            out.extend(held.into_iter().flat_map(|(_, f)| f));
            if st.compacting {
                // an interrupt during a compaction: claude calls it failed, the user stopped it
                st.compacting = false;
                let state = if st.stopping || st.interrupting {
                    "stopped"
                } else {
                    "failed"
                };
                out.push(json!({"kind": "compaction", "state": state}));
            }
            out.push(finished(&mut st, v));
            if let Some(secs) = sh.cfg.idle_exit {
                idle_closer(p, st.turns_done, secs);
            }
        }
        "user" if v.get("parent_tool_use_id").is_none_or(Value::is_null) => {
            // the main thread's tool results: a foreground subagent ends with its tool_result
            let content = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array);
            for block in content.into_iter().flatten() {
                if str_of(block, "type") != Some("tool_result") {
                    continue;
                }
                let Some(id) = str_of(block, "tool_use_id") else {
                    continue;
                };
                // what the tool gave back, for the loop detector and the tool-wait clock
                let bad = block.get("is_error").is_some_and(|e| e == &json!(true));
                let full = result_text(block);
                let digest = health::fnv(&format!("{bad}|{full}"));
                let mut res = json!({"kind": "tool_result", "id": id, "error": bad,
                                     "digest": format!("{digest:016x}")});
                // the output itself, for the step's expanded card
                tool_result_fields(&mut res, &full);
                out.push(res);
                let Some(&bg) = st.subs.get(id) else { continue };
                if bg && !bad || (!bad && launched(block)) {
                    st.subs.insert(id.to_string(), true); // runs on; task_notification ends it
                    continue;
                }
                st.subs.remove(id);
                let mut ev = subagent_end(id, if bad { "failed" } else { "done" });
                let text = result_text(block);
                if !text.trim().is_empty() {
                    ev["result"] = json!(cut(&text, 4000));
                }
                out.push(ev);
            }
        }
        _ => {} // stream events
    }
    if !st.turn {
        let now = bg_pending(&st);
        if now && !st.bg_told {
            st.bg_told = true;
            out.push(background_event(true));
        } else if !now && st.bg_told {
            // A finished task is usually followed at once by claude's own turn (`system/init`), so
            // wait a moment before saying nothing is pending: no Done flicker between the two.
            bg_settle(p, BG_SETTLE);
        }
    }
    (st.emit.clone(), out)
}

/// One main-thread `stream_event` (`--include-partial-messages`, an Anthropic API stream event): a
/// text or thinking block's start and deltas become a `partial` event with the block's text so
/// far. Tool input, signature and message events give none; an empty block gives none until it
/// has text.
fn stream_event(st: &mut ProcState, e: &Value) -> Option<Value> {
    let index = e.get("index").and_then(Value::as_u64).unwrap_or(0);
    match str_of(e, "type")? {
        "content_block_start" => {
            let block = e.get("content_block").unwrap_or(&Value::Null);
            let kind = match str_of(block, "type") {
                Some("text") => "text",
                Some("thinking") => "thinking",
                _ => {
                    st.partial = None;
                    return None;
                }
            };
            let text = str_of(block, kind).unwrap_or("").to_string();
            st.partial = Some((index, kind, text));
        }
        "content_block_delta" => {
            let d = e.get("delta").unwrap_or(&Value::Null);
            let (kind, piece) = match str_of(d, "type") {
                Some("text_delta") => ("text", str_of(d, "text")),
                Some("thinking_delta") => ("thinking", str_of(d, "thinking")),
                _ => return None,
            };
            match &mut st.partial {
                Some((i, k, text)) if *i == index && *k == kind => text.push_str(piece?),
                _ => return None,
            }
        }
        "content_block_stop" | "message_stop" => {
            st.partial = None;
            return None;
        }
        _ => return None,
    }
    let (_, kind, text) = st.partial.as_ref()?;
    (!text.trim().is_empty()).then(|| json!({"kind": "partial", "block": kind, "text": text}))
}

/// The tools that start a subagent.
const SUBAGENT_TOOLS: [&str; 2] = ["Task", "Agent"];

/// A subagent started: its tool_use id, a short name (the description, else the agent type) and
/// the agent type.
fn subagent_start(id: &str, input: &Value) -> Value {
    let pick = |k: &str| {
        str_of(input, k)
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
    };
    let kind = pick("subagent_type");
    let name = pick("description")
        .or_else(|| kind.clone())
        .unwrap_or_else(|| "Subagent".into());
    let mut ev = json!({"kind": "subagent", "id": id, "name": cut(&name, 80), "state": "running"});
    if let Some(k) = kind {
        ev["type"] = json!(cut(&k, 60));
    }
    if let Some(p) = str_of(input, "prompt").filter(|p| !p.trim().is_empty()) {
        ev["prompt"] = json!(cut(p, 2000));
    }
    // the model the main agent asked for (`model: "haiku"`), if it named one
    if let Some(m) = pick("model") {
        ev["requested"] = json!(cut(&m, 60));
    }
    ev
}

fn subagent_end(id: &str, state: &str) -> Value {
    json!({"kind": "subagent", "id": id, "state": state})
}

/// A tool_result that only says a background agent was launched (claude puts the real end in a
/// later `system/task_notification`).
fn launched(block: &Value) -> bool {
    result_text(block)
        .trim_start()
        .starts_with("Async agent launched")
}

/// The text of a tool_result block (a string, or text parts).
fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|b| str_of(b, "text"))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Sidechain parents held before their subagent starts, and frames held per parent.
pub const ORPHANS_MAX: usize = 64;
pub const ORPHAN_FRAMES_MAX: usize = 256;

/// A frame of subagent `parent`: out now when the subagent is known, else held until it starts
/// (the caps from t3code's ClaudeAdapterV2 sidechain buffer, MIT: 64 subagents x 256 frames;
/// past them a frame is dropped).
fn sidechain(st: &mut ProcState, out: &mut Vec<Value>, parent: &str, ev: Value) {
    if st.known.contains(parent) {
        out.push(ev);
        return;
    }
    if !st.orphans.contains_key(parent) && st.orphans.len() >= ORPHANS_MAX {
        return;
    }
    let held = st.orphans.entry(parent.to_string()).or_default();
    if held.len() < ORPHAN_FRAMES_MAX {
        held.push(ev);
    }
}

/// How long background work must stay gone before the engine hears `background_pending: false`.
const BG_SETTLE: Duration = Duration::from_millis(1500);

/// What the desktop bound to a child: its host scope and the bytes of the MCP config it names.
/// `--mcp-config` is read only at startup, so a turn restarts the child only when this changes,
/// never just because a binding exists (that ended every turn's child and refused follow-ups
/// while subagents ran).
fn binding(spec: &RunSpec) -> Result<Option<String>, AdapterError> {
    let host = crate::adapter::host(spec)?;
    if host.is_null() {
        return Ok(None);
    }
    let config = host["claudeConfig"]
        .as_str()
        .and_then(|p| std::fs::read(p).ok())
        .unwrap_or_default();
    Ok(Some(format!(
        "{host}\n{}",
        String::from_utf8_lossy(&config)
    )))
}

/// The ask tool's arguments plus the desktop's `appendPrompt` (who and where this thread is, Stavell
/// orchestration v2 B). Claude takes one `--append-system-prompt`, so both texts share it.
fn prompt_args(ask: Option<&AskTool>, host: &Value, thread_id: &str) -> Vec<String> {
    let extra = host["appendPrompt"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let mut args = ask.map(|a| a.args(thread_id)).unwrap_or_default();
    let Some(extra) = extra else { return args };
    match args
        .iter_mut()
        .find(|a| a.starts_with("--append-system-prompt="))
    {
        Some(a) => {
            a.push(' ');
            a.push_str(extra);
        }
        None => args.push(format!("--append-system-prompt={extra}")),
    }
    args
}

/// Claude still works with no turn of ours: its own turn, an open ask, or a running task.
fn bg_pending(st: &ProcState) -> bool {
    st.auto || !st.asks.is_empty() || !st.tasks.is_empty()
}

fn background_event(pending: bool) -> Value {
    json!({"kind": "background", "background_pending": pending})
}

/// After `delay`, tell the engine background work is over if it still is (no turn, nothing
/// pending) and the engine still thinks otherwise. The exit path covers a process that ends first.
fn bg_settle(p: &Arc<Proc>, delay: Duration) {
    let weak = Arc::downgrade(p);
    thread::spawn(move || {
        thread::sleep(delay);
        let Some(p) = weak.upgrade() else { return };
        let emit = {
            let mut st = lock(&p.st);
            if st.turn || bg_pending(&st) || !st.bg_told || p.exited.is_set() {
                return;
            }
            st.bg_told = false;
            st.emit.clone()
        };
        if let Some(emit) = emit {
            emit(background_event(false));
        }
    });
}

/// Close claude's stdin once the child has been idle for `secs` after turn `n` ended: no turn
/// (ours or claude's own), no open ask, no running task, and no stdout line for `secs`. Closing
/// stdin while a background task still runs would fail its next permission request with
/// "Stream closed". A later `result` starts its own closer, so this one ends.
fn idle_closer(p: &Arc<Proc>, n: u64, secs: f64) {
    let weak = Arc::downgrade(p);
    let secs = Duration::from_secs_f64(secs.max(0.0));
    thread::spawn(move || {
        let mut wait = secs;
        loop {
            thread::sleep(wait);
            let Some(p) = weak.upgrade() else { return };
            let st = lock(&p.st);
            if st.turns_done != n || st.turn || st.stopping || p.exited.is_set() {
                return;
            }
            let quiet = st.last_line.elapsed();
            let busy = st.auto || !st.asks.is_empty() || !st.tasks.is_empty();
            if !busy && quiet >= secs {
                drop(st);
                p.close_stdin(); // claude exits 0 when stdin closes
                return;
            }
            // check again once the quiet window could be over (at least every second while busy)
            wait = if busy {
                secs.clamp(Duration::from_millis(50), Duration::from_secs(1))
            } else {
                secs.saturating_sub(quiet).max(Duration::from_millis(10))
            };
        }
    });
}

/// `can_use_tool` to an open ask and its `request` event.
fn request_event(rid: &str, req: &Value) -> (Ask, Value) {
    let tool = str_of(req, "tool_name").unwrap_or("tool");
    let input = req.get("input").cloned().unwrap_or(json!({}));
    if tool == "AskUserQuestion" {
        let questions = input.get("questions").cloned().unwrap_or(json!([]));
        let first = questions.get(0).cloned().unwrap_or(json!({}));
        let qtext = str_of(&first, "question").unwrap_or("Question").to_string();
        let more = questions
            .as_array()
            .map_or(0, |a| a.len().saturating_sub(1));
        // `options` are the first question's; every question is in `payload.questions`
        let summary = if more > 0 {
            format!("{qtext} (+{more} more)")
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
        let ev = json!({"kind": "request", "id": rid, "type": "question",
                        "response_capability": "live", "summary": summary,
                        "payload": {"tool": tool, "question": qtext, "questions": questions,
                                    "tool_use_id": req.get("tool_use_id")},
                        "options": options});
        let ask = Ask {
            kind: AskKind::Question,
            tool: tool.into(),
            input,
            suggestions: None,
        };
        return (ask, ev);
    }
    let summary = str_of(req, "description")
        .filter(|d| !d.is_empty())
        .map(|d| cut(&format!("{tool}: {d}"), 160))
        .unwrap_or_else(|| tool_summary(tool, &input));
    let mut payload = json!({"tool": tool, "input": input});
    if tool.starts_with("mcp__stavell__") {
        payload["onceOnly"] = json!(true);
    }
    for k in ["display_name", "description", "tool_use_id"] {
        if let Some(x) = req.get(k).filter(|x| !x.is_null()) {
            payload[k] = x.clone();
        }
    }
    let ev = json!({"kind": "request", "id": rid, "type": "permission",
                    "response_capability": "live", "summary": summary,
                    "payload": payload, "options": []});
    let ask = Ask {
        kind: AskKind::Permission,
        tool: tool.into(),
        input,
        suggestions: req
            .get("permission_suggestions")
            .filter(|s| s.as_array().is_some_and(|a| !a.is_empty()))
            .cloned(),
    };
    (ask, ev)
}

/// `result` to `finished`, and the per-turn state reset.
fn finished(st: &mut ProcState, v: &Value) -> Value {
    let total = v.get("total_cost_usd").and_then(Value::as_f64);
    let cost = total.map_or(0.0, |t| (t - st.last_total).max(0.0));
    if let Some(t) = total {
        st.last_total = t;
    }
    let subtype = str_of(v, "subtype").unwrap_or("");
    let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let text = str_of(v, "result").map(String::from);
    let mut ev = json!({"kind": "finished", "result_line": v});
    if cost > 0.0 {
        ev["costUsd"] = json!(cost);
    }
    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        ev["usage"] = u.clone();
        // this turn's time in model calls, for output speed (tool time does not count)
        // (a `/compact` result reports 0, so 0 is skipped; a smaller total is a reset)
        if let Some(t) = v
            .get("duration_api_ms")
            .and_then(Value::as_u64)
            .filter(|t| *t > 0)
        {
            let api = if t >= st.last_api_ms {
                t - st.last_api_ms
            } else {
                t
            };
            st.last_api_ms = t;
            if api > 0 {
                ev["usage"]["api_ms"] = json!(api);
            }
        }
    }
    if subtype == "success" && !is_error {
        ev["ok"] = json!(true);
        ev["stop_reason"] = json!("end_turn");
        if let Some(t) = &text {
            ev["text"] = json!(t);
        }
    } else if st.stopping || st.interrupting {
        // error_during_execution after our interrupt: the user ended it, it did not fail
        ev["ok"] = json!(false);
        ev["stopped"] = json!(true);
        ev["stop_reason"] = json!(if st.stopping {
            "stopped"
        } else {
            "interrupted"
        });
    } else {
        let errors: Vec<&str> = v
            .get("errors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let msg = text
            .clone()
            .filter(|t| !t.is_empty())
            .or_else(|| (!errors.is_empty()).then(|| errors.join("; ")))
            .unwrap_or_else(|| format!("claude turn ended with {subtype}"));
        let reason = str_of(v, "terminal_reason").filter(|r| *r != "api_error" && !r.is_empty());
        let code = reason
            .or(st.api_code.as_deref())
            .or((subtype == "error_max_budget_usd").then_some(subtype));
        let status = v
            .get("api_error_status")
            .and_then(Value::as_u64)
            .or(st.api_status);
        ev["errorInfo"] = health::error_info(&health::Failure {
            status,
            code,
            message: &msg,
            blocked: st.blocked,
            exited: false,
        });
        ev["ok"] = json!(false);
        ev["error"] = json!(msg);
        ev["stop_reason"] = json!(if st.blocked {
            "limit"
        } else if subtype == "error_max_turns" {
            "max_turns"
        } else {
            "error"
        });
    }
    // Asks still open now belong to background work (the main turn cannot end while it waits on
    // one); claude still waits on them, so they stay open and answerable.
    let mut open: Vec<&String> = st.asks.keys().collect();
    open.sort();
    ev["open_requests"] = json!(open);
    let pending = !st.asks.is_empty() || !st.tasks.is_empty();
    ev["background_pending"] = json!(pending);
    st.bg_told = pending;
    st.turn = false;
    st.auto = false;
    st.interrupting = false;
    st.blocked = false;
    st.api_code = None;
    st.api_status = None;
    st.turns_done += 1;
    ev
}

/// The auto-compact window saved for adapter `name` in `file`: 100,000 to 1,000,000 tokens, the
/// range claude accepts. Anything else (no file, no entry, out of range) leaves claude's default.
fn auto_compact_window(file: Option<&Path>, name: &str) -> Option<u64> {
    let saved: Value = serde_json::from_slice(&std::fs::read(file?).ok()?).ok()?;
    saved
        .get(name)?
        .get("autoCompactWindow")?
        .as_u64()
        .filter(|w| (100_000..=1_000_000).contains(w))
}

/// The `context` event for what `st` knows: the window claude reported (else assumed) and the
/// auto-compact line `CLAUDE_AUTOCOMPACT_BUFFER` below it.
fn context_event(st: &ProcState) -> Value {
    let window = st.window.unwrap_or(health::WINDOW_ASSUMED);
    let threshold = window.saturating_sub(health::CLAUDE_AUTOCOMPACT_BUFFER);
    health::context_event(st.ctx_used, st.window, Some(threshold))
}

/// The context window from `result.modelUsage`: the entry of the model the child runs, else the
/// largest one.
fn context_window(v: &Value, model: Option<&str>) -> Option<u64> {
    let usage = v.get("modelUsage")?.as_object()?;
    let win = |u: &Value| u.get("contextWindow").and_then(Value::as_u64);
    model
        .and_then(|m| usage.get(m))
        .and_then(win)
        .or_else(|| usage.values().filter_map(win).max())
}

/// Compaction lines of `system` to `compaction` events (and a `context` event for the new size):
/// `status: compacting` starts one, `compact_result: failed` fails it, `compact_boundary` ends it
/// with `compact_metadata {pre_tokens, post_tokens?, trigger}`, and `conversation_reset` empties
/// the context.
fn compaction_events(st: &mut ProcState, v: &Value) -> Vec<Value> {
    let mut out = vec![];
    if str_of(v, "status") == Some("compacting") && !st.compacting {
        st.compacting = true;
        out.push(json!({"kind": "compaction", "state": "running"}));
    }
    if str_of(v, "compact_result") == Some("failed") && st.compacting {
        st.compacting = false;
        let state = if st.stopping || st.interrupting {
            "stopped"
        } else {
            "failed"
        };
        out.push(json!({"kind": "compaction", "state": state}));
    }
    match str_of(v, "subtype") {
        Some("compact_boundary") => {
            st.compacting = false;
            let m = v.get("compact_metadata").unwrap_or(&Value::Null);
            let n = |k: &str| m.get(k).and_then(Value::as_u64);
            let mut ev = json!({"kind": "compaction", "state": "done",
                                "trigger": str_of(m, "trigger").unwrap_or("auto")});
            if let Some(b) = n("pre_tokens") {
                ev["before"] = json!(b);
            }
            if let Some(a) = n("post_tokens") {
                ev["after"] = json!(a);
            }
            out.push(ev);
            if let Some(a) = n("post_tokens") {
                st.ctx_used = a;
                out.push(context_event(st));
            }
        }
        Some("conversation_reset") => {
            st.ctx_used = 0;
            out.push(context_event(st));
        }
        _ => {}
    }
    out
}

/// `system/api_retry` to a `retry` event: `{attempt, maxAttempts?, delayMs?, status?, errorInfo}`.
/// Claude retries on its own; the thread is waiting on the API, not stuck.
fn retry_event(st: &mut ProcState, v: &Value) -> Value {
    let status = v.get("error_status").and_then(Value::as_u64);
    if status.is_some() {
        st.api_status = status;
    }
    let msg = str_of(v, "error").unwrap_or("API error, retrying");
    let mut ev = json!({"kind": "retry",
    "errorInfo": health::error_info(&health::Failure {
        status,
        code: str_of(v, "error"),
        message: msg,
        ..health::Failure::default()
    })});
    for (from, to) in [
        ("attempt", "attempt"),
        ("max_retries", "maxAttempts"),
        ("retry_delay_ms", "delayMs"),
    ] {
        if let Some(n) = v.get(from).and_then(Value::as_u64) {
            ev[to] = json!(n);
        }
    }
    ev
}

/// The `updatedPermissions` for an accept-for-session answer, built from claude's
/// `permission_suggestions` (SPIKE-STDIO, "Allow for this session"):
/// - every rule lands in `destination: session`; claude suggests `localSettings` for Bash, which
///   would write the rule into the project's `.claude/settings.local.json` for good;
/// - a `setMode` wider than the thread's access ceiling (Write suggests `acceptEdits`) becomes an
///   allow rule for that one tool;
/// - no suggestion at all also becomes a rule for that one tool (Bash: that one command).
fn session_permissions(ask: &Ask, access: Access) -> Value {
    let tool_rule = || {
        let mut rule = json!({"toolName": ask.tool});
        if ask.tool == "Bash"
            && let Some(c) = str_of(&ask.input, "command").filter(|c| !c.is_empty())
        {
            rule["ruleContent"] = json!(c);
        }
        json!({"type": "addRules", "rules": [rule], "behavior": "allow", "destination": "session"})
    };
    let mut out: Vec<Value> = vec![];
    for s in ask.suggestions.iter().filter_map(Value::as_array).flatten() {
        let Some(obj) = s.as_object() else { continue };
        let mut s = Value::Object(obj.clone());
        if str_of(&s, "type") == Some("setMode") {
            let mode = str_of(&s, "mode").unwrap_or("");
            let fits = MODES.iter().any(|(m, need)| *m == mode && *need <= access);
            if !fits {
                s = tool_rule();
            }
        }
        s["destination"] = json!("session");
        if !out.contains(&s) {
            out.push(s);
        }
    }
    if out.is_empty() {
        out.push(tool_rule());
    }
    Value::Array(out)
}

/// One answer value for AskUserQuestion. Several picks (multiSelect) are joined with ", ", the form
/// claude reads back as one answer (SPIKE-STDIO, "Several questions").
fn answer_value(v: &Value) -> Option<Value> {
    match v {
        Value::String(s) => Some(json!(s)),
        Value::Array(a) => {
            let picks: Vec<String> = a
                .iter()
                .map(|x| x.as_str().map_or_else(|| x.to_string(), String::from))
                .collect();
            Some(json!(picks.join(", ")))
        }
        Value::Null => None,
        other => Some(json!(other.to_string())),
    }
}

/// `updatedInput.answers` for a question: keyed by each question's text.
/// - `option`: the pick answers the first question.
/// - `answer` with a JSON object `{"<question text>": "<label>" | ["<label>", ...]}`: one answer per
///   question; keys that name no question are dropped.
/// - `answer` with plain text: that text answers every question.
fn question_answers(ask: &Ask, d: &Answer) -> Map<String, Value> {
    let questions: Vec<String> = ask
        .input
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|q| str_of(q, "question").map(String::from))
        .collect();
    let mut answers = Map::new();
    if d.decision == Decision::ChooseOption {
        if let (Some(q), Some(o)) = (questions.first(), &d.option) {
            answers.insert(q.clone(), json!(o));
        }
        return answers;
    }
    let text = d.text.clone().unwrap_or_default();
    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&text) {
        for q in &questions {
            if let Some(v) = m.get(q).and_then(answer_value) {
                answers.insert(q.clone(), v);
            }
        }
        if !answers.is_empty() {
            return answers;
        }
    }
    for q in &questions {
        answers.insert(q.clone(), json!(text));
    }
    answers
}

/// The control response that answers an ask. `access` is the thread's ceiling for this turn.
fn answer_line(rid: &str, ask: &Ask, d: &Answer, access: Access) -> Value {
    let deny = |msg: &str| json!({"behavior": "deny", "message": msg});
    let expired = d.reason.as_deref() == Some("expired");
    let response = match (ask.kind, d.decision) {
        (_, Decision::Decline | Decision::Cancel) if expired => {
            deny("Nobody answered within the time limit, so this was declined.")
        }
        (AskKind::Permission, Decision::Accept) => {
            json!({"behavior": "allow", "updatedInput": ask.input})
        }
        (AskKind::Permission, Decision::AcceptForSession)
            if ask.tool.starts_with("mcp__stavell__") =>
        {
            deny("Stavell requests require a single approval.")
        }
        (AskKind::Permission, Decision::AcceptForSession) => {
            json!({"behavior": "allow", "updatedInput": ask.input,
                   "updatedPermissions": session_permissions(ask, access)})
        }
        (AskKind::Question, Decision::ChooseOption | Decision::Answer) => {
            let mut input = ask.input.clone();
            if let Some(obj) = input.as_object_mut() {
                obj.insert("answers".into(), Value::Object(question_answers(ask, d)));
            }
            json!({"behavior": "allow", "updatedInput": input})
        }
        (AskKind::Question, _) => deny("The user declined to answer."),
        (AskKind::Permission, Decision::Cancel) => deny("The user cancelled this request."),
        (AskKind::Permission, _) => deny("The user declined this command."),
    };
    json!({"type": "control_response",
           "response": {"subtype": "success", "request_id": rid, "response": response}})
}

impl Adapter for ClaudeAdapter {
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
            "preset_session": true,
            "thinking": true,
            "partial": true,
            "models": ["haiku", "sonnet", "opus"],
            "efforts": ["low", "medium", "high", "xhigh", "max"],
            "options": OPTIONS,
            "access": ["read-only", "supervised", "accept-edits", "full"],
        })
    }

    /// The models this login can use, from the `models` list a bare `initialize` returns (the same
    /// list Claude Code's own /model picker shows, older ones flagged `overflow`). No model call.
    fn models(&self) -> Vec<Value> {
        let cfg = self.inner.cfg.clone();
        self.inner.models.get(move || claude_models(&cfg))
    }

    /// `claude --version`, cached for 30 s. No model call.
    fn available(&self) -> Result<Availability, AdapterError> {
        if let Some((at, a)) = lock(&self.inner.avail).as_ref()
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(a.clone());
        }
        let cfg = &self.inner.cfg;
        let mut ver = Command::new(&cfg.bin);
        strip_session_markers(&mut ver);
        let out = ver
            .arg("--version")
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .output();
        let a = match out {
            Ok(o) if o.status.success() => {
                let s = String::from_utf8_lossy(&o.stdout);
                Availability::ok(s.split_whitespace().next().unwrap_or(""))
            }
            Ok(o) => Availability {
                ok: false,
                version: String::new(),
                reason: format!("claude --version failed ({})", o.status),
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
        if let Some(old) = self.proc(&spec.thread_id) {
            self.reap(&old);
        }
        self.spawn(&spec, emit, false)
    }

    /// The next turn: a user line to the live child, or a new child with `--resume`. A turn that
    /// asks for another model or effort switches the live child in place first (`set_model`,
    /// `apply_flag_settings`). When claude refuses or does not answer, an idle child is ended
    /// cleanly (stdin closed) and the session resumes in a new one with the new `--model` and
    /// `--effort`; a child with background work still running (a task, an open ask, a turn of its
    /// own) keeps going, and the change waits for the next child.
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        if let Some(p) = self.proc(&spec.thread_id) {
            if p.alive() {
                let mut st = lock(&p.st);
                if st.turn {
                    return Err(AdapterError::failed("claude is still running a turn"));
                }
                let want = binding(&spec)?;
                if want != st.binding {
                    if !bg_pending(&st) {
                        switch_log(&spec, "restart", "tool binding changed");
                        st.stopping = true; // its exit is ours, not a crash
                        drop(st);
                        self.reap(&p);
                        return self.spawn(&spec, emit, true);
                    }
                    // Preserve existing jobs, but never send a new task to a child
                    // that still has access to a revoked shared server.
                    if !st.shared_revision.is_null()
                        && st.shared_revision != crate::adapter::host(&spec)?["sharedMcpRevision"]
                    {
                        return Err(AdapterError::failed(
                            "Shared tools changed. Wait for background work to finish before continuing.",
                        ));
                    }
                    // Restarting would end the running subagents and open asks. Keep the child
                    // and its tools; `st.binding` stays old, so a later turn restarts it.
                    let why = "tool binding changed; background work runs";
                    switch_log(&spec, "next child", why);
                }
                if st.runs_other(&spec) {
                    let pending = self.begin_switch(&p, &mut st, &spec);
                    drop(st);
                    let why = self.finish_switch(&p, pending);
                    if !p.alive() {
                        switch_log(&spec, "new child", "claude exited during the switch");
                        self.reap(&p);
                        return self.spawn(&spec, emit, true);
                    }
                    st = lock(&p.st);
                    if st.turn {
                        return Err(AdapterError::failed("claude is still running a turn"));
                    }
                    if st.runs_other(&spec) {
                        let why = why.unwrap_or_else(|| "not switched".into());
                        let quiet = !st.auto && st.asks.is_empty() && st.tasks.is_empty();
                        if quiet {
                            switch_log(&spec, "restart", &why);
                            st.stopping = true; // its exit is ours, not a crash
                            drop(st);
                            self.reap(&p);
                            return self.spawn(&spec, emit, true);
                        }
                        switch_log(&spec, "next child", &format!("{why}; background work runs"));
                        st.switching = true;
                    } else {
                        switch_log(&spec, "live", "set in place");
                        st.switching = false;
                    }
                }
                st.turn = true;
                st.emit = Some(emit);
                st.access = spec.access;
                if let Err(e) = p.send_user(&mut st, &spec.prompt) {
                    st.turn = false;
                    return Err(e);
                }
                return Ok(());
            }
            self.reap(&p); // on its way out; one writer per session file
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
                let n = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
                let line = json!({"type": "control_request", "request_id": format!("awaito_stop_{n}"),
                                  "request": {"subtype": "interrupt"}});
                let _ = p.write(&line.to_string()); // best effort: ends the turn at once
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

    /// The last `rate_limit_info` windows claude reported.
    fn usage(&self) -> Value {
        let info = lock(&self.inner.usage).clone();
        let windows: Vec<Value> = info
            .get("unifiedWindows")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(scope, w)| {
                        json!({"scope": scope, "used": w.get("utilization"),
                               "resetAt": w.get("resetsAt").and_then(Value::as_f64).map(iso),
                               "status": w.get("status"), "at": w.get("at")})
                    })
                    .collect()
            })
            .unwrap_or_default();
        if windows.is_empty() {
            json!({})
        } else {
            json!({"windows": windows})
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

    fn forker(&self) -> Option<&dyn Fork> {
        Some(self)
    }

    /// Copy the session file into the new folder's slug, so the record's `sessionFile` names a file
    /// that exists and grows. `--resume` would find the old file from any folder, but it appends
    /// to the copy in the cwd's slug when there is one. Copy, never move: the old file stays as
    /// the history before the move. An older copy there (the thread was in `to` before) is
    /// replaced, since the newest file holds every turn. A failed copy keeps the old file.
    fn rehome(
        &self,
        _thread_id: &str,
        session: &str,
        from: &str,
        to: &str,
    ) -> Result<Rehome, AdapterError> {
        // a fork that has not run yet resumes its source from any folder
        if session.is_empty() || lock(&self.inner.forks).contains_key(session) {
            return Ok(Rehome::default());
        }
        let root = self.inner.config_dir().join("projects");
        let Some(src) = session_file(&root, session, from) else {
            return Ok(Rehome {
                lost: true,
                ..Rehome::default()
            });
        };
        let dir = root.join(slug(to));
        let dst = dir.join(format!("{session}.jsonl"));
        if dst == src {
            return Ok(Rehome::default());
        }
        let tmp = dir.join(format!(".{session}.jsonl.awaito-tmp"));
        let copied = fs::create_dir_all(&dir)
            .and_then(|_| fs::copy(&src, &tmp))
            .and_then(|_| fs::rename(&tmp, &dst));
        let file = if copied.is_ok() {
            dst
        } else {
            let _ = fs::remove_file(&tmp);
            src
        };
        Ok(Rehome {
            session_file: Some(file.to_string_lossy().into_owned()),
            lost: false,
        })
    }

    /// A session file under `<config>/projects/<slug of dir>/` whose first prompt holds
    /// `first_prompt` (T3 Code may wrap it), newest first.
    fn find_session(&self, dirs: &[String], first_prompt: &str) -> Option<String> {
        let root = self.inner.config_dir().join("projects");
        let mut hits: Vec<(std::time::SystemTime, String)> = vec![];
        for d in dirs {
            let Ok(rd) = fs::read_dir(root.join(slug(d))) else {
                continue;
            };
            for e in rd.filter_map(Result::ok) {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                    continue;
                }
                let Ok(f) = fs::File::open(&path) else {
                    continue;
                };
                if first_session_prompt(BufReader::new(f))
                    .is_some_and(|p| prompt_matches(&p, first_prompt))
                    && let Some(id) = path.file_stem().and_then(|x| x.to_str())
                {
                    let t = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    hits.push((t, id.to_string()));
                }
            }
        }
        hits.into_iter().max().map(|(_, id)| id)
    }

    fn lister(&self) -> Option<&dyn Sessions> {
        Some(self)
    }
}

impl Steer for ClaudeAdapter {
    /// A user line written mid-turn joins the running turn (SPIKE-STDIO, two_turns_steer). A new
    /// model or effort goes first as `set_model` / `apply_flag_settings`, so claude uses them from
    /// its next model call, the steer included. When claude refuses or does not answer, the
    /// running turn keeps its model and the next send starts a new child.
    fn steer(&self, spec: RunSpec, _emit: Emit) -> Result<(), AdapterError> {
        let p = self
            .proc(&spec.thread_id)
            .filter(|p| p.alive())
            .ok_or_else(|| AdapterError::failed("no running claude turn to steer"))?;
        let mut st = lock(&p.st);
        if !st.turn {
            return Err(AdapterError::failed("no running claude turn to steer"));
        }
        let switch = st.runs_other(&spec);
        let pending = if switch {
            self.begin_switch(&p, &mut st, &spec)
        } else {
            vec![]
        };
        let sent = p.send_user(&mut st, &spec.prompt);
        drop(st);
        if switch {
            let why = self.finish_switch(&p, pending);
            let mut st = lock(&p.st);
            if st.runs_other(&spec) {
                let why = why.unwrap_or_else(|| "not switched".into());
                switch_log(&spec, "next child", &format!("{why}; mid-turn"));
                st.switching = true;
            } else {
                switch_log(&spec, "live", "set in place mid-turn");
                st.switching = false;
            }
        }
        sent
    }
}

impl Interrupt for ClaudeAdapter {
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
            let n = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let line = json!({"type": "control_request", "request_id": format!("awaito_int_{n}"),
                              "request": {"subtype": "interrupt"}});
            p.write(&line.to_string())?;
            st.interrupting = true;
        }
        Ok(true)
    }
}

impl Respond for ClaudeAdapter {
    /// Answer an open `can_use_tool`. False when claude no longer waits on it (cancelled, or the
    /// process ended): a late answer is never sent. A turn's end leaves its background asks open.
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
        let Some(ask) = st.asks.remove(request_id) else {
            return Ok(false);
        };
        let line = answer_line(request_id, &ask, decision, st.access);
        p.write(&line.to_string())?;
        Ok(true)
    }
}

impl Fork for ClaudeAdapter {
    /// A new session that branches from `session` (`fork: checkpoint`). The new id is picked here
    /// and returned at once. Claude creates the session on the fork's first turn (`start` or `send`
    /// with `spec.session` set to the new id), run as `--resume <session> --fork-session
    /// --session-id <new>`; `system/init` then carries the new id (SPIKE-STDIO, fork). A fork at a
    /// point adds `--resume-session-at <uuid>`, the last assistant message of the kept turn, found
    /// in the session file by the prompt of the first dropped turn (`fork_cut`). A fork that never
    /// ran lives only in this adapter's memory.
    fn fork(
        &self,
        thread_id: &str,
        session: &str,
        at: Option<&ForkPoint>,
    ) -> Result<String, AdapterError> {
        if session.is_empty() {
            return Err(AdapterError::failed("no claude session to fork"));
        }
        if at.is_none()
            && self
                .proc(thread_id)
                .is_some_and(|p| p.alive() && lock(&p.st).turn)
        {
            return Err(AdapterError::failed("cannot fork while a turn runs"));
        }
        // a fork of a fork that has not run yet branches from the same place
        let (from, parent_at) = lock(&self.inner.forks)
            .get(session)
            .cloned()
            .unwrap_or_else(|| (session.to_string(), None));
        let root = self.inner.config_dir().join("projects");
        let file = format!("{from}.jsonl");
        let path = fs::read_dir(&root).ok().and_then(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.path().join(&file))
                .find(|p| p.is_file())
        });
        let Some(path) = path else {
            return Err(AdapterError::failed(format!(
                "no claude session file for {from}"
            )));
        };
        let cut = match at {
            None => parent_at,
            Some(at) => {
                let body = fs::read_to_string(&path).map_err(|e| {
                    AdapterError::failed(format!("cannot read {}: {e}", path.display()))
                })?;
                Some(fork_uuid(&body, at).ok_or_else(|| {
                    AdapterError::failed("cannot find that message in the claude session")
                })?)
            }
        };
        let new = uuid::Uuid::new_v4().to_string();
        lock(&self.inner.forks).insert(new.clone(), (from, cut));
        Ok(new)
    }
}

/// The claude arguments for a fork's first turn.
pub fn fork_args(from: &str, at: Option<&str>, new: &str) -> Vec<String> {
    let mut out = vec!["--resume".to_string(), from.to_string()];
    if let Some(u) = at {
        out.extend(["--resume-session-at".to_string(), u.to_string()]);
    }
    out.extend([
        "--fork-session".to_string(),
        "--session-id".to_string(),
        new.to_string(),
    ]);
    out
}

/// A person's prompt in a claude session file line: a main-thread `user` line that is not a tool
/// result, a meta line or a compaction summary.
/// The first user prompt of a session file (read only up to it).
pub fn first_session_prompt(r: impl BufRead) -> Option<String> {
    r.lines()
        .map_while(Result::ok)
        .take(2000)
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .find_map(|v| session_prompt(&v))
}

/// A session's first prompt matches the one Awaito sent: the same text, or that text inside it
/// (a program in between may add its own lines around it).
pub fn prompt_matches(found: &str, want: &str) -> bool {
    let (f, w) = (found.trim(), want.trim());
    !w.is_empty() && (f == w || f.contains(w))
}

fn session_prompt(v: &Value) -> Option<String> {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
    if str_of(v, "type") != Some("user")
        || flag("isSidechain")
        || flag("isMeta")
        || flag("isCompactSummary")
        || v.get("toolUseResult").is_some()
    {
        return None;
    }
    match v.get("message")?.get("content")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => {
            if a.iter().any(|b| str_of(b, "type") == Some("tool_result")) {
                return None;
            }
            let t: Vec<&str> = a
                .iter()
                .filter(|b| str_of(b, "type") == Some("text"))
                .filter_map(|b| str_of(b, "text"))
                .collect();
            (!t.is_empty()).then(|| t.join("\n"))
        }
        _ => None,
    }
}

/// The uuid of the last main-thread assistant message before the first prompt a fork at `at`
/// drops, within the turn before it. None when the session file does not show that point.
pub fn fork_uuid(body: &str, at: &ForkPoint) -> Option<String> {
    let lines: Vec<Value> = body
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let (pos, prompts): (Vec<usize>, Vec<String>) = lines
        .iter()
        .enumerate()
        .filter_map(|(i, v)| session_prompt(v).map(|t| (i, t)))
        .unzip();
    let k = fork_cut(&prompts, at)?;
    lines[pos[k - 1] + 1..pos[k]]
        .iter()
        .rev()
        .find(|v| {
            str_of(v, "type") == Some("assistant")
                && v.get("isSidechain").and_then(Value::as_bool) != Some(true)
        })
        .and_then(|v| str_of(v, "uuid"))
        .map(String::from)
}

/// The `entrypoint` T3 Code writes on every user and assistant line of a Claude session it runs. Such
/// a session is driven through T3, never through claude directly (ENGINE.md rule 6), so it is never
/// listed as an outside session.
pub const T3_ENTRYPOINT: &str = "t3-code";

/// What one session file says, read line by line. Only small lines of known types are parsed.
fn read_session(path: &Path) -> Option<(SessionInfo, Option<String>)> {
    let f = fs::File::open(path).ok()?;
    // tool calls of the newest assistant message that have no result yet: (id, label)
    let mut open: Vec<(String, String)> = vec![];
    let mut open_msg = String::new();
    let session = path.file_stem()?.to_string_lossy().into_owned();
    let mut info = SessionInfo {
        session,
        status_source: Some("files".into()),
        ..SessionInfo::default()
    };
    let wanted = [
        "\"type\":\"user\"",
        "\"type\":\"assistant\"",
        "\"type\":\"ai-title\"",
        "\"type\":\"summary\"",
        "\"type\":\"last-prompt\"",
    ];
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if line.len() > 256 * 1024 || !wanted.iter().any(|w| line.contains(w)) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(ts) = str_of(&v, "timestamp") {
            if info.created_at.is_none() {
                info.created_at = Some(ts.into());
            }
            info.updated_at = Some(ts.into());
        }
        match str_of(&v, "type").unwrap_or("") {
            "ai-title" => info.title = str_of(&v, "aiTitle").map(String::from),
            "summary" if info.title.is_none() => {
                info.title = str_of(&v, "summary").map(String::from);
            }
            "last-prompt" => info.last_user = str_of(&v, "lastPrompt").map(String::from),
            kind @ ("user" | "assistant") => {
                if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if str_of(&v, "entrypoint") == Some(T3_ENTRYPOINT) {
                    return None; // T3 Code runs this session: it belongs to T3 (ENGINE.md rule 6)
                }
                if info.project_path.is_empty()
                    && let Some(cwd) = str_of(&v, "cwd")
                {
                    info.project_path = cwd.into();
                }
                let msg = v.get("message").unwrap_or(&Value::Null);
                let blocks = msg.get("content").and_then(Value::as_array);
                if kind == "assistant" {
                    // a new assistant message means every earlier tool call was answered
                    let mid = str_of(msg, "id").unwrap_or("");
                    if mid != open_msg {
                        open.clear();
                        open_msg = mid.into();
                    }
                    for b in blocks.into_iter().flatten() {
                        if str_of(b, "type") == Some("tool_use")
                            && let Some(id) = str_of(b, "id")
                        {
                            let label = tool_summary(
                                str_of(b, "name").unwrap_or("tool"),
                                b.get("input").unwrap_or(&Value::Null),
                            );
                            open.push((id.into(), label));
                        }
                    }
                } else {
                    for b in blocks.into_iter().flatten() {
                        if str_of(b, "type") == Some("tool_result") {
                            let id = str_of(b, "tool_use_id");
                            open.retain(|(o, _)| Some(o.as_str()) != id);
                        }
                    }
                }
                let text = match msg.get("content") {
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(Value::Array(a)) => {
                        let t: Vec<&str> = a
                            .iter()
                            .filter(|b| str_of(b, "type") == Some("text"))
                            .filter_map(|b| str_of(b, "text"))
                            .collect();
                        (!t.is_empty()).then(|| t.join("\n"))
                    }
                    _ => None,
                };
                if kind == "assistant" {
                    if let Some(m) = str_of(msg, "model") {
                        info.model = Some(m.into());
                    }
                    if text.is_some() {
                        info.last_agent = text.map(|t| cut(&t, 500));
                    }
                } else if let Some(t) = text {
                    info.last_user = Some(cut(&t, 500));
                }
            }
            _ => {}
        }
    }
    if info.updated_at.is_none()
        && let Ok(t) = fs::metadata(path).and_then(|m| m.modified())
        && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
    {
        info.updated_at = Some(iso(d.as_secs_f64()));
    }
    let tool = open.into_iter().next().map(|(_, label)| label);
    (!info.project_path.is_empty()).then_some((info, tool))
}

/// What a running Claude Code process says about itself in `<config>/sessions/<pid>.json`.
struct Live {
    pid: u32,
    /// `busy`, `idle` or `waiting`.
    status: String,
    /// Set while `status` is `waiting`: `input needed` (a question dialog) or `permission prompt`.
    waiting_for: String,
    /// `statusUpdatedAt`, in ms.
    at: i64,
    /// The folder the process runs in.
    cwd: String,
    /// `interactive` for a session a person types into.
    kind: String,
    /// What started it: `cli` for a terminal, `t3-code` for T3 Code.
    entrypoint: String,
}

impl Live {
    /// A session a person has open in Claude Code itself: not one T3 Code runs (ENGINE.md rule 6)
    /// and not a headless run, which nobody sits in front of.
    fn in_person(&self) -> bool {
        self.entrypoint != T3_ENTRYPOINT && (self.kind.is_empty() || self.kind == "interactive")
    }
}

/// The file of `session` under `<config>/projects`: in the folder named after `cwd`, else in any
/// project folder (a session keeps the folder it started in). None for an id that is not a file name.
fn session_file(root: &Path, session: &str, cwd: &str) -> Option<PathBuf> {
    let plain = !session.is_empty()
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !plain {
        return None;
    }
    let name = format!("{session}.jsonl");
    if !cwd.is_empty() {
        let p = root.join(slug(cwd)).join(&name);
        if p.is_file() {
            return Some(p);
        }
    }
    fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path().join(&name))
        .find(|p| p.is_file())
}

/// Running Claude Code processes by session id, from `<config>/sessions/<pid>.json`. Claude Code
/// removes the file when it exits; a file a crash left behind is skipped because its process is gone.
/// Only `<pid>.json` is opened: the `.key` files beside them are never read.
fn live_sessions(config: &Path) -> HashMap<String, Live> {
    let mut out: HashMap<String, Live> = HashMap::new();
    let Ok(rd) = fs::read_dir(config.join("sessions")) else {
        return out;
    };
    for e in rd.filter_map(Result::ok) {
        let path = e.path();
        let is_pid = path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !is_pid
            || path.extension().and_then(|x| x.to_str()) != Some("json")
            || e.metadata().map_or(true, |m| m.len() > 64 * 1024)
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let pid = v
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok());
        let (Some(sid), Some(pid)) = (str_of(&v, "sessionId"), pid) else {
            continue;
        };
        if !crate::daemon::pid_alive(pid) {
            continue;
        }
        let live = Live {
            pid,
            status: str_of(&v, "status").unwrap_or("").into(),
            waiting_for: str_of(&v, "waitingFor").unwrap_or("").into(),
            at: v
                .get("statusUpdatedAt")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            cwd: str_of(&v, "cwd").unwrap_or("").into(),
            kind: str_of(&v, "kind").unwrap_or("").into(),
            entrypoint: str_of(&v, "entrypoint").unwrap_or("").into(),
        };
        if out.get(sid).is_none_or(|old| old.at <= live.at) {
            out.insert(sid.into(), live);
        }
    }
    out
}

/// The structural floor: what the process itself reports wins over anything read from the words.
/// `running`, `owner` and `waiting` come from the process file; `tool` is the tool call that has no
/// result yet, named in a permission request. A session with no running process is not running.
fn apply_live(info: &mut SessionInfo, live: Option<&Live>, tool: Option<String>) {
    let Some(live) = live else {
        info.running = Some(false);
        info.owner = Some(None);
        return;
    };
    info.owner = Some(Some(json!({"pid": live.pid})));
    info.running = match live.status.as_str() {
        "busy" | "waiting" => Some(true),
        "idle" => Some(false),
        _ => None,
    };
    if live.status != "waiting" {
        return;
    }
    let mut payload = Map::new();
    payload.insert("source".into(), json!("claude"));
    payload.insert("waitingFor".into(), json!(live.waiting_for));
    let (kind, summary) = if live.waiting_for.contains("permission") {
        let summary = match tool {
            Some(t) => {
                payload.insert("tool".into(), json!(t));
                format!("Permission needed in Claude Code: {t}")
            }
            None => "Permission needed in Claude Code".to_string(),
        };
        (RequestType::Permission, summary)
    } else if live.waiting_for.is_empty() || live.waiting_for == "input needed" {
        (
            RequestType::Question,
            "Waiting for your answer in Claude Code".to_string(),
        )
    } else {
        (
            RequestType::Question,
            format!("Waiting in Claude Code: {}", cut(&live.waiting_for, 120)),
        )
    };
    info.waiting = Some(Waiting {
        id: format!("claude-wait-{}", live.at),
        kind,
        summary,
        payload,
    });
}

/// True when a line of the session file says T3 Code runs it: the same test `read_session` makes,
/// without reading the rest of the file once it is found.
fn run_by_t3(path: &Path) -> bool {
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if line.len() > 256 * 1024 || !line.contains(T3_ENTRYPOINT) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = str_of(&v, "type").unwrap_or("");
        if (kind == "user" || kind == "assistant")
            && v.get("isSidechain").and_then(Value::as_bool) != Some(true)
            && str_of(&v, "entrypoint") == Some(T3_ENTRYPOINT)
        {
            return true;
        }
    }
    false
}

impl Sessions for ClaudeAdapter {
    /// `"t3-code"` when the session's file shows T3 Code runs it. The file is looked for in the
    /// project's folder under `<config>/projects`, then in every folder there (the cwd Claude used may
    /// differ from the record's real path).
    fn run_elsewhere(&self, session: &str, project_path: &str) -> Option<String> {
        if session.is_empty() || session.contains(['/', '\\']) || session.starts_with('.') {
            return None;
        }
        let root = self.inner.config_dir().join("projects");
        let file = format!("{session}.jsonl");
        let first = root.join(slug(project_path)).join(&file);
        let path = if first.is_file() {
            first
        } else {
            fs::read_dir(&root)
                .ok()?
                .filter_map(Result::ok)
                .map(|e| e.path().join(&file))
                .find(|p| p.is_file())?
        };
        run_by_t3(&path).then(|| T3_ENTRYPOINT.to_string())
    }

    /// Sessions from `<config>/projects/*/*.jsonl`. With a project, only that project's folder.
    /// Whether one runs, and whether it waits on a person, comes from `<config>/sessions/<pid>.json`.
    fn sessions(&self, project_path: Option<&str>) -> Vec<SessionInfo> {
        let config = self.inner.config_dir();
        let live = live_sessions(&config);
        let root = config.join("projects");
        let dirs: Vec<PathBuf> = match project_path {
            Some(p) => vec![root.join(slug(p))],
            None => fs::read_dir(&root)
                .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
                .unwrap_or_default(),
        };
        let want = project_path.map(realpath);
        let mut out = vec![];
        for dir in dirs {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.filter_map(Result::ok) {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                    continue;
                }
                if let Some((mut info, tool)) = read_session(&path)
                    && want
                        .as_ref()
                        .is_none_or(|w| realpath(&info.project_path) == *w)
                {
                    let state = live.get(&info.session);
                    apply_live(&mut info, state, tool);
                    out.push(info);
                }
            }
        }
        out
    }

    /// The sessions with a running Claude Code process a person has open, from `<config>/sessions`,
    /// each read from its own session file. No walk over every project folder. A session in `also`
    /// with no running process comes back as not running; when its file is gone too, with only
    /// that fact.
    fn sessions_live(&self, also: &[(String, String)]) -> Option<Vec<SessionInfo>> {
        let config = self.inner.config_dir();
        let root = config.join("projects");
        let live = live_sessions(&config);
        let mut out = vec![];
        for (sid, state) in &live {
            if !state.in_person() {
                continue;
            }
            let Some(path) = session_file(&root, sid, &state.cwd) else {
                continue; // no message yet: Claude Code writes the file with the first one
            };
            if let Some((mut info, tool)) = self.inner.read_cached(&path) {
                apply_live(&mut info, Some(state), tool);
                out.push(info);
            }
        }
        for (sid, project) in also {
            if live.contains_key(sid) {
                continue;
            }
            let read = session_file(&root, sid, project).and_then(|p| self.inner.read_cached(&p));
            let mut info = match read {
                Some((info, _)) => info,
                None => SessionInfo {
                    session: sid.clone(),
                    project_path: project.clone(),
                    ..SessionInfo::default()
                },
            };
            apply_live(&mut info, None, None);
            out.push(info);
        }
        Some(out)
    }
}

/// Windows: the child runs inside a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so `kill`
/// (`TerminateJobObject`) ends every process it started, and the tree also goes when the handle is
/// closed (the Proc is dropped, or Awaito itself exits).
#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub(super) struct Job(HANDLE);

    // SAFETY: a job handle is a kernel handle; any thread may use or close it.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// A new job holding `child`, or None when any step fails (then only the child is killed).
        pub(super) fn new(child: &Child) -> Option<Job> {
            // SAFETY: plain Win32 calls on handles we own; `info` outlives the call that reads it.
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return None;
                }
                let job = Job(h); // closed on every early return below
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return None;
                }
                if AssignProcessToJobObject(h, child.as_raw_handle() as HANDLE) == 0 {
                    return None;
                }
                Some(job)
            }
        }

        pub(super) fn kill(&self) {
            // SAFETY: self.0 is a live job handle until Drop.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closed once, here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Markers a running Claude Code session (or T3 Code) puts in its children's environment. A claude the engine
/// starts must not inherit them: CLAUDE_CODE_CHILD_SESSION turns transcript saving off, and the session id,
/// socket and token point at the parent session. Same list as `core/reader.py` SESSION_MARKERS.
pub(crate) const SESSION_MARKERS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "AI_AGENT",
    "T3CODE_THREAD_ID",
    "T3CODE_DESKTOP_HOST_SCOPE",
];

fn strip_session_markers(cmd: &mut Command) {
    for k in SESSION_MARKERS {
        cmd.env_remove(k);
    }
}

/// Keep every window claude has reported. One `rate_limit_event` names only the windows it is about
/// (often just `seven_day`), so a later event must not erase the five-hour window an earlier one gave.
fn merge_usage(store: &mut Value, info: &Value) {
    let mut wins = store.get("unifiedWindows").cloned().unwrap_or(json!({}));
    if let (Some(old), Some(new)) = (
        wins.as_object_mut(),
        info.get("unifiedWindows").and_then(Value::as_object),
    ) {
        for (k, w) in new {
            let mut w = w.clone();
            w["at"] = json!(iso(now()));
            old.insert(k.clone(), w);
        }
    }
    *store = info.clone();
    store["unifiedWindows"] = wins;
}

/// Ask a short-lived `claude -p` child for its model list: `initialize` only, no prompt, so no
/// model call and no session file. The `default` alias is folded into the model it resolves to.
fn claude_models(cfg: &ClaudeConfig) -> Vec<Value> {
    let mut cmd = Command::new(&cfg.bin);
    strip_session_markers(&mut cmd);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ])
    .envs(cfg.env.iter().map(|(k, v)| (k, v)))
    .current_dir(std::env::temp_dir());
    let init = json!({"type": "control_request", "request_id": "awaito-models",
                      "request": {"subtype": "initialize", "hooks": null}});
    let got = probe_json(cmd, &[init], Duration::from_secs(20), |v| {
        (v["type"] == "control_response").then(|| v["response"]["response"]["models"].clone())
    });
    claude_model_list(
        got.as_ref()
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    )
}

/// `initialize`'s `models` in the engine's shape (see `Adapter::models`).
fn claude_model_list(raw: &[Value]) -> Vec<Value> {
    let default = raw
        .iter()
        .find(|m| m["value"] == "default")
        .and_then(|m| m["resolvedModel"].as_str())
        .unwrap_or("");
    raw.iter()
        .filter_map(|m| {
            let id = m["value"]
                .as_str()
                .filter(|v| !v.is_empty() && *v != "default")?;
            let more = m["overflow"].as_bool().unwrap_or(false);
            Some(json!({
                // Keep the picker alias and expose the exact model for scoped launches.
                "id": id,
                "resolvedModel": m["resolvedModel"].as_str(),
                "name": m["displayName"].as_str().unwrap_or(id),
                "description": m["description"].as_str().unwrap_or(""),
                "efforts": m.get("supportedEffortLevels").cloned().unwrap_or_else(|| json!([])),
                "fast": m["supportsFastMode"].as_bool().unwrap_or(false),
                "more": more,
                "default": !more && !default.is_empty() && m["resolvedModel"] == default,
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn usage_keeps_windows_across_events() {
        let mut u = json!({});
        merge_usage(
            &mut u,
            &json!({"status": "allowed", "unifiedWindows": {"five_hour": {"utilization": 0.4, "resetsAt": 1.0e9, "status": "allowed"}}}),
        );
        merge_usage(
            &mut u,
            &json!({"status": "allowed", "unifiedWindows": {"seven_day": {"utilization": 0.27, "resetsAt": 2.0e9, "status": "allowed"}}}),
        );
        let w = &u["unifiedWindows"];
        assert_eq!(w["five_hour"]["utilization"], 0.4);
        assert_eq!(w["seven_day"]["utilization"], 0.27);
        assert!(w["seven_day"]["at"].is_string());
        merge_usage(&mut u, &json!({"status": "allowed"}));
        assert_eq!(u["unifiedWindows"]["five_hour"]["utilization"], 0.4);
    }

    #[test]
    fn tool_summary_names_notebooks_and_skills() {
        assert_eq!(tool_summary("WebSearch", &json!({"query": "tea"})), "tea");
        assert_eq!(
            tool_summary("NotebookEdit", &json!({"notebook_path": "/w/a.ipynb"})),
            "NotebookEdit /w/a.ipynb"
        );
        assert_eq!(
            tool_summary("Skill", &json!({"skill": "code-review"})),
            "Skill code-review"
        );
        assert_eq!(
            tool_summary("Edit", &json!({"file_path": "/w/x.rs"})),
            "Edit /w/x.rs"
        );
    }

    #[test]
    fn spawned_claude_drops_parent_session_markers() {
        let mut cmd = Command::new("true");
        strip_session_markers(&mut cmd);
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for k in [
            "CLAUDECODE",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_MESSAGING_TOKEN",
        ] {
            assert!(removed.iter().any(|r| r == k), "{k} not removed");
        }
        assert!(!removed.iter().any(|r| r == "CLAUDE_CONFIG_DIR"));
    }

    use super::*;

    #[test]
    fn report_prompt_names_every_field() {
        for f in [
            "awaito-report",
            "\"state\"",
            "\"headline\"",
            "\"outcome\"",
            "\"needs_you\"",
            "\"blockers\"",
            "\"next\"",
            "\"decisions\"",
            "\"changed\"",
            "\"links\"",
            "\"proof\"",
            "\"not_checked\"",
        ] {
            assert!(REPORT_PROMPT.contains(f), "{f}");
        }
        let all = appended_prompt();
        assert!(all.starts_with(ASK_PROMPT) && all.ends_with(REPORT_PROMPT));
        assert!(!all.contains('\u{2014}'), "no em dashes in prompt copy");
        // the example object in the prompt is valid JSON, so the agent copies a valid shape
        let start = REPORT_PROMPT.find('{').unwrap();
        let end = REPORT_PROMPT.rfind('}').unwrap();
        let v: Value = serde_json::from_str(&REPORT_PROMPT[start..=end]).unwrap();
        assert!(v.get("proof").is_some());
    }

    fn spec(access: Access, opts: Value) -> RunSpec {
        RunSpec {
            thread_id: "thr-1".into(),
            project_path: "/tmp".into(),
            prompt: "x".into(),
            session: None,
            model: None,
            effort: None,
            options: opts.as_object().cloned().unwrap_or_default(),
            access,
            parent_thread_id: None,
        }
    }

    #[test]
    fn permission_mode_only_narrows() {
        assert_eq!(
            permission_mode(&spec(Access::Supervised, json!({}))).unwrap(),
            "default"
        );
        assert_eq!(
            permission_mode(&spec(Access::ReadOnly, json!({}))).unwrap(),
            "plan"
        );
        assert_eq!(
            permission_mode(&spec(Access::Full, json!({}))).unwrap(),
            "bypassPermissions"
        );
        let narrower = json!({"permission_mode": "plan"});
        assert_eq!(
            permission_mode(&spec(Access::Supervised, narrower)).unwrap(),
            "plan"
        );
        let wider = json!({"permission_mode": "bypassPermissions"});
        assert!(permission_mode(&spec(Access::Supervised, wider)).is_err());
        assert!(permission_mode(&spec(Access::Full, json!({"permission_mode": "x"}))).is_err());
    }

    #[test]
    fn slug_turns_non_alphanumerics_into_dashes() {
        assert_eq!(slug("/nonexistent-x/a.b_c"), "-nonexistent-x-a-b-c");
    }

    #[test]
    fn question_answers_are_keyed_by_question_text() {
        let req = json!({"tool_name": "AskUserQuestion", "input": {"questions": [
            {"question": "Tabs or spaces?", "options": [{"label": "Tabs"}, {"label": "Spaces"}]}]}});
        let (ask, ev) = request_event("r1", &req);
        assert_eq!(ev["type"], "question");
        assert_eq!(ev["options"][1]["id"], "Spaces");
        let line = answer_line("r1", &ask, &Answer::option("Spaces"), Access::Supervised);
        let r = &line["response"]["response"];
        assert_eq!(r["behavior"], "allow");
        assert_eq!(r["updatedInput"]["answers"]["Tabs or spaces?"], "Spaces");
        let line = answer_line(
            "r1",
            &ask,
            &Answer::new(Decision::Cancel),
            Access::Supervised,
        );
        assert_eq!(line["response"]["response"]["behavior"], "deny");
    }

    fn ask(tool: &str, input: Value, suggestions: Value) -> Ask {
        Ask {
            kind: AskKind::Permission,
            tool: tool.into(),
            input,
            suggestions: Some(suggestions),
        }
    }

    #[test]
    fn session_rules_stay_in_the_session_and_under_the_ceiling() {
        // Bash: claude suggests localSettings; the rule must not be written to the project
        let bash = ask(
            "Bash",
            json!({"command": "ping -c 1 127.0.0.1"}),
            json!([{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ping -c 1 127.0.0.1"}],
                    "behavior": "allow", "destination": "localSettings"}]),
        );
        let p = session_permissions(&bash, Access::Supervised);
        assert_eq!(p.as_array().unwrap().len(), 1);
        assert_eq!(p[0]["destination"], "session");
        assert_eq!(p[0]["rules"][0]["ruleContent"], "ping -c 1 127.0.0.1");
        // Write: setMode acceptEdits is wider than supervised, so only Write is allowed
        let write = ask(
            "Write",
            json!({"file_path": "/w/a.txt"}),
            json!([{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]),
        );
        let p = session_permissions(&write, Access::Supervised);
        assert_eq!(p[0]["type"], "addRules");
        assert_eq!(p[0]["rules"][0], json!({"toolName": "Write"}));
        // on an accept-edits thread the mode fits the ceiling and is kept
        let p = session_permissions(&write, Access::AcceptEdits);
        assert_eq!(
            p[0],
            json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"})
        );
        // no suggestion: a rule for that one command
        let bare = Ask {
            suggestions: None,
            ..ask("Bash", json!({"command": "make"}), json!([]))
        };
        let p = session_permissions(&bare, Access::Supervised);
        assert_eq!(
            p[0]["rules"][0],
            json!({"toolName": "Bash", "ruleContent": "make"})
        );
        let line = answer_line(
            "r",
            &bash,
            &Answer::new(Decision::AcceptForSession),
            Access::Supervised,
        );
        let r = &line["response"]["response"];
        assert_eq!(r["behavior"], "allow");
        assert_eq!(r["updatedPermissions"][0]["destination"], "session");
    }

    #[test]
    fn stavell_permissions_cannot_be_saved_for_future_tasks() {
        let req = json!({"tool_name":"mcp__stavell__delegate","input":{"workers":[]}});
        let (ask, event) = request_event("r", &req);
        assert_eq!(event["payload"]["onceOnly"], true);
        let answer = |choice| {
            answer_line("r", &ask, &Answer::new(choice), Access::Supervised)["response"]["response"]
                .clone()
        };
        assert_eq!(answer(Decision::Accept)["behavior"], "allow");
        let persistent = answer(Decision::AcceptForSession);
        assert_eq!(persistent["behavior"], "deny");
        assert!(persistent.get("updatedPermissions").is_none());
    }

    #[test]
    fn several_questions_get_one_answer_each() {
        let req = json!({"tool_name": "AskUserQuestion", "input": {"questions": [
            {"question": "Which language?", "options": [{"label": "Rust"}, {"label": "Go"}]},
            {"question": "Which features?", "multiSelect": true,
             "options": [{"label": "Logging"}, {"label": "Metrics"}]}]}});
        let (ask, ev) = request_event("r1", &req);
        assert_eq!(ev["summary"], "Which language? (+1 more)");
        assert_eq!(ev["payload"]["questions"].as_array().unwrap().len(), 2);
        let text = json!({"Which language?": "Go", "Which features?": ["Logging", "Metrics"],
                          "Not asked?": "x"})
        .to_string();
        let line = answer_line("r1", &ask, &Answer::text(&text), Access::Supervised);
        let answers = &line["response"]["response"]["updatedInput"]["answers"];
        assert_eq!(
            *answers,
            json!({"Which language?": "Go", "Which features?": "Logging, Metrics"})
        );
        // plain text answers every question
        let line = answer_line("r1", &ask, &Answer::text("skip"), Access::Supervised);
        let answers = &line["response"]["response"]["updatedInput"]["answers"];
        assert_eq!(answers["Which features?"], "skip");
    }

    #[test]
    fn cost_is_per_turn() {
        let mut st = ProcState::default();
        let a = finished(
            &mut st,
            &json!({"subtype": "success", "total_cost_usd": 0.002}),
        );
        let b = finished(
            &mut st,
            &json!({"subtype": "success", "total_cost_usd": 0.005}),
        );
        assert!((a["costUsd"].as_f64().unwrap() - 0.002).abs() < 1e-12);
        assert!((b["costUsd"].as_f64().unwrap() - 0.003).abs() < 1e-12);
    }

    #[test]
    fn api_time_per_turn_from_the_running_total() {
        // claude 2.x: duration_api_ms grows per process; a `/compact` result reports 0
        let mut st = ProcState::default();
        let r = |ms: u64| json!({"subtype": "success", "duration_api_ms": ms, "usage": {"output_tokens": 3}});
        assert_eq!(finished(&mut st, &r(2047))["usage"]["api_ms"], 2047);
        assert_eq!(finished(&mut st, &r(3596))["usage"]["api_ms"], 1549);
        assert!(finished(&mut st, &r(0))["usage"].get("api_ms").is_none());
        assert_eq!(finished(&mut st, &r(4000))["usage"]["api_ms"], 404);
    }

    /// Edge 9 of a folder change: the session file is copied into the new folder's slug, the old
    /// one stays, a later move back replaces the stale copy, and a missing file is `lost`.
    #[test]
    fn rehome_copies_the_session_file_into_the_new_folder() {
        let base =
            std::env::temp_dir().join(format!("awaito-rh-{}", uuid::Uuid::new_v4().simple()));
        let (cfg_dir, a_dir, b_dir) = (base.join("cfg"), base.join("a"), base.join("b"));
        for d in [&cfg_dir, &a_dir, &b_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let (a, b) = (
            a_dir.to_string_lossy().into_owned(),
            b_dir.to_string_lossy().into_owned(),
        );
        let ad = ClaudeAdapter::new(ClaudeConfig {
            config_dir: Some(cfg_dir.clone()),
            ..ClaudeConfig::default()
        });
        let root = cfg_dir.join("projects");
        let in_a = root.join(slug(&a)).join("s1.jsonl");
        let in_b = root.join(slug(&b)).join("s1.jsonl");
        fs::create_dir_all(in_a.parent().unwrap()).unwrap();
        fs::write(&in_a, "{\"n\":1}\n").unwrap();

        let r = ad.rehome("thr-1", "s1", &a, &b).unwrap();
        assert!(!r.lost);
        assert_eq!(r.session_file.as_deref(), in_b.to_str());
        assert_eq!(fs::read_to_string(&in_b).unwrap(), "{\"n\":1}\n");
        assert!(in_a.is_file(), "copy, never move");

        // turns in b grow the copy; moving back to a replaces a's stale file with it
        fs::write(&in_b, "{\"n\":1}\n{\"n\":2}\n").unwrap();
        let r = ad.rehome("thr-1", "s1", &b, &a).unwrap();
        assert_eq!(r.session_file.as_deref(), in_a.to_str());
        assert_eq!(fs::read_to_string(&in_a).unwrap(), "{\"n\":1}\n{\"n\":2}\n");
        let leftovers: Vec<_> = fs::read_dir(in_a.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains("awaito-tmp"))
            .collect();
        assert!(leftovers.is_empty());

        // edge 19: no file anywhere is a lost session; an unsafe id is never a path
        assert!(ad.rehome("thr-1", "gone", &a, &b).unwrap().lost);
        assert!(ad.rehome("thr-1", "../x", &a, &b).unwrap().lost);
        assert_eq!(ad.rehome("thr-1", "", &a, &b).unwrap(), Rehome::default());
        // a fork that has not run yet needs nothing
        lock(&ad.inner.forks).insert("s-new".into(), ("s1".into(), None));
        assert_eq!(
            ad.rehome("thr-1", "s-new", &a, &b).unwrap(),
            Rehome::default()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reads_a_session_file() {
        let dir = std::env::temp_dir().join(format!("awaito-cc-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("abc.jsonl");
        let lines = [
            json!({"type": "user", "cwd": "/w", "timestamp": "2026-11-14T10:00:00Z",
                   "message": {"role": "user", "content": "hi"}}),
            json!({"type": "assistant", "cwd": "/w", "timestamp": "2026-11-14T10:00:05Z",
                   "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "hello"}]}}),
            json!({"type": "ai-title", "aiTitle": "Greeting"}),
        ];
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(&f, body.join("\n")).unwrap();
        let (info, _) = read_session(&f).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(info.session, "abc");
        assert_eq!(info.project_path, "/w");
        assert_eq!(info.title.as_deref(), Some("Greeting"));
        assert_eq!(info.last_user.as_deref(), Some("hi"));
        assert_eq!(info.last_agent.as_deref(), Some("hello"));
        assert_eq!(info.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(info.created_at.as_deref(), Some("2026-11-14T10:00:00Z"));
        assert_eq!(info.updated_at.as_deref(), Some("2026-11-14T10:00:05Z"));
    }

    #[test]
    fn model_list_folds_default_and_keeps_overflow() {
        let raw = vec![
            json!({"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default"}),
            json!({"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5",
                   "description": "Most capable", "supportedEffortLevels": ["low", "high"],
                   "supportsFastMode": true}),
            json!({"value": "sonnet", "resolvedModel": "claude-sonnet-5-5", "displayName": "Sonnet 5.5"}),
            json!({"value": "claude-opus-4-8", "resolvedModel": "claude-opus-4-8", "overflow": true}),
        ];
        let l = claude_model_list(&raw);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0]["id"], "opus");
        assert_eq!(l[0]["resolvedModel"], "claude-opus-5-5");
        assert_eq!(l[0]["default"], true);
        assert_eq!(l[0]["fast"], true);
        assert_eq!(l[0]["efforts"], json!(["low", "high"]));
        assert_eq!(l[1]["default"], false);
        assert_eq!(l[1]["efforts"], json!([]));
        assert_eq!(l[2]["more"], true);
        assert_eq!(l[2]["name"], "claude-opus-4-8");
    }

    /// Runs the real `claude` on PATH: `cargo test -- --ignored live_claude_models`.
    #[test]
    #[ignore]
    fn live_claude_models() {
        let l = claude_models(&ClaudeConfig::default());
        eprintln!("{}", serde_json::to_string_pretty(&l).unwrap());
        assert!(l.len() > 3);
    }

    #[test]
    fn auto_compact_window_reads_the_adapter_entry_in_range() {
        let dir = std::env::temp_dir().join(format!("awaito-acw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("compaction.json");
        std::fs::write(
            &f,
            r#"{"claude-work":{"autoCompactWindow":256000},"claude":{"autoCompactWindow":5000}}"#,
        )
        .unwrap();
        assert_eq!(auto_compact_window(Some(&f), "claude-work"), Some(256_000));
        assert_eq!(auto_compact_window(Some(&f), "claude"), None); // below claude's minimum
        assert_eq!(auto_compact_window(Some(&f), "claude-personal"), None);
        assert_eq!(auto_compact_window(None, "claude-work"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
