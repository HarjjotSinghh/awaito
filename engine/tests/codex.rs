//! The Codex adapter against the fake `codex app-server` (src/bin/fake_codex.rs), which replays the
//! recorded 0.172.0 turns in tests/fixtures/codex/0.172.0. No live Codex call.
mod common;

use std::path::PathBuf;
use std::sync::Arc;

use awaito_engine::{
    Access, Adapter, Answer, CodexAdapter, CodexConfig, Decision, Engine, EngineConfig,
    InterruptLevel, Record, SendArgs, SendMode, Source, StartArgs, Status, check_caps,
};
use common::{Base, until};
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex/0.172.0");
const THREAD: &str = "01a22f66-0bc7-75e0-b180-7482547e584d";

struct C {
    b: Base,
    a: Arc<CodexAdapter>,
    eng: Engine,
    log: PathBuf,
}

impl C {
    fn new() -> C {
        let b = Base::new();
        let log = b.root.path().join("fake-codex.log");
        let cfg = CodexConfig {
            bin: env!("CARGO_BIN_EXE_fake_codex").into(),
            env: vec![
                ("CODEX_HOME".into(), b.root_str()),
                ("FAKE_CODEX_LOG".into(), log.to_string_lossy().into_owned()),
            ],
            stop_grace: 1.0,
            codex_home: Some(PathBuf::from(FIXTURES)),
            ..CodexConfig::default()
        };
        let a = Arc::new(CodexAdapter::new(cfg));
        let config = EngineConfig {
            stop_grace: 2.0,
            ..EngineConfig::default()
        };
        let dyn_a: Arc<dyn Adapter> = a.clone();
        let eng = Engine::with_config(b.store.clone(), vec![dyn_a], config).unwrap();
        C { b, a, eng, log }
    }

    fn start(&self, prompt: &str, args: StartArgs) -> Record {
        self.eng.start("codex", &self.b.proj, prompt, args).unwrap()
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn events(&self, tid: &str) -> Vec<Value> {
        self.b.store.events(tid, None, None).unwrap()
    }

    fn fake_log(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The params of every call the adapter made with `method`.
    fn calls(&self, method: &str) -> Vec<Value> {
        self.fake_log()
            .into_iter()
            .filter(|e| e["what"] == method)
            .map(|e| e["v"].clone())
            .collect()
    }

    fn wait(&self, tid: &str) -> Record {
        assert!(self.eng.wait(tid, 30.0), "turn did not end");
        self.get(tid)
    }
}

#[test]
fn capabilities_pass_check_caps() {
    let c = C::new();
    let dyn_a: &dyn Adapter = c.a.as_ref();
    let caps = check_caps(&c.a.capabilities(), Some(dyn_a)).unwrap();
    assert!(!caps.preset_session);
    assert!(caps.thinking);
    assert!(c.eng.agents().iter().any(|a| a.name == "codex"));
    let av = c.a.available().unwrap();
    assert!(av.ok);
    assert_eq!(av.version, "0.172.0");
}

#[test]
fn first_turn_opens_a_thread_and_finishes() {
    let c = C::new();
    let r = c.start(
        "Reply with OK only.",
        StartArgs::default().model("gpt-6.2-sol").effort("low"),
    );
    let r = c.wait(&r.id);
    assert_eq!(r.agent, "codex");
    assert_eq!(r.status, Status::Idle);
    assert_eq!(r.session.as_deref(), Some(THREAD));
    assert_eq!(r.last_agent, "OK");
    let start = &c.calls("thread/start")[0];
    assert_eq!(start["sandbox"], "workspace-write");
    assert_eq!(start["approvalPolicy"], "untrusted");
    assert_eq!(start["approvalsReviewer"], "user");
    assert_eq!(start["model"], "gpt-6.2-sol");
    let turn = &c.calls("turn/start")[0];
    assert_eq!(turn["threadId"], THREAD);
    assert_eq!(turn["effort"], "low");
    assert_eq!(turn["input"][0]["text"], "Reply with OK only.");
    assert_eq!(c.calls("argv")[0][0], "app-server");
    // the same child takes the next turn
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    assert_eq!(c.calls("thread/start").len(), 1);
    assert_eq!(c.calls("turn/start").len(), 2);
    assert!(c.a.usage()["windows"].is_array());
    assert!(
        c.calls("turn/start")[1].get("sandboxPolicy").is_none(),
        "same access: no override"
    );
    // a reply with another access ceiling overrides the sandbox and approvals from that turn on
    let sent = c
        .eng
        .send(&r.id, "go wide", SendArgs::default().access(Access::Full))
        .unwrap();
    assert_eq!(sent.access, Access::Full);
    c.wait(&r.id);
    let turn = &c.calls("turn/start")[2];
    assert_eq!(turn["sandboxPolicy"]["type"], "dangerFullAccess");
    assert_eq!(turn["approvalPolicy"], "never");
    c.eng
        .send(&r.id, "again", SendArgs::default().access(Access::Full))
        .unwrap();
    c.wait(&r.id);
    assert!(c.calls("turn/start")[3].get("sandboxPolicy").is_none());
}

#[test]
fn approval_waits_for_the_user_and_is_answered() {
    let c = C::new();
    let r = c.start("Please approve touch spike.txt", StartArgs::default());
    assert!(
        until(|| c.get(&r.id).status == Status::Waiting, 10.0),
        "no request: {:?}",
        c.events(&r.id)
    );
    let rec = c.get(&r.id);
    let req = &rec.requests[0];
    assert_eq!(req.summary, "Run: touch spike.txt");
    let rid = req.id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::AcceptForSession),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    assert_eq!(r.last_agent, "DONE");
    let answers = c.calls("answer");
    assert_eq!(answers[0]["result"]["decision"], "acceptForSession");
}

#[test]
fn soft_interrupt_keeps_the_child() {
    let c = C::new();
    let r = c.start("count slowly to 300", StartArgs::default());
    assert!(until(|| !c.calls("turn/start").is_empty(), 10.0));
    assert!(until(
        || c.events(&r.id)
            .iter()
            .any(|e| e["kind"] == "text" || e["kind"] == "session"),
        10.0
    ));
    c.eng.interrupt(&r.id, InterruptLevel::Soft, None).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Stopped);
    assert_eq!(c.calls("turn/interrupt")[0]["threadId"], THREAD);
    assert!(c.a.is_running(&r.id), "soft interrupt ended the child");
}

