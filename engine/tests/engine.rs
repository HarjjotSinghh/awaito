//! Port of `EngineTests` in core/tests/test_engine.py: the engine on the fake adapter.
mod common;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::thread;

use awaito_engine::engine::CRASH_NOTE;
use awaito_engine::fake::{Call, FakeAdapter, FakeOptions};
use awaito_engine::{
    Engine, EngineConfig, EngineError, ErrorCode, Filter, NewThread, Patch, Record, SendArgs,
    StartArgs, Status, ThreadStore,
};
use common::{Base, Patched, as_json, counts, dyn_a, fake, sleep};
use serde_json::{Value, json};

struct T {
    b: Base,
    fake: Arc<FakeAdapter>,
    eng: Engine,
}

impl T {
    fn new() -> T {
        let b = Base::new();
        let fake = fake("fake");
        let eng = Engine::new(b.store.clone(), vec![dyn_a(&fake)]).unwrap();
        T { b, fake, eng }
    }

    fn store(&self) -> &ThreadStore {
        &self.b.store
    }

    fn get(&self, tid: &str) -> Record {
        self.store().get(tid).unwrap().unwrap()
    }

    /// Start a turn on the fake adapter and wait for it to end.
    fn start(&self, prompt: &str, args: StartArgs) -> Record {
        let r = self.eng.start("fake", &self.b.proj, prompt, args).unwrap();
        assert!(self.eng.wait(&r.id, 5.0));
        self.get(&r.id)
    }

    fn send(&self, tid: &str, text: &str) -> Result<Record, EngineError> {
        self.eng.send(tid, text, SendArgs::default())
    }

