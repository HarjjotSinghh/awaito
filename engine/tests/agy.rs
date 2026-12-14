//! The Antigravity adapter against the fake `agy acp` (src/bin/fake_agy.rs), which replays the
//! recorded 1.5.28 turns in tests/fixtures/agy/1.5.28. No live agy call.
mod common;

use std::path::PathBuf;
use std::sync::Arc;

use awaito_engine::{
    Access, Adapter, AgyAdapter, AgyConfig, Answer, Decision, Engine, EngineConfig, InterruptLevel,
    Record, SendArgs, Source, StartArgs, Status, check_caps,
};
use common::{Base, until};
use serde_json::Value;

const SESSION: &str = "d8e62d28-9b52-45f5-acfd-ec168d01e808";

struct C {
    b: Base,
    a: Arc<AgyAdapter>,
    eng: Engine,
    log: PathBuf,
}

impl C {
    fn new() -> C {
        Self::with_provider(false)
    }
    fn with_provider(opencode: bool) -> C {
        let b = Base::new();
        let log = b.root.path().join("fake-agy.log");
        let cfg = AgyConfig {
            bin: env!("CARGO_BIN_EXE_fake_agy").into(),
            env: vec![("FAKE_AGY_LOG".into(), log.to_string_lossy().into_owned())],
            stop_grace: 1.0,
            ..AgyConfig::default()
        };
        let a = Arc::new(if opencode {
            awaito_engine::AcpAdapter::opencode(cfg)
        } else {
            AgyAdapter::new(cfg)
        });
        let config = EngineConfig {
            stop_grace: 2.0,
            ..EngineConfig::default()
        };
        let dyn_a: Arc<dyn Adapter> = a.clone();
        let eng = Engine::with_config(b.store.clone(), vec![dyn_a], config).unwrap();
        C { b, a, eng, log }
    }

    fn start(&self, prompt: &str, args: StartArgs) -> Record {
        self.eng
            .start(self.a.name(), &self.b.proj, prompt, args)
            .unwrap()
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
fn stores_late_task_inputs_and_native_plan_updates() {
    let c = C::new();
    let r = c.wait(&c.start("show task progress", StartArgs::default()).id);
    let events = c.events(&r.id);
    let plans: Vec<_> = events.iter().filter(|e| e["kind"] == "plan").collect();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0]["toolId"], "tasks");
    assert_eq!(plans[0]["tasks"][0]["text"], "Verify");
    assert_eq!(plans[0]["tasks"][0]["status"], "running");
    assert_eq!(plans[1]["tasks"][0]["status"], "completed");
    assert!(plans[0]["seq"].as_u64().unwrap() < plans[1]["seq"].as_u64().unwrap());
    assert!(events.iter().any(|e| e["kind"] == "tool_result" && e["id"] == "tasks"));
}

#[test]
fn capabilities_pass_check_caps() {
    let c = C::new();
    let dyn_a: &dyn Adapter = c.a.as_ref();
    let caps = check_caps(&c.a.capabilities(), Some(dyn_a)).unwrap();
    assert!(!caps.preset_session);
    assert!(caps.thinking);
    // no native fork: a transcript fork needs no forker
    assert!(c.a.forker().is_none());
    assert_eq!(caps.fork, awaito_engine::ForkMode::Transcript);
    assert!(c.eng.agents().iter().any(|a| a.name == "agy"));
    let av = c.a.available().unwrap();
    assert!(av.ok);
    assert_eq!(av.version, "1.5.28");
    let models = c.a.models();
    assert_eq!(models[0]["id"], "gemini-4-neon");
    assert_eq!(models[0]["efforts"], serde_json::json!(["low", "high"]));
}

