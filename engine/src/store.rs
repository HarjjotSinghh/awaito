//! The Awaito thread store: one record per thread, whichever agent runs it (port of core/threads.py).
//!
//! Layout under `~/.awaito/threads/`:
//!   `<thread id>.json`       the record (written atomically)
//!   `<thread id>.jsonl`      the thread's events, one JSON object per line, append only
//!   `<thread id>.jsonl.<n>`  older event files, rotated by size and never pruned
//!   `.lock`                  taken while a record is read, changed and written back
//!   `.shutdown`              written by a clean `Engine::shutdown`, removed by the next engine start

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::adapter::{SessionInfo, Waiting, present};
use crate::json::{EventOut, OwnerOnly, to_pretty_ascii, to_py_line, write_atomic};
use crate::sync::{RLock, lock};
use crate::time::{iso, now, parse_iso};
use crate::types::{
    Access, AnswerPolicy, LimitState, Origin, RequestType, ResponseCapability, Status,
};

/// Command receipts kept per thread, oldest dropped first.
pub const RECEIPTS_MAX: usize = 64;
/// An event file past this size is renamed `<id>.jsonl.<n>`; nothing is ever pruned.
pub const ROTATE_BYTES: u64 = 8 << 20;
pub const TITLE_CHARS: usize = 120;
pub const LAST_AGENT_CHARS: usize = 600;
pub const LAST_USER_CHARS: usize = 300;

/// `threads.FIELDS`: the record keys `update` may change.
pub const FIELDS: [&str; 42] = [
    "title",
    "status",
    "session",
    "model",
    "effort",
    "lastUser",
    "lastAgent",
    "activity",
    "error",
    "costUsd",
    "limit",
    "readOnly",
    "createdAt",
    "updatedAt",
    "turns",
    "requests",
    "requestTimeout",
    "access",
    "parentThreadId",
    "answerPolicy",
    "autoResume",
    "resumeAt",
    "resumeTries",
    "receipts",
    "capabilities",
    "agentVersion",
    "sessionFile",
    "statusSource",
    "owner",
    "usage",
    "backgroundPending",
    "turnStartedAt",
    "hidden",
    "subagents",
    "movedTo",
    "movedFrom",
    "forkedFrom",
    "lastError",
    "retry",
    "context",
    "compactions",
    "looping",
];

// --- record types --------------------------------------------------------------------------------

/// A project is a folder. Its id is the real path, so the same folder always maps to one project.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub path: String,
    pub title: String,
}

/// `record.limit`: the last usage limit the agent reported.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limit {
    pub scope: String,
    #[serde(rename = "resetAt")]
    pub reset_at: Option<String>,
    pub verified: bool,
    pub source: String,
    pub state: LimitState,
    pub info: Option<Value>,
    pub at: String,
}

/// One open request (permission, question or auth) on a record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: RequestType,
    #[serde(default)]
    pub response_capability: ResponseCapability,
    #[serde(default = "open_state")]
    pub state: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub payload: Map<String, Value>,
    #[serde(default)]
    pub options: Vec<Value>,
    #[serde(default, rename = "createdAt")]
    pub created_at: String,
    #[serde(default, rename = "expiresAt")]
    pub expires_at: String,
}

fn open_state() -> String {
    "open".into()
}

/// One command receipt: what the command did and when.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Receipt {
    pub action: String,
    pub at: String,
}

/// Command receipts in the order they were stored (a JSON object on disk, like the Python dict).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Receipts(pub Vec<(String, Receipt)>);

impl Receipts {
    pub fn contains(&self, command_id: &str) -> bool {
        self.0.iter().any(|(k, _)| k == command_id)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    pub fn get(&self, command_id: &str) -> Option<&Receipt> {
        self.0.iter().find(|(k, _)| k == command_id).map(|(_, r)| r)
    }

    /// `threads.with_receipt`: these receipts plus one, capped at RECEIPTS_MAX.
    pub fn with(&self, command_id: &str, action: &str) -> Receipts {
        let mut got = self.0.clone();
        let entry = Receipt {
            action: action.into(),
            at: iso(now()),
        };
        match got.iter_mut().find(|(k, _)| k == command_id) {
            Some(slot) => slot.1 = entry,
            None => got.push((command_id.into(), entry)),
        }
        while got.len() > RECEIPTS_MAX {
            got.remove(0);
        }
        Receipts(got)
    }
}

impl Serialize for Receipts {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            m.serialize_entry(k, v)?;
        }
        m.end()
    }
}

impl<'de> Deserialize<'de> for Receipts {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Receipts;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of command receipts")
            }
            fn visit_unit<E>(self) -> Result<Receipts, E> {
                Ok(Receipts::default())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Receipts, A::Error> {
                let mut out = Vec::new();
                while let Some((k, v)) = a.next_entry::<String, Receipt>()? {
                    out.retain(|(old, _): &(String, Receipt)| *old != k);
                    out.push((k, v));
                }
                Ok(Receipts(out))
            }
        }
        d.deserialize_any(V)
    }
}