    fn kinds(&self, tid: &str) -> Vec<String> {
        self.store()
            .events(tid, None, None)
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn set_outside(&self, a: &FakeAdapter, items: Vec<Value>) {
        *a.outside.lock().unwrap() = items;
    }
}

fn code<T: std::fmt::Debug>(r: Result<T, EngineError>) -> ErrorCode {
    r.expect_err("an EngineError").code
}

fn almost(a: f64, b: f64) -> bool {
    ((a - b) * 1e7).round() == 0.0
}

fn wait_status(t: &T, tid: &str, want: Status) {
    for _ in 0..200 {
        if t.get(tid).status == want {
            break;
        }
        sleep(0.01);
    }
}

#[test]
fn test_agents() {
    let t = T::new();
    let off = FakeAdapter::with(
        "off",
        FakeOptions {
            ok: false,
            ..FakeOptions::default()
        },
    );
    t.eng.register(Arc::new(off)).unwrap();
    let got: BTreeMap<String, _> = t
        .eng
        .agents()
        .into_iter()
        .map(|a| (a.name.clone(), a))
        .collect();
    assert!(got["fake"].available.ok);
    assert!(!got["off"].available.ok);
    assert!(as_json(&got["fake"].capabilities).get("models").is_some());
}

#[test]
fn test_broken_available_is_reported() {
    let t = T::new();
    let mut broken = Patched::new(FakeAdapter::new("broken"));
    broken.available_err = Some("no binary".into());
    t.eng.register(Arc::new(broken)).unwrap();
    let got: BTreeMap<String, _> = t
        .eng
        .agents()
        .into_iter()
        .map(|a| (a.name.clone(), a))
        .collect();
    assert!(got["broken"].available.reason.contains("no binary"));
}

#[test]
fn test_start_runs_a_turn() {
    let t = T::new();
    let r = t.start(
        "hello",
        StartArgs::default().model("fake-large").effort("high"),
    );
    assert_eq!(r.status, Status::Idle);
    assert!(r.session.as_deref().unwrap().starts_with("fake-"));
    assert_eq!(
        (r.model.as_deref(), r.effort.as_deref()),
        (Some("fake-large"), Some("high"))
    );
    assert_eq!(r.last_agent, "echo: hello");
    assert_eq!(r.last_user, "hello");
    assert_eq!(r.turns, 1);
    assert!(almost(r.cost_usd, 0.001));
    assert_eq!(t.kinds(&r.id), ["user", "session", "text", "finished"]);
    assert_eq!(
        t.fake.calls()[0],
        Call::Start {
            thread: r.id.clone(),
            prompt: "hello".into(),
            model: Some("fake-large".into()),
            effort: Some("high".into())
        }
    );
}

#[test]
fn test_send_continues_the_same_session() {
    let t = T::new();
    let r = t.start("one", StartArgs::default());
    t.send(&r.id, "two").unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let r2 = t.get(&r.id);
    assert_eq!(r2.session, r.session);
    assert_eq!(
        (r2.last_agent.as_str(), r2.turns, r2.status),
        ("echo: two", 2, Status::Idle)
    );
    assert!(almost(r2.cost_usd, 0.002));
    assert_eq!(
        *t.fake.calls().last().unwrap(),
        Call::Send {
            thread: r.id.clone(),
            prompt: "two".into(),
            session: r.session.clone()
        }
    );
}

#[test]
fn test_turn_started_at_marks_each_new_turn() {
    let t = T::new();
    let r = t.start("one", StartArgs::default());
    let first = r.turn_started_at.clone().expect("start sets turnStartedAt");
    assert!(t.eng.wait(&r.id, 5.0));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    t.send(&r.id, "two").unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let second = t
        .get(&r.id)
        .turn_started_at
        .expect("send sets turnStartedAt");
    assert!(second > first, "{second} after {first}");
}

#[test]
fn test_stop_mid_turn() {
    let t = T::new();
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:30 long job", StartArgs::default())
        .unwrap();
    wait_status(&t, &r.id, Status::Running);
    // status can turn Running a moment before the fake sets its activity text
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while t.get(&r.id).activity != "sleep 30" && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(t.get(&r.id).activity, "sleep 30");
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let r = t.get(&r.id);
    assert_eq!((r.status, r.activity.as_str()), (Status::Stopped, ""));
    // a stopped thread takes the next message
    t.send(&r.id, "carry on").unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert_eq!(t.get(&r.id).status, Status::Idle);
}

#[test]
fn test_stop_when_nothing_runs() {
    let t = T::new();
    let r = t.start("quick", StartArgs::default());
    assert_eq!(t.eng.stop(&r.id, None).unwrap().status, Status::Idle); // idle stays idle
    // a record that says running while the adapter has nothing: stop clears it
    t.store()
        .update(
            &r.id,
            Patch {
                status: Some(Status::Running),
                ..Patch::default()
            },
        )
        .unwrap();
    assert_eq!(t.eng.stop(&r.id, None).unwrap().status, Status::Stopped);
}

#[test]
fn test_busy_thread_refuses_a_second_message() {
    let t = T::new();
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:30 long job", StartArgs::default())
        .unwrap();
    assert_eq!(code(t.send(&r.id, "and this")), ErrorCode::Busy);
    t.eng.stop(&r.id, None).unwrap();
    t.eng.wait(&r.id, 5.0);
}

#[test]
fn test_send_while_running_when_the_agent_queues() {
    let t = T::new();
    let q = Arc::new(FakeAdapter::with(
        "queue",
        FakeOptions {
            send_modes: vec!["queue"],
            ..FakeOptions::default()
        },
    ));
    t.eng.register(dyn_a(&q)).unwrap();
    let r = t
        .eng
        .start(
            "queue",
            &t.b.proj,
            "sleep:30 long job",
            StartArgs::default(),
        )
        .unwrap();
    t.send(&r.id, "also this").unwrap(); // no error
    t.eng.stop(&r.id, None).unwrap();
    assert!(q.wait_idle(2.0));
    assert!(t.eng.wait(&r.id, 2.0));
}

#[test]
fn test_failed_turn_and_retry() {
    let t = T::new();
    let r = t.start("fail please", StartArgs::default());
    assert_eq!(
        (r.status, r.error.as_str()),
        (Status::Error, "fake failure")
    );
    t.send(&r.id, "try again").unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let r = t.get(&r.id);
    assert_eq!((r.status, r.error.as_str()), (Status::Idle, ""));
}

#[test]
fn test_adapter_crash_marks_the_thread() {
    let t = T::new();
    assert_eq!(
        code(
            t.eng
                .start("fake", &t.b.proj, "crash now", StartArgs::default())
        ),
        ErrorCode::Adapter
    );
    let r = t.store().list(&Filter::default())[0].clone();
    assert_eq!(r.status, Status::Error);
    assert!(r.error.contains("fake crash"));
    assert_eq!(code(t.send(&r.id, "again")), ErrorCode::BadRequest); // no session to continue
}

#[test]
fn test_refusals() {
    let t = T::new();
    let off = FakeAdapter::with(
        "off",
        FakeOptions {
            ok: false,
            ..FakeOptions::default()
        },
    );
    t.eng.register(Arc::new(off)).unwrap();
    let p = t.b.proj.as_str();
    let d = StartArgs::default;
    let cases: Vec<(Result<Record, EngineError>, ErrorCode)> = vec![
        (t.eng.start("nope", p, "x", d()), ErrorCode::UnknownAgent),
        (t.eng.start("fake", p, "   ", d()), ErrorCode::BadRequest),
        (
            t.eng.start("fake", "/definitely/not/here", "x", d()),
            ErrorCode::BadRequest,
        ),
        (t.send("thr-000000000000", "x"), ErrorCode::NotFound),
        (t.send("../etc/passwd", "x"), ErrorCode::BadRequest),
        (t.eng.start("off", p, "x", d()), ErrorCode::Unavailable),
    ];
    for (got, want) in cases {
        assert_eq!(code(got), want);
    }
    assert_eq!(t.store().all().len(), 0); // nothing was created by a refused start
}

#[test]
fn test_outside_session_is_read_only_until_take_over() {
    let t = T::new();
    let item = json!({"session": "ext-1", "project_path": t.b.proj, "title": "Terminal work",
                      "lastUser": "do it", "lastAgent": "did it", "createdAt": "2026-11-14T01:00:00Z",
                      "updatedAt": "2026-11-14T01:05:00Z", "running": false, "model": "fake-small"});
    t.set_outside(&t.fake, vec![item]);
    assert_eq!(t.eng.sync(None, None).unwrap(), counts(&[("fake", 1, 0)]));
    assert_eq!(t.eng.sync(None, None).unwrap(), counts(&[("fake", 0, 0)]));
    let r = t.store().find_session("fake", "ext-1").unwrap();
    assert_eq!(code(t.send(&r.id, "hello")), ErrorCode::ReadOnly);
    t.eng.take_over(&r.id, false, None).unwrap();
    t.send(&r.id, "hello").unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let r = t.get(&r.id);
    assert_eq!(
        (r.session.as_deref(), r.last_agent.as_str(), r.read_only),
        (Some("ext-1"), "echo: hello", false)
    );
    assert_eq!(t.fake.calls().last().unwrap().kind(), "send");
    t.fake.outside.lock().unwrap()[0]["updatedAt"] = json!("2999-01-01T00:00:00Z");
    assert_eq!(
        t.eng.sync(None, Some(&t.b.proj)).unwrap(),
        counts(&[("fake", 0, 1)])
    );
    assert_eq!(
        t.eng.sync(None, Some(&t.b.root_str())).unwrap(),
        counts(&[("fake", 0, 0)])
    );
}

#[test]
fn test_limit_and_tool_events() {
    let t = T::new();
    let r = t.start("limit check", StartArgs::default());
    let limit = r.limit.clone().unwrap();
    assert_eq!(
        (
            limit.info.as_ref().unwrap()["status"].as_str(),
            limit.state.as_str(),
            r.status
        ),
        (Some("allowed_warning"), "warning", Status::Idle)
    );
    let r = t.start("tool:Edit change a file", StartArgs::default());
    assert!(t.kinds(&r.id).iter().any(|k| k == "tool"));
    assert_eq!(r.activity, ""); // cleared when the turn ends
}

#[test]
fn test_end_event_with_no_pending_turn_changes_nothing() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    t.eng
        .handle(&r.id, json!({"kind": "error", "message": "pipe closed"}));
    t.eng
        .handle(&r.id, json!({"kind": "finished", "ok": true, "costUsd": 5}));
    let after = t.get(&r.id);
    assert_eq!(
        (after.status, after.turns, after.cost_usd),
        (Status::Idle, 1, r.cost_usd)
    );
    let kinds = t.kinds(&r.id);
    assert_eq!(kinds[kinds.len() - 2..], ["error", "finished"]);
}

