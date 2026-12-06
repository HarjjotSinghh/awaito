//! Port of `ContractV1Tests` in core/tests/test_engine.py: engine contract v1 (engine/ENGINE.md) on the
//! fake adapter. Capabilities, requests, limits, statuses, receipts, the event log cursor, options and
//! outside-session owners.
mod common;

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};

use awaito_engine::engine::{
    AUTO_CONTINUE_TEXT, AUTO_CONTINUE_WITHIN, QUIET_AFTER, RESTART_NOTE, RESUME_TEXT, STALLED_AFTER,
};
use awaito_engine::fake::{Call, FakeAdapter, FakeOptions};
use awaito_engine::store::{RECEIPTS_MAX, to_snap};
use awaito_engine::time::parse_iso;
use awaito_engine::{
    Access, Answer, Channel, Clock, Decision, Engine, EngineConfig, EngineError, ErrorCode,
    InterruptLevel, NewThread, Patch, Record, SendArgs, SendMode, Source, Stall, StartArgs, Status,
    ThreadStore,
};
use common::{Bare, Base, as_json, dyn_a, until};
use serde_json::{Value, json};

struct T {
    b: Base,
    fake: Arc<FakeAdapter>,
    eng: Engine,
}

fn preset(name: &str) -> FakeAdapter {
    FakeAdapter::with(
        name,
        FakeOptions {
            preset_session: true,
            ..FakeOptions::default()
        },
    )
}

fn grace(stop_grace: f64) -> EngineConfig {
    EngineConfig {
        stop_grace,
        ..EngineConfig::default()
    }
}

/// A clock the test moves by hand.
fn hand_clock(start: f64) -> (Arc<Mutex<f64>>, Clock) {
    let c = Arc::new(Mutex::new(start));
    let read = c.clone();
    (c, Arc::new(move || *read.lock().unwrap()))
}

fn bump(c: &Mutex<f64>, by: f64) {
    *c.lock().unwrap() += by;
}

impl T {
    fn new() -> T {
        let b = Base::new();
        let fake = Arc::new(preset("fake"));
        let eng = Engine::with_config(b.store.clone(), vec![dyn_a(&fake)], grace(0.3)).unwrap();
        T { b, fake, eng }
    }

    fn store(&self) -> &ThreadStore {
        &self.b.store
    }

    fn get(&self, tid: &str) -> Record {
        self.store().get(tid).unwrap().unwrap()
    }

    fn start(&self, prompt: &str) -> Record {
        self.eng
            .start("fake", &self.b.proj, prompt, StartArgs::default())
            .unwrap()
    }

    fn run_turn(&self, prompt: &str, args: StartArgs) -> Record {
        let r = self.eng.start("fake", &self.b.proj, prompt, args).unwrap();
        assert!(self.eng.wait(&r.id, 5.0));
        self.get(&r.id)
    }

    fn waiting(&self, tid: &str) -> Record {
        assert!(until(|| self.get(tid).status == Status::Waiting, 5.0));
        self.get(tid)
    }

    fn status_is(&self, tid: &str, s: Status) -> bool {
        until(|| self.get(tid).status == s, 5.0)
    }