/// One thread record. Field order is the Python record's key order, so a record written here reads
/// the same as one written by core/threads.py. Keys this crate does not know are kept in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    pub agent: String,
    pub origin: Origin,
    pub project: Project,
    pub title: String,
    pub status: Status,
    pub session: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub read_only: bool,
    pub last_user: String,
    pub last_agent: String,
    pub activity: String,
    pub error: String,
    pub cost_usd: f64,
    pub turns: i64,
    pub limit: Option<Limit>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_source: Option<String>,
    pub requests: Vec<Request>,
    pub request_timeout: i64,
    pub access: Access,
    pub parent_thread_id: Option<String>,
    pub answer_policy: AnswerPolicy,
    pub auto_resume: bool,
    pub resume_at: Option<String>,
    pub resume_tries: i64,
    pub receipts: Receipts,
    pub capabilities: Option<Value>,
    pub agent_version: String,
    pub session_file: String,
    pub owner: Option<Value>,
    pub usage: Option<Value>,
    pub background_pending: bool,
    /// When the current or last turn started (ISO). Absent on records written before it existed, so
    /// those still write back byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<String>,
    /// Set when the engine hides a record from thread lists without deleting it: `{why, at}`. Today
    /// only the one-time rule-6 cleanup sets it (`Engine::hide_run_elsewhere`). Absent otherwise, so
    /// older records still write back byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<Value>,
    /// The subagents the thread started through its Task or Agent tool, oldest first:
    /// `[{id, name, type?, state, startedAt, endedAt?}]` with state running, done, failed or stopped
    /// (`Engine::subagent`). Absent until the first one, so older records still write back byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Value>,
    /// Set when the thread moved to another agent (`Engine::move_to`): `{id, agent, at}` of the new
    /// thread. Absent otherwise, so older records still write back byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<Value>,
    /// On the thread a move started: `{id, agent, at}` of the thread it came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<Value>,
    /// On a thread made by `Engine::fork`: `{threadId, at}`, the thread it branched from and the
    /// seq of the agent message it was cut at (null for the tip). Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<Value>,
    /// Why the last turn failed, from `health::error_info`: `{kind, message, retryable, status?,
    /// code?, at}`. Cleared when a turn ends well. Absent otherwise, so older records still write
    /// back byte for byte (as are the four fields below).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<Value>,
    /// The agent is retrying an API call now: `{attempt, maxAttempts?, delayMs?, kind, message,
    /// at}`. Cleared by the next output or the end of the turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<Value>,
    /// The context window in use: `{used, window, threshold?, source, at}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    /// Recent compactions, oldest first: `{state, trigger, before?, after?, at, endedAt?}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compactions: Option<Value>,
    /// A suspected loop in the current turn: `{kind: tool|compact, rule, tool?, signature?, count,
    /// at}`. Cleared when the next turn starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub looping: Option<Value>,
    /// Set when `Engine::set_project` changed the project folder: `{from, to, at, mode}` of the
    /// last change, mode `native` (the session follows) or `transcript` (the session could not
    /// follow; the next turn opens a new one with the conversation as text, and `session` names the
    /// old session). Absent otherwise, so older records still write back byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehomed: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Record {
    /// The Python base keys plus `threads.DEFAULTS`.
    fn default() -> Self {
        Record {
            id: String::new(),
            agent: String::new(),
            origin: Origin::Awaito,
            project: Project::default(),
            title: String::new(),
            status: Status::Idle,
            session: None,
            model: None,
            effort: None,
            read_only: false,
            last_user: String::new(),
            last_agent: String::new(),
            activity: String::new(),
            error: String::new(),
            cost_usd: 0.0,
            turns: 0,
            limit: None,
            created_at: String::new(),
            updated_at: String::new(),
            status_source: None,
            requests: vec![],
            request_timeout: 3600,
            access: Access::Supervised,
            parent_thread_id: None,
            answer_policy: AnswerPolicy::Human,
            auto_resume: false,
            resume_at: None,
            resume_tries: 0,
            receipts: Receipts::default(),
            capabilities: None,
            agent_version: String::new(),
            session_file: String::new(),
            owner: None,
            usage: None,
            background_pending: false,
            turn_started_at: None,
            hidden: None,
            subagents: None,
            moved_to: None,
            moved_from: None,
            forked_from: None,
            last_error: None,
            retry: None,
            context: None,
            compactions: None,
            looping: None,
            rehomed: None,
            extra: Map::new(),
        }
    }
}