#[test]
fn test_unknown_event_kind_is_logged_only() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    let before = t.get(&r.id);
    t.eng
        .handle(&r.id, json!({"kind": "something_new", "x": 1}));
    assert_eq!(t.get(&r.id), before);
    assert_eq!(t.kinds(&r.id).last().unwrap(), "something_new");
}

#[test]
fn test_many_threads_at_once() {
    let t = T::new();
    let ids: Vec<String> = (0..12)
        .map(|i| {
            t.eng
                .start("fake", &t.b.proj, &format!("job {i}"), StartArgs::default())
                .unwrap()
                .id
        })
        .collect();
    for id in &ids {
        assert!(t.eng.wait(id, 5.0));
    }
    let statuses: HashSet<Status> = ids.iter().map(|id| t.get(id).status).collect();
    assert_eq!(statuses, HashSet::from([Status::Idle]));
    let sessions: HashSet<Option<String>> = ids.iter().map(|id| t.get(id).session).collect();
    assert_eq!(sessions.len(), 12);
}

#[test]
fn test_sync_mode_adapter() {
    let t = T::new();
    let inline = FakeAdapter::with(
        "inline",
        FakeOptions {
            sync: true,
            ..FakeOptions::default()
        },
    );
    t.eng.register(Arc::new(inline)).unwrap();
    let r = t
        .eng
        .start("inline", &t.b.proj, "hi", StartArgs::default())
        .unwrap();
    assert_eq!(r.status, Status::Idle); // finished before start() returned
}

// --- review round 1 (14 Nov): races, restarts, queued turns, duplicates -------------

#[test]
fn test_two_quick_sends_start_one_turn() {
    let t = T::new();
    let r = t.start("first", StartArgs::default());
    let out: Arc<Mutex<Vec<String>>> = Arc::default();
    thread::scope(|s| {
        for _ in 0..8 {
            let out = out.clone();
            let (eng, id) = (&t.eng, &r.id);
            s.spawn(move || {
                let res = match eng.send(id, "sleep:1 again", SendArgs::default()) {
                    Ok(_) => "ok".to_string(),
                    Err(e) => e.code.as_str().to_string(),
                };
                out.lock().unwrap().push(res);
            });
        }
    });
    let mut got = out.lock().unwrap().clone();
    got.sort();
    let mut want = vec!["busy".to_string(); 7];
    want.push("ok".into());
    assert_eq!(got, want);
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert_eq!(
        t.fake.calls().iter().filter(|c| c.kind() == "send").count(),
        1
    );
}