#[test]
fn first_turn_opens_a_session_sets_model_and_finishes() {
    let c = C::new();
    let r = c.start(
        "Reply with ok only.",
        StartArgs::default()
            .model("claude-sonnet-5-5")
            .effort("low"),
    );
    let r = c.wait(&r.id);
    assert_eq!(r.agent, "agy");
    assert_eq!(r.status, Status::Idle, "{:?}", c.events(&r.id));
    assert_eq!(r.session.as_deref(), Some(SESSION));
    assert_eq!(r.last_agent, "ok");
    assert_eq!(c.calls("argv")[0][0], "acp");
    assert_eq!(c.calls("session/new").len(), 1);
    let sets = c.calls("session/set_config_option");
    assert_eq!(sets[0]["configId"], "model");
    assert_eq!(sets[0]["value"], "claude-sonnet-5-5");
    assert_eq!(sets[1]["configId"], "thought_level");
    assert_eq!(sets[1]["value"], "low");
    assert_eq!(
        sets.len(),
        2,
        "supervised is agy's default mode: no mode call"
    );
    let prompt = &c.calls("session/prompt")[0];
    assert_eq!(prompt["sessionId"], SESSION);
    assert_eq!(prompt["prompt"][0]["text"], "Reply with ok only.");
    // the same child takes the next turn, with no config call when nothing changed
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    assert_eq!(c.calls("session/new").len(), 1);
    assert_eq!(c.calls("session/prompt").len(), 2);
    assert_eq!(c.calls("session/set_config_option").len(), 2);
    // a change of access within agy's modes is a mode call on the same child
    c.eng
        .send(&r.id, "go", SendArgs::default().access(Access::AcceptEdits))
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    let sets = c.calls("session/set_config_option");
    assert_eq!(sets[2]["configId"], "mode");
    assert_eq!(sets[2]["value"], "accept-edits");
    assert_eq!(c.calls("argv").len(), 1);
    // full access needs a child started with --dangerously-skip-permissions, on the same session
    c.eng
        .send(&r.id, "go wide", SendArgs::default().access(Access::Full))
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    let argv = c.calls("argv");
    assert_eq!(argv.len(), 2);
    assert_eq!(argv[1][1], "--dangerously-skip-permissions");
    assert_eq!(c.calls("session/resume")[0]["sessionId"], SESSION);
}

#[test]
fn folded_effort_survives_cold_resume() {
    let c = C::new();
    let model = "claude-sonnet-5-5-low";
    let r = c.start("Reply with ok only.", StartArgs::default().model(model));
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    assert_eq!(r.model.as_deref(), Some(model));
    c.a.shutdown();
    assert!(until(|| !c.a.is_running(&r.id), 10.0));
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    assert_eq!(r.model.as_deref(), Some(model));
    assert_eq!(c.calls("session/resume")[0]["sessionId"], SESSION);
    let sets = c.calls("session/set_config_option");
    assert_eq!(sets.len(), 4);
    for pair in sets.chunks_exact(2) {
        assert_eq!(pair[0]["configId"], "model");
        assert_eq!(pair[0]["value"], "claude-sonnet-5-5");
        assert_eq!(pair[1]["configId"], "thought_level");
        assert_eq!(pair[1]["value"], "low");
    }
}

#[test]
fn approval_waits_for_the_user_and_is_answered() {
    let c = C::new();
    let r = c.start("Please approve echo hi > probe.txt", StartArgs::default());
    assert!(
        until(|| c.get(&r.id).status == Status::Waiting, 10.0),
        "no request: {:?}",
        c.events(&r.id)
    );
    let rec = c.get(&r.id);
    let req = &rec.requests[0];
    assert_eq!(req.summary, "Run: echo hi > probe.txt");
    let rid = req.id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle, "{:?}", c.events(&r.id));
    assert_eq!(r.last_agent, "done");
    let answers = c.calls("answer");
    assert_eq!(answers[0]["result"]["outcome"]["outcome"], "selected");
    assert_eq!(answers[0]["result"]["outcome"]["optionId"], "allow");
}

#[test]
fn soft_interrupt_cancels_and_keeps_the_child() {
    let c = C::new();
    let r = c.start("sleep 30 then count", StartArgs::default());
    assert!(until(|| c.get(&r.id).status == Status::Waiting, 10.0));
    let rid = c.get(&r.id).requests[0].id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    assert!(until(|| !c.calls("answer").is_empty(), 5.0));
    c.eng.interrupt(&r.id, InterruptLevel::Soft, None).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Stopped, "{:?}", c.events(&r.id));
    assert_eq!(c.calls("session/cancel")[0]["sessionId"], SESSION);
    assert!(c.a.is_running(&r.id), "soft interrupt ended the child");
    assert!(
        c.events(&r.id)
            .iter()
            .any(|e| e["kind"] == "tool_result" && e["error"] == true)
    );
}

#[test]
fn usage_limit_error_carries_its_kind() {
    let c = C::new();
    let r = c.start("hit the limit", StartArgs::default());
    let r = c.wait(&r.id);
    assert_ne!(r.status, Status::Idle);
    let evs = c.events(&r.id);
    assert!(
        evs.iter()
            .any(|e| e["kind"] == "limit" && e["source"] == "text"),
        "{evs:?}"
    );
    let fin = evs.iter().rev().find(|e| e["kind"] == "finished").unwrap();
    assert_eq!(fin["errorInfo"]["kind"], "usage_limit");
}