/// The fields of one `update`. `None` leaves a field as it is; for nullable fields `Some(None)` writes
/// null. Deserializes from a JSON object of record keys (the Python keyword arguments).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Patch {
    pub title: Option<String>,
    pub status: Option<Status>,
    #[serde(deserialize_with = "present")]
    pub session: Option<Option<String>>,
    #[serde(deserialize_with = "present")]
    pub model: Option<Option<String>>,
    #[serde(deserialize_with = "present")]
    pub effort: Option<Option<String>>,
    pub last_user: Option<String>,
    pub last_agent: Option<String>,
    pub activity: Option<String>,
    pub error: Option<String>,
    pub cost_usd: Option<f64>,
    #[serde(deserialize_with = "present")]
    pub limit: Option<Option<Limit>>,
    pub read_only: Option<bool>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub turns: Option<i64>,
    pub requests: Option<Vec<Request>>,
    pub request_timeout: Option<i64>,
    pub access: Option<Access>,
    #[serde(deserialize_with = "present")]
    pub parent_thread_id: Option<Option<String>>,
    pub answer_policy: Option<AnswerPolicy>,
    pub auto_resume: Option<bool>,
    #[serde(deserialize_with = "present")]
    pub resume_at: Option<Option<String>>,
    pub resume_tries: Option<i64>,
    pub receipts: Option<Receipts>,
    #[serde(deserialize_with = "present")]
    pub capabilities: Option<Option<Value>>,
    pub agent_version: Option<String>,
    pub session_file: Option<String>,
    #[serde(deserialize_with = "present")]
    pub status_source: Option<Option<String>>,
    #[serde(deserialize_with = "present")]
    pub owner: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub usage: Option<Option<Value>>,
    pub background_pending: Option<bool>,
    #[serde(deserialize_with = "present")]
    pub turn_started_at: Option<Option<String>>,
    #[serde(deserialize_with = "present")]
    pub hidden: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub subagents: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub moved_to: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub moved_from: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub forked_from: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub last_error: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub retry: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub context: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub compactions: Option<Option<Value>>,
    #[serde(deserialize_with = "present")]
    pub looping: Option<Option<Value>>,
    /// Only `Engine::set_project` changes the project; `from_json` refuses the key.
    pub project: Option<Project>,
    #[serde(deserialize_with = "present")]
    pub rehomed: Option<Option<Value>>,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        *self == Patch::default()
    }

    /// A patch from a JSON object of record keys, refusing keys `update` does not take.
    pub fn from_json(fields: Value) -> Result<Patch, StoreError> {
        let Some(map) = fields.as_object() else {
            return Err(StoreError::Bad("fields must be an object".into()));
        };
        let mut bad: Vec<&str> = map
            .keys()
            .map(String::as_str)
            .filter(|k| !FIELDS.contains(k))
            .collect();
        if !bad.is_empty() {
            bad.sort_unstable();
            return Err(StoreError::Bad(format!(
                "unknown fields: {}",
                crate::json::py_list(&bad)
            )));
        }
        serde_json::from_value(fields).map_err(|e| StoreError::Bad(e.to_string()))
    }

    fn apply(self, rec: &mut Record) {
        macro_rules! set {
            ($($f:ident),+) => { $(if let Some(v) = self.$f { rec.$f = v; })+ };
        }
        set!(
            title,
            status,
            session,
            model,
            effort,
            last_user,
            last_agent,
            activity,
            error,
            cost_usd,
            limit,
            read_only,
            created_at,
            updated_at,
            turns,
            requests,
            request_timeout,
            access,
            parent_thread_id,
            answer_policy,
            auto_resume,
            resume_at,
            resume_tries,
            receipts,
            capabilities,
            agent_version,
            session_file,
            status_source,
            owner,
            usage,
            background_pending,
            turn_started_at,
            hidden,
            subagents,
            moved_to,
            moved_from,
            forked_from,
            last_error,
            retry,
            context,
            compactions,
            looping,
            project,
            rehomed
        );
    }
}

/// What `create` takes besides the agent and project path.
#[derive(Debug, Clone, Default)]
pub struct NewThread {
    pub origin: Origin,
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub session: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub project_title: Option<String>,
    /// Extra record fields, written as given (`createdAt`, `updatedAt` and `status` set the start values).
    pub fields: Patch,
}