#[test]
fn test_queued_turns_keep_the_thread_running() {
    let t = T::new();
    let q = Arc::new(FakeAdapter::with(
        "queue",
        FakeOptions {
            send_modes: vec!["queue"],
            ..FakeOptions::default()
        },
    ));
    t.eng.register(dyn_a(&q)).unwrap();
    let r = t
        .eng
        .start("queue", &t.b.proj, "sleep:0.4 first", StartArgs::default())
        .unwrap();
    for _ in 0..200 {
        if t.get(&r.id).session.is_some_and(|s| !s.is_empty()) {
            break;
        }
        sleep(0.01);
    }
    t.send(&r.id, "second").unwrap(); // finishes long before the first
    for _ in 0..100 {
        if t.get(&r.id).turns == 1 {
            break;
        }
        sleep(0.01);
    }
    let mid = t.get(&r.id);
    assert_eq!((mid.turns, mid.status), (1, Status::Running));
    assert!(!t.eng.wait(&r.id, 0.01));
    assert!(t.eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!((end.turns, end.status), (2, Status::Idle));
}

#[test]
fn test_waiter_is_not_dropped_by_a_queued_send() {
    let t = T::new();
    let opts = FakeOptions {
        send_modes: vec!["queue"],
        preset_session: true,
        ..FakeOptions::default()
    };
    t.eng
        .register(Arc::new(FakeAdapter::with("queue", opts)))
        .unwrap();
    let r = t
        .eng
        .start("queue", &t.b.proj, "sleep:0.3 first", StartArgs::default())
        .unwrap();
    let got = thread::scope(|s| {
        let w = s.spawn(|| t.eng.wait(&r.id, 5.0));
        t.send(&r.id, "sleep:0.2 second").unwrap();
        w.join().unwrap()
    });
    assert!(got);
    assert_eq!(t.get(&r.id).turns, 2);
}

#[test]
fn test_sync_does_not_flip_a_taken_over_thread() {
    let t = T::new();
    let item = json!({"session": "ext-2", "project_path": t.b.proj, "title": "T", "running": false,
                      "updatedAt": "2026-11-14T01:00:00Z", "createdAt": "2026-11-14T01:00:00Z"});
    t.set_outside(&t.fake, vec![item]);
    t.eng.sync(None, None).unwrap();
    let r = t.store().find_session("fake", "ext-2").unwrap();
    t.eng.take_over(&r.id, false, None).unwrap();
    t.send(&r.id, "sleep:30 work").unwrap();
    {
        let mut out = t.fake.outside.lock().unwrap();
        out[0]["updatedAt"] = json!("2999-01-01T00:00:00Z");
        out[0]["running"] = json!(false);
        out[0]["title"] = json!("renamed");
    }
    t.eng.sync(None, None).unwrap();
    let now = t.get(&r.id);
    assert_eq!((now.status, now.title.as_str()), (Status::Running, "T"));
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

#[test]
fn test_quiet_outside_session_goes_idle() {
    let t = T::new();
    let item = json!({"session": "ext-3", "project_path": t.b.proj, "running": true,
                      "updatedAt": "2026-11-14T01:00:00Z", "createdAt": "2026-11-14T01:00:00Z"});
    t.set_outside(&t.fake, vec![item]);
    t.eng.sync(None, None).unwrap();
    assert_eq!(
        t.store().find_session("fake", "ext-3").unwrap().status,
        Status::Running
    );
    t.fake.outside.lock().unwrap()[0]["running"] = json!(false); // same updatedAt: the agent stopped writing
    assert_eq!(t.eng.sync(None, None).unwrap(), counts(&[("fake", 0, 1)]));
    assert_eq!(
        t.store().find_session("fake", "ext-3").unwrap().status,
        Status::Idle
    );
}

#[test]
fn test_stop_on_outside_session_does_nothing() {
    let t = T::new();
    let item = json!({"session": "ext-4", "project_path": t.b.proj, "running": true,
                      "updatedAt": "2026-11-14T01:00:00Z"});
    t.set_outside(&t.fake, vec![item]);
    t.eng.sync(None, None).unwrap();
    let r = t.store().find_session("fake", "ext-4").unwrap();
    assert_eq!(t.eng.stop(&r.id, None).unwrap().status, Status::Running);
    assert!(!t.fake.calls().contains(&Call::Stop {
        thread: r.id.clone()
    }));
}

#[test]
fn test_restart_reconciles_stale_running_threads() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    // as if Awaito died mid-turn
    let mid = Patch {
        status: Some(Status::Running),
        activity: Some("Bash".into()),
        ..Patch::default()
    };
    t.store().update(&r.id, mid).unwrap();
    let outside = t
        .store()
        .create_json(
            "fake",
            &t.b.proj,
            json!({"origin": "outside", "session": "x", "status": "running"}),
        )
        .unwrap();
    let fake2 = fake("fake");
    let eng2 = Engine::new(t.b.store.clone(), vec![dyn_a(&fake2)]).unwrap();
    let r = t.get(&r.id);
    assert_eq!(
        (r.status, r.activity.as_str(), r.error.as_str()),
        (Status::Interrupted, "", CRASH_NOTE)
    );
    assert_eq!(
        fake2.calls().iter().filter(|c| c.kind() == "send").count(),
        0
    ); // never replayed
    assert_eq!(t.get(&outside.id).status, Status::Running); // sync() owns that one
    eng2.send(&r.id, "carry on", SendArgs::default()).unwrap();
    assert!(eng2.wait(&r.id, 5.0));
    assert_eq!(t.get(&r.id).status, Status::Idle);
}

#[test]
fn test_reconcile_leaves_live_turns_alone() {
    let t = T::new();
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:30 job", StartArgs::default())
        .unwrap();
    assert_eq!(t.eng.reconcile(), Vec::<String>::new());
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

#[test]
fn test_stop_with_a_pending_turn_waits_for_its_finish() {
    let t = T::new();
    // claims nothing runs, but the turn is still on its way
    let mut deaf = Patched::new(FakeAdapter::with(
        "deaf",
        FakeOptions {
            preset_session: true,
            ..FakeOptions::default()
        },
    ));
    deaf.stop_returns = Some(false);
    t.eng.register(Arc::new(deaf)).unwrap();
    let r = t
        .eng
        .start("deaf", &t.b.proj, "sleep:0.2 job", StartArgs::default())
        .unwrap();
    assert!([Status::Starting, Status::Running].contains(&t.eng.stop(&r.id, None).unwrap().status));
    assert!(t.eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!((end.turns, end.status), (1, Status::Idle));
}

#[test]
fn test_preset_session_blocks_a_duplicate_from_sync() {
    let t = T::new();
    let p = Arc::new(FakeAdapter::with(
        "pre",
        FakeOptions {
            preset_session: true,
            ..FakeOptions::default()
        },
    ));
    t.eng.register(dyn_a(&p)).unwrap();
    let r = t
        .eng
        .start("pre", &t.b.proj, "sleep:30 job", StartArgs::default())
        .unwrap();
    assert!(r.session.as_deref().is_some_and(|s| !s.is_empty())); // known before the first event
    let item = json!({"session": r.session, "project_path": t.b.proj, "running": true,
                      "updatedAt": "2999-01-01T00:00:00Z"});
    t.set_outside(&p, vec![item]);
    assert_eq!(
        t.eng.sync(Some("pre"), None).unwrap(),
        counts(&[("pre", 0, 1)])
    );
    assert_eq!(t.store().list(&Filter::default().agent("pre")).len(), 1);
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

#[test]
fn test_find_session_prefers_the_awaito_record() {
    let t = T::new();
    let out = t
        .store()
        .create_json(
            "fake",
            &t.b.proj,
            json!({"origin": "outside", "session": "dup", "createdAt": "2026-01-01T00:00:00Z"}),
        )
        .unwrap();
    let mine = t
        .store()
        .create(
            "fake",
            &t.b.proj,
            NewThread {
                session: Some("dup".into()),
                prompt: Some("x".into()),
                ..NewThread::default()
            },
        )
        .unwrap();
    assert_eq!(t.store().find_session("fake", "dup").unwrap().id, mine.id);
    assert_ne!(out.id, mine.id);
}

fn mode(p: &std::path::Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn test_event_log_is_private_and_safe() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    let root = t.b.store_root();
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&root.join(format!("{}.jsonl", r.id))), 0o600);
    assert_eq!(mode(&root.join(format!("{}.json", r.id))), 0o600);
    // Python passes object(), which is not JSON and is kept as text; a serde Value is always JSON, so the
    // nearest case is a nested value the engine does not know
    t.eng.handle(
        &r.id,
        json!({"kind": "text", "text": "ok", "blob": {"opaque": [1, 2, 3]}}),
    );
    assert_eq!(
        t.store().events(&r.id, None, None).unwrap().last().unwrap()["text"],
        "ok"
    );
    assert!(
        t.store()
            .append("thr-000000000000", json!({"kind": "text"}))
            .is_err()
    ); // no orphan logs
    assert!(!root.join("thr-000000000000.jsonl").exists());
    t.eng
        .handle("thr-000000000000", json!({"kind": "text", "text": "x"})); // ignored, no panic
}

#[test]
fn test_big_event_lines_stay_whole_across_processes() {
    let t = T::new();
    let r = t
        .store()
        .create(
            "fake",
            &t.b.proj,
            NewThread {
                prompt: Some("x".into()),
                ..NewThread::default()
            },
        )
        .unwrap();
    let other = ThreadStore::new(Some(t.store().root()));
    let big = "x".repeat(70000);
    thread::scope(|s| {
        for (st, tag) in [(t.store(), "a"), (&other, "b")] {
            let (id, big) = (&r.id, &big);
            s.spawn(move || {
                for _ in 0..20 {
                    st.append(id, json!({"kind": "text", "text": format!("{tag}{big}")}))
                        .unwrap();
                }
            });
        }
    });
    let evs = t.store().events(&r.id, None, None).unwrap();
    assert_eq!(evs.len(), 40);
    assert!(
        evs.iter()
            .all(|e| e["text"].as_str().unwrap().chars().count() == 70001)
    );
}

#[test]
fn test_records_are_plain_json() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    let raw = fs::read(t.b.store_root().join(format!("{}.json", r.id))).unwrap();
    let v: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(v["id"], json!(r.id));
}

#[test]
fn test_failed_turn_keeps_a_structured_error_kind() {
    let t = T::new();
    let r = t.start("overloaded now", StartArgs::default());
    assert_eq!(r.status, Status::Error);
    let e = r.last_error.clone().unwrap();
    assert_eq!(
        (e["kind"].as_str(), e["status"].as_u64()),
        (Some("overloaded"), Some(529))
    );
    assert!(e["at"].is_string());
    assert!(r.retry.is_none(), "the end of the turn clears the retry");
    assert!(t.kinds(&r.id).contains(&"retry".to_string()));
    // no errorInfo from the agent: the kind comes from the error text
    let r2 = t.start("fail please", StartArgs::default());
    assert_eq!(r2.last_error.unwrap()["kind"], "unknown");
    // a turn that ends well clears it
    t.send(&r.id, "hello").unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert!(t.get(&r.id).last_error.is_none());
}

#[test]
fn test_retry_shows_until_the_agent_answers() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    t.eng.handle(
        &r.id,
        json!({"kind": "retry", "attempt": 2, "maxAttempts": 10,
        "errorInfo": {"kind": "rate_limit", "message": "429"}}),
    );
    let rec = t.get(&r.id);
    let retry = rec.retry.clone().unwrap();
    assert_eq!(
        (retry["attempt"].as_u64(), retry["kind"].as_str()),
        (Some(2), Some("rate_limit"))
    );
    t.eng.handle(&r.id, json!({"kind": "text", "text": "back"}));
    assert!(t.get(&r.id).retry.is_none());
}

