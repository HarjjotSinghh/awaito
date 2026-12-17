//! The Claude Code adapter against the fake claude binary (src/bin/fake_claude.rs): every recorded
//! wire fixture in tests/fixtures/claude/2.1.323 is replayed through the engine, and the fake checks
//! that what the adapter writes has the recorded shape. Plus resume, expiry and a live smoke test
//! (`AWAITO_LIVE_CLAUDE=1 cargo test --test claude -- --ignored`).
mod common;

use std::path::PathBuf;
use std::sync::Arc;

use awaito_engine::{
    Access, Adapter, Answer, AskTool, ClaudeAdapter, ClaudeConfig, Decision, Engine, EngineConfig,
    Record, RequestType, SendArgs, SendMode, Source, StartArgs, Status,
};
use common::{Base, until};
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/claude/2.1.323");

struct C {
    b: Base,
    a: Arc<ClaudeAdapter>,
    eng: Engine,
    log: PathBuf,
}

impl C {
    /// Replay `fixture` (None: script mode only).
    fn new(fixture: Option<&str>, idle_exit: Option<f64>) -> C {
        C::with_env(fixture, idle_exit, &[])
    }

    fn with_env(fixture: Option<&str>, idle_exit: Option<f64>, extra: &[(&str, &str)]) -> C {
        C::build(fixture, idle_exit, extra, |_| {})
    }

    fn build(
        fixture: Option<&str>,
        idle_exit: Option<f64>,
        extra: &[(&str, &str)],
        tweak: impl FnOnce(&mut ClaudeConfig),
    ) -> C {
        let b = Base::new();
        let log = b.root.path().join("fake-claude.log");
        let mut env = vec![
            ("CLAUDE_CONFIG_DIR".to_string(), b.root_str()),
            (
                "FAKE_CLAUDE_LOG".to_string(),
                log.to_string_lossy().into_owned(),
            ),
        ];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        if let Some(f) = fixture {
            env.push((
                "FAKE_CLAUDE_FIXTURE".into(),
                format!("{FIXTURES}/{f}.jsonl"),
            ));
        }
        let mut cfg = ClaudeConfig {
            bin: env!("CARGO_BIN_EXE_fake_claude").into(),
            env,
            stop_grace: 1.0,
            idle_exit,
            ..ClaudeConfig::default()
        };
        tweak(&mut cfg);
        let a = Arc::new(ClaudeAdapter::new(cfg));
        let config = EngineConfig {
            stop_grace: 2.0,
            ..EngineConfig::default()
        };
        let dyn_a: Arc<dyn Adapter> = a.clone();
        let eng = Engine::with_config(b.store.clone(), vec![dyn_a], config).unwrap();
        C { b, a, eng, log }
    }