/// Python raises `StoreError` (a ValueError) and its subclass `Duplicate`.
#[derive(Debug)]
pub enum StoreError {
    Bad(String),
    /// A command_id this thread has already seen. Holds the thread as it is now.
    Duplicate(Box<Record>),
    Io(io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Bad(m) => f.write_str(m),
            StoreError::Duplicate(_) => f.write_str("command already applied"),
            StoreError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

fn bad(msg: impl Into<String>) -> StoreError {
    StoreError::Bad(msg.into())
}

// --- helpers -------------------------------------------------------------------------------------

/// `^thr-[0-9a-f]{12}$`
pub fn is_thread_id(s: &str) -> bool {
    s.len() == 16
        && s.starts_with("thr-")
        && s[4..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `^[a-z0-9][a-z0-9._-]{0,31}$`
pub fn is_agent_name(s: &str) -> bool {
    let b = s.as_bytes();
    let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty()
        && b.len() <= 32
        && ok(b[0])
        && b[1..]
            .iter()
            .all(|&c| ok(c) || matches!(c, b'.' | b'_' | b'-'))
}

/// Python `repr()` of a string, close enough for error messages.
fn repr(s: &str) -> String {
    format!("'{s}'")
}

/// `threads.short`: stripped, then the first (or with `tail` the last) `n` characters.
pub fn short(text: &str, n: usize, tail: bool) -> String {
    let t = text.trim();
    let count = t.chars().count();
    if count <= n {
        t.to_string()
    } else if tail {
        t.chars().skip(count - n).collect()
    } else {
        t.chars().take(n).collect()
    }
}

/// `os.path.expanduser`: a leading `~` or `~/` becomes $HOME.
pub fn expanduser(path: &str) -> String {
    if (path == "~" || path.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{}{}", home.trim_end_matches('/'), &path[1..]);
    }
    path.to_string()
}

/// `os.path.realpath` for an absolute path, including paths that do not exist: the part that exists is
/// resolved through symlinks, the rest is added as written.
pub fn realpath(path: &str) -> String {
    let mut out = PathBuf::from("/");
    for comp in Path::new(path).components() {
        match comp {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                out.push(name);
                if let Ok(real) = fs::canonicalize(&out) {
                    out = real;
                }
            }
        }
    }
    out.to_string_lossy().into_owned()
}

/// `threads.project_of`.
pub fn project_of(path: &str, title: Option<&str>) -> Result<Project, StoreError> {
    let expanded = expanduser(path);
    if path.is_empty() || !expanded.starts_with('/') {
        return Err(bad("project path must be absolute"));
    }
    let real = realpath(&expanded);
    let base = Path::new(&real)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = match title {
        Some(t) if !t.is_empty() => t.to_string(),
        _ if !base.is_empty() => base,
        _ => real.clone(),
    };
    Ok(Project { path: real, title })
}

/// `watcher.HOME`: `~/.awaito`.
pub fn awaito_home() -> PathBuf {
    PathBuf::from(expanduser("~/.awaito"))
}

fn load_record(path: &Path) -> Option<Record> {
    let text = fs::read(path).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Torn-write tolerant: a line cut by a crash mid-write is skipped, never fatal.
fn read_events(path: &Path) -> Vec<Value> {
    let Ok(bytes) = fs::read(path) else {
        return vec![];
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .filter(Value::is_object)
        .collect()
}

fn int_seq(ev: &Value) -> Option<i64> {
    ev.get("seq").and_then(Value::as_i64)
}

// --- the store -----------------------------------------------------------------------------------

/// Called with the thread id after a record is written or an event appended. It runs while the store
/// lock may be held, so it must be quick and must not call back into the store.
pub type OnChange = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ThreadStore {
    root: PathBuf,
    epoch: RwLock<String>,
    rotate_bytes: AtomicU64,
    mu: RLock,
    lockfile: Mutex<Option<File>>,
    seq: Mutex<HashMap<String, (u64, i64)>>,
    on_change: RwLock<Option<OnChange>>,
}

/// Holds the store lock (see `ThreadStore::locked`) until dropped.
pub struct StoreGuard<'a> {
    store: &'a ThreadStore,
}

impl Drop for StoreGuard<'_> {
    fn drop(&mut self) {
        self.store.unlock();
    }
}

impl ThreadStore {
    /// A store rooted at `root`, or at `~/.awaito/threads` when None.
    pub fn new(root: Option<&Path>) -> ThreadStore {
        let root = root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| awaito_home().join("threads"));
        let epoch = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        ThreadStore {
            root,
            epoch: RwLock::new(epoch),
            rotate_bytes: AtomicU64::new(ROTATE_BYTES),
            mu: RLock::default(),
            lockfile: Mutex::new(None),
            seq: Mutex::new(HashMap::new()),
            on_change: RwLock::new(None),
        }
    }

    /// Set (or clear) the change hook. The engine daemon uses it to feed its change cursor.
    pub fn set_on_change(&self, hook: Option<OnChange>) {
        *self.on_change.write().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    fn changed(&self, tid: &str) {
        let hook = self
            .on_change
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(f) = hook {
            f(tid);
        }
    }

    /// Tell the change hook `tid` changed without writing anything: the engine's in-memory thread
    /// state (the block an agent is writing, `View.partial`) moved on.
    pub fn notify(&self, tid: &str) {
        self.changed(tid);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Stamped on every event this store writes. The engine sets its own.
    pub fn epoch(&self) -> String {
        self.epoch.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_epoch(&self, epoch: &str) {
        *self.epoch.write().unwrap_or_else(|e| e.into_inner()) = epoch.to_string();
    }

    pub fn set_rotate_bytes(&self, n: u64) {
        self.rotate_bytes.store(n, Ordering::SeqCst);
    }

    // --- files ---------------------------------------------------------------------------------

    fn path(&self, tid: &str, ext: &str) -> Result<PathBuf, StoreError> {
        if !is_thread_id(tid) {
            return Err(bad(format!("bad thread id: {}", repr(tid))));
        }
        Ok(self.root.join(format!("{tid}{ext}")))
    }

    /// Prompts and agent output live here: only the owner may read them.
    fn mkroot(&self) -> io::Result<()> {
        if !self.root.is_dir() {
            fs::DirBuilder::new()
                .recursive(true)
                .owner_only(0o700)
                .create(&self.root)?;
        }
        Ok(())
    }

    /// The store lock, for callers that read, decide and write in one step: a process lock plus a file
    /// lock for other processes. Re-entrant: only the outer call takes the file lock.
    pub fn locked(&self) -> StoreGuard<'_> {
        if self.mu.acquire() == 1 {
            let file = self.mkroot().and_then(|_| {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .owner_only(0o600)
                    .open(self.root.join(".lock"))
            });
            if let Ok(fh) = file {
                // A failed flock still leaves the in-process lock, like Python without fcntl.
                let _ = fh.lock();
                *lock(&self.lockfile) = Some(fh);
            }
        }
        StoreGuard { store: self }
    }

    fn unlock(&self) {
        if self.mu.depth() == 1
            && let Some(fh) = lock(&self.lockfile).take()
        {
            let _ = fh.unlock();
        }
        self.mu.release();
    }

    pub fn mark_shutdown(&self) -> Result<(), StoreError> {
        self.mkroot()?;
        let body = to_pretty_ascii(&json!({"at": iso(now())}));
        write_atomic(&self.root.join(".shutdown"), &body)?;
        Ok(())
    }

    /// When the last engine shut down cleanly, from its marker; None without one. Leaves it in place.
    pub fn shutdown_at(&self) -> Option<f64> {
        let body = fs::read_to_string(self.root.join(".shutdown")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&body).ok()?;
        parse_iso(v.get("at")?.as_str()?)
    }

    /// True when the last engine shut down cleanly. Removes the marker either way.
    pub fn take_shutdown_marker(&self) -> bool {
        fs::remove_file(self.root.join(".shutdown")).is_ok()
    }

    pub(crate) fn write(&self, rec: &Record) -> Result<(), StoreError> {
        self.mkroot()?;
        write_atomic(&self.path(&rec.id, ".json")?, &to_pretty_ascii(rec))?;
        self.changed(&rec.id);
        Ok(())
    }

    // --- records -------------------------------------------------------------------------------

    pub fn create(
        &self,
        agent: &str,
        project_path: &str,
        new: NewThread,
    ) -> Result<Record, StoreError> {
        if !is_agent_name(agent) {
            return Err(bad(format!("bad agent name: {}", repr(agent))));
        }
        let proj = project_of(project_path, new.project_title.as_deref())?;
        let awaito = new.origin == Origin::Awaito;
        if awaito && !Path::new(&proj.path).is_dir() {
            return Err(bad(format!("project folder not found: {}", proj.path)));
        }
        let mut fields = new.fields;
        let ts = fields
            .created_at
            .take()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| iso(now()));
        let updated = fields
            .updated_at
            .take()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ts.clone());
        let title = new.title.as_deref().filter(|s| !s.is_empty());
        let prompt = new.prompt.as_deref().unwrap_or("");
        let mut rec = Record {
            id: format!("thr-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            agent: agent.into(),
            origin: new.origin,
            project: proj,
            title: short(
                title
                    .or(Some(prompt).filter(|s| !s.is_empty()))
                    .unwrap_or("Untitled"),
                TITLE_CHARS,
                false,
            ),
            status: if awaito {
                Status::Starting
            } else {
                Status::Idle
            },
            session: new.session,
            model: new.model,
            effort: new.effort,
            read_only: !awaito,
            last_user: short(prompt, LAST_USER_CHARS, false),
            created_at: ts,
            updated_at: updated,
            status_source: Some(if awaito { "engine" } else { "files" }.into()),
            ..Record::default()
        };
        fields.apply(&mut rec);
        let _g = self.locked();
        self.write(&rec)?;
        Ok(rec)
    }

    /// `create` with Python-style keyword arguments as a JSON object: origin, title, prompt, session,
    /// model, effort, project_title, plus record fields. Unknown keys are ignored, as in Python.
    pub fn create_json(
        &self,
        agent: &str,
        project_path: &str,
        kwargs: Value,
    ) -> Result<Record, StoreError> {
        let mut map = kwargs.as_object().cloned().unwrap_or_default();
        let mut text = |k: &str| map.remove(k).and_then(|v| v.as_str().map(String::from));
        let origin = match text("origin") {
            None => Origin::Awaito,
            Some(o) => Origin::parse(&o).ok_or_else(|| bad(format!("bad origin: {}", repr(&o))))?,
        };
        let new = NewThread {
            origin,
            title: text("title"),
            prompt: text("prompt"),
            session: text("session"),
            model: text("model"),
            effort: text("effort"),
            project_title: text("project_title"),
            fields: Patch::default(),
        };
        map.retain(|k, _| FIELDS.contains(&k.as_str()));
        let fields = Patch::from_json(Value::Object(map))?;
        self.create(agent, project_path, NewThread { fields, ..new })
    }

    pub fn get(&self, tid: &str) -> Result<Option<Record>, StoreError> {
        Ok(load_record(&self.path(tid, ".json")?))
    }

    fn must_get(&self, tid: &str) -> Result<Record, StoreError> {
        self.get(tid)?
            .ok_or_else(|| bad(format!("no such thread: {tid}")))
    }

    /// `update` only when the status is one of `expect`, checked and written in one locked step. A
    /// status in `keep` is left as it is. A command_id already in the receipts returns Duplicate; a new
    /// one is stored in the same write.
    pub fn transition(
        &self,
        tid: &str,
        expect: &[Status],
        keep: &[Status],
        command_id: Option<&str>,
        action: &str,
        mut fields: Patch,
    ) -> Result<Record, StoreError> {
        let _g = self.locked();
        let rec = self.must_get(tid)?;
        if let Some(c) = command_id.filter(|c| !c.is_empty())
            && rec.receipts.contains(c)
        {
            return Err(StoreError::Duplicate(Box::new(rec)));
        }
        if !expect.contains(&rec.status) {
            return Err(bad(format!("thread is {}", rec.status)));
        }
        if keep.contains(&rec.status) {
            fields.status = None;
        }
        if let Some(c) = command_id.filter(|c| !c.is_empty()) {
            fields.receipts = Some(rec.receipts.with(c, action));
        }
        self.update(tid, fields)
    }

    /// Store a command receipt. False when the thread already has it (the command is a repeat).
    pub fn receipt(
        &self,
        tid: &str,
        command_id: Option<&str>,
        action: &str,
    ) -> Result<bool, StoreError> {
        let Some(c) = command_id.filter(|c| !c.is_empty()) else {
            return Ok(true);
        };
        let _g = self.locked();
        let rec = self.must_get(tid)?;
        if rec.receipts.contains(c) {
            return Ok(false);
        }
        self.update(
            tid,
            Patch {
                receipts: Some(rec.receipts.with(c, action)),
                ..Patch::default()
            },
        )?;
        Ok(true)
    }

    /// The thread that holds this command receipt, if any (used to repeat-proof start).
    pub fn find_receipt(&self, command_id: &str) -> Option<Record> {
        self.all()
            .into_iter()
            .find(|r| r.receipts.contains(command_id))
    }

    pub fn update(&self, tid: &str, mut fields: Patch) -> Result<Record, StoreError> {
        let _g = self.locked();
        let mut rec = self.must_get(tid)?;
        if let Some(new) = fields.status
            && !rec.status.can_become(new)
        {
            return Err(bad(format!("status {} cannot become {new}", rec.status)));
        }
        if let Some(t) = fields.last_agent.take() {
            fields.last_agent = Some(short(&t, LAST_AGENT_CHARS, true));
        }
        if let Some(t) = fields.last_user.take() {
            fields.last_user = Some(short(&t, LAST_USER_CHARS, false));
        }
        if let Some(t) = fields.title.take() {
            fields.title = Some(short(&t, TITLE_CHARS, false));
        }
        let stamp = fields.updated_at.is_none();
        fields.apply(&mut rec);
        if stamp {
            rec.updated_at = iso(now());
        }
        self.write(&rec)?;
        Ok(rec)
    }

    /// `update` with Python-style keyword arguments as a JSON object. Unknown keys are refused.
    pub fn update_json(&self, tid: &str, fields: Value) -> Result<Record, StoreError> {
        let patch = Patch::from_json(fields)?;
        self.update(tid, patch)
    }

    /// The user taps "Take over": Awaito may now send to an outside session.
    pub fn take_over(&self, tid: &str) -> Result<Record, StoreError> {
        let _g = self.locked();
        let rec = self.must_get(tid)?;
        // a request copied from the session's own UI stays there: Awaito runs the next turn
        let shown = rec.read_only && !rec.requests.is_empty();
        self.update(
            tid,
            Patch {
                read_only: Some(false),
                requests: shown.then(Vec::new),
                status: (shown && rec.status == Status::Waiting).then_some(Status::Running),
                ..Patch::default()
            },
        )
    }

    pub fn all(&self) -> Vec<Record> {
        let Ok(dir) = fs::read_dir(&self.root) else {
            return vec![];
        };
        dir.filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?;
                if !is_thread_id(id) {
                    return None;
                }
                load_record(&e.path())
            })
            .collect()
    }

    /// Records matching every filter given, newest first.
    pub fn list(&self, f: &Filter) -> Vec<Record> {
        let real = f.project_path.as_deref().map(|p| realpath(&expanduser(p)));
        let mut out: Vec<Record> = self
            .all()
            .into_iter()
            .filter(|r| {
                f.agent.as_deref().is_none_or(|a| r.agent == a)
                    && real.as_deref().is_none_or(|p| r.project.path == p)
                    && f.status.is_none_or(|s| r.status == s)
                    && f.origin.is_none_or(|o| r.origin == o)
            })
            .collect();
        out.sort_by(|a, b| (&b.updated_at, &b.id).cmp(&(&a.updated_at, &a.id)));
        out
    }

    /// The record for an agent's session. If two exist (an old race), the one Awaito started wins.
    pub fn find_session(&self, agent: &str, session: &str) -> Option<Record> {
        if session.is_empty() {
            return None;
        }
        let mut hits: Vec<Record> = self
            .all()
            .into_iter()
            .filter(|r| r.agent == agent && r.session.as_deref() == Some(session))
            .collect();
        hits.sort_by(|a, b| {
            (a.origin != Origin::Awaito, &a.created_at, &a.id).cmp(&(
                b.origin != Origin::Awaito,
                &b.created_at,
                &b.id,
            ))
        });
        hits.into_iter().next()
    }

    /// The request a watched outside session shows while it waits on a person in the agent's own UI.
    /// It is answered there, so it never expires here and `respond` refuses it. `old` is the record's
    /// request for the same wait, whose time is kept.
    fn outside_request(wait: &Waiting, old: Option<&Request>) -> Request {
        Request {
            id: wait.id.clone(),
            kind: wait.kind,
            response_capability: ResponseCapability::NotResumable,
            state: open_state(),
            summary: short(&wait.summary, LAST_AGENT_CHARS, false),
            payload: wait.payload.clone(),
            options: vec![],
            created_at: old.map_or_else(|| iso(now()), |o| o.created_at.clone()),
            expires_at: String::new(),
        }
    }

    /// Add or refresh a session the agent's own files list. Returns (record, created). A session Awaito
    /// started keeps its record and origin; only its newer words are copied.
    pub fn upsert_outside(
        &self,
        agent: &str,
        info: &SessionInfo,
    ) -> Result<(Record, bool), StoreError> {
        let _g = self.locked();
        let truthy = |s: &Option<String>| s.as_deref().filter(|t| !t.is_empty()).map(String::from);
        let Some(rec) = self.find_session(agent, &info.session) else {
            let fields = Patch {
                last_agent: Some(short(
                    info.last_agent.as_deref().unwrap_or(""),
                    LAST_AGENT_CHARS,
                    true,
                )),
                created_at: info.created_at.clone(),
                updated_at: info.updated_at.clone(),
                status: Some(if info.waiting.is_some() {
                    Status::Waiting
                } else if info.running == Some(true) {
                    Status::Running
                } else {
                    Status::Idle
                }),
                requests: info
                    .waiting
                    .as_ref()
                    .map(|w| vec![Self::outside_request(w, None)]),
                status_source: Some(Some(
                    truthy(&info.status_source).unwrap_or_else(|| "files".into()),
                )),
                owner: Some(info.owner.clone().flatten()),
                ..Patch::default()
            };
            let new = NewThread {
                origin: Origin::Outside,
                session: Some(info.session.clone()),
                title: truthy(&info.title).or_else(|| info.last_user.clone()),
                prompt: info.last_user.clone(),
                model: info.model.clone(),
                fields,
                ..NewThread::default()
            };
            return Ok((self.create(agent, &info.project_path, new)?, true));
        };
        // Only a session nobody has taken over takes its status and title from the agent's files.
        // Once Awaito runs it (started here, or taken over), the engine owns those fields.
        let watched = rec.read_only;
        let mut rec = rec;
        let mut fields = Patch::default();
        // Every request on a watched record comes from here: the one the session waits on, or none.
        if watched {
            let old = rec.requests.first();
            let want: Vec<Request> = info
                .waiting
                .iter()
                .map(|w| Self::outside_request(w, old.filter(|o| o.id == w.id)))
                .collect();
            if want != rec.requests {
                fields.requests = Some(want);
            }
        }
        let want = match (&info.waiting, info.running) {
            (Some(_), _) => Some(Status::Waiting),
            (None, Some(true)) => Some(Status::Running),
            (None, Some(false)) => Some(Status::Idle),
            (None, None) => None,
        };
        if watched
            && let Some(want) = want
            && want != rec.status
        {
            // a quiet session cannot start waiting in one step: it runs first
            if !rec.status.can_become(want) && want == Status::Waiting {
                rec = self.update(
                    &rec.id,
                    Patch {
                        status: Some(Status::Running),
                        updated_at: Some(rec.updated_at.clone()),
                        ..Patch::default()
                    },
                )?;
            }
            if rec.status.can_become(want) {
                fields.status = Some(want); // even with no newer words: a session that went quiet stops
            }
        }
        if watched
            && let Some(owner) = &info.owner
            && *owner != rec.owner
        {
            fields.owner = Some(owner.clone());
        }
        if watched
            && let Some(src) = truthy(&info.status_source)
            && Some(&src) != rec.status_source.as_ref()
        {
            fields.status_source = Some(Some(src));
        }
        let newer = info.updated_at.as_deref().unwrap_or("");
        if newer > rec.updated_at.as_str() {
            fields.updated_at = Some(newer.into());
            fields.last_user = truthy(&info.last_user);
            fields.last_agent = truthy(&info.last_agent);
            if let Some(m) = truthy(&info.model) {
                fields.model = Some(Some(m));
            }
            if watched && let Some(t) = truthy(&info.title) {
                fields.title = Some(t);
            }
        }
        if fields.is_empty() {
            return Ok((rec, false));
        }
        Ok((self.update(&rec.id, fields)?, false))
    }

    // --- events --------------------------------------------------------------------------------

    /// Event files oldest first: rotated `<id>.jsonl.<n>` by n, then the live `<id>.jsonl`.
    fn files(&self, tid: &str) -> Result<Vec<PathBuf>, StoreError> {
        let live = self.path(tid, ".jsonl")?;
        let base = format!("{tid}.jsonl.");
        let Ok(dir) = fs::read_dir(&self.root) else {
            return Ok(vec![]);
        };
        let mut rotated: Vec<(u64, PathBuf)> = dir
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let n = name.strip_prefix(&base)?;
                if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                Some((n.parse().ok()?, e.path()))
            })
            .collect();
        rotated.sort();
        let mut out: Vec<PathBuf> = rotated.into_iter().map(|(_, p)| p).collect();
        if live.exists() {
            out.push(live);
        }
        Ok(out)
    }

    /// The highest seq in the newest event file that has one. Lines are appended under the lock with
    /// seq = last + 1, so the last line that carries a seq holds the highest one.
    pub fn last_seq(&self, tid: &str) -> Result<i64, StoreError> {
        let live = self.path(tid, ".jsonl")?;
        let live_size = fs::metadata(&live).map(|m| m.len()).unwrap_or(0);
        if live_size > 0
            && let Some((s, last)) = lock(&self.seq).get(tid).copied()
            && s == live_size
        {
            return Ok(last);
        }
        for path in self.files(tid)?.iter().rev() {
            let Ok(bytes) = fs::read(path) else { continue };
            let text = String::from_utf8_lossy(&bytes);
            let found = text
                .lines()
                .rev()
                .filter(|ln| ln.contains("\"seq\""))
                .find_map(|ln| {
                    serde_json::from_str::<Value>(ln)
                        .ok()
                        .as_ref()
                        .and_then(int_seq)
                });
            if let Some(s) = found {
                if live_size > 0 {
                    lock(&self.seq).insert(tid.into(), (live_size, s));
                }
                return Ok(s);
            }
        }
        Ok(0)
    }

    /// One write on an O_APPEND file under the lock, so lines from two processes never mix. Each event
    /// gets the next `seq` for its thread and the writer's `epoch`. Returns the event as written.
    pub fn append(&self, tid: &str, event: Value) -> Result<Value, StoreError> {
        let path = self.path(tid, ".jsonl")?;
        let Value::Object(mut ev) = event else {
            return Err(bad("an event must be a JSON object"));
        };
        ev.entry("ts").or_insert_with(|| Value::String(iso(now())));
        let _g = self.locked();
        if !self.path(tid, ".json")?.exists() {
            return Err(bad(format!("no such thread: {tid}")));
        }
        let mut size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let cached = lock(&self.seq).get(tid).copied();
        let last = match cached {
            Some((s, last)) if s == size => last,
            _ => self.last_seq(tid)?,
        };
        let seq = last + 1;
        ev.insert("seq".into(), json!(seq));
        ev.insert("epoch".into(), Value::String(self.epoch()));
        let mut data = to_py_line(&EventOut(&ev));
        data.push(b'\n');
        if size > 0 && size + data.len() as u64 > self.rotate_bytes.load(Ordering::SeqCst) {
            let mut n = self.files(tid)?.len();
            let rotated = |n: usize| PathBuf::from(format!("{}.{n}", path.display()));
            while rotated(n).exists() {
                n += 1;
            }
            fs::rename(&path, rotated(n))?;
            size = 0;
        }
        let mut fh = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .owner_only(0o600)
            .open(&path)?;
        if size > 0 {
            let mut last_byte = [0u8; 1];
            if crate::json::read_at(&fh, &mut last_byte, size - 1).is_ok_and(|n| n == 1)
                && last_byte[0] != b'\n'
            {
                data.insert(0, b'\n'); // the last line was cut by a crash: start a fresh line
            }
        }
        fh.write_all(&data)?;
        drop(fh);
        lock(&self.seq).insert(tid.into(), (size + data.len() as u64, seq));
        self.changed(tid);
        Ok(Value::Object(ev))
    }

    /// The thread's events, oldest first. `after_seq` keeps only events with a higher seq (events
    /// written before seq existed have none and are left out). `limit` keeps the last `limit` of those;
    /// None or 0 keeps all.
    pub fn events(
        &self,
        tid: &str,
        limit: Option<usize>,
        after_seq: Option<i64>,
    ) -> Result<Vec<Value>, StoreError> {
        let cap = limit.filter(|n| *n > 0);
        if let Some(after) = after_seq
            && after >= self.last_seq(tid)?
        {
            return Ok(vec![]);
        }
        if after_seq.is_some() || cap.is_some() {
            let mut rev = vec![];
            'files: for path in self.files(tid)?.iter().rev() {
                let Ok(bytes) = fs::read(path) else { continue };
                let text = String::from_utf8_lossy(&bytes);
                for ln in text.lines().rev() {
                    let Ok(ev) = serde_json::from_str::<Value>(ln) else {
                        continue;
                    };
                    if !ev.is_object() {
                        continue;
                    }
                    if let Some(after) = after_seq {
                        match int_seq(&ev) {
                            Some(s) if s > after => {}
                            Some(_) => break 'files,
                            None => continue,
                        }
                    }
                    rev.push(ev);
                    if cap.is_some_and(|n| rev.len() >= n) {
                        break 'files;
                    }
                }
            }
            rev.reverse();
            return Ok(rev);
        }
        let mut out = vec![];
        for path in self.files(tid)? {
            out.extend(read_events(&path));
        }
        Ok(out)
    }
}