#[test]
fn usage_limit_pauses_with_reason() {
    let c = C::new();
    let r = c.start("hit the limit", StartArgs::default());
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Paused);
    let limit = r.limit.expect("limit on the record");
    assert_eq!(limit.scope, "five_hour");
    assert_eq!(limit.info.as_ref().unwrap()["reason"], "usage_limit");
    assert!(r.resume_at.is_some());
}

#[test]
fn stop_then_send_resumes_the_thread() {
    let c = C::new();
    let r = c.start("count to 300", StartArgs::default());
    assert!(until(|| !c.calls("turn/start").is_empty(), 10.0));
    c.eng.stop(&r.id, None).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Stopped);
    assert!(until(|| !c.a.is_running(&r.id), 5.0));
    c.eng
        .send(&r.id, "Reply with OK", SendArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    let resume = &c.calls("thread/resume")[0];
    assert_eq!(resume["threadId"], THREAD);
}

#[test]
fn steer_folds_into_the_running_turn() {
    let c = C::new();
    let r = c.start("count to 300", StartArgs::default());
    assert!(until(|| !c.calls("turn/start").is_empty(), 10.0));
    let args = SendArgs {
        mode: Some(SendMode::Steer),
        ..SendArgs::default()
    };
    assert!(until(
        || c.eng.send(&r.id, "faster", args.clone()).is_ok(),
        5.0
    ));
    assert!(until(|| !c.calls("turn/steer").is_empty(), 5.0));
    let steer = &c.calls("turn/steer")[0];
    assert_eq!(
        steer["expectedTurnId"],
        "01a22f66-3a1a-7b02-b7f3-b48d279016ff"
    );
    assert_eq!(steer["input"][0]["text"], "faster");
    c.eng.stop(&r.id, None).unwrap();
    c.wait(&r.id);
}

#[test]
fn sessions_list_rollouts_from_outside() {
    let c = C::new();
    let all = awaito_engine::Sessions::sessions(c.a.as_ref(), None);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].session, "01a22f64-bfa9-7941-a4a7-a9bce18c161c");
    assert_eq!(all[0].running, None);
    let none = awaito_engine::Sessions::sessions(c.a.as_ref(), Some("/nowhere"));
    assert!(none.is_empty());
}

#[test]
fn thinking_arrives_between_the_tool_events() {
    let c = C::new();
    let r = c.wait(
        &c.start("Think about it, then run echo ok.", StartArgs::default())
            .id,
    );
    let evs = c.events(&r.id);
    let seen: Vec<&str> = evs
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .filter(|k| ["thinking", "tool", "tool_result"].contains(k))
        .collect();
    assert_eq!(seen, ["thinking", "tool", "tool_result", "thinking"]);
    let th = evs.iter().find(|e| e["kind"] == "thinking").unwrap();
    assert!(!th["text"].as_str().unwrap().is_empty());
    assert!(th["seq"].is_u64() && th["ts"].is_string(), "{th}");
}

/// One real thinking turn through `codex app-server` with the default reasoning summaries: at least
/// one `thinking` event with text. Run with
/// `AWAITO_LIVE_CODEX=1 cargo test --test codex live_thinking -- --ignored`.
#[test]
#[ignore]
fn test_live_thinking() {
    if std::env::var("AWAITO_LIVE_CODEX").as_deref() != Ok("1") {
        eprintln!("set AWAITO_LIVE_CODEX=1 to run");
        return;
    }
    let b = Base::new();
    let bin = std::env::var("AWAITO_CODEX").unwrap_or_else(|_| "codex".into());
    let a = Arc::new(CodexAdapter::new(CodexConfig {
        bin: bin.into(),
        ..CodexConfig::default()
    }));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a], EngineConfig::default()).unwrap();
    let r = eng
        .start(
            "codex",
            &b.proj,
            "Think carefully, step by step, about which of 391, 437, 493, 527 and 551 are prime, \
             and how many distinct prime factors their product has. Reply with just the primes.",
            StartArgs::default().access(Access::Full).effort("medium"),
        )
        .unwrap();
    assert!(eng.wait(&r.id, 240.0), "turn did not end");
    let evs = b.store.events(&r.id, None, None).unwrap();
    let kinds: Vec<&str> = evs.iter().filter_map(|e| e["kind"].as_str()).collect();
    eprintln!("kinds: {kinds:?}");
    for e in evs.iter().filter(|e| e["kind"] == "thinking") {
        eprintln!("thinking: {}", e["text"]);
    }
    assert!(kinds.contains(&"thinking"), "{evs:?}");
    eng.shutdown();
    a.shutdown();
}