#[test]
fn test_new_health_fields_stay_off_old_records() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    let v = as_json(&t.get(&r.id));
    for k in ["lastError", "retry", "context", "compactions", "looping"] {
        assert!(
            v.get(k).is_none(),
            "{k} written on a record that never needed it"
        );
    }
}

fn tool(t: &T, tid: &str, id: &str, sig: &str) {
    t.eng.handle(
        tid,
        json!({"kind": "tool", "name": "Bash", "summary": "pnpm test", "id": id, "sig": sig}),
    );
}

fn result(t: &T, tid: &str, id: &str, digest: &str, error: bool) {
    t.eng.handle(
        tid,
        json!({"kind": "tool_result", "id": id, "digest": digest, "error": error}),
    );
}

/// A thread busy in a long fake turn, so events can be fed by hand.
fn busy(t: &T) -> String {
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:20 work", StartArgs::default())
        .unwrap();
    // the fake's own sleep tool lands after Running: wait for it, so it cannot reset progress
    // after a test has moved the clock
    assert!(common::until(
        || {
            let g = t.get(&r.id);
            g.status == Status::Running && g.activity == "sleep 20"
        },
        5.0
    ));
    r.id
}

#[test]
fn test_loop_suspected_on_three_identical_calls_and_results() {
    let t = T::new();
    let id = busy(&t);
    for i in 0..3 {
        tool(&t, &id, &format!("c{i}"), "Bash:1");
        result(&t, &id, &format!("c{i}"), "same", false);
    }
    let l = t.get(&id).looping.unwrap();
    assert_eq!(
        (l["kind"].as_str(), l["rule"].as_str(), l["tool"].as_str()),
        (Some("tool"), Some("repeat"), Some("Bash"))
    );
    assert!(t.kinds(&id).contains(&"loop_suspected".to_string()));
    // the thread is not failed: the user decides
    assert_eq!(t.get(&id).status, Status::Running);
    t.eng.stop(&id, None).unwrap();
    assert!(t.eng.wait(&id, 5.0));
    // the next turn starts clean
    t.send(&id, "hello").unwrap();
    assert!(t.eng.wait(&id, 5.0));
    assert!(t.get(&id).looping.is_none());
}

