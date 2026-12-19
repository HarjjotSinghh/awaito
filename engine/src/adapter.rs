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

/// Optional host policy for one desktop daemon. No wire parameter can supply
/// these options. The hook runs after the engine has allocated a thread ID.
pub struct ProviderPolicy {
    pub scope: Box<dyn Fn(&crate::store::Record) -> Option<Value> + Send + Sync>,
    pub matches_account: fn(&str, &Value) -> bool,
}
pub static PROVIDER_POLICY: std::sync::OnceLock<ProviderPolicy> = std::sync::OnceLock::new();
pub(crate) const HOST: &str = "__desktop_provider";

pub(crate) fn host(spec: &RunSpec) -> Result<&Value, AdapterError> {
    let scope = spec.options.get(HOST).unwrap_or(&Value::Null);
    if scope["denied"] == true {
        return Err(AdapterError::failed(
            "Desktop provider binding is no longer valid",
        ));
    }
    Ok(scope)
}

/// Environment the desktop asks for: `STAVELL_*` names with string values only, so a binding can
/// never change PATH, the account directory or anything else the engine set.
pub(crate) fn host_env(host: &Value) -> Vec<(String, String)> {
    host["env"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(k, _)| {
                    k.starts_with("STAVELL_")
                        && k.len() <= 64
                        && k.bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                })
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the desktop bound this turn to anything beyond the identity text and
/// `STAVELL_*` env every Stavell thread gets. An empty or malformed scope still counts,
/// so it is refused rather than read as "no binding".
pub(crate) fn bound(host: &Value) -> bool {
    match host.as_object() {
        Some(m) => m.is_empty() || m.keys().any(|k| k != "appendPrompt" && k != "env"),
        None => !host.is_null(),
    }
}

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

/// What an adapter did when its thread's project folder changed (`Adapter::rehome`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rehome {
    /// The session file the record names from now on, for an agent that keeps its sessions in a
    /// folder per project. None: the record keeps the one it has.
    pub session_file: Option<String>,
    /// The session cannot go on from the new folder (its file is gone). The engine then starts a
    /// new session on the next turn, opened with the conversation as text.
    pub lost: bool,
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

    /// Host-only routing identity. A missing descriptor opts out of delegation.
    fn orchestration_route(&self) -> Option<Value> {
        None
    }

    /// Account usage windows; may be `{}`.
    fn usage(&self) -> Value {
        json!({})
    }

    /// The models the agent offers right now, as it reports them (`{id, name, description,
    /// efforts, defaultEffort, fast, more, default}` each; `more` marks one a picker folds under
    /// "Show more"). No model call; an adapter may run a short helper child and cache the list.
    /// Empty when the agent cannot say; callers then fall back to `capabilities.models`.
    fn models(&self) -> Vec<Value> {
        Vec::new()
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

    /// Needed when `fork` is `tip` or `checkpoint`.
    fn forker(&self) -> Option<&dyn Fork> {
        None
    }

    /// For `fork: transcript`: how a fork of `session` should run. An agent that runs another
    /// agent's sessions (T3 Code on Claude Code or Codex) names that agent, so the engine forks its
    /// session instead. None: a transcript fork with no start options.
    fn branch(&self, _thread_id: &str, _session: &str, _project_path: &str) -> Option<Branch> {
        None
    }

    /// The id of this agent's session in one of `dirs` whose first prompt is `first_prompt`, for
    /// a session another program started and named (T3 Code keeps its own ids). The newest one
    /// wins. None when there is none.
    fn find_session(&self, _dirs: &[String], _first_prompt: &str) -> Option<String> {
        None
    }

    /// Needed when `sessions` is true.
    fn lister(&self) -> Option<&dyn Sessions> {
        None
    }

    /// The thread's project folder changes from `from` to `to` (`Engine::set_project`). No turn
    /// runs and the engine has already stopped any idle process, so the next turn starts a new one
    /// in `to` and resumes `session` there. An agent that files its sessions by folder makes the
    /// session findable from `to` here. The default does nothing: the agent takes the folder on
    /// resume (Codex `thread/resume` with `cwd`).
    fn rehome(
        &self,
        _thread_id: &str,
        _session: &str,
        _from: &str,
        _to: &str,
    ) -> Result<Rehome, AdapterError> {
        Ok(Rehome::default())
    }
}

/// Fold text into the running turn. No new turn, no extra `finished`.
pub trait Steer: Send + Sync {
    /// An adapter opting in must wait for the original turn and never start a new one.
    fn can_steer_during_startup(&self) -> bool {
        false
    }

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

/// A new session that branches from `session`. Returns the new session id, which the engine stores
/// on the new thread; the fork's first turn (`send` with that id as `spec.session`) runs it.
/// `at` is None for a fork at the tip (capability `fork: tip`), else the point to cut at
/// (capability `fork: checkpoint`). Only a checkpoint can fork while `thread_id` runs a turn.
pub trait Fork: Send + Sync {
    fn fork(
        &self,
        thread_id: &str,
        session: &str,
        at: Option<&ForkPoint>,
    ) -> Result<String, AdapterError>;
}

/// What `Adapter::branch` answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Branch {
    /// Fork the session of `agent` that backs the thread; `dirs` are the folders it may run in.
    Native { agent: String, dirs: Vec<String> },
    /// A transcript fork whose first turn starts with these `RunSpec.options`.
    Transcript { options: Map<String, Value> },
}

/// Where a fork cuts, worked out by the engine from the thread's event log. The fork keeps the
/// turns up to and including the one that holds the agent message `seq`, and drops `dropped` turns
/// after it (always at least one; a cut in the last turn is a tip fork and has no `ForkPoint`).
/// `next_prompt` is the prompt of the first dropped turn, which an adapter matches against its own
/// history: the event log of a synced or taken-over thread may not start where the session did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkPoint {
    pub seq: i64,
    pub kept: usize,
    pub dropped: usize,
    pub next_prompt: Option<String>,
}