#[test]
fn stop_then_send_resumes_the_session() {
    let c = C::new();
    let r = c.start("count to 300", StartArgs::default());
    assert!(until(|| !c.calls("session/prompt").is_empty(), 10.0));
    c.eng.stop(&r.id, None).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Stopped);
    assert!(until(|| !c.a.is_running(&r.id), 5.0));
    c.eng
        .send(&r.id, "Reply with ok", SendArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle, "{:?}", c.events(&r.id));
    assert_eq!(c.calls("session/resume")[0]["sessionId"], SESSION);
    assert_eq!(c.calls("session/new").len(), 1);
}

/// One real turn through `agy acp`, then a cold resume in a new child. Costs two small model calls.
/// Run with `AWAITO_LIVE_AGY=1 cargo test --test agy -- --ignored` (agy from `AWAITO_AGY` or PATH).
#[test]
#[ignore]
fn test_live_agy() {
    if std::env::var("AWAITO_LIVE_AGY").as_deref() != Ok("1") {
        eprintln!("set AWAITO_LIVE_AGY=1 to run");
        return;
    }
    let b = Base::new();
    let bin = std::env::var("AWAITO_AGY").unwrap_or_else(|_| "agy".into());
    let a = Arc::new(AgyAdapter::new(AgyConfig {
        bin: bin.into(),
        stop_grace: 3.0,
        ..AgyConfig::default()
    }));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a], EngineConfig::default()).unwrap();
    let r = eng
        .start(
            "agy",
            &b.proj,
            "Reply with the single word ok and nothing else.",
            StartArgs::default().model("gemini-4-neon").effort("low"),
        )
        .unwrap();
    assert!(eng.wait(&r.id, 180.0), "first turn did not end");
    let rec = b.store.get(&r.id).unwrap().unwrap();
    let evs = b.store.events(&r.id, None, None).unwrap();
    assert_eq!(rec.status, Status::Idle, "{evs:?}");
    assert!(rec.session.is_some());
    assert!(
        rec.last_agent.to_lowercase().contains("ok"),
        "{}",
        rec.last_agent
    );
    eprintln!(
        "turn 1: session {:?}, reply {:?}",
        rec.session, rec.last_agent
    );
    // an idle thread keeps its child: end it, so the next message reopens the session cold
    a.shutdown();
    assert!(until(|| !a.is_running(&r.id), 10.0), "child did not exit");
    eng.send(
        &r.id,
        "What single word did you reply with last time? Answer with that word only.",
        SendArgs::default(),
    )
    .unwrap();
    assert!(eng.wait(&r.id, 180.0), "resumed turn did not end");
    let rec2 = b.store.get(&r.id).unwrap().unwrap();
    let evs = b.store.events(&r.id, None, None).unwrap();
    assert_eq!(rec2.status, Status::Idle, "{evs:?}");
    assert_eq!(rec2.session, rec.session, "resume kept the session");
    eprintln!("turn 2 (cold resume): reply {:?}", rec2.last_agent);
    a.shutdown();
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

/// One real thinking turn through `agy acp`: at least one `thinking` event with text. Run with
/// `AWAITO_LIVE_AGY=1 cargo test --test agy live_thinking -- --ignored`.
#[test]
#[ignore]
fn test_live_thinking() {
    if std::env::var("AWAITO_LIVE_AGY").as_deref() != Ok("1") {
        eprintln!("set AWAITO_LIVE_AGY=1 to run");
        return;
    }
    let b = Base::new();
    let bin = std::env::var("AWAITO_AGY").unwrap_or_else(|_| "agy".into());
    let a = Arc::new(AgyAdapter::new(AgyConfig {
        bin: bin.into(),
        stop_grace: 3.0,
        ..AgyConfig::default()
    }));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a], EngineConfig::default()).unwrap();
    let r = eng
        .start(
            "agy",
            &b.proj,
            "Think step by step about which of 391, 437 and 493 are prime, then reply with just \
             the primes.",
            StartArgs::default().access(awaito_engine::Access::Full),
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
    a.shutdown();
}