#[test]
fn test_failing_build_with_changing_output_is_not_a_loop() {
    let t = T::new();
    let id = busy(&t);
    for i in 0..5 {
        tool(&t, &id, &format!("c{i}"), "Bash:build");
        result(
            &t,
            &id,
            &format!("c{i}"),
            &format!("error at line {i}"),
            true,
        );
    }
    let r = t.get(&id);
    assert!(r.looping.is_none());
    assert!(
        r.last_error.is_none(),
        "a failed tool is never an agent failure"
    );
    assert_eq!(r.status, Status::Running);
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_subagent_calls_do_not_count_toward_a_loop() {
    let t = T::new();
    let id = busy(&t);
    for i in 0..4 {
        let c = format!("s{i}");
        t.eng.handle(
            &id,
            json!({"kind": "tool", "name": "Read", "id": c, "sig": "Read:1", "parent": "toolu_a"}),
        );
        result(&t, &id, &c, "same", false);
    }
    assert!(t.get(&id).looping.is_none());
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_compaction_history_survives_a_turn_without_reusing_its_warning() {
    let t = T::new();
    let id = busy(&t);
    let compact = || {
        t.eng.handle(
            &id,
            json!({"kind":"compaction", "state":"done", "trigger":"auto",
                   "before":170000, "after":20000}),
        );
    };
    compact();
    t.eng.stop(&id, None).unwrap();
    assert!(t.eng.wait(&id, 5.0));
    t.send(&id, "sleep:20 continue").unwrap();
    wait_status(&t, &id, Status::Running);
    compact();
    let r = t.get(&id);
    assert!(r.looping.is_none());
    assert!(!t.kinds(&id).iter().any(|k| k == "loop_suspected"));
    let history = r.compactions.unwrap();
    assert_eq!(history[0]["turn"], 1);
    assert_eq!(history[1]["turn"], 2);
    compact();
    assert_eq!(t.get(&id).looping.unwrap()["rule"], "refill");
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_compaction_warning_clears_on_main_thread_progress_and_can_recur() {
    let t = T::new();
    let id = busy(&t);
    let compact = || {
        t.eng.handle(
            &id,
            json!({"kind":"compaction","state":"done","before":170000,"after":20000}),
        );
    };
    compact();
    compact();
    t.eng
        .handle(&id, json!({"kind":"context","used":20000,"window":200000}));
    t.eng
        .handle(&id, json!({"kind":"tool","name":"Read","parent":"child"}));
    partial(&t, &id, "text", " ");
    assert!(t.get(&id).looping.is_some());
    partial(&t, &id, "text", "Checking the next file.");
    assert!(t.get(&id).looping.is_none());
    t.eng
        .handle(&id, json!({"kind":"text","text":"Checking the next file."}));
    compact();
    assert!(t.get(&id).looping.is_some());
    tool(&t, &id, "read", "ViewImage:1");
    assert!(t.get(&id).looping.is_none());
    compact();
    t.eng
        .handle(&id, json!({"kind":"text","text":"The image is ready."}));
    assert!(t.get(&id).looping.is_none());
    assert_eq!(t.get(&id).status, Status::Running);
    assert_eq!(
        t.kinds(&id)
            .iter()
            .filter(|k| *k == "loop_suspected")
            .count(),
        3
    );
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_retry_clears_when_streaming_resumes_mid_turn() {
    let t = T::new();
    let id = busy(&t);
    partial(&t, &id, "text", "First.");
    t.eng.handle(&id, json!({"kind":"text","text":"First."}));
    t.eng.handle(&id, json!({"kind":"retry","attempt":1}));
    assert!(t.get(&id).retry.is_some());
    partial(&t, &id, "text", "Back.");
    assert!(t.get(&id).retry.is_none());
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_tool_loop_requires_a_changed_result_to_recover() {
    let t = T::new();
    let id = busy(&t);
    for i in 0..4 {
        tool(&t, &id, &format!("t{i}"), "Bash:1");
        result(&t, &id, &format!("t{i}"), "same", false);
    }
    assert!(t.get(&id).looping.is_some());
    result(&t, &id, "unrelated", "child result", false);
    tool(&t, &id, "next", "Bash:1");
    assert!(t.get(&id).looping.is_some());
    result(&t, &id, "next", "new result", false);
    assert!(t.get(&id).looping.is_none());
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_compaction_loop_when_the_context_refills_fast() {
    let t = T::new();
    let id = busy(&t);
    t.eng.handle(
        &id,
        json!({"kind": "context", "used": 170000, "window": 200000}),
    );
    for _ in 0..2 {
        t.eng
            .handle(&id, json!({"kind": "compaction", "state": "running"}));
        t.eng.handle(
            &id,
            json!({"kind": "compaction", "state": "done", "trigger": "auto",
                                 "before": 170000, "after": 20000}),
        );
    }
    let r = t.get(&id);
    let l = r.looping.unwrap();
    assert_eq!(
        (l["kind"].as_str(), l["rule"].as_str()),
        (Some("compact"), Some("refill"))
    );
    assert_eq!(r.compactions.unwrap().as_array().unwrap().len(), 2);
    assert_eq!(r.context.unwrap()["used"], 20000);
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_a_quiet_tool_gets_longer_than_a_quiet_model() {
    let now = Arc::new(Mutex::new(1_800_000_000.0_f64));
    let read = now.clone();
    let b = Base::new();
    let fake = fake("fake");
    let config = EngineConfig {
        clock: Some(Arc::new(move || *read.lock().unwrap())),
        ..EngineConfig::default()
    };
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a(&fake)], config).unwrap();
    let t = T { b, fake, eng };
    let id = busy(&t);
    let bump = |s: f64| *now.lock().unwrap() += s;
    let view = |t: &T| as_json(&t.eng.view(&id).unwrap());
    tool(&t, &id, "c1", "Bash:watch");
    bump(300.0);
    let v = view(&t);
    assert_eq!(
        (v["stalled"].as_str(), v["stalledOn"].as_str()),
        (Some("quiet"), Some("tool"))
    );
    bump(600.0);
    assert_eq!(view(&t)["stalled"], "stalled");
    result(&t, &id, "c1", "ok", false);
    assert!(view(&t)["stalledOn"].is_null());
    bump(300.0);
    let v = view(&t);
    assert_eq!(
        (v["stalled"].as_str(), v["stalledOn"].as_str()),
        (Some("stalled"), Some("model"))
    );
    t.eng.stop(&id, None).unwrap();
}

#[test]
fn test_parallel_tools_keep_the_tool_wait_until_the_last_result() {
    let now = Arc::new(Mutex::new(1_800_000_000.0_f64));
    let read = now.clone();
    let b = Base::new();
    let fake = fake("fake");
    let config = EngineConfig {
        clock: Some(Arc::new(move || *read.lock().unwrap())),
        ..EngineConfig::default()
    };
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a(&fake)], config).unwrap();
    let t = T { b, fake, eng };
    let id = busy(&t);
    let bump = |s: f64| *now.lock().unwrap() += s;
    let view = |t: &T| as_json(&t.eng.view(&id).unwrap());
    tool(&t, &id, "build", "Bash:cargo build");
    tool(&t, &id, "read", "Read:a.rs");
    result(&t, &id, "read", "ok", false); // the quick read ends; the build still runs
    bump(300.0);
    let v = view(&t);
    assert_eq!(
        (v["stalled"].as_str(), v["stalledOn"].as_str()),
        (Some("quiet"), Some("tool"))
    );
    result(&t, &id, "build", "ok", false);
    bump(300.0);
    assert_eq!(view(&t)["stalledOn"], "model");
    t.eng.stop(&id, None).unwrap();
}

fn partial_text(t: &T, tid: &str) -> Option<(String, String)> {
    let v = serde_json::to_value(t.eng.view(tid).unwrap()).unwrap();
    v.get("partial").map(|p| {
        (
            p["kind"].as_str().unwrap().to_string(),
            p["text"].as_str().unwrap().to_string(),
        )
    })
}

fn partial(t: &T, tid: &str, block: &str, text: &str) {
    t.eng.handle(
        tid,
        json!({"kind": "partial", "block": block, "text": text}),
    );
}

#[test]
fn test_partial_grows_then_clears_when_the_final_event_lands() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    assert_eq!(partial_text(&t, &r.id), None);
    partial(&t, &r.id, "thinking", "Let me");
    assert_eq!(
        partial_text(&t, &r.id),
        Some(("thinking".into(), "Let me".into()))
    );
    partial(&t, &r.id, "thinking", "Let me look.");
    assert_eq!(partial_text(&t, &r.id).unwrap().1, "Let me look.");
    t.eng
        .handle(&r.id, json!({"kind": "thinking", "text": "Let me look."}));
    assert_eq!(
        partial_text(&t, &r.id),
        None,
        "cleared with the final event"
    );
    partial(&t, &r.id, "text", "First sentence.");
    assert_eq!(
        partial_text(&t, &r.id),
        Some(("text".into(), "First sentence.".into()))
    );
    t.eng.handle(
        &r.id,
        json!({"kind": "text", "text": "First sentence. Second."}),
    );
    assert_eq!(partial_text(&t, &r.id), None);
    // whitespace alone is not shown
    partial(&t, &r.id, "text", "  \n");
    assert_eq!(partial_text(&t, &r.id), None);
    // the end of a turn drops a block that never got its final event
    partial(&t, &r.id, "text", "cut off");
    assert!(partial_text(&t, &r.id).is_some());
    t.eng.handle(&r.id, json!({"kind": "finished"}));
    assert_eq!(partial_text(&t, &r.id), None);
}

#[test]
fn test_partial_is_not_in_the_event_log_or_on_disk() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    let before = t.kinds(&r.id);
    partial(&t, &r.id, "text", "streaming words");
    assert_eq!(t.kinds(&r.id), before, "partial is never logged");
    let raw = fs::read_to_string(t.b.store_root().join(format!("{}.json", r.id))).unwrap();
    assert!(!raw.contains("partial") && !raw.contains("streaming words"));
    let log = t.store().events(&r.id, None, None).unwrap();
    assert!(log.iter().all(|e| e["kind"] != "partial"));
    // subagent output never reaches the partial
    t.eng.handle(
        &r.id,
        json!({"kind": "partial", "block": "text", "text": "sub", "parent": "toolu_1"}),
    );
    assert_eq!(partial_text(&t, &r.id).unwrap().1, "streaming words");
    // a subagent's final text does not clear the main block either
    t.eng.handle(
        &r.id,
        json!({"kind": "text", "text": "sub done", "parent": "toolu_1"}),
    );
    assert_eq!(partial_text(&t, &r.id).unwrap().1, "streaming words");
}

#[test]
fn test_partial_notifications_are_throttled() {
    let t = T::new();
    let r = t.start("hello", StartArgs::default());
    let seen = Arc::new(Mutex::new(0usize));
    let s = seen.clone();
    let id = r.id.clone();
    t.store().set_on_change(Some(Arc::new(move |tid: &str| {
        if tid == id {
            *s.lock().unwrap() += 1;
        }
    })));
    let mut text = String::new();
    for i in 0..50 {
        text.push_str(&format!("w{i} "));
        partial(&t, &r.id, "text", &text);
    }
    let burst = *seen.lock().unwrap();
    assert!(burst <= 2, "50 quick deltas sent {burst} notifications");
    sleep(0.25);
    let after = *seen.lock().unwrap();
    assert!(
        after > burst && after <= 3,
        "the trailing edge flushes once: {burst} then {after}"
    );
    assert_eq!(partial_text(&t, &r.id).unwrap().1, text);
    // the final event is never held back
    t.eng
        .handle(&r.id, json!({"kind": "text", "text": text.trim()}));
    assert!(*seen.lock().unwrap() > after);
    assert_eq!(partial_text(&t, &r.id), None);
    t.store().set_on_change(None);
}

/// An engine whose clock stands at `t0`, with one fake adapter named `name` and a
/// `compaction.json` in the store folder.
fn idle_engine(name: &str, t0: f64) -> (T, std::path::PathBuf) {
    let b = Base::new();
    let fake = fake(name);
    let file = b.store.root().join("compaction.json");
    let config = EngineConfig {
        clock: Some(Arc::new(move || t0)),
        compaction_file: Some(file.clone()),
        ..EngineConfig::default()
    };
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a(&fake)], config).unwrap();
    (T { b, fake, eng }, file)
}