/// Filters for `ThreadStore::list`; None matches anything.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub agent: Option<String>,
    pub project_path: Option<String>,
    pub status: Option<Status>,
    pub origin: Option<Origin>,
}

impl Filter {
    pub fn agent(mut self, a: &str) -> Self {
        self.agent = Some(a.into());
        self
    }
    pub fn project(mut self, p: &str) -> Self {
        self.project_path = Some(p.into());
        self
    }
    pub fn status(mut self, s: Status) -> Self {
        self.status = Some(s);
        self
    }
    pub fn origin(mut self, o: Origin) -> Self {
        self.origin = Some(o);
        self
    }
}

/// The record in the watcher's snapshot shape, so the card code can show it next to T3 threads.
pub fn to_snap(rec: &Record) -> Value {
    json!({
        "threadId": rec.id,
        "projectId": rec.project.path,
        "project": rec.project.title,
        "title": rec.title,
        "status": if rec.status.is_busy() { "running" } else { "completed" },
        "engineStatus": rec.status,
        "resumeAt": rec.resume_at,
        "provider": rec.agent,
        "model": rec.model.clone().unwrap_or_default(),
        "link": "",
        "updatedAt": rec.updated_at,
        "createdAt": rec.created_at,
        "pendingRequests": rec.requests.len(),
        "lastAgent": rec.last_agent,
        "lastUser": rec.last_user,
        "agent": rec.agent,
        "origin": rec.origin,
        "readOnly": rec.read_only,
    })
}

