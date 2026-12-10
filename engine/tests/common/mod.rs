//! Shared test helpers: the Python `Base` set-up (a temp store and project folder), `until`, and
//! adapter wrappers that stand in for the Python test subclasses.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use awaito_engine::fake::FakeAdapter;
use awaito_engine::{
    Adapter, AdapterError, Availability, Emit, Fork, Interrupt, Respond, RunSpec, SessionInfo,
    Sessions, Steer, SyncCount, ThreadStore,
};
use serde_json::{Value, json};

/// A folder under the system temp dir, removed on drop (Python `tempfile.mkdtemp`).
pub struct TempDir(PathBuf);

static N: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    pub fn new() -> TempDir {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let name = format!("awaito-test-{}-{n}-{}", std::process::id(), uuid_like());
        let p = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&p).expect("make temp dir");
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn str(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn uuid_like() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:x}", t.as_nanos())
}

/// Python `Base.setUp`: a store under `root/threads` and an empty project folder.
pub struct Base {
    pub root: TempDir,
    pub proj_dir: TempDir,
    pub proj: String,
    pub store: Arc<ThreadStore>,
}

impl Base {
    pub fn new() -> Base {
        let root = TempDir::new();
        let proj_dir = TempDir::new();
        let store = Arc::new(ThreadStore::new(Some(&root.path().join("threads"))));
        let proj = proj_dir.str();
        Base {
            root,
            proj_dir,
            proj,
            store,
        }
    }

    pub fn root_str(&self) -> String {
        self.root.str()
    }

    pub fn store_root(&self) -> PathBuf {
        self.store.root().to_path_buf()
    }
}

/// Poll `cond` every 10 ms for up to `secs` seconds.
pub fn until(mut cond: impl FnMut() -> bool, secs: f64) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

pub fn sleep(secs: f64) {
    std::thread::sleep(Duration::from_secs_f64(secs));
}

/// A session listing item from JSON.
pub fn info(v: Value) -> SessionInfo {
    serde_json::from_value(v).expect("session info")
}

/// The `sync()` result `{name: {"added": a, "updated": u}}`.
pub fn counts(items: &[(&str, usize, usize)]) -> BTreeMap<String, SyncCount> {
    items
        .iter()
        .map(|(n, a, u)| {
            (
                n.to_string(),
                SyncCount {
                    added: *a,
                    updated: *u,
                },
            )
        })
        .collect()
}

pub fn dyn_a<A: Adapter + 'static>(a: &Arc<A>) -> Arc<dyn Adapter> {
    a.clone()
}

pub fn fake(name: &str) -> Arc<FakeAdapter> {
    Arc::new(FakeAdapter::new(name))
}

/// A record or event as JSON, for checks on keys.
pub fn as_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(json!(null))
}

/// A FakeAdapter with some methods replaced, for the Python test subclasses (`Broken`, `Deaf`).
pub struct Patched {
    pub inner: Arc<FakeAdapter>,
    /// When set, `available()` fails with this message.
    pub available_err: Option<String>,
    /// When set, `stop()` returns this without stopping anything.
    pub stop_returns: Option<bool>,
}

impl Patched {
    pub fn new(inner: FakeAdapter) -> Patched {
        Patched {
            inner: Arc::new(inner),
            available_err: None,
            stop_returns: None,
        }
    }
}

impl Adapter for Patched {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn capabilities(&self) -> Value {
        self.inner.capabilities()
    }
    fn available(&self) -> Result<Availability, AdapterError> {
        match &self.available_err {
            Some(e) => Err(AdapterError::failed(e.clone())),
            None => self.inner.available(),
        }
    }
    fn start(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.inner.start(spec, emit)
    }
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.inner.send(spec, emit)
    }
    fn stop(&self, thread_id: &str, session: Option<&str>) -> Result<bool, AdapterError> {
        match self.stop_returns {
            Some(b) => Ok(b),
            None => self.inner.stop(thread_id, session),
        }
    }
    fn is_running(&self, thread_id: &str) -> bool {
        self.inner.is_running(thread_id)
    }
    fn steerer(&self) -> Option<&dyn Steer> {
        self.inner.steerer()
    }
    fn interrupter(&self) -> Option<&dyn Interrupt> {
        self.inner.interrupter()
    }
    fn responder(&self) -> Option<&dyn Respond> {
        self.inner.responder()
    }
    fn lister(&self) -> Option<&dyn Sessions> {
        self.inner.lister()
    }
    fn forker(&self) -> Option<&dyn Fork> {
        self.inner.forker()
    }
}

/// An adapter with only the required methods (Python subclasses of `engine.Adapter` that override
/// nothing but `available`). Its declaration is whatever the test gives it.
pub struct Bare {
    pub name: &'static str,
    pub caps: Value,
}

impl Adapter for Bare {
    fn name(&self) -> &str {
        self.name
    }
    fn capabilities(&self) -> Value {
        self.caps.clone()
    }
    fn available(&self) -> Result<Availability, AdapterError> {
        Ok(Availability {
            ok: true,
            ..Availability::default()
        })
    }
    fn start(&self, _spec: RunSpec, _emit: Emit) -> Result<(), AdapterError> {
        Err(AdapterError::Unsupported("start"))
    }
    fn send(&self, _spec: RunSpec, _emit: Emit) -> Result<(), AdapterError> {
        Err(AdapterError::Unsupported("send"))
    }
    fn stop(&self, _thread_id: &str, _session: Option<&str>) -> Result<bool, AdapterError> {
        Err(AdapterError::Unsupported("stop"))
    }
}