/// The prompts the engine sent `/compact` with (the user events it marked `idleCompact`).
fn idle_compacts(t: &T, tid: &str) -> usize {
    t.store()
        .events(tid, None, None)
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "user" && e["idleCompact"] == true && e["text"] == "/compact")
        .count()
}

fn big_thread(t: &T, agent: &str, ttl: &str) -> String {
    let r = t
        .eng
        .start(agent, &t.b.proj, &format!("bigctx:{ttl} work"), StartArgs::default())
        .unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    r.id
}

#[test]
fn test_idle_thread_compacts_just_before_its_prompt_cache_expires() {
    let t0 = 1_800_000_000.0_f64;
    let (t, _file) = idle_engine("claude-work", t0);
    let id = big_thread(&t, "claude-work", "1h");
    let c = t.get(&id).context.unwrap();
    assert_eq!((c["cacheTtl"].as_u64(), c["used"].as_u64()), (Some(3600), Some(250_000)));
    // 1 hour cache: the window opens 5 minutes before it expires
    t.eng.tick(Some(t0 + 3000.0), None);
    assert_eq!(idle_compacts(&t, &id), 0);
    t.eng.tick(Some(t0 + 3400.0), None);
    assert!(t.eng.wait(&id, 5.0));
    assert_eq!(idle_compacts(&t, &id), 1);
    assert!(t.fake.calls().iter().any(|c| matches!(c, Call::Send { prompt, .. } if prompt == "/compact")));
    // once per idle spell
    t.eng.tick(Some(t0 + 3450.0), None);
    assert!(t.eng.wait(&id, 5.0));
    assert_eq!(idle_compacts(&t, &id), 1);
}

