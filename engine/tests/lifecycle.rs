//! The daemon's idle exit and parent watch (engine/ENGINE.md, "Engine daemon", Lifecycle), in process
//! with a hand-moved engine clock: what counts as live, what resets the idle window, and that a gone
//! parent only shortens the window without stopping running threads.
mod common;

use std::process::Command;
use std::sync::{Arc, Mutex};

use awaito_engine::daemon::{Daemon, Feed, Lifecycle};
use awaito_engine::fake::FakeAdapter;
use awaito_engine::time::parse_iso;
use awaito_engine::{Clock, Engine, EngineConfig, StartArgs, Status};
use common::{Base, dyn_a};

struct T {
    b: Base,
    clock: Arc<Mutex<f64>>,
    d: Daemon,
}

impl T {
    /// A daemon over the fake adapter whose engine clock starts an hour before the fake's reset.
    fn new(life: Lifecycle) -> T {
        let b = Base::new();
        let fake = Arc::new(FakeAdapter::new("fake"));
        let reset = parse_iso(&fake.reset_at).unwrap();
        let clock = Arc::new(Mutex::new(reset - 3600.0));
        let read = clock.clone();
        let c: Clock = Arc::new(move || *read.lock().unwrap());
        let feed = Arc::new(Feed::default());
        let hook = feed.clone();
        b.store
            .set_on_change(Some(Arc::new(move |tid: &str| hook.bump(tid))));
        let config = EngineConfig {
            clock: Some(c),
            stop_grace: 0.3,
            ..EngineConfig::default()
        };
        let eng = Engine::with_config(b.store.clone(), vec![dyn_a(&fake)], config).unwrap();
        let d = Daemon::with_lifecycle(eng, feed, b.root.path().to_path_buf(), life);
        T { b, clock, d }
    }

    fn idle(secs: f64) -> T {
        T::new(Lifecycle {
            idle_exit: secs,
            ..Lifecycle::default()
        })
    }

    fn bump(&self, by: f64) {
        *self.clock.lock().unwrap() += by;
    }

    fn start(&self, prompt: &str, args: StartArgs) -> String {
        self.d
            .engine
            .start("fake", &self.b.proj, prompt, args)
            .unwrap()
            .id
    }

    fn status(&self, tid: &str) -> Status {
        self.b.store.get(tid).unwrap().unwrap().status
    }

    /// One idle check that absorbs any store change, then the window passes with nothing new.
    fn settle_then_check(&self, window: f64) -> Option<String> {
        self.d.idle_check(); // takes in the store changes so far
        self.bump(window + 0.5);
        self.d.idle_check()
    }
}

impl Drop for T {
    fn drop(&mut self) {
        self.d.engine.shutdown();
    }
}

#[test]
fn idle_exit_fires_when_nothing_is_live() {
    let t = T::idle(1.0);
    assert_eq!(t.d.idle_check(), None);
    t.bump(0.5);
    assert_eq!(t.d.idle_check(), None); // not a whole window yet
    t.bump(0.6);
    let why = t.d.idle_check().expect("idle exit");
    assert!(why.starts_with("idle for 1 s"), "{why}");
}

#[test]
fn idle_exit_zero_never_fires() {
    let t = T::idle(0.0);
    t.bump(1e6);
    assert_eq!(t.d.idle_check(), None);
}

#[test]
fn a_running_thread_keeps_the_daemon() {
    let t = T::idle(1.0);
    let tid = t.start("sleep:30 job", StartArgs::default());
    assert!(t.status(&tid).is_busy());
    for _ in 0..3 {
        assert_eq!(t.settle_then_check(1.0), None);
    }
    t.d.engine.stop(&tid, None).unwrap();
    assert!(t.d.engine.wait(&tid, 5.0));
    // the stop wrote the store: the window starts again from that change
    assert_eq!(t.d.idle_check(), None);
    t.bump(1.1);
    assert!(t.d.idle_check().is_some());
}

#[test]
fn an_open_request_keeps_the_daemon_until_it_expires() {
    let t = T::idle(1.0);
    // a plain-text question: the thread is idle but the request stays open until it expires
    let tid = t.start("askmsg pick a file", StartArgs::default());
    assert!(t.d.engine.wait(&tid, 5.0));
    let rec = t.b.store.get(&tid).unwrap().unwrap();
    assert_eq!((rec.status, rec.requests.len()), (Status::Idle, 1));
    assert_eq!(t.settle_then_check(1.0), None);
    // past its expiry it is still live until the ticker has closed it
    let expires = parse_iso(&rec.requests[0].expires_at).unwrap();
    *t.clock.lock().unwrap() = expires + 1.0;
    assert_eq!(t.d.idle_check(), None);
    assert_eq!(t.d.engine.tick(None, None).expired.len(), 1);
    assert_eq!(t.d.idle_check(), None); // the expiry wrote the store
    t.bump(1.1);
    assert!(t.d.idle_check().is_some());
}