    fn start(&self, prompt: &str) -> Record {
        self.eng
            .start("claude", &self.b.proj, prompt, StartArgs::default())
            .unwrap()
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn events(&self, tid: &str) -> Vec<Value> {
        self.b.store.events(tid, None, None).unwrap()
    }

    fn kinds(&self, tid: &str) -> Vec<String> {
        self.events(tid)
            .iter()
            .map(|e| e["kind"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn fake_log(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The fake replayed every fixture row and every "out" row matched.
    fn assert_replayed(&self) {
        let log = self.fake_log();
        let bad: Vec<&Value> = log.iter().filter(|e| e["what"] == "mismatch").collect();
        assert!(bad.is_empty(), "fixture mismatch: {bad:?}");
        assert!(
            log.iter().any(|e| e["what"] == "replay_ok"),
            "fixture not replayed to the end: {log:?}"
        );
    }

    fn argvs(&self) -> Vec<Vec<String>> {
        self.fake_log()
            .iter()
            .filter(|e| e["what"] == "argv")
            .map(|e| serde_json::from_value(e["v"].clone()).unwrap_or_default())
            .collect()
    }

    fn wait(&self, tid: &str) -> Record {
        assert!(self.eng.wait(tid, 30.0), "turn did not end");
        self.get(tid)
    }

    fn waiting(&self, tid: &str) -> Record {
        assert!(
            until(|| self.get(tid).status == Status::Waiting, 10.0),
            "no request arrived: {:?}",
            self.kinds(tid)
        );
        self.get(tid)
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn arg_after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    let i = argv.iter().position(|a| a == flag)?;
    argv.get(i + 1).map(String::as_str)
}

#[test]
fn test_fixture_handshake() {
    let c = C::new(Some("handshake"), None);
    let r = c.start("Reply with exactly PONG.");
    let preset = r.session.clone().expect("preset session id");
    let r = c.wait(&r.id);
    c.assert_replayed();
    assert_eq!(
        (r.status, r.turns, r.last_agent.as_str()),
        (Status::Idle, 1, "PONG")
    );
    assert_eq!(r.session.as_deref(), Some(preset.as_str()));
    assert!(close(r.cost_usd, 0.001964));
    assert_eq!(r.agent_version, "claude-code 2.1.323");
    assert!(
        r.session_file
            .ends_with(&format!("/projects/{}/{preset}.jsonl", slug(&c.b.proj)))
    );
    assert!(r.limit.is_none(), "an allowed rate limit is not a limit");
    // the command line: one stream-json process on the stdio permission channel
    let argv = &c.argvs()[0];
    for flag in [
        "-p",
        "--verbose",
        "--permission-prompt-tool",
        "--input-format",
    ] {
        assert!(argv.iter().any(|a| a == flag), "{flag} missing in {argv:?}");
    }
    assert_eq!(arg_after(argv, "--permission-prompt-tool"), Some("stdio"));
    assert_eq!(arg_after(argv, "--permission-mode"), Some("default"));
    assert_eq!(arg_after(argv, "--session-id"), Some(preset.as_str()));
    assert!(!argv.iter().any(|a| a == "--strict-mcp-config"));
    // the initialize reply carries an email; it must never reach the store
    for e in std::fs::read_dir(c.b.store_root()).unwrap() {
        let body = std::fs::read_to_string(e.unwrap().path()).unwrap_or_default();
        assert!(!body.contains("user@example.com"));
    }
}

fn slug(p: &str) -> String {
    awaito_engine::store::realpath(p)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[test]
fn test_fixture_permission_allow() {
    let c = C::new(Some("permission_allow"), None);
    let r = c.start(
        "Use the Write tool to create the file allow.txt containing the word ok. Then reply DONE.",
    );
    let w = c.waiting(&r.id);
    let req = &w.requests[0];
    assert_eq!(req.kind, RequestType::Permission);
    assert_eq!(req.payload["tool"], "Write");
    assert_eq!(req.id, "9d427b4f-105f-4bbf-bdcb-49b0903df803"); // claude's id, unchanged
    assert!(c.kinds(&r.id).iter().any(|k| k == "tool"));
    c.eng
        .respond(
            &r.id,
            &req.id,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    c.assert_replayed();
    assert_eq!((r.status, r.last_agent.as_str()), (Status::Idle, "DONE"));
    assert!(r.requests.is_empty());
    // the tool's output reaches the log, so the UI can show it under the step
    let evs = c.events(&r.id);
    let res = evs
        .iter()
        .find(|e| e["kind"] == "tool_result")
        .expect("a tool_result event");
    assert_eq!(res["error"], false);
    assert!(
        res["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("File created successfully"))
    );
    let tool = evs.iter().find(|e| e["kind"] == "tool").unwrap();
    assert_eq!(tool["id"], res["id"]);
}

#[test]
fn test_fixture_permission_deny() {
    let c = C::new(Some("permission_deny"), None);
    let r = c.start("Use the Write tool to create the file deny.txt containing the word no.");
    let w = c.waiting(&r.id);
    let rid = w.requests[0].id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::Decline),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    c.assert_replayed();
    assert_eq!((r.status, r.last_agent.as_str()), (Status::Idle, "REFUSED"));
}

#[test]
fn test_fixture_question() {
    let c = C::new(Some("question"), None);
    let r = c.start("Use the AskUserQuestion tool once to ask me whether to use tabs or spaces.");
    let w = c.waiting(&r.id);
    let req = &w.requests[0];
    assert_eq!(req.kind, RequestType::Question);
    assert_eq!(req.summary, "Tabs or spaces for indentation?");
    let ids: Vec<&str> = req
        .options
        .iter()
        .filter_map(|o| o["id"].as_str())
        .collect();
    assert_eq!(ids, ["Tabs", "Spaces"]);
    c.eng
        .respond(
            &r.id,
            &req.id,
            &Answer::option("Spaces"),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    c.assert_replayed(); // the fake checked updatedInput.answers keyed by the question text
    assert_eq!((r.status, r.last_agent.as_str()), (Status::Idle, "Spaces"));
}

#[test]
fn test_fixture_interrupt_pending() {
    let c = C::new(Some("interrupt_pending"), None);
    let r = c.start("Use the Write tool to create the file wait.txt containing the word wait.");
    let w = c.waiting(&r.id);
    let rid = w.requests[0].id.clone();
    c.eng
        .interrupt(&r.id, awaito_engine::InterruptLevel::Soft, None)
        .unwrap();
    let r = c.wait(&r.id);
    c.assert_replayed();
    assert_eq!(r.status, Status::Stopped);
    assert!(r.requests.is_empty());
    let evs = c.events(&r.id);
    assert!(
        evs.iter()
            .any(|e| e["kind"] == "request_closed" && e["state"] == "cancelled")
    );
    let fin = evs.iter().rfind(|e| e["kind"] == "finished").unwrap();
    assert_eq!(fin["stop_reason"], "interrupted");
    // claude has moved on: a late answer is refused and never written
    let late = c.eng.respond(
        &r.id,
        &rid,
        &Answer::new(Decision::Accept),
        Source::Human,
        None,
    );
    assert!(late.is_err());
    assert!(
        !c.a.responder()
            .unwrap()
            .respond(&r.id, &rid, &Answer::new(Decision::Accept))
            .unwrap()
    );
}

#[test]
fn test_fixture_interrupt_running() {
    let c = C::new(Some("interrupt_running"), None);
    let r = c.start("Use the Bash tool to run exactly: ping -c 30 127.0.0.1 . Then reply DONE.");
    let w = c.waiting(&r.id);
    c.eng
        .respond(
            &r.id,
            &w.requests[0].id,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    assert_eq!(c.get(&r.id).status, Status::Running);
    c.eng
        .interrupt(&r.id, awaito_engine::InterruptLevel::Soft, None)
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Stopped);
    assert!(c.a.is_running(&r.id), "a soft interrupt keeps the process");
    c.eng
        .send(&r.id, "Reply with exactly AFTER.", SendArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    c.assert_replayed();
    assert_eq!(
        (r.status, r.turns, r.last_agent.as_str()),
        (Status::Idle, 2, "AFTER")
    );
    assert!(close(r.cost_usd, 0.002438));
    assert_eq!(c.argvs().len(), 1, "no respawn after a soft interrupt");
}

#[test]
fn test_fixture_two_turns_steer() {
    let c = C::new(Some("two_turns_steer"), None);
    let r = c.start("Reply with exactly ONE.");
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Idle);
    c.eng
        .send(
            &r.id,
            "Use the Bash tool to run exactly: sleep 15 . Then reply TWO.",
            SendArgs::default(),
        )
        .unwrap();
    assert!(until(
        || c.kinds(&r.id).iter().filter(|k| *k == "tool").count() == 1,
        10.0
    ));
    let steer = SendArgs::default().mode(SendMode::Steer);
    c.eng
        .send(&r.id, "Also add the word EXTRA to your final reply.", steer)
        .unwrap();
    let r = c.wait(&r.id);
    c.assert_replayed();
    assert_eq!(
        (r.status, r.turns, r.last_agent.as_str()),
        (Status::Idle, 2, "TWO EXTRA")
    );
    let ends = c.kinds(&r.id).iter().filter(|k| *k == "finished").count();
    assert_eq!(ends, 2, "the steer joined the running turn");
    assert!(
        c.events(&r.id)
            .iter()
            .any(|e| e["kind"] == "user" && e["mode"] == "steer")
    );
}

#[test]
fn test_resume_after_the_process_exits() {
    let c = C::new(None, Some(0.2));
    let r = c.start("hello");
    let r = c.wait(&r.id);
    assert!(
        until(|| !c.a.is_running(&r.id), 10.0),
        "idle child did not exit"
    );
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!(
        (r2.status, r2.turns, r2.last_agent.as_str()),
        (Status::Idle, 2, "echo: again")
    );
    assert_eq!(r2.session, r.session);
    let argvs = c.argvs();
    assert_eq!(argvs.len(), 2);
    assert_eq!(arg_after(&argvs[1], "--resume"), r.session.as_deref());
    assert!(arg_after(&argvs[1], "--session-id").is_none());
}

/// The stdin lines the fake got, in order: `user:<text>` or `<control subtype>:<model or effort>`.
fn wire(c: &C) -> Vec<String> {
    c.fake_log()
        .iter()
        .filter(|e| e["what"] == "got")
        .filter_map(|e| {
            let v = &e["v"];
            match v["type"].as_str()? {
                "user" => Some(format!("user:{}", v["message"]["content"].as_str()?)),
                "control_request" => {
                    let r = &v["request"];
                    let val = r["model"]
                        .as_str()
                        .or_else(|| r["settings"]["effortLevel"].as_str())
                        .or_else(|| r["mode"].as_str())
                        .unwrap_or("");
                    Some(format!("{}:{val}", r["subtype"].as_str()?))
                }
                _ => None,
            }
        })
        .collect()
}

/// Start a thread on opus and let its first turn end; the child stays up.
fn on_opus(c: &C) -> Record {
    let args = StartArgs {
        model: Some("opus".into()),
        ..StartArgs::default()
    };
    let r = c.eng.start("claude", &c.b.proj, "hello", args).unwrap();
    let r = c.wait(&r.id);
    assert!(
        c.a.is_running(&r.id),
        "the idle child stays up with no idle exit"
    );
    r
}

/// DECK model switch, like `/model` and `/effort` in the CLI: a send that picks another model or
/// effort switches the live child in place with `set_model` and `apply_flag_settings`, then sends
/// the user line. No new child.
#[test]
fn test_model_change_switches_the_live_child() {
    let c = C::new(None, None);
    let r = on_opus(&c);
    let args = SendArgs::default().model("sonnet").effort("high");
    let sent = c.eng.send(&r.id, "again", args).unwrap();
    assert_eq!(sent.effort.as_deref(), Some("high"));
    let r2 = c.wait(&r.id);
    assert_eq!(
        (r2.status, r2.turns, r2.last_agent.as_str()),
        (Status::Idle, 2, "echo: again")
    );
    assert_eq!(c.argvs().len(), 1, "the same child takes the turn");
    assert_eq!(
        wire(&c)[2..],
        ["set_model:sonnet", "apply_flag_settings:high", "user:again"],
        "the switch goes before the user line"
    );
    assert_eq!(
        r2.model.as_deref(),
        Some("claude-sonnet-fake"),
        "system/init names the new model"
    );
    assert_eq!(r2.effort.as_deref(), Some("high"));
    assert!(!c.kinds(&r.id).iter().any(|k| k == "error"));
    let user = c
        .events(&r.id)
        .into_iter()
        .rfind(|e| e["kind"] == "user")
        .unwrap();
    assert_eq!(
        (user["model"].as_str(), user["effort"].as_str()),
        (Some("sonnet"), Some("high"))
    );
    // the same picks again: nothing to switch
    c.eng
        .send(&r.id, "third", SendArgs::default().effort("high"))
        .unwrap();
    assert_eq!(c.wait(&r.id).turns, 3);
    assert_eq!(c.argvs().len(), 1);
    assert_eq!(wire(&c).len(), 6, "no second switch: {:?}", wire(&c));
}

/// A reply that moves the thread to another access ceiling (the app's permission chip) switches
/// the live child's permission mode in place with `set_permission_mode`, then sends the user line.
#[test]
fn test_access_change_switches_the_permission_mode() {
    let c = C::new(None, None);
    let r = on_opus(&c);
    assert_eq!(r.access, Access::Supervised);
    let sent = c
        .eng
        .send(&r.id, "again", SendArgs::default().access(Access::Full))
        .unwrap();
    assert_eq!(sent.access, Access::Full);
    let r2 = c.wait(&r.id);
    assert_eq!((r2.turns, r2.last_agent.as_str()), (2, "echo: again"));
    assert_eq!(c.argvs().len(), 1, "the same child takes the turn");
    assert_eq!(
        wire(&c)[2..],
        ["set_permission_mode:bypassPermissions", "user:again"]
    );
    let user = c
        .events(&r.id)
        .into_iter()
        .rfind(|e| e["kind"] == "user")
        .unwrap();
    assert_eq!(user["access"].as_str(), Some("full"));
    // the same access again, or none: nothing to switch
    c.eng
        .send(&r.id, "third", SendArgs::default().access(Access::Full))
        .unwrap();
    c.wait(&r.id);
    c.eng.send(&r.id, "fourth", SendArgs::default()).unwrap();
    assert_eq!(c.wait(&r.id).turns, 4);
    assert_eq!(wire(&c).len(), 6, "no second switch: {:?}", wire(&c));
    // an access the agent cannot enforce is refused before anything is sent
    let e = c
        .eng
        .send(&r.id, "fifth", SendArgs::default().access(Access::Auto))
        .unwrap_err();
    assert!(e.to_string().contains("cannot enforce access"), "{e}");
}

/// A CLI that refuses `set_permission_mode`: the idle child is closed and the session resumes in a
/// new child with the new `--permission-mode`.
#[test]
fn test_refused_access_switch_falls_back_to_a_new_child() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SWITCH", "error")]);
    let r = on_opus(&c);
    c.eng
        .send(
            &r.id,
            "again",
            SendArgs::default().access(Access::AcceptEdits),
        )
        .unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!((r2.turns, r2.last_agent.as_str()), (2, "echo: again"));
    let argvs = c.argvs();
    assert_eq!(argvs.len(), 2, "a new child for the new access");
    assert_eq!(arg_after(&argvs[0], "--permission-mode"), Some("default"));
    assert_eq!(
        arg_after(&argvs[1], "--permission-mode"),
        Some("acceptEdits")
    );
    assert_eq!(arg_after(&argvs[1], "--resume"), r.session.as_deref());
    assert_eq!(c.get(&r.id).access, Access::AcceptEdits);
}

/// A model picked with a steer mid-turn is switched at once: the control requests go before the
/// steer line, so claude's next model call (the steer's) runs on it. The next send needs nothing.
#[test]
fn test_model_picked_mid_turn_switches_at_once() {
    let c = C::new(None, None);
    let r = c.start("sleep:1.5");
    assert!(until(|| c.kinds(&r.id).iter().any(|k| k == "tool"), 10.0));
    let steer = SendArgs::default()
        .mode(SendMode::Steer)
        .model("haiku")
        .effort("low");
    c.eng.send(&r.id, "keep it short", steer).unwrap();
    assert!(until(|| wire(&c).len() == 5, 10.0), "{:?}", wire(&c));
    assert_eq!(
        wire(&c)[2..],
        [
            "set_model:haiku",
            "apply_flag_settings:low",
            "user:keep it short"
        ]
    );
    let r = c.wait(&r.id);
    assert_eq!(
        (r.model.as_deref(), r.effort.as_deref()),
        (Some("haiku"), Some("low"))
    );
    c.eng.send(&r.id, "next", SendArgs::default()).unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!(r2.last_agent, "echo: next");
    assert_eq!(c.argvs().len(), 1, "no new child");
    assert_eq!(r2.model.as_deref(), Some("claude-haiku-fake"));
}

/// A CLI that refuses the switch (an error `control_response`): the idle child is ended cleanly
/// and the session resumes in a new child with the new `--model` and `--effort`.
#[test]
fn test_refused_switch_falls_back_to_a_new_child() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SWITCH", "error")]);
    let r = on_opus(&c);
    let args = SendArgs::default().model("sonnet").effort("high");
    c.eng.send(&r.id, "again", args).unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!((r2.turns, r2.last_agent.as_str()), (2, "echo: again"));
    assert_eq!(r2.session, r.session);
    let argvs = c.argvs();
    assert_eq!(argvs.len(), 2, "a new child for the new model");
    assert_eq!(arg_after(&argvs[0], "--model"), Some("opus"));
    assert_eq!(arg_after(&argvs[1], "--model"), Some("sonnet"));
    assert_eq!(arg_after(&argvs[1], "--effort"), Some("high"));
    assert_eq!(arg_after(&argvs[1], "--resume"), r.session.as_deref());
    let fresh = c
        .fake_log()
        .iter()
        .filter(|e| e["what"] == "got" && e["v"]["type"] == "user")
        .map(|e| (e["pid"].clone(), e["v"]["message"]["content"].clone()))
        .collect::<Vec<_>>();
    assert_ne!(
        fresh[0].0, fresh[1].0,
        "the user line went to the new child"
    );
    assert!(
        !c.kinds(&r.id).iter().any(|k| k == "error"),
        "closing the old child is not a crash"
    );
    assert_eq!(c.get(&r.id).effort.as_deref(), Some("high"));
}

/// A CLI that never answers (one that predates `set_model`): after `control_timeout` the idle
/// child is replaced, as with a refusal.
#[test]
fn test_unanswered_switch_falls_back_to_a_new_child() {
    let c = C::build(None, None, &[("FAKE_CLAUDE_SWITCH", "silent")], |cfg| {
        cfg.control_timeout = 0.3
    });
    let r = on_opus(&c);
    c.eng
        .send(&r.id, "again", SendArgs::default().model("haiku"))
        .unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!(r2.last_agent, "echo: again");
    let argvs = c.argvs();
    assert_eq!(argvs.len(), 2);
    assert_eq!(arg_after(&argvs[1], "--model"), Some("haiku"));
    assert_eq!(arg_after(&argvs[1], "--resume"), r.session.as_deref());
}

/// A refused switch mid-turn leaves the running turn on its model; the next send starts the new
/// child.
#[test]
fn test_refused_switch_mid_turn_applies_from_the_next_child() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SWITCH", "error")]);
    let r = c.start("sleep:1.5");
    assert!(until(|| c.kinds(&r.id).iter().any(|k| k == "tool"), 10.0));
    let steer = SendArgs::default()
        .mode(SendMode::Steer)
        .model("haiku")
        .effort("low");
    c.eng.send(&r.id, "keep it short", steer).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(c.argvs().len(), 1, "the steer joins the running child");
    assert_eq!(
        (r.model.as_deref(), r.effort.as_deref()),
        (Some("haiku"), Some("low")),
        "the record shows the new pick, not the model the old child reports"
    );
    c.eng.send(&r.id, "next", SendArgs::default()).unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!(r2.last_agent, "echo: next");
    let argvs = c.argvs();
    assert_eq!(argvs.len(), 2);
    assert_eq!(arg_after(&argvs[1], "--model"), Some("haiku"));
    assert_eq!(arg_after(&argvs[1], "--effort"), Some("low"));
    assert_eq!(arg_after(&argvs[1], "--resume"), r.session.as_deref());
}

/// A refused switch while background work runs (an ask still open after the turn): the child is
/// not closed under the task. The turn runs on it and the change waits for the next child.
#[test]
fn test_refused_switch_with_background_work_keeps_the_child() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SWITCH", "error")]);
    let r = c.start("bg:0");
    assert!(
        until(|| c.kinds(&r.id).iter().any(|k| k == "finished"), 10.0),
        "turn did not end"
    );
    let w = c.waiting(&r.id);
    assert_eq!(w.requests.len(), 1);
    c.eng
        .send(&r.id, "hello", SendArgs::default().model("sonnet"))
        .unwrap();
    assert!(
        until(|| c.get(&r.id).last_agent == "echo: hello", 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    assert_eq!(c.argvs().len(), 1, "the child with background work stays");
    assert!(!c.fake_log().iter().any(|e| e["what"] == "stream_closed"));
    assert_eq!(c.get(&r.id).model.as_deref(), Some("sonnet"));
}

#[test]
fn test_unknown_effort_is_refused() {
    let c = C::new(None, None);
    let r = c.start("hello");
    let r = c.wait(&r.id);
    let e = c
        .eng
        .send(&r.id, "again", SendArgs::default().effort("turbo"))
        .unwrap_err();
    assert_eq!(e.code, awaito_engine::ErrorCode::BadRequest);
    let e = c
        .eng
        .send(
            &r.id,
            "again",
            SendArgs::default().model("--dangerously-skip-permissions"),
        )
        .unwrap_err();
    assert_eq!(e.code, awaito_engine::ErrorCode::BadRequest);
    assert_eq!(c.get(&r.id).turns, 1);
    assert_eq!(c.argvs().len(), 1);
}

/// thr-ea1cf61f072d, 30 Nov: a turn started background subagents and ended; 900 s later idle exit
/// closed claude's stdin while a subagent still ran, and its Bash asks failed with "Tool permission
/// request failed: AbortError: Stream closed". A background ask after `finished` must surface as a
/// request, keep the channel open until it is answered, and reach claude.
#[test]
fn test_background_ask_after_the_turn_ended_is_answered() {
    let c = C::new(None, Some(0.3));
    let r = c.start("bg:1.0");
    let r = c.wait(&r.id);
    assert_eq!(r.last_agent, "started a background worker");
    let w = c.waiting(&r.id); // idle, then waiting: the subagent asks after the turn ended
    assert_eq!(w.requests.len(), 1, "{:?}", c.kinds(&r.id));
    assert!(
        c.a.is_running(&r.id),
        "idle exit closed stdin under a running background task"
    );
    let rid = w.requests[0].id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    // claude got the answer, the task reported back, and claude ran its own turn
    assert!(
        until(|| c.get(&r.id).last_agent == "background: allow", 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    let done = c.get(&r.id);
    assert_eq!(done.status, Status::Idle);
    assert!(done.requests.is_empty());
    assert!(!c.fake_log().iter().any(|e| e["what"] == "stream_closed"));
    assert!(!c.kinds(&r.id).iter().any(|k| k == "request_stale"));
    // with nothing left running, idle exit still closes the child
    assert!(
        until(|| !c.a.is_running(&r.id), 10.0),
        "idle child did not exit"
    );
}

/// The same thread: a subagent's ask was open when the turn's `result` came. It stayed open, so
/// the thread waits on it instead of marking it stale.
#[test]
fn test_ask_open_at_the_turn_end_stays_open() {
    let c = C::new(None, Some(0.3));
    let r = c.start("bg:0");
    assert!(
        until(|| c.kinds(&r.id).iter().any(|k| k == "finished"), 10.0),
        "turn did not end"
    );
    c.waiting(&r.id);
    // the record catches up with the `finished` event a moment later under load
    assert!(
        until(
            || {
                let g = c.get(&r.id);
                g.turns == 1 && g.requests.len() == 1 && g.background_pending
            },
            10.0
        ),
        "{:?}",
        c.kinds(&r.id)
    );
    let w = c.get(&r.id);
    assert!(!c.kinds(&r.id).iter().any(|k| k == "request_stale"));
    let fin = c
        .events(&r.id)
        .into_iter()
        .find(|e| e["kind"] == "finished")
        .unwrap();
    assert_eq!(fin["open_requests"], serde_json::json!([w.requests[0].id]));
    // a message to a thread that waits only on background work starts the next turn
    let sent = c.eng.send(&r.id, "hello", SendArgs::default()).unwrap();
    assert_eq!(sent.status, Status::Waiting); // still waiting on the subagent's ask
    assert!(
        until(|| c.get(&r.id).last_agent == "echo: hello", 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    let rid = w.requests[0].id.clone();
    c.eng
        .respond(
            &r.id,
            &rid,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap();
    assert!(
        until(
            || {
                let g = c.get(&r.id);
                g.last_agent == "background: allow"
                    && g.status == Status::Idle
                    && !g.background_pending
            },
            10.0
        ),
        "{:?}",
        c.kinds(&r.id)
    );
    let done = c.get(&r.id);
    assert_eq!((done.status, done.requests.len()), (Status::Idle, 0));
    assert!(!done.background_pending);
    assert!(!c.fake_log().iter().any(|e| e["what"] == "stream_closed"));
}

/// 30 Nov: a taken-over thread showed "Done" while its background subagent still read files.
/// The turn ends with the subagent running: the record keeps `background_pending` and the
/// subagent's tool line as its now line, until claude's own turn after the task reports back.
#[test]
fn test_background_work_keeps_the_thread_pending_until_its_own_turn() {
    let c = C::new(None, None);
    let r = c.start("bgwork:1.0:turn");
    let r = c.wait(&r.id);
    assert_eq!(r.last_agent, "visual QA still running");
    assert!(
        until(|| c.get(&r.id).activity.contains("d1280_02.png"), 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    let mid = c.get(&r.id);
    assert_eq!(mid.status, Status::Idle);
    assert!(mid.background_pending, "{:?}", c.kinds(&r.id));
    assert!(c.eng.view(&r.id).unwrap().record.background_pending);
    assert!(
        until(|| c.get(&r.id).last_agent == "background: done", 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    assert!(until(|| !c.get(&r.id).background_pending, 10.0));
    let done = c.get(&r.id);
    assert_eq!(done.status, Status::Idle);
    assert!(done.activity.is_empty(), "{:?}", done.activity);
}

/// A task that ends with no turn after it (completed quietly, failed or killed) still clears the
/// flag, and the thread leaves "working" while claude stays warm.
#[test]
fn test_background_flag_clears_when_the_task_ends_without_a_turn() {
    for end in ["quiet", "failed", "killed"] {
        let c = C::new(None, None);
        let r = c.start(&format!("bgwork:0.5:{end}"));
        let r = c.wait(&r.id);
        assert!(
            c.get(&r.id).background_pending || c.kinds(&r.id).iter().any(|k| k == "background"),
            "{end}: {:?}",
            c.kinds(&r.id)
        );
        assert!(
            until(|| !c.get(&r.id).background_pending, 10.0),
            "{end}: stuck pending: {:?}",
            c.kinds(&r.id)
        );
        let done = c.get(&r.id);
        assert_eq!(done.status, Status::Idle, "{end}");
        assert!(done.activity.is_empty(), "{end}: {:?}", done.activity);
        assert!(c.a.is_running(&r.id), "{end}: the process should stay warm");
        // no Done flicker: the flag went down once and never came back
        let flips: Vec<bool> = c
            .events(&r.id)
            .iter()
            .filter(|e| e["kind"] == "background")
            .map(|e| e["background_pending"].as_bool().unwrap_or(true))
            .collect();
        assert_eq!(flips, vec![false], "{end}");
    }
}

/// `record.subagents` as (name, state) pairs, oldest first.
fn subs(r: &Record) -> Vec<(String, String)> {
    r.subagents
        .as_ref()
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|s| {
                    (
                        s["name"].as_str().unwrap_or("").to_string(),
                        s["state"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// BUILD-LIST item 1 (30 Nov): a thread that splits one request into three subagents shows each
/// one by name, running until its own end: the foreground one by its tool_result inside the turn,
/// the background ones by `task_notification` after it. A subagent's own tool calls add none.
#[test]
fn test_subagents_are_tracked_from_start_to_end() {
    let c = C::new(None, None);
    let r = c.start("workers:0.4");
    let r = c.wait(&r.id);
    assert_eq!(
        subs(&r),
        pairs(&[
            ("chat routing", "done"),
            ("marketing", "running"),
            ("season page", "running")
        ]),
        "{:?}",
        c.kinds(&r.id)
    );
    let first = &r.subagents.as_ref().unwrap()[0];
    assert_eq!(first["type"], "general-purpose");
    assert_eq!(first["id"], "toolu_w1");
    assert!(first["startedAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(first["endedAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(r.subagents.as_ref().unwrap()[1].get("endedAt").is_none());
    assert!(r.background_pending);
    assert!(
        until(|| subs(&c.get(&r.id))[2].1 == "failed", 10.0),
        "{:?}",
        subs(&c.get(&r.id))
    );
    assert_eq!(
        subs(&c.get(&r.id)),
        pairs(&[
            ("chat routing", "done"),
            ("marketing", "done"),
            ("season page", "failed")
        ])
    );
    // the tool events carry the tool_use id, so the Activity feed can match them
    let ids: Vec<String> = c
        .events(&r.id)
        .iter()
        .filter(|e| e["kind"] == "tool" && e["name"] == "Agent")
        .filter_map(|e| e["id"].as_str().map(String::from))
        .collect();
    assert_eq!(ids, vec!["toolu_w1", "toolu_w2"]);
}

/// claude exits while a subagent runs: the subagent is marked stopped, never left running.
#[test]
fn test_subagent_stops_when_claude_exits() {
    let c = C::new(None, None);
    let r = c.start("bgwork:0.5:die");
    let r = c.wait(&r.id);
    assert_eq!(subs(&r), pairs(&[("visual QA", "running")]));
    assert!(
        until(
            || subs(&c.get(&r.id)) == pairs(&[("visual QA", "stopped")]),
            10.0
        ),
        "{:?}",
        subs(&c.get(&r.id))
    );
}

/// claude dies while a background task runs: nothing is pending any more.
#[test]
fn test_background_flag_clears_when_claude_exits() {
    let c = C::new(None, None);
    let r = c.start("bgwork:0.5:die");
    let r = c.wait(&r.id);
    assert!(
        until(|| !c.a.is_running(&r.id), 10.0),
        "the fake did not exit"
    );
    assert!(
        until(|| !c.get(&r.id).background_pending, 10.0),
        "stuck pending after exit: {:?}",
        c.kinds(&r.id)
    );
    assert!(c.get(&r.id).activity.is_empty());
}

/// Stop on a thread whose turn ended but whose background work runs stops the process, and the
/// flag clears.
#[test]
fn test_stop_ends_background_work() {
    let c = C::new(None, None);
    let r = c.start("bgwork:30:quiet");
    let r = c.wait(&r.id);
    assert!(until(|| c.get(&r.id).background_pending, 10.0));
    // 17 Dec: an ended thread's background shell blocked "Install and restart" with no name.
    let live = c.eng.live_reasons();
    assert_eq!(live.len(), 1);
    assert_eq!(
        (live[0].0.id.as_str(), live[0].1),
        (r.id.as_str(), "background")
    );
    c.eng.stop(&r.id, None).unwrap();
    assert!(
        until(|| !c.a.is_running(&r.id), 10.0),
        "stop left claude running"
    );
    assert!(
        until(|| !c.get(&r.id).background_pending, 10.0),
        "stuck pending after stop: {:?}",
        c.kinds(&r.id)
    );
    assert!(c.kinds(&r.id).iter().any(|k| k == "stop_background"));
}

/// Safety: a record that says background work is pending while no claude process runs (a crash,
/// an old record) reads as not pending, and the ticker writes that back.
#[test]
fn test_stale_background_flag_clears_with_no_process() {
    let c = C::new(None, Some(0.1));
    let r = c.start("hello");
    let r = c.wait(&r.id);
    assert!(
        until(|| !c.a.is_running(&r.id), 10.0),
        "idle child did not exit"
    );
    c.b.store
        .update(
            &r.id,
            awaito_engine::Patch {
                background_pending: Some(true),
                activity: Some("Read: /WORK/fullres_duo2.png".into()),
                ..awaito_engine::Patch::default()
            },
        )
        .unwrap();
    assert!(!c.eng.view(&r.id).unwrap().record.background_pending);
    c.eng.tick(None, None);
    let rec = c.get(&r.id);
    assert!(!rec.background_pending);
    assert!(rec.activity.is_empty());
}

#[test]
fn test_expired_request_is_declined() {
    let c = C::new(None, None);
    let r = c.start("ask:permission x");
    c.waiting(&r.id);
    c.eng
        .tick(Some(awaito_engine::time::now() + 7200.0), Some(&r.id));
    let r = c.wait(&r.id);
    assert_eq!((r.status, r.last_agent.as_str()), (Status::Idle, "denied"));
    assert!(r.requests.is_empty());
    assert!(c.kinds(&r.id).iter().any(|k| k == "request_expired"));
    // claude got a deny that says why, and the turn went on to its own end
    let deny = c
        .fake_log()
        .into_iter()
        .find(|e| e["what"] == "got" && e["v"]["type"] == "control_response")
        .expect("an answer reached claude");
    let resp = &deny["v"]["response"]["response"];
    assert_eq!(resp["behavior"], "deny");
    assert!(resp["message"].as_str().unwrap().contains("time limit"));
    let ends = c.kinds(&r.id).iter().filter(|k| *k == "finished").count();
    assert_eq!(ends, 1);
}

#[test]
fn test_accept_for_session_does_not_ask_again() {
    let c = C::new(None, None);
    let r = c.start("ask:bash ping -c 1 127.0.0.1");
    let w = c.waiting(&r.id);
    c.eng
        .respond(
            &r.id,
            &w.requests[0].id,
            &Answer::new(Decision::AcceptForSession),
            Source::Human,
            None,
        )
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.last_agent, "allowed");
    let got = c
        .fake_log()
        .into_iter()
        .find(|e| e["what"] == "got" && e["v"]["type"] == "control_response")
        .unwrap();
    let perms = &got["v"]["response"]["response"]["updatedPermissions"];
    assert_eq!(perms[0]["destination"], "session", "never localSettings");
    assert_eq!(perms[0]["rules"][0]["ruleContent"], "ping -c 1 127.0.0.1");
    // the same command again: no request this time
    c.eng
        .send(&r.id, "ask:bash ping -c 1 127.0.0.1", SendArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(
        (r.status, r.last_agent.as_str()),
        (Status::Idle, "auto-allowed")
    );
    let asks = c.kinds(&r.id).iter().filter(|k| *k == "request").count();
    assert_eq!(asks, 1);
    // Write on a supervised thread: acceptEdits would widen the mode, so only Write is allowed
    c.eng
        .send(&r.id, "ask:permission x", SendArgs::default())
        .unwrap();
    let w = c.waiting(&r.id);
    c.eng
        .respond(
            &r.id,
            &w.requests[0].id,
            &Answer::new(Decision::AcceptForSession),
            Source::Human,
            None,
        )
        .unwrap();
    c.wait(&r.id);
    let got: Vec<Value> = c
        .fake_log()
        .into_iter()
        .filter(|e| e["what"] == "got" && e["v"]["type"] == "control_response")
        .collect();
    let perms = &got[1]["v"]["response"]["response"]["updatedPermissions"];
    assert_eq!(
        perms[0],
        serde_json::json!({"type": "addRules", "rules": [{"toolName": "Write"}],
                           "behavior": "allow", "destination": "session"})
    );
}

#[test]
fn test_several_questions_in_one_ask() {
    let c = C::new(None, None);
    let r = c.start("ask:questions x");
    let w = c.waiting(&r.id);
    let req = &w.requests[0];
    assert_eq!(req.kind, RequestType::Question);
    assert_eq!(req.summary, "Which language? (+1 more)");
    let qs = req.payload["questions"].as_array().unwrap();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1]["multiSelect"], true);
    let text = serde_json::json!({"Which language?": "Rust",
                                  "Which features?": ["Logging", "Metrics"]})
    .to_string();
    c.eng
        .respond(&r.id, &req.id, &Answer::text(&text), Source::Human, None)
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(
        (r.status, r.last_agent.as_str()),
        (Status::Idle, "answer: Rust / Logging, Metrics")
    );
}

/// Run one turn on the adapter itself and return its events.
fn direct_turn(a: &ClaudeAdapter, spec: awaito_engine::RunSpec) -> Vec<Value> {
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let tx = std::sync::Mutex::new(tx);
    let emit: awaito_engine::Emit = Arc::new(move |v| {
        let _ = tx.lock().unwrap().send(v);
    });
    a.send(spec, emit).unwrap();
    let mut evs = vec![];
    while let Ok(v) = rx.recv_timeout(std::time::Duration::from_secs(180)) {
        let end = v["kind"] == "finished" || v["kind"] == "error";
        evs.push(v);
        if end {
            break;
        }
    }
    evs
}

fn fork_spec(
    proj: &str,
    session: &str,
    prompt: &str,
    model: Option<&str>,
) -> awaito_engine::RunSpec {
    awaito_engine::RunSpec {
        thread_id: "thr-fork".into(),
        project_path: proj.into(),
        prompt: prompt.into(),
        session: Some(session.into()),
        model: model.map(String::from),
        effort: None,
        options: Default::default(),
        access: awaito_engine::Access::Supervised,
        parent_thread_id: None,
    }
}

#[test]
fn different_config_dirs_keep_same_project_sessions_separate() {
    let first = C::with_env(None, None, &[("FAKE_CLAUDE_SESSIONS", "1")]);
    let second = C::with_env(None, None, &[("FAKE_CLAUDE_SESSIONS", "1")]);
    let r = first.start("remember FIRST");
    let sid = first.wait(&r.id).session.unwrap();
    // The same session ID in an empty config directory has no earlier messages.
    let events = direct_turn(&second.a, fork_spec(&first.b.proj, &sid, "recall", None));
    let reply = events.last().unwrap();
    assert_eq!(reply["kind"], "finished");
    assert_eq!(reply["ok"], true);
    assert!(!reply["text"].as_str().unwrap().contains("FIRST"));
    first.eng.send(&r.id, "recall", SendArgs::default()).unwrap();
    assert_eq!(first.wait(&r.id).last_agent, "recall: remember FIRST");
}

#[test]
fn test_fork_branches_from_the_tip() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SESSIONS", "1")]);
    assert_eq!(c.a.capabilities()["fork"], "checkpoint");
    let r = c.start("remember PELICAN");
    let r = c.wait(&r.id);
    let sid = r.session.clone().unwrap();
    let f = c.a.forker().unwrap();
    assert!(f.fork(&r.id, "no-such-session", None).is_err());
    let new = f.fork(&r.id, &sid, None).unwrap();
    assert_ne!(new, sid);
    let evs = direct_turn(&c.a, fork_spec(&c.b.proj, &new, "recall", None));
    let fin = evs.last().unwrap();
    assert_eq!(fin["kind"], "finished");
    assert_eq!(fin["text"], "recall: remember PELICAN");
    let init = evs.iter().find(|e| e["kind"] == "session").unwrap();
    assert_eq!(init["session"], new.as_str());
    let argv = c.argvs().last().cloned().unwrap();
    assert_eq!(arg_after(&argv, "--resume"), Some(sid.as_str()));
    assert_eq!(arg_after(&argv, "--session-id"), Some(new.as_str()));
    assert!(argv.iter().any(|a| a == "--fork-session"));
    assert!(!argv.iter().any(|a| a == "--resume-session-at"));
    // the parent goes on alone: the fork's turn is not in it
    c.eng.send(&r.id, "recall", SendArgs::default()).unwrap();
    assert_eq!(c.wait(&r.id).last_agent, "recall: remember PELICAN");
    c.a.shutdown();
}

#[test]
fn fork_while_waiting_preserves_the_pending_question() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SESSIONS", "1")]);
    let r = c.start("remember PELICAN");
    c.wait(&r.id);
    let at = c
        .events(&r.id)
        .into_iter()
        .find(|e| e["kind"] == "text")
        .unwrap()["seq"]
        .as_i64();
    c.eng
        .send(&r.id, "ask:question", SendArgs::default())
        .unwrap();
    let waiting = c.waiting(&r.id);
    let f = c.eng.fork(&r.id, at, None).unwrap();
    assert!(f.requests.is_empty());
    c.eng.send(&f.id, "recall", SendArgs::default()).unwrap();
    assert_eq!(c.wait(&f.id).last_agent, "recall: remember PELICAN");
    assert_eq!(c.waiting(&r.id).requests[0].id, waiting.requests[0].id);
    c.eng.stop(&r.id, None).unwrap();
    c.a.shutdown();
}

/// The engine's fork at an earlier agent message: the new thread holds turn 1 only, and claude
/// resumes the parent session at turn 1's last assistant line.
#[test]
fn test_engine_fork_at_an_earlier_message() {
    let c = C::with_env(None, None, &[("FAKE_CLAUDE_SESSIONS", "1")]);
    let r = c.start("remember PELICAN");
    c.wait(&r.id);
    c.eng
        .send(&r.id, "remember OTTER", SendArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    let sid = r.session.clone().unwrap();
    let first = c
        .events(&r.id)
        .into_iter()
        .find(|e| e["kind"] == "text")
        .unwrap();
    let at = first["seq"].as_i64().unwrap();
    let f = c.eng.fork(&r.id, Some(at), None).unwrap();
    assert_eq!(f.title, format!("Fork of {}", r.title));
    assert_eq!(f.status, Status::Idle);
    assert_eq!(
        f.forked_from,
        Some(serde_json::json!({"threadId": r.id, "at": at, "mode": "native"}))
    );
    let kinds: Vec<String> = c.kinds(&f.id);
    assert_eq!(
        kinds.iter().filter(|k| *k == "user").count(),
        1,
        "{kinds:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some("forked"));
    c.eng.send(&f.id, "recall", SendArgs::default()).unwrap();
    let f = c.wait(&f.id);
    assert_eq!(f.last_agent, "recall: remember PELICAN");
    let argv = c.argvs().last().cloned().unwrap();
    assert_eq!(arg_after(&argv, "--resume"), Some(sid.as_str()));
    assert!(
        arg_after(&argv, "--resume-session-at").is_some(),
        "{argv:?}"
    );
    assert_ne!(f.session.as_deref(), Some(sid.as_str()));
    // the source keeps both turns
    c.eng.send(&r.id, "recall", SendArgs::default()).unwrap();
    assert_eq!(
        c.wait(&r.id).last_agent,
        "recall: remember PELICAN | remember OTTER"
    );
    c.a.shutdown();
}

#[test]
fn test_fork_args_and_cut_uuid() {
    use awaito_engine::ForkPoint;
    use awaito_engine::adapter_claude::{fork_args, fork_uuid};
    assert_eq!(
        fork_args("A", Some("u1"), "B"),
        [
            "--resume",
            "A",
            "--resume-session-at",
            "u1",
            "--fork-session",
            "--session-id",
            "B"
        ]
    );
    assert_eq!(
        fork_args("A", None, "B"),
        ["--resume", "A", "--fork-session", "--session-id", "B"]
    );
    let body = [
        r#"{"type":"user","uuid":"p1","message":{"role":"user","content":"one"}}"#,
        r#"{"type":"assistant","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
        r#"{"type":"assistant","uuid":"side","isSidechain":true,"message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"assistant","uuid":"a2","message":{"role":"assistant","content":[{"type":"text","text":"y"}]}}"#,
        r#"{"type":"user","uuid":"p2","message":{"role":"user","content":[{"type":"text","text":"two"}]}}"#,
        r#"{"type":"assistant","uuid":"b1","message":{"role":"assistant","content":[]}}"#,
    ]
    .join("\n");
    let at = ForkPoint {
        seq: 3,
        kept: 1,
        dropped: 1,
        next_prompt: Some("two".into()),
    };
    assert_eq!(fork_uuid(&body, &at).as_deref(), Some("a2"));
    let missing = ForkPoint {
        next_prompt: Some("nope".into()),
        dropped: 5,
        ..at
    };
    assert_eq!(fork_uuid(&body, &missing), None);
}

#[test]
fn test_stop_ends_the_process() {
    let c = C::new(None, None);
    let r = c.start("sleep:30 x");
    assert!(until(|| c.kinds(&r.id).iter().any(|k| k == "tool"), 10.0));
    c.eng.stop(&r.id, None).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.status, Status::Stopped);
    assert!(until(|| !c.a.is_running(&r.id), 5.0));
}

#[test]
fn test_wider_permission_mode_is_refused() {
    let c = C::new(None, None);
    let args =
        StartArgs::default().options(serde_json::json!({"permission_mode": "bypassPermissions"}));
    assert!(c.eng.start("claude", &c.b.proj, "hello", args).is_err());
}

/// The real `claude` CLI with Haiku: one text turn, then one approved Write. Costs a few cents.
#[test]
#[ignore]
fn test_live_claude() {
    if std::env::var("AWAITO_LIVE_CLAUDE").as_deref() != Ok("1") {
        eprintln!("set AWAITO_LIVE_CLAUDE=1 to run");
        return;
    }
    let b = Base::new();
    let a = Arc::new(ClaudeAdapter::new(ClaudeConfig::default()));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let eng = Engine::new(b.store.clone(), vec![dyn_a]).unwrap();
    let r = eng
        .start(
            "claude",
            &b.proj,
            "Reply with exactly PONG.",
            StartArgs::default().model("haiku"),
        )
        .unwrap();
    assert!(eng.wait(&r.id, 180.0), "first turn did not end");
    let r = b.store.get(&r.id).unwrap().unwrap();
    eprintln!(
        "live turn 1: {:?} {:?} cost {} version {}",
        r.status, r.last_agent, r.cost_usd, r.agent_version
    );
    assert_eq!(r.status, Status::Idle, "error: {}", r.error);
    assert!(r.last_agent.contains("PONG"));
    eng.send(
        &r.id,
        "Use the Write tool to create the file allow.txt containing the word ok. Then reply DONE.",
        SendArgs::default(),
    )
    .unwrap();
    assert!(until(
        || b.store.get(&r.id).unwrap().unwrap().status == Status::Waiting,
        120.0
    ));
    let req = b.store.get(&r.id).unwrap().unwrap().requests[0].clone();
    eprintln!("live request: {:?} {}", req.kind, req.summary);
    eng.respond(
        &r.id,
        &req.id,
        &Answer::new(Decision::Accept),
        Source::Human,
        None,
    )
    .unwrap();
    assert!(eng.wait(&r.id, 180.0), "second turn did not end");
    let r = b.store.get(&r.id).unwrap().unwrap();
    eprintln!(
        "live turn 2: {:?} {:?} cost {}",
        r.status, r.last_agent, r.cost_usd
    );
    assert_eq!((r.status, r.turns), (Status::Idle, 2));
    assert!(b.proj_dir.path().join("allow.txt").exists());
    eng.shutdown();
    a.shutdown();
}

// --- live tests: the real `claude` CLI with Haiku (AWAITO_LIVE_CLAUDE=1, run with --ignored) -----

fn live_on() -> bool {
    let on = std::env::var("AWAITO_LIVE_CLAUDE").as_deref() == Ok("1");
    if !on {
        eprintln!("set AWAITO_LIVE_CLAUDE=1 to run");
    }
    on
}

/// A live engine. `skew` (seconds) is added to the engine's clock, so a test can move time past a
/// request's expiry without waiting an hour.
fn live_engine(skew: Arc<std::sync::atomic::AtomicU64>) -> (Base, Arc<ClaudeAdapter>, Engine) {
    let b = Base::new();
    let a = Arc::new(ClaudeAdapter::new(ClaudeConfig::default()));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let clock: awaito_engine::Clock = Arc::new(move || {
        awaito_engine::time::now() + skew.load(std::sync::atomic::Ordering::SeqCst) as f64
    });
    let config = EngineConfig {
        clock: Some(clock),
        ..EngineConfig::default()
    };
    let eng = Engine::with_config(b.store.clone(), vec![dyn_a], config).unwrap();
    (b, a, eng)
}

fn live_start(b: &Base, eng: &Engine, prompt: &str) -> Record {
    eng.start(
        "claude",
        &b.proj,
        prompt,
        StartArgs::default().model("haiku"),
    )
    .unwrap()
}

fn live_get(b: &Base, tid: &str) -> Record {
    b.store.get(tid).unwrap().unwrap()
}

fn live_waiting(b: &Base, tid: &str) -> Record {
    assert!(
        until(|| live_get(b, tid).status == Status::Waiting, 120.0),
        "no request: {:?}",
        live_get(b, tid).status
    );
    live_get(b, tid)
}

fn live_end(b: &Base, eng: &Engine, tid: &str) -> Record {
    assert!(eng.wait(tid, 180.0), "turn did not end");
    live_get(b, tid)
}

fn count(b: &Base, tid: &str, kind: &str) -> usize {
    b.store
        .events(tid, None, None)
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == kind)
        .count()
}

/// Task: an ask left open past its expiry is declined to claude, and the turn ends on its own.
#[test]
#[ignore]
fn test_live_request_expiry() {
    if !live_on() {
        return;
    }
    let skew = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (b, a, eng) = live_engine(skew.clone());
    let r = live_start(
        &b,
        &eng,
        "Use the Write tool to create the file exp.txt containing the word x. If it is refused, reply EXPIRED and stop.",
    );
    let w = live_waiting(&b, &r.id);
    std::thread::sleep(std::time::Duration::from_secs(5)); // the ask really sits open in claude
    assert!(eng.tick(None, None).expired.is_empty(), "not expired yet");
    skew.store(
        awaito_engine::engine::REQUEST_TIMEOUT as u64 + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    let t = eng.tick(None, None);
    assert_eq!(t.expired, vec![w.requests[0].id.clone()]);
    let r = live_end(&b, &eng, &r.id);
    eprintln!(
        "live expiry: {:?} {:?} cost {}",
        r.status, r.last_agent, r.cost_usd
    );
    assert_eq!(r.status, Status::Idle, "error: {}", r.error);
    assert!(r.requests.is_empty());
    assert_eq!(count(&b, &r.id, "request_expired"), 1);
    assert_eq!(count(&b, &r.id, "finished"), 1);
    assert!(!b.proj_dir.path().join("exp.txt").exists());
    eng.shutdown();
    a.shutdown();
}

/// Task: accept for session; the same command in the next turn does not ask again.
#[test]
#[ignore]
fn test_live_accept_for_session() {
    if !live_on() {
        return;
    }
    let (b, a, eng) = live_engine(Arc::new(std::sync::atomic::AtomicU64::new(0)));
    let prompt = "Use the Bash tool to run exactly: ping -c 1 127.0.0.1 . Then reply DONE.";
    let r = live_start(&b, &eng, prompt);
    let w = live_waiting(&b, &r.id);
    eprintln!(
        "live request: {:?} {}",
        w.requests[0].kind, w.requests[0].summary
    );
    eng.respond(
        &r.id,
        &w.requests[0].id,
        &Answer::new(Decision::AcceptForSession),
        Source::Human,
        None,
    )
    .unwrap();
    let r = live_end(&b, &eng, &r.id);
    assert_eq!(r.status, Status::Idle, "error: {}", r.error);
    eng.send(&r.id, prompt, SendArgs::default()).unwrap();
    let asked = until(|| live_get(&b, &r.id).status == Status::Waiting, 60.0);
    if asked {
        let w = live_get(&b, &r.id);
        let _ = eng.respond(
            &r.id,
            &w.requests[0].id,
            &Answer::new(Decision::Decline),
            Source::Human,
            None,
        );
    }
    let r = live_end(&b, &eng, &r.id);
    eprintln!(
        "live session allow: asked again {asked}, {:?} {:?} cost {}",
        r.status, r.last_agent, r.cost_usd
    );
    assert!(!asked, "the second identical call asked again");
    assert_eq!((r.status, r.turns), (Status::Idle, 2));
    assert_eq!(count(&b, &r.id, "request"), 1);
    assert!(
        !b.proj_dir
            .path()
            .join(".claude/settings.local.json")
            .exists(),
        "a session rule must not be written to the project"
    );
    eng.shutdown();
    a.shutdown();
}

/// Task: two questions in one AskUserQuestion, the second multi-select.
#[test]
#[ignore]
fn test_live_several_questions() {
    if !live_on() {
        return;
    }
    let (b, a, eng) = live_engine(Arc::new(std::sync::atomic::AtomicU64::new(0)));
    let r = live_start(
        &b,
        &eng,
        "Call the AskUserQuestion tool exactly once with TWO questions in the same call: first \
         'Which language?' with options Rust and Go (single select); second 'Which features?' with \
         options Logging, Metrics, Tracing and multiSelect true. Then reply with exactly: \
         LANG=<answer1> FEAT=<answer2>",
    );
    let w = live_waiting(&b, &r.id);
    let req = &w.requests[0];
    assert_eq!(req.kind, RequestType::Question);
    let mut answers = serde_json::Map::new();
    let mut want = vec![];
    for q in req.payload["questions"].as_array().unwrap() {
        let labels: Vec<&str> = q["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|o| o["label"].as_str())
            .collect();
        let text = q["question"].as_str().unwrap().to_string();
        if q["multiSelect"] == true {
            answers.insert(text, serde_json::json!(labels[..2]));
            want.push(labels[..2].join(", "));
        } else {
            answers.insert(text, serde_json::json!(labels[0]));
            want.push(labels[0].to_string());
        }
    }
    assert_eq!(answers.len(), 2, "claude asked {} questions", answers.len());
    let text = Value::Object(answers).to_string();
    eng.respond(&r.id, &req.id, &Answer::text(&text), Source::Human, None)
        .unwrap();
    let r = live_end(&b, &eng, &r.id);
    eprintln!(
        "live questions: {:?} {:?} cost {}",
        r.status, r.last_agent, r.cost_usd
    );
    assert_eq!(r.status, Status::Idle, "error: {}", r.error);
    for w in &want {
        assert!(
            r.last_agent.contains(w.as_str()),
            "{w:?} not in {:?}",
            r.last_agent
        );
    }
    eng.shutdown();
    a.shutdown();
}

/// Task: fork after turn 1; the fork remembers turn 1 under a new session id.
#[test]
#[ignore]
fn test_live_fork() {
    if !live_on() {
        return;
    }
    let (b, a, eng) = live_engine(Arc::new(std::sync::atomic::AtomicU64::new(0)));
    let r = live_start(
        &b,
        &eng,
        "Remember the secret word PELICAN. Reply with exactly OK.",
    );
    let r = live_end(&b, &eng, &r.id);
    assert_eq!(r.status, Status::Idle, "error: {}", r.error);
    let sid = r.session.clone().unwrap();
    let new = a.forker().unwrap().fork(&r.id, &sid, None).unwrap();
    let evs = direct_turn(
        &a,
        fork_spec(
            &b.proj,
            &new,
            "What secret word did I ask you to remember? Reply with just the word.",
            Some("haiku"),
        ),
    );
    let fin = evs.last().unwrap();
    let init = evs.iter().find(|e| e["kind"] == "session").unwrap();
    eprintln!(
        "live fork: parent {sid} fork {} text {} cost {} + {}",
        init["session"], fin["text"], r.cost_usd, fin["costUsd"]
    );
    assert_eq!(fin["kind"], "finished");
    assert!(fin["text"].as_str().unwrap_or("").contains("PELICAN"));
    assert_eq!(init["session"], new.as_str());
    assert_ne!(init["session"], sid.as_str());
    eng.shutdown();
    a.shutdown();
}

#[test]
fn test_ask_tool_rides_along_without_strict_mcp_config() {
    // M1 step 5: the awaito MCP server goes in next to the user's own servers, bound to this thread
    let b = Base::new();
    let log = b.root.path().join("fake-claude.log");
    let ask = AskTool {
        python: "/usr/bin/python3".into(),
        server: "/repo/core/mcp_server.py".into(),
        home: b.root.path().to_path_buf(),
    };
    let cfg = ClaudeConfig {
        bin: env!("CARGO_BIN_EXE_fake_claude").into(),
        env: vec![
            ("CLAUDE_CONFIG_DIR".into(), b.root_str()),
            ("FAKE_CLAUDE_LOG".into(), log.to_string_lossy().into_owned()),
            (
                "FAKE_CLAUDE_FIXTURE".into(),
                format!("{FIXTURES}/handshake.jsonl"),
            ),
        ],
        stop_grace: 1.0,
        ask: Some(ask.clone()),
        ..ClaudeConfig::default()
    };
    let a: Arc<dyn Adapter> = Arc::new(ClaudeAdapter::new(cfg));
    let eng = Engine::new(b.store.clone(), vec![a]).unwrap();
    let r = eng
        .start(
            "claude",
            &b.proj,
            "Reply with exactly PONG.",
            StartArgs::default(),
        )
        .unwrap();
    assert!(eng.wait(&r.id, 30.0));
    let argv: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|e| e["what"] == "argv")
        .and_then(|e| serde_json::from_value(e["v"].clone()).ok())
        .expect("argv logged");
    assert!(
        !argv.iter().any(|a| a.starts_with("--strict-mcp-config")),
        "{argv:?}"
    );
    let conf = argv
        .iter()
        .find_map(|a| a.strip_prefix("--mcp-config="))
        .expect("--mcp-config passed");
    let conf: Value = serde_json::from_str(conf).unwrap();
    let srv = &conf["mcpServers"]["awaito-engine"];
    assert_eq!(srv["command"], "/usr/bin/python3");
    assert_eq!(
        srv["args"],
        serde_json::json!(["-I", "/repo/core/mcp_server.py"])
    );
    assert_eq!(srv["env"]["AWAITO_THREAD_ID"], r.id.as_str());
    assert_eq!(srv["env"]["AWAITO_HOME"], b.root_str().as_str());
    assert_eq!(conf, ask.mcp_config(&r.id));
    assert!(
        argv.iter()
            .any(|a| a == "--allowedTools=mcp__awaito-engine")
    );
    assert!(
        argv.iter()
            .any(|a| a.starts_with("--append-system-prompt=") && a.contains("awaito_ask"))
    );
    // one appended prompt carries both the ask rule and the turn report block
    let appended: Vec<&String> = argv
        .iter()
        .filter(|a| a.starts_with("--append-system-prompt="))
        .collect();
    assert_eq!(appended.len(), 1);
    assert_eq!(
        appended[0].as_str(),
        format!(
            "--append-system-prompt={}",
            awaito_engine::appended_prompt()
        )
    );
    assert!(appended[0].contains("awaito-report"));
    assert!(appended[0].ends_with(awaito_engine::REPORT_PROMPT));
    // the turn itself still ran from the fixture
    assert_eq!(b.store.get(&r.id).unwrap().unwrap().last_agent, "PONG");
}

#[test]
fn test_no_ask_tool_by_default() {
    let c = C::new(Some("handshake"), None);
    let r = c.start("Reply with exactly PONG.");
    c.wait(&r.id);
    let argv = &c.argvs()[0];
    assert!(
        !argv.iter().any(|a| a.starts_with("--mcp-config")),
        "{argv:?}"
    );
}

/// Rule 6: a Claude session that T3 Code runs (`"entrypoint": "t3-code"` on its lines) belongs to
/// T3, so it never becomes an outside thread with Take over. A plain terminal session does.
#[test]
fn test_sessions_run_by_t3_code_are_not_outside_threads() {
    let c = C::new(None, None);
    let dir = c.b.root.path().join("projects").join(slug(&c.b.proj));
    std::fs::create_dir_all(&dir).unwrap();
    let real = awaito_engine::store::realpath(&c.b.proj);
    for (id, entry) in [("cli-session", "cli"), ("t3-session", "t3-code")] {
        let lines = [
            serde_json::json!({"type": "user", "cwd": real, "entrypoint": entry,
                "timestamp": "2026-11-16T10:00:00Z", "message": {"role": "user", "content": "hi"}}),
            serde_json::json!({"type": "assistant", "cwd": real, "entrypoint": entry,
                "timestamp": "2026-11-16T10:00:05Z",
                "message": {"content": [{"type": "text", "text": "hello"}]}}),
        ];
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(dir.join(format!("{id}.jsonl")), body.join("\n")).unwrap();
    }
    c.eng.sync(None, None).unwrap();
    let outside: Vec<Record> =
        c.b.store
            .list(&awaito_engine::Filter::default())
            .into_iter()
            .filter(|r| r.read_only)
            .collect();
    let sessions: Vec<Option<String>> = outside.iter().map(|r| r.session.clone()).collect();
    assert_eq!(sessions, vec![Some("cli-session".to_string())]);
}

/// Rule 6 cleanup: outside rows synced before the `t3-code` check stay in the store. The one-time
/// pass hides (never deletes) each one T3 Code runs that nobody took over, keeps its updatedAt and
/// its log, leaves terminal sessions and taken-over threads alone, and a second run changes nothing.
#[test]
fn test_hide_run_elsewhere_hides_old_t3_rows_once() {
    let c = C::new(None, None);
    let dir = c.b.root.path().join("projects").join(slug(&c.b.proj));
    std::fs::create_dir_all(&dir).unwrap();
    let real = awaito_engine::store::realpath(&c.b.proj);
    let mut ids = std::collections::HashMap::new();
    for (id, entry) in [
        ("cli-old", "cli"),
        ("t3-old", "t3-code"),
        ("t3-taken", "t3-code"),
    ] {
        let line = serde_json::json!({"type": "user", "cwd": real, "entrypoint": entry,
            "timestamp": "2026-11-10T10:00:00Z", "message": {"role": "user", "content": "hi"}});
        std::fs::write(dir.join(format!("{id}.jsonl")), line.to_string()).unwrap();
        // what a sync before rule 6 wrote
        let info = awaito_engine::SessionInfo {
            session: id.into(),
            project_path: real.clone(),
            title: Some(format!("old {id}")),
            updated_at: Some("2026-11-10T10:00:00Z".into()),
            status_source: Some("files".into()),
            ..Default::default()
        };
        let (rec, created) = c.b.store.upsert_outside("claude", &info).unwrap();
        assert!(created && rec.read_only);
        c.b.store
            .append(&rec.id, serde_json::json!({"kind": "text", "text": "kept"}))
            .unwrap();
        ids.insert(id, rec.id);
    }
    c.eng.take_over(&ids["t3-taken"], false, None).unwrap();
    let before = c.b.store.get(&ids["t3-old"]).unwrap().unwrap();

    let (hidden, skipped) = c.eng.hide_run_elsewhere();
    assert_eq!(skipped, 0);
    assert_eq!(hidden, vec![ids["t3-old"].clone()]);
    let after =
        c.b.store
            .get(&ids["t3-old"])
            .unwrap()
            .expect("hidden, not deleted");
    let h = after.hidden.clone().expect("hidden is set");
    assert_eq!(h["why"], "t3-code");
    assert!(h["at"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(after.title, before.title);
    let evs = c.eng.events(&ids["t3-old"], None, None).unwrap();
    assert!(evs.iter().any(|e| e["text"] == "kept"), "the log stays");
    assert!(
        c.b.store
            .get(&ids["cli-old"])
            .unwrap()
            .unwrap()
            .hidden
            .is_none()
    );
    assert!(
        c.b.store
            .get(&ids["t3-taken"])
            .unwrap()
            .unwrap()
            .hidden
            .is_none()
    );

    assert!(
        c.eng.hide_run_elsewhere() == (vec![], 0),
        "a second run changes nothing"
    );
    assert_eq!(c.b.store.get(&ids["t3-old"]).unwrap().unwrap(), after);
    // a later sync never brings it back: the T3 session is not listed
    c.eng.sync(None, None).unwrap();
    assert_eq!(c.b.store.get(&ids["t3-old"]).unwrap().unwrap(), after);

    // an outside record of an agent this engine has no adapter for is skipped on an error and counted,
    // so the daemon writes no marker and tries again on its next start
    let info = awaito_engine::SessionInfo {
        session: "codex-old".into(),
        project_path: real.clone(),
        ..Default::default()
    };
    c.b.store.upsert_outside("codex", &info).unwrap();
    assert_eq!(c.eng.hide_run_elsewhere(), (vec![], 1));
}

/// The structural floor (docs/PORTABILITY.md item 3). Whether a terminal session waits on a person
/// comes from what its process reports in `<config>/sessions/<pid>.json`, never from its words: a
/// permission prompt and a question dialog each show as one request that is answered in Claude Code.
#[test]
fn test_outside_session_waits_when_its_process_says_so() {
    use serde_json::json;
    let c = C::new(None, None);
    let root = c.b.root.path();
    let dir = root.join("projects").join(slug(&c.b.proj));
    let live = root.join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&live).unwrap();
    let real = awaito_engine::store::realpath(&c.b.proj);
    let user = json!({"type": "user", "cwd": real, "entrypoint": "cli",
        "timestamp": "2026-11-18T10:00:00Z", "message": {"role": "user", "content": "run the tests"}});
    let call = json!({"type": "assistant", "cwd": real, "entrypoint": "cli",
        "timestamp": "2026-11-18T10:00:05Z",
        "message": {"id": "m1", "content": [
            {"type": "text", "text": "Running them."},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "python3 test_calc.py"}}]}});
    let result = json!({"type": "user", "cwd": real, "entrypoint": "cli",
        "timestamp": "2026-11-18T10:00:09Z",
        "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}});
    let write = |name: &str, lines: &[&Value]| {
        let body: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        std::fs::write(dir.join(format!("{name}.jsonl")), body.join("\n")).unwrap();
    };
    write("term", &[&user, &call]);
    write("gone", &[&user, &call]);
    // "term" runs in this test's own process; the process of "gone" has exited
    let me = std::process::id();
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    let state = |pid: u32, session: &str, status: &str, waiting_for: Option<&str>, at: i64| {
        let mut v = json!({"pid": pid, "sessionId": session, "cwd": real, "kind": "interactive",
            "entrypoint": "cli", "status": status, "statusUpdatedAt": at});
        if let Some(w) = waiting_for {
            v["waitingFor"] = json!(w);
        }
        std::fs::write(live.join(format!("{pid}.json")), v.to_string()).unwrap();
    };
    state(dead, "gone", "waiting", Some("input needed"), 50);
    std::fs::write(live.join(format!("{me}.abc123.key")), "not json").unwrap();
    let find = |session: &str| -> Record {
        c.eng.sync(None, None).unwrap();
        c.b.store.find_session("claude", session).unwrap()
    };

    // a permission prompt: the request names the tool call that has no result yet
    state(me, "term", "waiting", Some("permission prompt"), 100);
    let r = find("term");
    assert_eq!(
        (r.status, r.read_only, r.requests.len()),
        (Status::Waiting, true, 1)
    );
    let req = &r.requests[0];
    assert_eq!(
        (
            req.id.as_str(),
            req.kind,
            req.response_capability,
            req.summary.as_str()
        ),
        (
            "claude-wait-100",
            RequestType::Permission,
            awaito_engine::ResponseCapability::NotResumable,
            "Permission needed in Claude Code: Bash: python3 test_calc.py"
        )
    );
    assert_eq!(req.expires_at, "");
    assert_eq!(r.owner, Some(json!({"pid": me})));
    // it is answered in Claude Code, never from Awaito
    let err = c
        .eng
        .respond(
            &r.id,
            &req.id,
            &Answer::new(Decision::Accept),
            Source::Human,
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("where the agent runs"), "{err}");
    // the same wait seen again is the same request
    let again = find("term");
    assert_eq!(again.requests, r.requests);

    // a session whose process is gone does not wait, whatever its stale file says
    let gone = find("gone");
    assert_eq!(
        (gone.status, gone.requests.len(), gone.owner.clone()),
        (Status::Idle, 0, None)
    );

    // answered: the tool ran, the agent works on
    write("term", &[&user, &call, &result]);
    state(me, "term", "busy", None, 200);
    let r = find("term");
    assert_eq!((r.status, r.requests.len()), (Status::Running, 0));

    // the turn ended
    state(me, "term", "idle", None, 300);
    assert_eq!(find("term").status, Status::Idle);

    // a question dialog: its text is not on disk, so the request says where to answer
    state(me, "term", "waiting", Some("input needed"), 400);
    let r = find("term");
    assert_eq!((r.status, r.requests.len()), (Status::Waiting, 1));
    assert_eq!(
        (
            r.requests[0].id.as_str(),
            r.requests[0].kind,
            r.requests[0].summary.as_str()
        ),
        (
            "claude-wait-400",
            RequestType::Question,
            "Waiting for your answer in Claude Code"
        )
    );

    // the terminal is closed while it waits: no request is left behind
    std::fs::remove_file(live.join(format!("{me}.json"))).unwrap();
    let r = find("term");
    assert_eq!(
        (r.status, r.requests.len(), r.owner.clone()),
        (Status::Idle, 0, None)
    );
}

/// The live scan (`sync_live`) is what the app calls every few seconds: only sessions a person has
/// open now, read from `sessions/<pid>.json`, never a walk over every project folder.
#[test]
fn test_live_sync_lists_only_sessions_a_person_has_open() {
    use serde_json::json;
    let c = C::new(None, None);
    let root = c.b.root.path();
    let dir = root.join("projects").join(slug(&c.b.proj));
    let far = root.join("projects").join("-some-other-folder");
    let live = root.join("sessions");
    for d in [&dir, &far, &live] {
        std::fs::create_dir_all(d).unwrap();
    }
    let real = awaito_engine::store::realpath(&c.b.proj);
    let line = |kind: &str, entry: &str, at: &str, text: &str| {
        json!({"type": kind, "cwd": real, "entrypoint": entry, "timestamp": at,
            "message": {"role": kind, "id": at, "content": [{"type": "text", "text": text}]}})
        .to_string()
    };
    let write =
        |folder: &std::path::Path, name: &str, entry: &str, lines: &[(&str, &str, &str)]| {
            let body: Vec<String> = lines
                .iter()
                .map(|(k, at, text)| line(k, entry, at, text))
                .collect();
            std::fs::write(folder.join(format!("{name}.jsonl")), body.join("\n")).unwrap();
        };
    let turn = [
        ("user", "2026-11-14T10:00:00Z", "run the tests"),
        ("assistant", "2026-11-14T10:00:05Z", "Running them."),
    ];
    write(&dir, "term", "cli", &turn); // open in a terminal
    write(&dir, "old", "cli", &turn); // ended days ago: no process
    write(&dir, "auto", "sdk-cli", &turn); // a headless run
    write(&dir, "t3s", "t3-code", &turn); // T3 Code runs it
    write(&far, "moved", "cli", &turn); // its file sits in another project's folder
    let state =
        |pid: u32, session: &str, kind: &str, entry: &str, status: &str, cwd: &str, at: i64| {
            let mut v = json!({"pid": pid, "sessionId": session, "cwd": cwd, "kind": kind,
            "entrypoint": entry, "status": status, "statusUpdatedAt": at});
            if status == "waiting" {
                v["waitingFor"] = json!("input needed");
            }
            std::fs::write(live.join(format!("{pid}.json")), v.to_string()).unwrap();
        };
    let me = std::process::id();
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid2 = other.id();
    let added = |n: usize, updated: usize| {
        let got = c.eng.sync_live(None).unwrap();
        assert_eq!(
            got.get("claude").map(|k| (k.added, k.updated)),
            Some((n, updated))
        );
    };
    let find = |session: &str| c.b.store.find_session("claude", session);

    // one session is open; a headless run is not something a person sits in front of
    state(me, "term", "interactive", "cli", "waiting", &real, 100);
    state(pid2, "auto", "sdk", "sdk-cli", "busy", &real, 100);
    added(1, 0);
    let r = find("term").unwrap();
    assert_eq!(
        (r.status, r.read_only, r.requests.len()),
        (Status::Waiting, true, 1)
    );
    assert!(
        find("old").is_none(),
        "a session with no process is not listed"
    );
    assert!(find("auto").is_none(), "a headless run is not listed");

    // a session T3 Code runs belongs to T3
    state(pid2, "t3s", "interactive", "t3-code", "busy", &real, 110);
    added(0, 0);
    assert!(find("t3s").is_none());

    // the process moved to another folder: the file is found by its name
    state(
        pid2,
        "moved",
        "interactive",
        "cli",
        "busy",
        "/nowhere/else",
        120,
    );
    added(1, 0);
    assert_eq!(find("moved").unwrap().status, Status::Running);

    // the status changes while the file does not: the cached read still takes the new status
    state(me, "term", "interactive", "cli", "busy", &real, 200);
    added(0, 1);
    assert_eq!(
        find("term").map(|r| (r.status, r.requests.len())),
        Some((Status::Running, 0))
    );
    // new words in the file are read again (dated after the store's own stamp for the status change)
    let mut more = turn.to_vec();
    more.push(("assistant", "2099-01-01T00:00:00Z", "All 4 tests pass."));
    write(&dir, "term", "cli", &more);
    state(me, "term", "interactive", "cli", "idle", &real, 300);
    added(0, 1);
    let r = find("term").unwrap();
    assert_eq!(
        (r.status, r.last_agent.as_str()),
        (Status::Idle, "All 4 tests pass.")
    );
    added(0, 0); // nothing changed, nothing counted

    // the terminal closes while it waits: the next scan clears the request, though nothing lists it
    state(me, "term", "interactive", "cli", "waiting", &real, 400);
    added(0, 1);
    assert_eq!(find("term").unwrap().requests.len(), 1);
    std::fs::remove_file(live.join(format!("{me}.json"))).unwrap();
    added(0, 1);
    let r = find("term").unwrap();
    assert_eq!(
        (r.status, r.requests.len(), r.owner.clone()),
        (Status::Idle, 0, None)
    );

    // the same, with the session file deleted as well
    state(me, "term", "interactive", "cli", "waiting", &real, 500);
    added(0, 1);
    std::fs::remove_file(live.join(format!("{me}.json"))).unwrap();
    std::fs::remove_file(dir.join("term.jsonl")).unwrap();
    added(0, 1);
    let r = find("term").unwrap();
    assert_eq!((r.status, r.requests.len()), (Status::Idle, 0));
    assert_eq!(r.last_agent, "All 4 tests pass."); // what was read before stays

    other.kill().ok();
    other.wait().ok();
}

/// A `wire:` prompt for the fake claude: the given stream-json lines in order.
fn wired(lines: &[Value]) -> String {
    let parts: Vec<String> = lines.iter().map(Value::to_string).collect();
    format!("wire: {}", parts.join(" ||| "))
}

#[test]
fn test_api_retry_then_overloaded_failure_has_a_kind() {
    use serde_json::json;
    let c = C::new(None, None);
    let prompt = wired(&[
        json!({"type": "system", "subtype": "api_retry", "attempt": 1, "max_retries": 10,
               "retry_delay_ms": 600, "error_status": 529, "error": "overloaded_error"}),
        json!({"type": "result", "subtype": "success", "is_error": true,
               "result": "API Error: 529 Overloaded", "terminal_reason": "api_error",
               "api_error_status": 529, "total_cost_usd": 0.0}),
    ]);
    let r = c.wait(&c.start(&prompt).id);
    assert_eq!(r.status, Status::Error);
    let e = r.last_error.unwrap();
    assert_eq!(
        (e["kind"].as_str(), e["status"].as_u64()),
        (Some("overloaded"), Some(529))
    );
    let retry = c
        .events(&r.id)
        .into_iter()
        .find(|e| e["kind"] == "retry")
        .unwrap();
    assert_eq!(
        (retry["attempt"].as_u64(), retry["maxAttempts"].as_u64()),
        (Some(1), Some(10))
    );
    assert_eq!(retry["errorInfo"]["kind"], "overloaded");
}

#[test]
fn test_auth_error_from_the_assistant_line() {
    use serde_json::json;
    let c = C::new(None, None);
    let prompt = wired(&[
        json!({"type": "assistant", "parent_tool_use_id": null, "error": "authentication_failed",
               "message": {"role": "assistant", "model": "<synthetic>",
                           "content": [{"type": "text", "text": "Invalid API key. Please run /login"}]}}),
        json!({"type": "result", "subtype": "success", "is_error": true,
               "result": "Invalid API key. Please run /login", "total_cost_usd": 0.0}),
    ]);
    let r = c.wait(&c.start(&prompt).id);
    assert_eq!(r.last_error.unwrap()["kind"], "auth");
}

#[test]
fn test_claude_exit_mid_turn_is_a_crash() {
    let c = C::new(None, None);
    let r = c.wait(&c.start("crash now").id);
    assert_eq!(r.status, Status::Error);
    assert_eq!(r.last_error.unwrap()["kind"], "crash");
}

#[test]
fn test_context_and_compaction_from_the_stream() {
    use serde_json::json;
    let c = C::new(None, None);
    let usage = |i: u64| {
        json!({"input_tokens": 5, "cache_creation_input_tokens": 0,
                               "cache_read_input_tokens": i, "output_tokens": 9})
    };
    let prompt = wired(&[
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"role": "assistant",
               "model": "claude-fake", "usage": usage(150_000),
               "content": [{"type": "text", "text": "reading"}]}}),
        // a subagent's usage is not the main context
        json!({"type": "assistant", "parent_tool_use_id": "toolu_x", "message": {"role": "assistant",
               "model": "claude-fake", "usage": usage(9),
               "content": [{"type": "text", "text": "sub"}]}}),
        json!({"type": "system", "subtype": "status", "status": "compacting"}),
        json!({"type": "system", "subtype": "status", "status": null, "compact_result": "success"}),
        json!({"type": "system", "subtype": "compact_boundary",
               "compact_metadata": {"trigger": "auto", "pre_tokens": 150_005, "post_tokens": 21_000}}),
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "done",
               "total_cost_usd": 0.0,
               "modelUsage": {"claude-fake": {"contextWindow": 1_000_000}}}),
    ]);
    let r = c.wait(&c.start(&prompt).id);
    assert_eq!(r.status, Status::Idle);
    let ctx = r.context.unwrap();
    assert_eq!(
        ctx["used"], 21_000,
        "the bar drops to the size after the compaction"
    );
    assert_eq!(
        (ctx["window"].as_u64(), ctx["source"].as_str()),
        (Some(1_000_000), Some("wire"))
    );
    assert_eq!(ctx["threshold"], 1_000_000 - 33_000);
    let list = r.compactions.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    let done = &list[0];
    assert_eq!(
        (
            done["state"].as_str(),
            done["trigger"].as_str(),
            done["before"].as_u64(),
            done["after"].as_u64()
        ),
        (Some("done"), Some("auto"), Some(150_005), Some(21_000))
    );
    let used: Vec<u64> = c
        .events(&r.id)
        .iter()
        .filter(|e| e["kind"] == "context")
        .filter_map(|e| e["used"].as_u64())
        .collect();
    assert_eq!(used, [150_005, 21_000, 21_000]);
}

#[test]
fn test_subagent_steps_prompt_and_result() {
    use serde_json::json;
    let c = C::new(None, None);
    let main = |content: Value| {
        json!({"type": "assistant", "parent_tool_use_id": null,
        "message": {"role": "assistant", "model": "claude-fake", "content": content}})
    };
    let side = |parent: &str, content: Value| {
        json!({"type": "assistant",
        "parent_tool_use_id": parent,
        "message": {"role": "assistant", "model": "claude-haiku-5-5", "content": content}})
    };
    let prompt = wired(&[
        main(
            json!([{"type": "tool_use", "id": "toolu_a", "name": "Agent", "input": {
            "description": "Audit the auth tests", "subagent_type": "Explore",
            "prompt": "Find why the auth tests fail.", "model": "haiku"}}]),
        ),
        json!({"type": "system", "subtype": "task_started", "task_id": "t1", "tool_use_id": "toolu_a",
               "task_type": "local_agent", "description": "Audit the auth tests"}),
        // a background Bash is a task, never a subagent
        json!({"type": "system", "subtype": "task_started", "task_id": "t2",
               "tool_use_id": "toolu_bash", "task_type": "local_bash", "description": "pnpm dev"}),
        side(
            "toolu_a",
            json!([{"type": "tool_use", "id": "toolu_r", "name": "Read",
                                "input": {"file_path": "/w/auth.ts"}}]),
        ),
        json!({"type": "system", "subtype": "task_progress", "task_id": "t1",
               "description": "Reading auth.ts"}),
        side(
            "toolu_a",
            json!([{"type": "text", "text": "Three tests fail on the token check."}]),
        ),
        // a frame before its subagent started is held, then follows the start
        side("toolu_b", json!([{"type": "text", "text": "early frame"}])),
        main(json!([{"type": "tool_use", "id": "toolu_b", "name": "Task",
                     "input": {"description": "Scan routes", "prompt": "List the routes."}}])),
        json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a",
             "content": [{"type": "text", "text": "Found 3 failing tests in auth.ts"}]},
            {"type": "tool_result", "tool_use_id": "toolu_b", "content": "No routes."}]}}),
        // a late failure for an ended subagent changes nothing
        json!({"type": "system", "subtype": "task_notification", "task_id": "t1",
               "tool_use_id": "toolu_a", "status": "failed"}),
    ]);
    let r = c.wait(&c.start(&prompt).id);
    let subs = r.subagents.unwrap();
    let subs = subs.as_array().unwrap();
    assert_eq!(
        subs.len(),
        2,
        "the local_bash task is not a subagent: {subs:?}"
    );
    let a = &subs[0];
    assert_eq!(
        (
            a["state"].as_str(),
            a["type"].as_str(),
            a["prompt"].as_str()
        ),
        (
            Some("done"),
            Some("Explore"),
            Some("Find why the auth tests fail.")
        )
    );
    assert_eq!(a["result"], "Found 3 failing tests in auth.ts");
    assert_eq!(a["action"], "Reading auth.ts");
    assert_eq!(subs[1]["result"], "No routes.");
    // the model each subagent ran on comes from its own frames; the asked-for one from the Agent input
    assert_eq!((a["model"].as_str(), a["requested"].as_str()), (Some("claude-haiku-5-5"), Some("haiku")));
    assert_eq!((subs[1]["model"].as_str(), subs[1].get("requested")), (Some("claude-haiku-5-5"), None));
    let evs = c.events(&r.id);
    let tool = evs
        .iter()
        .find(|e| e["kind"] == "tool" && e["name"] == "Read")
        .unwrap();
    assert_eq!(tool["parent"], "toolu_a");
    let steps: Vec<(&str, &str)> = evs
        .iter()
        .filter(|e| e["kind"] == "step")
        .map(|e| (e["parent"].as_str().unwrap(), e["text"].as_str().unwrap()))
        .collect();
    assert_eq!(
        steps,
        [
            ("toolu_a", "Three tests fail on the token check."),
            ("toolu_b", "early frame")
        ]
    );
    let start_b = evs
        .iter()
        .position(|e| e["kind"] == "subagent" && e["id"] == "toolu_b")
        .unwrap();
    let early = evs.iter().position(|e| e["text"] == "early frame").unwrap();
    assert!(early > start_b, "a held frame follows its subagent's start");
    // the main thread's last words are not the subagent's
    assert_ne!(r.last_agent, "Three tests fail on the token check.");
}

#[test]
fn test_repeated_call_with_the_same_result_is_a_loop_and_breaker_is_a_compaction_loop() {
    use serde_json::json;
    let c = C::new(None, None);
    let mut lines = vec![];
    for i in 0..3 {
        let id = format!("toolu_{i}");
        lines.push(
            json!({"type": "assistant", "parent_tool_use_id": null, "message": {
            "role": "assistant", "model": "claude-fake", "content": [{"type": "tool_use", "id": id,
            "name": "Bash", "input": {"command": "cat missing.txt"}}]}}),
        );
        lines.push(
            json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user",
            "content": [{"type": "tool_result", "tool_use_id": id, "is_error": true,
                         "content": "cat: missing.txt: No such file"}]}}),
        );
    }
    let r = c.wait(&c.start(&wired(&lines)).id);
    let l = r.looping.unwrap();
    assert_eq!(
        (l["rule"].as_str(), l["tool"].as_str()),
        (Some("repeat"), Some("Bash"))
    );
    assert_eq!(
        r.status,
        Status::Idle,
        "a failing tool is not an agent failure"
    );
    // claude's own compaction breaker
    let c = C::new(None, None);
    let prompt = wired(&[
        json!({"type": "result", "subtype": "error_during_execution",
        "is_error": true, "terminal_reason": "rapid_refill_breaker",
        "errors": ["Context refilled right after compacting"], "total_cost_usd": 0.0}),
    ]);
    let r = c.wait(&c.start(&prompt).id);
    assert_eq!(r.last_error.unwrap()["kind"], "context_overflow");
    assert_eq!(r.looping.unwrap()["rule"], "breaker");
}

#[test]
fn test_a_subagent_ask_names_its_subagent() {
    use serde_json::json;
    // claude 2.x frame order, checked live 9 Dec 2026: the subagent's tool_use frame, then
    // can_use_tool with `agent_id` (the task id) and `tool_use_id`
    let c = C::new(None, None);
    let ask = |rid: &str, tool_use: &str, agent: Option<&str>| {
        let mut req = json!({"subtype": "can_use_tool", "tool_name": "Bash",
                             "input": {"command": "touch x"}, "tool_use_id": tool_use});
        if let Some(a) = agent {
            req["agent_id"] = json!(a);
        }
        json!({"type": "control_request", "request_id": rid, "request": req})
    };
    let prompt = wired(&[
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"role": "assistant",
               "model": "claude-fake", "content": [{"type": "tool_use", "id": "toolu_a",
               "name": "Agent", "input": {"description": "Touch", "prompt": "touch x"}}]}}),
        json!({"type": "system", "subtype": "task_started", "task_id": "a20426",
               "tool_use_id": "toolu_a", "task_type": "local_agent"}),
        json!({"type": "assistant", "parent_tool_use_id": "toolu_a", "message": {"role": "assistant",
               "model": "claude-fake", "content": [{"type": "tool_use", "id": "toolu_x",
               "name": "Bash", "input": {"command": "touch x"}}]}}),
        ask("r1", "toolu_x", Some("a20426")),
        // no agent_id: the tool call's frame still names the subagent
        ask("r2", "toolu_x", None),
        // the main thread's own ask names none
        ask("r3", "toolu_main", None),
    ]);
    let r = c.start(&prompt);
    c.waiting(&r.id);
    assert!(
        until(|| c.get(&r.id).requests.len() == 3, 10.0),
        "three asks"
    );
    let w = c.get(&r.id);
    let sub = |id: &str| {
        w.requests
            .iter()
            .find(|q| q.id == id)
            .map(|q| q.payload.get("subagent").cloned())
    };
    assert_eq!(sub("r1"), Some(Some(json!("toolu_a"))));
    assert_eq!(sub("r2"), Some(Some(json!("toolu_a"))));
    assert_eq!(sub("r3"), Some(None));
    c.eng.stop(&r.id, None).unwrap();
}

/// Thinking blocks from claude 2.1.339 (tests/fixtures/claude/2.1.339/thinking_stream.jsonl):
/// one `thinking` event per block with text, in stream order between the tool events; the
/// signature-only block (claude without `showThinkingSummaries`) and `redacted_thinking` give none.
#[test]
fn test_thinking_blocks_are_thinking_events_in_stream_order() {
    let c = C::new(None, None);
    let lines: Vec<Value> = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude/2.1.339/thinking_stream.jsonl"
    ))
    .unwrap()
    .lines()
    .map(|l| serde_json::from_str(l).unwrap())
    .collect();
    let r = c.wait(&c.start(&wired(&lines)).id);
    assert_eq!(r.status, Status::Idle);
    let evs = c.events(&r.id);
    let seen: Vec<&str> = evs
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .filter(|k| ["thinking", "tool", "tool_result", "text"].contains(k))
        .collect();
    assert_eq!(seen, ["thinking", "tool", "tool_result", "text"]);
    let th = evs.iter().find(|e| e["kind"] == "thinking").unwrap();
    let text = th["text"].as_str().unwrap();
    assert!(text.starts_with("I'm checking whether 391"), "{text}");
    assert!(text.ends_with("run the echo command."), "trimmed: {text:?}");
    assert!(th.get("parent").is_none_or(Value::is_null));
    assert!(th.get("signature").is_none());
    assert!(th["seq"].is_u64() && th["ts"].is_string(), "{th}");
    // the adapter asks claude for its thinking text
    let argv = &c.argvs()[0];
    assert!(
        argv.iter()
            .any(|a| a == r#"--settings={"showThinkingSummaries":true}"#),
        "{argv:?}"
    );
}

#[test]
fn test_subagent_thinking_carries_its_parent() {
    use serde_json::json;
    let c = C::new(None, None);
    let prompt = wired(&[
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"role": "assistant",
               "model": "claude-fake", "content": [
                   {"type": "thinking", "thinking": "Hand the audit to a subagent.", "signature": "S"},
                   {"type": "tool_use", "id": "toolu_a", "name": "Agent", "input": {
                       "description": "Audit", "prompt": "Audit it."}}]}}),
        json!({"type": "assistant", "parent_tool_use_id": "toolu_a", "message": {"role": "assistant",
               "model": "claude-fake", "content": [
                   {"type": "thinking", "thinking": "  Read auth.ts first.\n", "signature": "S"},
                   {"type": "tool_use", "id": "toolu_r", "name": "Read",
                    "input": {"file_path": "/w/auth.ts"}}]}}),
        json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "content": "done"}]}}),
    ]);
    let r = c.wait(&c.start(&prompt).id);
    let th: Vec<Value> = c
        .events(&r.id)
        .into_iter()
        .filter(|e| e["kind"] == "thinking")
        .collect();
    assert_eq!(th.len(), 2, "{th:?}");
    assert_eq!(th[0]["text"], "Hand the audit to a subagent.");
    assert!(th[0].get("parent").is_none_or(Value::is_null));
    assert_eq!(th[1]["text"], "Read auth.ts first.");
    assert_eq!(th[1]["parent"], "toolu_a");
}