    fn kinds(&self, tid: &str) -> Vec<String> {
        self.store()
            .events(tid, None, None)
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

fn code<X: std::fmt::Debug>(r: Result<X, EngineError>) -> ErrorCode {
    r.expect_err("an EngineError").code
}

fn message<X: std::fmt::Debug>(r: Result<X, EngineError>) -> String {
    r.expect_err("an EngineError").message
}

fn with_cap(a: &FakeAdapter, key: &str, v: Value) {
    a.caps
        .lock()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert(key.into(), v);
}

// capabilities -------------------------------------------------------------

#[test]
fn test_caps_are_checked_at_register() {
    let t = T::new();
    let old = FakeAdapter::new("old");
    with_cap(&old, "send_while_running", json!(true));
    assert!(
        t.eng
            .register(Arc::new(old))
            .unwrap_err()
            .to_string()
            .contains("send_modes")
    );
    let typo = FakeAdapter::new("typo");
    with_cap(&typo, "approvls", json!("protocol"));
    assert!(
        t.eng
            .register(Arc::new(typo))
            .unwrap_err()
            .to_string()
            .contains("unknown")
    );
    let bad = FakeAdapter::new("bad");
    with_cap(&bad, "fork", json!("sideways"));
    assert!(t.eng.register(Arc::new(bad)).is_err());
}

#[test]
fn test_declared_capability_needs_its_method() {
    let t = T::new();
    let no_steer = Bare {
        name: "nosteer",
        caps: json!({"version": 1, "send_modes": ["steer"]}),
    };
    assert!(
        t.eng
            .register(Arc::new(no_steer))
            .unwrap_err()
            .to_string()
            .contains("steer")
    );
    let no_respond = Bare {
        name: "norespond",
        caps: json!({"version": 1, "approvals": "protocol"}),
    };
    assert!(
        t.eng
            .register(Arc::new(no_respond))
            .unwrap_err()
            .to_string()
            .contains("respond")
    );
    let plain = Bare {
        name: "plain",
        caps: json!({"version": 1}),
    };
    t.eng.register(Arc::new(plain)).unwrap(); // nothing declared, nothing needed
    let caps = t
        .eng
        .agents()
        .into_iter()
        .find(|a| a.name == "plain")
        .unwrap()
        .capabilities;
    assert_eq!(
        (caps.send_modes, caps.approvals, caps.access),
        (vec![], Channel::None, vec![Access::Supervised])
    );
}

#[test]
fn test_session_event_refines_caps_and_records_version() {
    let t = T::new();
    *t.fake.reported_caps.lock().unwrap() =
        Some(json!({"interrupt": ["hard"], "approvals": "none", "send_modes": ["queue"]}));
    let r = t.run_turn("hello", StartArgs::default());
    assert_eq!(r.agent_version, "fake 1.0");
    let caps = t.eng.caps_for(&r);
    assert_eq!(
        (caps.interrupt, caps.approvals),
        (vec![InterruptLevel::Hard], Channel::None)
    );
    assert_eq!(caps.send_modes, vec![]); // cannot widen what the adapter declared
    assert_eq!(
        code(t.eng.interrupt(&r.id, InterruptLevel::Soft, None)),
        ErrorCode::BadRequest
    );
}

// requests ----------------------------------------------------------------

#[test]
fn test_permission_round_trip() {
    let t = T::new();
    let r = t.start("ask:permission run ls");
    let w = t.waiting(&r.id);
    assert_eq!(w.requests.len(), 1);
    let req = w.requests[0].clone();
    assert_eq!(
        (
            req.kind.as_str(),
            req.response_capability.as_str(),
            req.state.as_str()
        ),
        ("permission", "live", "open")
    );
    assert_eq!(to_snap(&w)["pendingRequests"], json!(1));
    t.eng
        .respond(
            &r.id,
            &req.id,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!(
        (end.status, end.last_agent.as_str(), end.requests.len()),
        (Status::Idle, "allowed", 0)
    );
    assert!(t.kinds(&r.id).iter().any(|k| k == "request_answered"));
}

#[test]
fn test_approvals_only_from_a_human() {
    let t = T::new();
    let r = t.start("ask:permission run ls");
    let req = t.waiting(&r.id).requests[0].clone();
    let accept = Answer::new(Decision::Accept);
    assert_eq!(
        code(t.eng.respond(&r.id, &req.id, &accept, Source::Parent, None)),
        ErrorCode::Forbidden
    );
    // not a decision a permission takes
    let opt = Answer::option("yes");
    assert_eq!(
        code(t.eng.respond(&r.id, &req.id, &opt, Source::Human, None)),
        ErrorCode::BadRequest
    );
    t.eng
        .respond(
            &r.id,
            &req.id,
            &Answer::new(Decision::Decline),
            Source::Human,
            None,
        )
        .unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert_eq!(t.get(&r.id).last_agent, "denied");
}

#[test]
fn test_question_with_options_and_parent_policy() {
    let t = T::new();
    let r = t.start("ask:question go on");
    let req = t.waiting(&r.id).requests[0].clone();
    let yes = Answer::option("yes");
    // answerPolicy is human by default
    assert_eq!(
        code(t.eng.respond(&r.id, &req.id, &yes, Source::Parent, None)),
        ErrorCode::Forbidden
    );
    t.store()
        .update_json(&r.id, json!({"answerPolicy": "parent"}))
        .unwrap();
    assert!(
        t.eng
            .respond(
                &r.id,
                &req.id,
                &Answer::option("maybe"),
                Source::Human,
                None
            )
            .is_err()
    );
    t.eng
        .respond(&r.id, &req.id, &yes, Source::Parent, None)
        .unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert_eq!(t.get(&r.id).last_agent, "answer: yes");
}

#[test]
fn test_expired_request_is_declined_never_granted() {
    let t = T::new();
    let (clock, read) = hand_clock(1_800_000_000.0);
    let clk = Arc::new(FakeAdapter::new("clk"));
    let config = EngineConfig {
        clock: Some(read),
        ..grace(0.3)
    };
    let eng = Engine::with_config(t.b.store.clone(), vec![dyn_a(&clk)], config).unwrap();
    let r = eng
        .start(
            "clk",
            &t.b.proj,
            "ask:permission run ls",
            StartArgs::default().request_timeout(60),
        )
        .unwrap();
    let req = t.waiting(&r.id).requests[0].clone();
    assert_eq!(eng.tick(None, None).expired, Vec::<String>::new());
    bump(&clock, 61.0);
    assert_eq!(eng.tick(None, None).expired, vec![req.id.clone()]);
    assert!(eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!((end.last_agent.as_str(), end.requests.len()), ("denied", 0));
    let want = Call::Respond {
        thread: r.id.clone(),
        request: req.id.clone(),
        decision: Decision::Decline,
    };
    assert!(clk.calls().contains(&want));
    let accept = Answer::new(Decision::Accept);
    assert_eq!(
        code(eng.respond(&r.id, &req.id, &accept, Source::Human, None)),
        ErrorCode::Stale
    );
}

#[test]
fn test_request_timeout_is_per_thread_with_one_hour_default() {
    let t = T::new();
    let r = t.start("ask:permission x");
    let w = t.waiting(&r.id);
    assert_eq!(w.request_timeout, 3600);
    let req = &w.requests[0];
    let left = parse_iso(&req.expires_at).unwrap() - parse_iso(&req.created_at).unwrap();
    assert_eq!(left, 3600.0);
    assert!(
        t.eng
            .start(
                "fake",
                &t.b.proj,
                "x",
                StartArgs::default().request_timeout(5)
            )
            .is_err()
    );
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

#[test]
fn test_turn_end_settles_live_requests() {
    let t = T::new();
    let r = t.start("ask:permission x");
    let req = t.waiting(&r.id).requests[0].clone();
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!((end.status, end.requests.len()), (Status::Stopped, 0));
    let evs = t.store().events(&r.id, None, None).unwrap();
    let stale: Vec<&Value> = evs
        .iter()
        .filter(|e| e["kind"] == "request_stale")
        .collect();
    assert_eq!(stale[0]["id"], json!(req.id));
}

#[test]
fn test_message_question_waits_for_the_next_message() {
    let t = T::new();
    let r = t.run_turn("askmsg pick a file", StartArgs::default());
    assert_eq!(r.status, Status::Idle);
    let req = r.requests[0].clone();
    assert_eq!(req.response_capability.as_str(), "message");
    t.eng
        .respond(&r.id, &req.id, &Answer::option("b"), Source::Human, None)
        .unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!(
        (
            end.requests.len(),
            end.last_user.as_str(),
            end.last_agent.as_str()
        ),
        (0, "b.py", "echo: b.py")
    );
}

#[test]
fn test_request_needs_the_capability() {
    let t = T::new();
    let noask = FakeAdapter::with(
        "noask",
        FakeOptions {
            approvals: false,
            ..FakeOptions::default()
        },
    );
    t.eng.register(Arc::new(noask)).unwrap();
    let r = t
        .eng
        .start("noask", &t.b.proj, "ask:permission x", StartArgs::default())
        .unwrap();
    assert!(until(
        || t.kinds(&r.id).iter().any(|k| k == "request_rejected"),
        5.0
    ));
    assert_eq!(t.get(&r.id).requests.len(), 0);
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

// limits and pause ---------------------------------------------------------

#[test]
fn test_blocked_limit_pauses_with_resume_at() {
    let t = T::new();
    let r = t.run_turn("limitblock work", StartArgs::default());
    assert_eq!(
        (r.status, r.resume_at.as_deref()),
        (Status::Paused, Some(t.fake.reset_at.as_str()))
    );
    let limit = r.limit.clone().unwrap();
    assert_eq!(
        (limit.scope.as_str(), limit.verified, limit.state.as_str()),
        ("session", true, "blocked")
    );
    assert_eq!(to_snap(&r)["status"], json!("completed"));
    t.eng.send(&r.id, "carry on", SendArgs::default()).unwrap(); // a paused thread takes a message
    assert!(t.eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!(
        (end.status, end.resume_at, end.limit.unwrap().state.as_str()),
        (Status::Idle, None, "cleared")
    );
}

#[test]
fn test_auto_resume_guards() {
    let t = T::new();
    let reset = parse_iso(&t.fake.reset_at).unwrap();
    let (_clock, read) = hand_clock(reset - 3600.0);
    let ar = Arc::new(preset("ar"));
    let config = EngineConfig {
        clock: Some(read),
        ..EngineConfig::default()
    };
    let eng = Engine::with_config(t.b.store.clone(), vec![dyn_a(&ar)], config).unwrap();
    let off = eng
        .start("ar", &t.b.proj, "limitblock a", StartArgs::default())
        .unwrap();
    let on = eng
        .start(
            "ar",
            &t.b.proj,
            "limitblock b",
            StartArgs::default().auto_resume(true),
        )
        .unwrap();
    for id in [&off.id, &on.id] {
        assert!(eng.wait(id, 5.0));
    }
    assert_eq!(
        eng.tick(Some(reset + 5.0), None).resumed,
        Vec::<String>::new()
    ); // not yet: reset plus 30 s
    assert_eq!(
        eng.tick(Some(reset + 31.0), None).resumed,
        vec![on.id.clone()]
    );
    assert!(eng.wait(&on.id, 5.0));
    assert_eq!(t.get(&on.id).last_user, RESUME_TEXT);
    assert_eq!(t.get(&off.id).status, Status::Paused); // opt-in only
    // hits the limit again: one try per reset, so it stays paused
    eng.send(&on.id, "limitblock again", SendArgs::default())
        .unwrap();
    assert!(eng.wait(&on.id, 5.0));
    t.store()
        .update(
            &on.id,
            Patch {
                resume_tries: Some(1),
                ..Patch::default()
            },
        )
        .unwrap();
    assert_eq!(
        eng.tick(Some(reset + 60.0), None).resumed,
        Vec::<String>::new()
    );
}

// statuses, stop, interrupt -------------------------------------------------

#[test]
fn test_soft_interrupt() {
    let t = T::new();
    let r = t.start("sleep:30 job");
    assert!(t.status_is(&r.id, Status::Running));
    t.eng.interrupt(&r.id, InterruptLevel::Soft, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert_eq!(t.get(&r.id).status, Status::Stopped);
    assert!(t.fake.calls().contains(&Call::Interrupt {
        thread: r.id.clone(),
        level: InterruptLevel::Soft
    }));
    // Python passes "gentle" to interrupt(); in Rust the level is an enum, so the refusal is the parse
    assert!("gentle".parse::<InterruptLevel>().is_err());
}

#[test]
fn test_stop_grace_closes_a_deaf_turn_as_cancelled() {
    let t = T::new();
    let r = t.start("hang:1 job");
    assert!(t.status_is(&r.id, Status::Running));
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 0.9)); // closed by the 0.3 s grace window, not the turn
    let mid = t.get(&r.id);
    assert_eq!((mid.status, mid.turns), (Status::Stopped, 1));
    assert!(t.kinds(&r.id).iter().any(|k| k == "cancelled"));
    assert!(t.fake.wait_idle(3.0));
    assert_eq!(t.get(&r.id).turns, 1); // the late finished changed nothing
}

#[test]
fn test_reconcile_writes_interrupted_and_closes_requests() {
    let t = T::new();
    let r = t.start("ask:permission x");
    t.waiting(&r.id);
    t.eng.shutdown(); // clean quit: marker written
    let eng2 = Engine::new(t.b.store.clone(), vec![Arc::new(FakeAdapter::new("fake"))]).unwrap();
    assert!(eng2.clean_start());
    let end = t.get(&r.id);
    assert_eq!(
        (end.status, end.error.as_str(), end.requests.len()),
        (Status::Interrupted, RESTART_NOTE, 0)
    );
    let eng3 = Engine::new(t.b.store.clone(), vec![Arc::new(FakeAdapter::new("fake"))]).unwrap();
    assert!(!eng3.clean_start()); // marker is used once
    t.fake.halt(&r.id);
}

/// A finished turn with a session, put back to running as if the engine died mid-turn.
fn cut_off(t: &T, last_user: &str) -> Record {
    let r = t.run_turn("hello", StartArgs::default());
    assert!(r.session.is_some());
    let mid = Patch {
        status: Some(Status::Running),
        last_user: Some(last_user.into()),
        ..Patch::default()
    };
    t.store().update(&r.id, mid).unwrap();
    t.get(&r.id)
}

/// A second engine on the same store with auto-continue on, its clock at `at` (None: wall clock).
fn restart(t: &T, at: Option<f64>) -> (Arc<FakeAdapter>, Engine) {
    let f = Arc::new(preset("fake"));
    let config = EngineConfig {
        auto_continue: true,
        clock: at.map(|v| hand_clock(v).1),
        ..grace(0.3)
    };
    let eng = Engine::with_config(t.b.store.clone(), vec![dyn_a(&f)], config).unwrap();
    (f, eng)
}

fn sends(f: &FakeAdapter) -> usize {
    f.calls().iter().filter(|c| c.kind() == "send").count()
}

#[test]
fn test_restart_continues_a_recent_cut_off_turn_once() {
    let t = T::new();
    let r = cut_off(&t, "do the thing");
    let (f, eng) = restart(&t, None);
    assert_eq!(sends(&f), 1);
    assert!(eng.wait(&r.id, 5.0));
    let end = t.get(&r.id);
    assert_eq!(
        (end.status, end.last_user.as_str()),
        (Status::Idle, AUTO_CONTINUE_TEXT)
    );
    assert!(t.kinds(&r.id).contains(&"auto_continue".to_string()));
    // cut off again during the continue: one try only, it waits for Retry
    t.store()
        .update(
            &r.id,
            Patch {
                status: Some(Status::Running),
                ..Patch::default()
            },
        )
        .unwrap();
    let (f2, _eng2) = restart(&t, None);
    assert_eq!(sends(&f2), 0);
    assert_eq!(t.get(&r.id).status, Status::Interrupted);
}

#[test]
fn test_restart_leaves_old_cut_off_turns_for_retry() {
    let t = T::new();
    let r = cut_off(&t, "do the thing");
    let stopped = parse_iso(&r.updated_at).unwrap();
    let (f, _eng) = restart(&t, Some(stopped + AUTO_CONTINUE_WITHIN + 60.0));
    assert_eq!(sends(&f), 0);
    assert_eq!(t.get(&r.id).status, Status::Interrupted);
}

#[test]
fn test_restart_never_continues_past_an_open_request() {
    let t = T::new();
    let r = t.start("ask:permission x");
    t.waiting(&r.id);
    t.eng.shutdown();
    let (f, _eng) = restart(&t, None);
    assert_eq!(sends(&f), 0);
    assert_eq!(t.get(&r.id).status, Status::Interrupted);
    t.fake.halt(&r.id);
}

#[test]
fn test_restart_without_auto_continue_replays_nothing() {
    let t = T::new();
    let r = cut_off(&t, "do the thing");
    let f = Arc::new(preset("fake"));
    let _eng = Engine::with_config(t.b.store.clone(), vec![dyn_a(&f)], grace(0.3)).unwrap();
    assert_eq!(sends(&f), 0);
    assert_eq!(t.get(&r.id).status, Status::Interrupted);
}

#[test]
fn test_derived_stall_fields() {
    let t = T::new();
    let (clock, read) = hand_clock(1_800_000_000.0);
    let st = Arc::new(FakeAdapter::new("st"));
    let config = EngineConfig {
        clock: Some(read),
        ..grace(0.3)
    };
    let eng = Engine::with_config(t.b.store.clone(), vec![dyn_a(&st)], config).unwrap();
    let r = eng
        .start("st", &t.b.proj, "sleep:30 job", StartArgs::default())
        .unwrap();
    assert!(t.status_is(&r.id, Status::Running));
    assert_eq!(eng.view(&r.id).unwrap().stalled, None);
    bump(&clock, QUIET_AFTER);
    let v = eng.view(&r.id).unwrap();
    assert_eq!((v.stalled, v.quiet_for), (Some(Stall::Quiet), QUIET_AFTER));
    bump(&clock, STALLED_AFTER);
    assert_eq!(eng.view(&r.id).unwrap().stalled, Some(Stall::Stalled));
    assert!(as_json(&t.get(&r.id)).get("stalled").is_none()); // derived, never stored
    eng.stop(&r.id, None).unwrap();
    assert!(eng.wait(&r.id, 5.0));
    assert_eq!(eng.view(&r.id).unwrap().stalled, None);
}

// send modes ----------------------------------------------------------------

#[test]
fn test_send_modes() {
    let t = T::new();
    let st = Arc::new(FakeAdapter::with(
        "st2",
        FakeOptions {
            send_modes: vec!["steer", "queue"],
            ..FakeOptions::default()
        },
    ));
    t.eng.register(dyn_a(&st)).unwrap();
    let r = t
        .eng
        .start("st2", &t.b.proj, "sleep:30 job", StartArgs::default())
        .unwrap();
    assert!(until(
        || t.get(&r.id).session.is_some_and(|s| !s.is_empty()),
        5.0
    ));
    t.eng
        .send(&r.id, "look at b.py", SendArgs::default())
        .unwrap(); // default_send_mode is the first declared: steer
    assert!(st.calls().contains(&Call::Steer {
        thread: r.id.clone(),
        prompt: "look at b.py".into()
    }));
    assert_eq!(t.get(&r.id).last_agent, "steered: look at b.py");
    t.eng
        .send(
            &r.id,
            "then this",
            SendArgs::default().mode(SendMode::Queue),
        )
        .unwrap();
    let restart = SendArgs::default().mode(SendMode::Restart);
    assert_eq!(code(t.eng.send(&r.id, "x", restart)), ErrorCode::Busy); // not declared
    // Python passes mode="sideways"; in Rust the mode is an enum, so the refusal is the parse
    assert!("sideways".parse::<SendMode>().is_err());
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
    assert_eq!(st.calls().iter().filter(|c| c.kind() == "send").count(), 1);
}

// receipts ------------------------------------------------------------------

#[test]
fn test_command_ids_make_actions_repeat_proof() {
    let t = T::new();
    let a = t.run_turn("hello", StartArgs::default().command_id("c-start"));
    let b = t
        .eng
        .start(
            "fake",
            &t.b.proj,
            "hello",
            StartArgs::default().command_id("c-start"),
        )
        .unwrap();
    assert_eq!(a.id, b.id);
    assert_eq!(t.store().all().len(), 1);
    t.eng
        .send(&a.id, "two", SendArgs::default().command_id("c-send"))
        .unwrap();
    assert!(t.eng.wait(&a.id, 5.0));
    t.eng
        .send(&a.id, "two", SendArgs::default().command_id("c-send"))
        .unwrap(); // a retry: no second turn
    assert!(t.eng.wait(&a.id, 5.0));
    assert_eq!(t.get(&a.id).turns, 2);
    let keys: BTreeSet<String> = t.get(&a.id).receipts.keys().map(String::from).collect();
    assert_eq!(
        keys,
        BTreeSet::from(["c-start".to_string(), "c-send".to_string()])
    );
}

#[test]
fn test_receipts_are_capped() {
    let t = T::new();
    let r = t.run_turn("hello", StartArgs::default());
    for i in 0..RECEIPTS_MAX + 5 {
        assert!(
            t.store()
                .receipt(&r.id, Some(&format!("c{i}")), "x")
                .unwrap()
        );
    }
    let got = t.get(&r.id).receipts;
    assert_eq!(got.len(), RECEIPTS_MAX);
    assert!(!got.contains("c0"));
    assert!(
        !t.store()
            .receipt(&r.id, Some(&format!("c{}", RECEIPTS_MAX + 4)), "x")
            .unwrap()
    );
}

// event log -------------------------------------------------------------------

fn seqs(evs: &[Value]) -> Vec<i64> {
    evs.iter().map(|e| e["seq"].as_i64().unwrap()).collect()
}

#[test]
fn test_seq_epoch_and_cursor() {
    let t = T::new();
    let r = t.run_turn("hello", StartArgs::default());
    let evs = t.eng.events(&r.id, None, None).unwrap();
    assert_eq!(seqs(&evs), (1..=evs.len() as i64).collect::<Vec<_>>());
    let epochs: HashSet<&str> = evs.iter().map(|e| e["epoch"].as_str().unwrap()).collect();
    assert_eq!(epochs, HashSet::from([t.eng.epoch()]));
    assert_eq!(t.eng.events(&r.id, Some(2), None).unwrap(), evs[2..]);
    let last = evs.last().unwrap()["seq"].as_i64().unwrap();
    assert_eq!(
        t.eng.events(&r.id, Some(last), None).unwrap(),
        Vec::<Value>::new()
    );
    let other = ThreadStore::new(Some(t.store().root())); // a second process on the same folder
    other
        .append(&r.id, json!({"kind": "text", "text": "from elsewhere"}))
        .unwrap();
    t.store()
        .append(&r.id, json!({"kind": "text", "text": "back here"}))
        .unwrap();
    let tail = t.eng.events(&r.id, Some(last), None).unwrap();
    assert_eq!(seqs(&tail), vec![last + 1, last + 2]);
}

fn plain(t: &T) -> Record {
    t.store()
        .create(
            "fake",
            &t.b.proj,
            NewThread {
                prompt: Some("x".into()),
                ..NewThread::default()
            },
        )
        .unwrap()
}

#[test]
fn test_torn_tail_does_not_eat_the_next_event() {
    let t = T::new();
    let r = plain(&t);
    t.store()
        .append(&r.id, json!({"kind": "text", "text": "a"}))
        .unwrap();
    let mut fh = fs::OpenOptions::new()
        .append(true)
        .open(t.b.store_root().join(format!("{}.jsonl", r.id)))
        .unwrap();
    fh.write_all(br#"{"kind": "text", "te"#).unwrap();
    drop(fh);
    t.store()
        .append(&r.id, json!({"kind": "text", "text": "b"}))
        .unwrap();
    let texts: Vec<Value> = t
        .store()
        .events(&r.id, None, None)
        .unwrap()
        .iter()
        .map(|e| e["text"].clone())
        .collect();
    assert_eq!(texts, vec![json!("a"), json!("b")]);
}

#[test]
fn test_log_rotates_by_size_and_keeps_everything() {
    let t = T::new();
    let r = plain(&t);
    t.store().set_rotate_bytes(400);
    for i in 0..30 {
        t.store()
            .append(
                &r.id,
                json!({"kind": "text", "text": format!("line {i:02} {}", "x".repeat(40))}),
            )
            .unwrap();
    }
    let prefix = format!("{}.jsonl", r.id);
    let names = fs::read_dir(t.b.store_root())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .count();
    assert!(names > 3);
    let evs = t.store().events(&r.id, None, None).unwrap();
    assert_eq!(seqs(&evs), (1..=30).collect::<Vec<_>>());
    assert_eq!(
        seqs(&t.store().events(&r.id, None, Some(27)).unwrap()),
        vec![28, 29, 30]
    );
    let fresh = ThreadStore::new(Some(t.store().root()));
    assert_eq!(
        fresh.append(&r.id, json!({"kind": "text"})).unwrap()["seq"],
        json!(31)
    );
}

// options and access ---------------------------------------------------------

#[test]
fn test_options_are_allow_listed() {
    let t = T::new();
    t.run_turn("ok", StartArgs::default().options(json!({"mode": "plan"})));
    for (opts, msg) in [
        (json!({"secret_flag": 1}), "does not take"),
        (json!({"worktree": {}}), "reserved"),
    ] {
        let got = message(
            t.eng
                .start("fake", &t.b.proj, "x", StartArgs::default().options(opts)),
        );
        assert!(got.contains(msg), "{got}");
    }
}

#[test]
fn test_access_ceiling() {
    let t = T::new();
    let parent = t.run_turn("p", StartArgs::default().access(Access::AcceptEdits));
    assert_eq!(parent.access, Access::AcceptEdits);
    let child_args = StartArgs::default()
        .access(Access::Supervised)
        .options(json!({"parent_thread_id": parent.id}));
    let child = t.run_turn("c", child_args);
    assert_eq!(child.parent_thread_id.as_deref(), Some(parent.id.as_str()));
    let wide = StartArgs::default()
        .access(Access::Full)
        .options(json!({"parent_thread_id": parent.id}));
    assert!(message(t.eng.start("fake", &t.b.proj, "c", wide)).contains("wider"));
    let narrow = FakeAdapter::with(
        "narrow",
        FakeOptions {
            access: vec!["supervised"],
            ..FakeOptions::default()
        },
    );
    t.eng.register(Arc::new(narrow)).unwrap();
    let full = StartArgs::default().access(Access::Full);
    assert!(message(t.eng.start("narrow", &t.b.proj, "x", full)).contains("cannot enforce"));
}

// outside sessions --------------------------------------------------------------

#[test]
fn test_take_over_refuses_a_live_owner() {
    let t = T::new();
    let item = json!({"session": "ext-9", "project_path": t.b.proj, "running": true,
                      "updatedAt": "2026-11-14T01:00:00Z", "status_source": "hooks",
                      "owner": {"pid": std::os::unix::process::parent_id()}});
    *t.fake.outside.lock().unwrap() = vec![item];
    t.eng.sync(None, None).unwrap();
    let r = t.store().find_session("fake", "ext-9").unwrap();
    assert_eq!(r.status_source.as_deref(), Some("hooks"));
    assert_eq!(code(t.eng.take_over(&r.id, false, None)), ErrorCode::Busy);
    t.fake.outside.lock().unwrap()[0]["owner"] = json!({"lease_until": "2000-01-01T00:00:00Z"});
    t.eng.sync(None, None).unwrap();
    assert!(!t.eng.take_over(&r.id, false, None).unwrap().read_only);
}

#[test]
fn test_rule_6_never_guesses_the_adapter() {
    let t = T::new();
    let r = t.run_turn("hello", StartArgs::default());
    let eng2 = Engine::new(t.b.store.clone(), vec![Arc::new(FakeAdapter::new("other"))]).unwrap();
    assert_eq!(
        code(eng2.send(&r.id, "next", SendArgs::default())),
        ErrorCode::UnknownAgent
    );
}