#[test]
fn an_open_connection_or_request_keeps_the_daemon() {
    let t = T::idle(1.0);
    assert!(t.d.conn_open());
    t.bump(5.0);
    assert_eq!(t.d.idle_check(), None);
    {
        let _busy = t.d.request_begin();
        t.bump(5.0);
        assert_eq!(t.d.idle_check(), None);
    }
    t.d.conn_close();
    // closing starts the window again
    t.bump(0.5);
    assert_eq!(t.d.idle_check(), None);
    t.bump(0.6);
    assert!(t.d.idle_check().is_some());
    // a new connection resets it once more
    assert!(t.d.conn_open());
    t.d.conn_close();
    assert_eq!(t.d.idle_check(), None);
}

#[test]
fn a_pending_auto_resume_keeps_the_daemon() {
    let t = T::idle(1.0);
    let tid = t.start("limitblock job", StartArgs::default().auto_resume(true));
    assert!(t.d.engine.wait(&tid, 5.0));
    assert_eq!(t.status(&tid), Status::Paused);
    assert_eq!(t.d.engine.live(), vec![tid.clone()]);
    // the reset is an hour away on the engine clock: stay up for it
    assert_eq!(t.settle_then_check(1.0), None);
    t.bump(1800.0);
    assert_eq!(t.d.idle_check(), None);
    // without auto-resume a paused thread needs nothing from the ticker
    t.d.engine.set_auto_resume(&tid, false).unwrap();
    assert!(t.d.engine.live().is_empty());
    assert!(t.settle_then_check(1.0).is_some());
}

#[test]
fn parent_gone_switches_to_exit_when_idle_and_keeps_running_threads() {
    let mut parent = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    let t = T::new(Lifecycle {
        idle_exit: 0.0, // would never exit for idleness while the parent lives
        parent_pid: Some(parent.id()),
        parent_grace: 2.0,
    });
    let tid = t.start("sleep:30 job", StartArgs::default());
    t.bump(100.0);
    assert_eq!(t.d.idle_check(), None);
    assert!(!t.d.parent_gone());

    let status = t.d.call("update_status", &serde_json::json!({})).unwrap();
    assert_eq!(status["live"], 1);
    assert_eq!(status["threads"][0]["id"], tid.as_str());
    assert_eq!(status["threads"][0]["reason"], "turn");
    parent.kill().unwrap();
    parent.wait().unwrap(); // reaped, so kill(pid, 0) sees it gone
    assert_eq!(t.d.idle_check(), None);
    assert!(t.d.parent_gone());
    // the running thread is untouched and keeps the daemon up past the grace window
    for _ in 0..3 {
        assert_eq!(t.settle_then_check(2.0), None);
    }
    assert!(t.status(&tid).is_busy());

    t.d.engine.stop(&tid, None).unwrap();
    assert!(t.d.engine.wait(&tid, 5.0));
    assert_eq!(t.d.idle_check(), None);
    t.bump(1.0);
    assert_eq!(t.d.idle_check(), None); // inside the 2 s grace
    t.bump(1.1);
    assert_eq!(
        t.d.call("update_status", &serde_json::json!({})).unwrap()["live"],
        0
    );
    let why = t.d.idle_check().expect("exit once idle");
    assert!(why.contains("parent") && why.contains("gone"), "{why}");
}

#[test]
fn parent_exit_wakes_watchers_once_without_spurious_edits() {
    let mut parent = Command::new("sleep").arg("30").spawn().unwrap();
    let t = T::new(Lifecycle {
        parent_pid: Some(parent.id()),
        parent_grace: 1.0,
        ..Lifecycle::default()
    });
    let first = t.d.changes(None, 0.0);
    let cursor = first["cursor"].as_str().unwrap();
    parent.kill().unwrap();
    parent.wait().unwrap();
    assert_eq!(t.d.idle_check(), None);
    let wake = t.d.changes(Some(cursor), 0.0);
    assert_ne!(wake["cursor"], cursor);
    assert_eq!(wake["threads"], serde_json::json!([]));
    assert_eq!(wake["reset"], false);
    assert_eq!(t.d.idle_check(), None);
    assert_eq!(wake, t.d.changes(Some(cursor), 0.0));
    let start = std::time::Instant::now();
    let next =
        t.d.call(
            "changes",
            &serde_json::json!({"cursor":wake["cursor"], "wait":5}),
        )
        .unwrap();
    assert!(start.elapsed().as_secs_f64() < 2.0);
    assert_eq!(next, wake);
}