#[test]
fn test_idle_compaction_follows_the_cache_lifetime_and_the_setting() {
    let t0 = 1_800_000_000.0_f64;
    let (t, file) = idle_engine("claude-work", t0);
    // 5 minute cache: 90 seconds of lead
    let short = big_thread(&t, "claude-work", "5m");
    t.eng.tick(Some(t0 + 200.0), None);
    assert_eq!(idle_compacts(&t, &short), 0);
    t.eng.tick(Some(t0 + 230.0), None);
    assert!(t.eng.wait(&short, 5.0));
    assert_eq!(idle_compacts(&t, &short), 1);
    // past the expiry it is too late: a cold read costs the same either way
    let late = big_thread(&t, "claude-work", "5m");
    t.eng.tick(Some(t0 + 290.0), None);
    assert_eq!(idle_compacts(&t, &late), 0);
    // switched off for this agent
    fs::write(&file, r#"{"claude-work":{"idle":"off"}}"#).unwrap();
    let off = big_thread(&t, "claude-work", "1h");
    t.eng.tick(Some(t0 + 3400.0), None);
    assert_eq!(idle_compacts(&t, &off), 0);
}

#[test]
fn test_archived_threads_never_idle_compact() {
    let t0 = 1_800_000_000.0_f64;
    let (t, file) = idle_engine("claude-work", t0);
    let kept = big_thread(&t, "claude-work", "1h");
    let archived = big_thread(&t, "claude-work", "1h");
    fs::write(&file, format!(r#"{{"noIdle":["{archived}"]}}"#)).unwrap();
    t.eng.tick(Some(t0 + 3400.0), None);
    assert!(t.eng.wait(&kept, 5.0));
    assert_eq!(idle_compacts(&t, &archived), 0);
    assert_eq!(idle_compacts(&t, &kept), 1);
    // the desktop sorts by the turn the compaction followed, so `idleTried` outlives the turn
    let c = t.get(&kept).context.unwrap();
    assert!(c["idleTried"].is_string() && c["idleCompactAt"].is_string());
}

#[test]
fn test_agents_without_a_cache_lifetime_never_idle_compact() {
    let t0 = 1_800_000_000.0_f64;
    let (t, _file) = idle_engine("fake", t0);
    let id = big_thread(&t, "fake", "1h");
    t.eng.tick(Some(t0 + 3400.0), None);
    assert_eq!(idle_compacts(&t, &id), 0);
}