#[test]
fn test_fake_tool_turn_thinks_before_the_tool() {
    let c = C::new(None, None);
    let r = c.wait(&c.start("tool:Read").id);
    let k: Vec<String> = c
        .events(&r.id)
        .iter()
        .filter_map(|e| e["kind"].as_str().map(String::from))
        .filter(|k| k == "thinking" || k == "tool")
        .collect();
    assert_eq!(k, ["thinking", "tool"]);
}

#[test]
fn test_thinking_summaries_can_be_turned_off() {
    let c = C::build(None, None, &[], |cfg| cfg.thinking_summaries = false);
    c.wait(&c.start("hello").id);
    assert!(!c.argvs()[0].iter().any(|a| a.starts_with("--settings")));
}

/// One real thinking turn through `claude` (Opus, effort high): at least one `thinking` event with
/// text. Run with `AWAITO_LIVE_CLAUDE=1 cargo test --test claude live_thinking -- --ignored`.
#[test]
#[ignore]
fn test_live_thinking() {
    if !live_on() {
        return;
    }
    let (b, a, eng) = live_engine(Arc::default());
    let r = eng
        .start(
            "claude",
            &b.proj,
            LIVE_THINK,
            StartArgs::default().model("opus").effort("high"),
        )
        .unwrap();
    let rec = live_end(&b, &eng, &r.id);
    let evs = b.store.events(&r.id, None, None).unwrap();
    let kinds: Vec<&str> = evs.iter().filter_map(|e| e["kind"].as_str()).collect();
    eprintln!("kinds: {kinds:?}");
    for e in evs.iter().filter(|e| e["kind"] == "thinking") {
        eprintln!("thinking: {}", e["text"]);
    }
    assert_eq!(rec.status, Status::Idle, "{evs:?}");
    assert!(count(&b, &r.id, "thinking") >= 1, "{kinds:?}");
    eng.shutdown();
    a.shutdown();
}