fn pad(s: &str, n: usize) -> String {
    format!("{s:<n$}")
}

/// `python3 -I core/threads.py list|show <id>`, with the store under `home/threads`.
pub fn cli_main(args: &[&str], home: &Path, out: &mut dyn Write) -> i32 {
    let store = ThreadStore::new(Some(&home.join("threads")));
    if args.first() == Some(&"list") {
        for r in store.list(&Filter::default()) {
            let title: String = r.title.chars().take(60).collect();
            let _ = writeln!(
                out,
                "{}  {} {} {} {} {}",
                r.id,
                pad(&r.agent, 8),
                pad(r.status.as_str(), 8),
                pad(r.origin.as_str(), 7),
                pad(&r.project.title, 16),
                title
            );
        }
        return 0;
    }
    if args.len() == 2 && args[0] == "show" {
        #[derive(Serialize)]
        struct Show {
            record: Option<Record>,
            events: Vec<Value>,
        }
        let show = Show {
            record: store.get(args[1]).ok().flatten(),
            events: store.events(args[1], Some(20), None).unwrap_or_default(),
        };
        let _ = out.write_all(&to_pretty_ascii(&show));
        let _ = writeln!(out);
        return 0;
    }
    let _ = writeln!(out, "usage: threads list | threads show <thread id>");
    2
}