/// One real agy turn: `View.partial` shows the chunks before their final event lands. Run with
/// `AWAITO_LIVE_AGY=1 cargo test --test agy live_partial -- --ignored`.
#[test]
#[ignore]
fn test_live_partial() {
    if std::env::var("AWAITO_LIVE_AGY").as_deref() != Ok("1") {
        eprintln!("set AWAITO_LIVE_AGY=1 to run");
        return;
    }
    let b = Base::new();
    let bin = std::env::var("AWAITO_AGY").unwrap_or_else(|_| "agy".into());
    let a = Arc::new(AgyAdapter::new(AgyConfig {
        bin: bin.into(),
        stop_grace: 3.0,
        ..AgyConfig::default()
    }));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a], EngineConfig::default()).unwrap();
    let r = eng
        .start(
            "agy",
            &b.proj,
            "Write four short sentences about rivers. Do not run any commands.",
            StartArgs::default().access(Access::Full),
        )
        .unwrap();
    let count = |k: &str| {
        b.store
            .events(&r.id, None, None)
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == k)
            .count()
    };
    let mut first: Option<(String, String, usize)> = None;
    let start = std::time::Instant::now();
    while !eng.wait(&r.id, 0.02) {
        assert!(start.elapsed().as_secs() < 240, "turn did not end");
        let v = serde_json::to_value(eng.view(&r.id).unwrap()).unwrap();
        if first.is_none()
            && let Some(t) = v["partial"]["text"].as_str()
        {
            let kind = v["partial"]["kind"].as_str().unwrap_or("").to_string();
            first = Some((kind.clone(), t.to_string(), count(&kind)));
        }
    }
    eprintln!("first partial: {first:?}");
    let (_, _, finals_then) = first.expect("a partial showed mid-turn");
    assert_eq!(finals_then, 0, "the partial came before its final event");
    assert!(count("text") >= 1);
    a.shutdown();
}

#[test]
fn opencode_denies_then_reopens_without_replaying_history() {
    let c = C::with_provider(true);
    let caps = c.a.capabilities();
    check_caps(&caps, Some(c.a.as_ref())).unwrap();
    assert_eq!(caps["access"], serde_json::json!(["supervised"]));
    assert!(
        c.eng
            .start(
                "opencode",
                &c.b.proj,
                "no",
                StartArgs::default().access(Access::Full)
            )
            .is_err()
    );
    assert!(c.fake_log().is_empty());
    let r = c.start("approve", StartArgs::default().model("local/model-high"));
    assert!(
        until(|| c.get(&r.id).status == Status::Waiting, 8.0),
        "{:?}",
        c.events(&r.id)
    );
    let req = &c.get(&r.id).requests[0];
    c.eng
        .respond(
            &r.id,
            &req.id,
            &Answer::new(Decision::Decline),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(
        c.calls("answer")[0]["result"]["outcome"]["optionId"],
        "deny"
    );
    assert_eq!(c.calls("argv")[0], serde_json::json!(["acp", "--pure", "--print-logs", "--log-level", "ERROR"]));
    assert_eq!(c.calls("session/set_config_option").len(), 1);
    assert_eq!(
        c.calls("session/set_config_option")[0]["value"],
        "local/model-high"
    );
    assert_eq!(r.agent, "opencode");
    assert!(c.events(&r.id).iter().any(|e| e["provider"] == "opencode"));
    c.a.shutdown();
    assert!(!c.a.is_running(&r.id));
    c.eng.send(&r.id, "reply ok", SendArgs::default()).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.last_agent, "ok");
    assert_eq!(r.session.as_deref(), Some(SESSION));
    assert_eq!(c.calls("session/load")[0]["sessionId"], SESSION);
    assert_eq!(c.calls("session/new").len(), 1);
    assert!(!format!("{:?}", c.events(&r.id)).contains("old history"));
    c.a.shutdown();
}

#[test]
fn opencode_approval_and_cancel() {
    let c = C::with_provider(true);
    let r = c.start("sleep 30", StartArgs::default());
    assert!(until(|| c.get(&r.id).status == Status::Waiting, 8.0));
    let rid = c.get(&r.id).requests[0].id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    assert!(until(|| !c.calls("answer").is_empty(), 5.0));
    assert_eq!(
        c.calls("answer")[0]["result"]["outcome"]["optionId"],
        "allow"
    );
    c.eng.interrupt(&r.id, InterruptLevel::Soft, None).unwrap();
    assert_eq!(c.wait(&r.id).status, Status::Stopped);
    assert_eq!(c.calls("session/cancel")[0]["sessionId"], SESSION);
    assert!(c.events(&r.id).iter().any(|e| e["kind"] == "tool_result"));
    c.a.shutdown();
    assert!(!c.a.is_running(&r.id));
}