const LIVE_THINK: &str = "Think step by step about which of 391, 437 and 493 are prime, then reply with just the primes.";

/// Start a turn on the adapter directly and collect every event it emits, `partial` included.
fn direct_start(a: &ClaudeAdapter, proj: &str, prompt: &str) -> Vec<Value> {
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let tx = std::sync::Mutex::new(tx);
    let emit: awaito_engine::Emit = Arc::new(move |v| {
        let _ = tx.lock().unwrap().send(v);
    });
    let spec = awaito_engine::RunSpec {
        session: None,
        ..fork_spec(proj, "unused", prompt, None)
    };
    a.start(spec, emit).unwrap();
    let mut evs = vec![];
    while let Ok(v) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
        let end = v["kind"] == "finished" || v["kind"] == "error";
        evs.push(v);
        if end {
            break;
        }
    }
    evs
}

fn delta(index: u64, kind: &str, text: &str, parent: Option<&str>) -> Value {
    let (dt, key) = if kind == "text" {
        ("text_delta", "text")
    } else {
        ("thinking_delta", "thinking")
    };
    serde_json::json!({"type": "stream_event", "parent_tool_use_id": parent, "event": {
        "type": "content_block_delta", "index": index, "delta": {"type": dt, key: text}}})
}

fn block_edge(index: u64, kind: Option<&str>, parent: Option<&str>) -> Value {
    let event = match kind {
        Some(k) => {
            serde_json::json!({"type": "content_block_start", "index": index,
                               "content_block": {"type": k, k: ""}})
        }
        None => serde_json::json!({"type": "content_block_stop", "index": index}),
    };
    serde_json::json!({"type": "stream_event", "parent_tool_use_id": parent, "event": event})
}