/// The index in `prompts` (an agent's own turn prompts, oldest first) of the first prompt a fork at
/// `at` drops. A prompt equal to `at.next_prompt` (trimmed) wins, the one nearest index `at.kept`
/// when the text repeats; with no match, `at.kept` when the counts agree. None when the point
/// cannot be placed, or would drop the first prompt.
pub fn fork_cut(prompts: &[String], at: &ForkPoint) -> Option<usize> {
    let want = at
        .next_prompt
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let hit = want.and_then(|w| {
        prompts
            .iter()
            .enumerate()
            .filter(|(i, p)| *i > 0 && p.trim() == w)
            .min_by_key(|(i, _)| i.abs_diff(at.kept))
            .map(|(i, _)| i)
    });
    hit.or_else(|| (prompts.len() == at.kept + at.dropped && at.kept > 0).then_some(at.kept))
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
mod fork_cut_tests {
    use super::*;

    fn pt(kept: usize, dropped: usize, next: Option<&str>) -> ForkPoint {
        ForkPoint {
            seq: 1,
            kept,
            dropped,
            next_prompt: next.map(String::from),
        }
    }

    fn v(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_next_prompt_text_places_the_cut() {
        let p = v(&["a", "steered", "b", "c"]);
        assert_eq!(fork_cut(&p, &pt(1, 2, Some("b"))), Some(2));
        assert_eq!(fork_cut(&p, &pt(1, 2, Some("  c\n"))), Some(3));
    }

    #[test]
    fn a_repeated_prompt_takes_the_one_nearest_the_count() {
        let p = v(&["go", "go", "go", "go"]);
        assert_eq!(fork_cut(&p, &pt(2, 2, Some("go"))), Some(2));
        assert_eq!(fork_cut(&p, &pt(3, 1, Some("go"))), Some(3));
    }

    #[test]
    fn no_match_falls_back_to_the_count_only_when_it_agrees() {
        let p = v(&["a", "b", "c"]);
        assert_eq!(fork_cut(&p, &pt(1, 2, Some("zzz"))), Some(1));
        assert_eq!(fork_cut(&p, &pt(1, 3, Some("zzz"))), None);
        assert_eq!(fork_cut(&p, &pt(2, 1, None)), Some(2));
        // never drops the first prompt
        assert_eq!(fork_cut(&p, &pt(0, 3, Some("a"))), None);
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

/// A model list cached by an adapter: fresh for ten minutes, then served stale while one
/// background probe refreshes it, so a picker never waits on the helper child twice.
#[derive(Default)]
pub struct ModelCache {
    /// The last good list with its time, and whether a background refresh is running.
    st: std::sync::Mutex<(Option<Stamped>, bool)>,
}

type Stamped = (std::time::Instant, Vec<Value>);

impl ModelCache {
    const FRESH: std::time::Duration = std::time::Duration::from_secs(600);

    /// The cached list, probing with `probe` when there is none yet (blocking, once) or in the
    /// background when it is stale. A failed probe (empty list) keeps the last good one.
    pub fn get(self: &Arc<Self>, probe: impl Fn() -> Vec<Value> + Send + 'static) -> Vec<Value> {
        let mut g = self.st.lock().unwrap_or_else(|e| e.into_inner());
        match &g.0 {
            Some((at, list)) if at.elapsed() < Self::FRESH => list.clone(),
            Some((_, list)) => {
                let list = list.clone();
                if !g.1 {
                    g.1 = true;
                    let me = Arc::clone(self);
                    std::thread::spawn(move || {
                        let fresh = probe();
                        let mut g = me.st.lock().unwrap_or_else(|e| e.into_inner());
                        if !fresh.is_empty() {
                            g.0 = Some((std::time::Instant::now(), fresh));
                        }
                        g.1 = false;
                    });
                }
                list
            }
            None => {
                drop(g);
                let fresh = probe();
                if !fresh.is_empty() {
                    let mut g = self.st.lock().unwrap_or_else(|e| e.into_inner());
                    g.0 = Some((std::time::Instant::now(), fresh.clone()));
                }
                fresh
            }
        }
    }
}

/// Run a short-lived helper child (a model list probe): write `lines` to its stdin as JSON lines
/// and return the first stdout JSON line `pick` accepts, or None after `wait`. The child leads its
/// own process group and the whole group is killed either way. No model call.
pub fn probe_json(
    mut cmd: std::process::Command,
    lines: &[Value],
    wait: std::time::Duration,
    pick: impl Fn(&Value) -> Option<Value> + Send + 'static,
) -> Option<Value> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let kill = |child: &mut std::process::Child| {
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            if let Ok(pid) = i32::try_from(child.id())
                && pid > 0
            {
                // SAFETY: the child leads its own process group, so -pid names that group only.
                unsafe {
                    kill(-pid, 9);
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        kill(&mut child);
        return None;
    };
    for l in lines {
        if writeln!(stdin, "{l}").is_err() {
            break;
        }
    }
    let _ = stdin.flush();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(x) = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| pick(&v))
            {
                let _ = tx.send(x);
                return;
            }
        }
    });
    let got = rx.recv_timeout(wait).ok();
    drop(stdin);
    kill(&mut child);
    got
}

#[cfg(test)]
mod model_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn probe_json_returns_the_picked_line_and_kills_the_child() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "read l; echo nope; echo '{\"a\":1}'; sleep 30"]);
        let t = std::time::Instant::now();
        let got = probe_json(
            cmd,
            &[json!({"hi": 1})],
            std::time::Duration::from_secs(5),
            |v| v.get("a").cloned(),
        );
        assert_eq!(got, Some(json!(1)));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn probe_json_times_out_on_a_silent_child() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let got = probe_json(cmd, &[], std::time::Duration::from_millis(300), |v| {
            Some(v.clone())
        });
        assert_eq!(got, None);
    }

    #[test]
    fn model_cache_probes_once_and_keeps_the_last_good_list() {
        let c = Arc::new(ModelCache::default());
        let n = Arc::new(AtomicUsize::new(0));
        let n1 = n.clone();
        assert_eq!(
            c.get(move || {
                n1.fetch_add(1, Ordering::SeqCst);
                vec![json!("a")]
            }),
            vec![json!("a")]
        );
        let n2 = n.clone();
        assert_eq!(
            c.get(move || {
                n2.fetch_add(1, Ordering::SeqCst);
                vec![json!("b")]
            }),
            vec![json!("a")]
        );
        assert_eq!(n.load(Ordering::SeqCst), 1);
        // an empty first probe caches nothing, so the next call probes again
        let e = Arc::new(ModelCache::default());
        assert!(e.get(Vec::new).is_empty());
        assert_eq!(e.get(|| vec![json!("x")]), vec![json!("x")]);
    }
}