#[test]
fn test_stream_events_become_partials_before_the_final_event() {
    use serde_json::json;
    let c = C::new(None, None);
    let prompt = wired(&[
        block_edge(0, Some("thinking"), None),
        delta(0, "thinking", "Check ", None),
        delta(0, "thinking", "391.", None),
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"role": "assistant",
               "model": "claude-fake", "content": [
                   {"type": "thinking", "thinking": "Check 391.", "signature": "S"}]}}),
        block_edge(0, None, None),
        // a subagent's stream never reaches the partial
        block_edge(0, Some("text"), Some("toolu_a")),
        delta(0, "text", "sub words", Some("toolu_a")),
        block_edge(1, Some("text"), None),
        delta(1, "text", "17 x 23", None),
        delta(1, "text", " = 391.", None),
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"role": "assistant",
               "model": "claude-fake", "content": [{"type": "text", "text": "17 x 23 = 391."}]}}),
        block_edge(1, None, None),
        json!({"type": "result", "subtype": "success", "is_error": false,
               "result": "17 x 23 = 391.", "total_cost_usd": 0.0}),
    ]);
    let evs = direct_start(&c.a, &c.b.proj, &prompt);
    let seen: Vec<String> = evs
        .iter()
        .filter(|e| ["partial", "thinking", "text"].contains(&e["kind"].as_str().unwrap()))
        .map(|e| {
            format!(
                "{}:{}",
                e["kind"].as_str().unwrap(),
                e["text"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            "partial:Check ",
            "partial:Check 391.",
            "thinking:Check 391.",
            "partial:17 x 23",
            "partial:17 x 23 = 391.",
            "text:17 x 23 = 391.",
        ],
        "{evs:?}"
    );
    let blocks: Vec<&str> = evs
        .iter()
        .filter(|e| e["kind"] == "partial")
        .map(|e| e["block"].as_str().unwrap())
        .collect();
    assert_eq!(blocks, ["thinking", "thinking", "text", "text"]);
}

#[test]
fn test_fake_stream_shows_partial_in_the_view_mid_turn() {
    let c = C::new(None, None);
    let r = c.start("stream:150");
    let mut texts: Vec<String> = vec![];
    while !c.eng.wait(&r.id, 0.02) {
        let v = serde_json::to_value(c.eng.view(&r.id).unwrap()).unwrap();
        if let Some(t) = v["partial"]["text"].as_str()
            && texts.last().map(String::as_str) != Some(t)
        {
            assert_eq!(v["partial"]["kind"], "text");
            texts.push(t.to_string());
        }
    }
    let argv = &c.argvs()[0];
    assert!(
        argv.iter().any(|a| a == "--include-partial-messages"),
        "{argv:?}"
    );
    assert!(texts.len() >= 2, "partial grew: {texts:?}");
    assert!(
        texts.windows(2).all(|w| w[1].starts_with(&w[0])),
        "{texts:?}"
    );
    let v = serde_json::to_value(c.eng.view(&r.id).unwrap()).unwrap();
    assert!(v.get("partial").is_none(), "cleared at the end: {v}");
    let evs = c.events(&r.id);
    assert!(evs.iter().all(|e| e["kind"] != "partial"));
    let text = evs.iter().rfind(|e| e["kind"] == "text").unwrap();
    assert_eq!(text["text"], "First sentence here. Second one. Third bit.");
}

/// One real turn through `claude` with partial messages on: `View.partial` shows the reply before
/// its `text` event lands. Run with `AWAITO_LIVE_CLAUDE=1 cargo test --test claude live_partial -- --ignored`.
#[test]
#[ignore]
fn test_live_partial() {
    if !live_on() {
        return;
    }
    let (b, a, eng) = live_engine(Arc::default());
    let r = live_start(
        &b,
        &eng,
        "Write four short sentences about rivers. No tools.",
    );
    let mut first: Option<(String, usize)> = None;
    while !eng.wait(&r.id, 0.02) {
        let v = serde_json::to_value(eng.view(&r.id).unwrap()).unwrap();
        if first.is_none()
            && let Some(t) = v["partial"]["text"].as_str()
        {
            first = Some((t.to_string(), count(&b, &r.id, "text")));
        }
    }
    let rec = live_end(&b, &eng, &r.id);
    eprintln!("first partial: {first:?}");
    assert_eq!(rec.status, Status::Idle);
    let (_, texts_then) = first.expect("a partial showed mid-turn");
    assert_eq!(texts_then, 0, "the partial came before the text event");
    assert!(count(&b, &r.id, "text") >= 1);
    eng.shutdown();
    a.shutdown();
}

/// A T3 thread on Claude Code forks natively once its session file is found: the newest file in
/// one of the thread's folders whose first prompt is the thread's.
#[test]
fn test_find_session_by_first_prompt() {
    let c = C::new(None, None);
    let dir = c.b.root.path().join("projects").join(slug(&c.b.proj));
    std::fs::create_dir_all(&dir).unwrap();
    for (id, prompt) in [
        ("s-other", "something else"),
        ("s-mine", "fix the pricing page"),
    ] {
        let lines = [
            serde_json::json!({"type": "summary", "summary": "x"}),
            serde_json::json!({"type": "user", "isMeta": true,
                "message": {"role": "user", "content": "caveat"}}),
            serde_json::json!({"type": "user",
                "message": {"role": "user", "content": [{"type": "text", "text": prompt}]}}),
        ];
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(dir.join(format!("{id}.jsonl")), body.join("\n")).unwrap();
    }
    let dirs = vec!["/nowhere".to_string(), c.b.proj.clone()];
    assert_eq!(
        c.a.find_session(&dirs, "fix the pricing page").as_deref(),
        Some("s-mine")
    );
    assert_eq!(c.a.find_session(&dirs, "never sent"), None);
    assert_eq!(c.a.find_session(&dirs, "  "), None);
    assert!(awaito_engine::adapter_claude::prompt_matches(
        "<ctx>\nfix it\n</ctx>",
        "fix it"
    ));
}
