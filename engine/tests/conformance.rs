//! Port of `ConformanceTests` in core/tests/test_engine.py: the scenario list every adapter must pass
//! (ENGINE.md, "Conformance"). It runs on the fake adapter (top-level tests, 1:1 with Python) and on
//! the Claude Code adapter driven by the fake claude binary (`mod claude`), and on the T3 Code adapter
//! driven by the fake t3 binary (`mod t3`).
mod common;

use std::sync::Arc;

use awaito_engine::fake::{FakeAdapter, FakeOptions};
use awaito_engine::{
    Adapter, Answer, ClaudeAdapter, ClaudeConfig, Decision, Engine, EngineConfig, EngineError,
    Filter, Record, SendArgs, Source, StartArgs, Status, T3Adapter, T3Config,
};
use common::{Base, until};

/// The fake adapter's scripts. The fake claude binary reads the same words.
fn script(scenario: &str) -> &'static str {
    match scenario {
        "text_turn" => "hello",
        "tool_turn" => "tool:Edit x",
        "long_turn" => "sleep:30 x",
        "permission" => "ask:permission x",
        "question" => "ask:question x",
        "limit" => "limitblock x",
        "crash" => "crash x",
        _ => panic!("no scenario {scenario}"),
    }
}

struct T {
    b: Base,
    a: Arc<dyn Adapter>,
    eng: Engine,
}

impl T {
    fn with(b: Base, a: Arc<dyn Adapter>) -> T {
        let config = EngineConfig {
            stop_grace: 1.0,
            ..EngineConfig::default()
        };
        let eng = Engine::with_config(b.store.clone(), vec![a.clone()], config).unwrap();
        T { b, a, eng }
    }

    fn new() -> T {
        let a = Arc::new(FakeAdapter::with(
            "conf",
            FakeOptions {
                preset_session: true,
                ..FakeOptions::default()
            },
        ));
        T::with(Base::new(), a)
    }

    /// The Claude Code adapter, pointed at the fake claude binary.
    fn claude() -> T {
        let b = Base::new();
        let cfg = ClaudeConfig {
            bin: env!("CARGO_BIN_EXE_fake_claude").into(),
            env: vec![("CLAUDE_CONFIG_DIR".into(), b.root_str())],
            stop_grace: 1.0,
            ..ClaudeConfig::default()
        };
        let a: Arc<dyn Adapter> = Arc::new(ClaudeAdapter::named("conf", cfg));
        T::with(b, a)
    }

    /// The T3 Code adapter, pointed at the fake t3 binary. Its state and argv log live in the temp
    /// root.
    fn t3() -> T {
        let b = Base::new();
        let state = format!("{}/t3state", b.root_str());
        std::fs::create_dir_all(&state).unwrap();
        let cfg = T3Config {
            bin: env!("CARGO_BIN_EXE_fake_t3").into(),
            env: vec![
                ("FAKE_T3_DIR".into(), state),
                ("FAKE_T3_LOG".into(), format!("{}/t3.log", b.root_str())),
            ],
            poll: 0.05,
            settle: 5.0,
            ..T3Config::default()
        };
        let a: Arc<dyn Adapter> = Arc::new(T3Adapter::named("conf", cfg));
        T::with(b, a)
    }

    fn go(&self, scenario: &str) -> Result<Record, EngineError> {
        self.eng.start(
            self.a.name(),
            &self.b.proj,
            script(scenario),
            StartArgs::default(),
        )
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn kinds(&self, tid: &str) -> Vec<String> {
        self.b
            .store
            .events(tid, None, None)
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

fn text_turn_and_resume(t: &T) {
    let r = t.go("text_turn").unwrap();
    assert!(t.eng.wait(&r.id, 30.0));
    let r = t.get(&r.id);
    assert_eq!((r.status, r.turns), (Status::Idle, 1));
    assert!(r.session.as_deref().is_some_and(|s| !s.is_empty()) && !r.last_agent.is_empty());
    t.eng
        .send(&r.id, script("text_turn"), SendArgs::default())
        .unwrap();
    assert!(t.eng.wait(&r.id, 30.0));
    assert_eq!(t.get(&r.id).session, r.session);
}

fn tool_turn(t: &T) {
    let r = t.go("tool_turn").unwrap();
    assert!(t.eng.wait(&r.id, 30.0));
    assert!(t.kinds(&r.id).iter().any(|k| k == "tool"));
}

fn interrupt(t: &T) {
    let r = t.go("long_turn").unwrap();
    assert!(until(|| t.get(&r.id).status == Status::Running, 5.0));
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 30.0));
    assert_eq!(t.get(&r.id).status, Status::Stopped);
}

fn permission_and_question(t: &T) {
    for (scenario, answer) in [
        ("permission", Answer::new(Decision::Accept)),
        ("question", Answer::text("go")),
    ] {
        let r = t.go(scenario).unwrap();
        assert!(until(|| t.get(&r.id).status == Status::Waiting, 5.0));
        let req = t.get(&r.id).requests[0].clone();
        t.eng
            .respond(&r.id, &req.id, &answer, Source::Human, None)
            .unwrap();
        assert!(t.eng.wait(&r.id, 30.0));
        assert_eq!(t.get(&r.id).status, Status::Idle);
    }
}

fn limit(t: &T) {
    let r = t.go("limit").unwrap();
    assert!(t.eng.wait(&r.id, 30.0));
    assert_eq!(t.get(&r.id).status, Status::Paused);
}

fn crash_exit(t: &T) {
    // The fake fails start itself; a process adapter may only see the crash once the child exits.
    if let Ok(r) = t.go("crash") {
        assert!(t.eng.wait(&r.id, 30.0));
    }
    assert_eq!(t.b.store.list(&Filter::default())[0].status, Status::Error);
}

fn exactly_one_end_per_turn(t: &T) {
    let r = t.go("text_turn").unwrap();
    assert!(t.eng.wait(&r.id, 30.0));
    let ends = t
        .kinds(&r.id)
        .into_iter()
        .filter(|k| k == "finished" || k == "error")
        .count();
    assert_eq!(ends, 1);
}

macro_rules! scenarios {
    ($make:path) => {
        #[test]
        fn test_text_turn_and_resume() {
            super::text_turn_and_resume(&$make());
        }

        #[test]
        fn test_tool_turn() {
            super::tool_turn(&$make());
        }

        #[test]
        fn test_interrupt() {
            super::interrupt(&$make());
        }

        #[test]
        fn test_permission_and_question() {
            super::permission_and_question(&$make());
        }

        #[test]
        fn test_limit() {
            super::limit(&$make());
        }

        #[test]
        fn test_crash_exit() {
            super::crash_exit(&$make());
        }

        #[test]
        fn test_exactly_one_end_per_turn() {
            super::exactly_one_end_per_turn(&$make());
        }
    };
}

/// The fake adapter, under the Python test names.
mod fake {
    use super::T;
    scenarios!(T::new);
}

/// The Claude Code adapter with the fake claude binary.
mod claude {
    use super::T;
    scenarios!(T::claude);
}

/// The T3 Code adapter with the fake t3 binary. The t3 command line has no stop, interrupt or answer
/// verb and reports no tool steps or limits, so `tool_turn`, `interrupt`, `permission_and_question`
/// and `limit` do not apply; the scenarios below check what it does instead.
mod t3 {
    use super::*;
    use awaito_engine::{ErrorCode, ResponseCapability, SendMode};
    use serde_json::json;

    fn t() -> T {
        T::t3()
    }

    #[test]
    fn test_text_turn_and_resume() {
        super::text_turn_and_resume(&t());
    }

    #[test]
    fn test_crash_exit() {
        super::crash_exit(&t());
    }

    #[test]
    fn test_exactly_one_end_per_turn() {
        super::exactly_one_end_per_turn(&t());
    }

    /// A T3 thread on a provider with no native fork forks from its transcript: the fork's first
    /// send starts a new T3 thread whose prompt carries the conversation, once.
    #[test]
    fn test_fork_from_the_transcript() {
        let t = t();
        let r = t.go("text_turn").unwrap();
        assert!(t.eng.wait(&r.id, 30.0));
        let f = t.eng.fork(&r.id, None, None).unwrap();
        assert_eq!(f.agent, "conf");
        assert_eq!(f.session, None);
        assert_eq!(
            f.forked_from,
            Some(serde_json::json!({"threadId": r.id, "at": null, "mode": "transcript"}))
        );
        t.eng.send(&f.id, "after", SendArgs::default()).unwrap();
        assert!(t.eng.wait(&f.id, 30.0));
        let f2 = t.get(&f.id);
        assert!(f2.session.as_deref().is_some_and(|s| !s.is_empty()));
        assert_ne!(f2.session, t.get(&r.id).session, "a new T3 thread");
        // the fake echoes the prompt it got
        let echo =
            t.b.store
                .events(&f.id, None, None)
                .unwrap()
                .into_iter()
                .rev()
                .filter(|e| e["kind"] == "text")
                .find_map(|e| e["text"].as_str().map(String::from))
                .unwrap();
        assert!(echo.starts_with("echo: This thread is a fork"), "{echo}");
        assert!(echo.contains("User: hello\nAgent: echo: hello"), "{echo}");
        assert!(echo.ends_with("New message:\nafter"), "{echo}");
        t.eng.send(&f.id, "again", SendArgs::default()).unwrap();
        assert!(t.eng.wait(&f.id, 30.0));
        assert_eq!(t.get(&f.id).last_agent, "echo: again");
        assert_eq!(t.get(&f.id).session, f2.session);
    }

    /// Stop is refused (no CLI verb): the thread keeps running and its turn ends as usual.
    #[test]
    fn test_stop_is_refused_and_the_turn_ends() {
        let t = t();
        let r = t
            .eng
            .start("conf", &t.b.proj, "sleep:1", StartArgs::default())
            .unwrap();
        assert!(until(|| t.get(&r.id).status == Status::Running, 5.0));
        let e = t.eng.stop(&r.id, None).unwrap_err();
        assert_eq!(e.code, ErrorCode::Adapter);
        assert!(t.eng.wait(&r.id, 30.0));
        assert_eq!(t.get(&r.id).status, Status::Idle);
    }

    /// A T3 thread waiting on a person shows one not_resumable request; it is answered in T3 Code.
    #[test]
    fn test_waiting_in_t3_is_a_not_resumable_request() {
        let t = t();
        let r = t.go("permission").unwrap();
        assert!(until(|| t.get(&r.id).status == Status::Waiting, 10.0));
        let req = t.get(&r.id).requests[0].clone();
        assert_eq!(req.response_capability, ResponseCapability::NotResumable);
        let answer = Answer::new(Decision::Accept);
        assert!(
            t.eng
                .respond(&r.id, &req.id, &answer, Source::Human, None)
                .is_err()
        );
        assert!(t.eng.wait(&r.id, 30.0));
        let done = t.get(&r.id);
        assert_eq!(done.status, Status::Idle);
        assert!(done.requests.is_empty());
        assert!(t.kinds(&r.id).iter().any(|k| k == "request_closed"));
    }

    /// T3 reports `waiting` with a background task or a thread wait after the reply. The turn stays
    /// open, the now line says what it waits on, and the turn ends once T3 is done.
    #[test]
    fn test_background_task_and_thread_wait_keep_the_turn_open() {
        for (prompt, note) in [
            ("bg:1.2", "Waiting on a background task"),
            ("tw:1.2", "Waiting on another thread"),
        ] {
            let t = t();
            let r = t
                .eng
                .start("conf", &t.b.proj, prompt, StartArgs::default())
                .unwrap();
            assert!(
                until(|| t.get(&r.id).activity == note, 10.0),
                "{prompt}: {:?}",
                t.get(&r.id)
            );
            let mid = t.get(&r.id);
            assert_eq!((mid.status, mid.turns), (Status::Running, 0), "{prompt}");
            assert_eq!(mid.last_agent, format!("echo: {prompt}"));
            assert!(!t.kinds(&r.id).iter().any(|k| k == "finished"));
            assert!(t.eng.wait(&r.id, 30.0));
            let done = t.get(&r.id);
            assert_eq!((done.status, done.turns), (Status::Idle, 1), "{prompt}");
            assert_eq!(done.activity, "");
            // the now line comes as an `activity` event, set and then cleared; no fake tool event
            let kinds = t.kinds(&r.id);
            assert_eq!(
                kinds.iter().filter(|k| *k == "activity").count(),
                2,
                "{kinds:?}"
            );
            assert!(!kinds.iter().any(|k| k == "tool"));
        }
    }

    /// A send while T3 is busy is its next turn: both turns end, one end each.
    #[test]
    fn test_queue_send_mid_turn() {
        let t = t();
        let r = t
            .eng
            .start("conf", &t.b.proj, "sleep:0.6", StartArgs::default())
            .unwrap();
        let queued = SendArgs {
            mode: Some(SendMode::Queue),
            ..SendArgs::default()
        };
        t.eng.send(&r.id, "second", queued).unwrap();
        assert!(t.eng.wait(&r.id, 30.0));
        assert!(until(|| t.get(&r.id).turns == 2, 10.0));
        let done = t.get(&r.id);
        assert_eq!(done.status, Status::Idle);
        assert_eq!(done.last_agent, "echo: second");
        let ends = t.kinds(&r.id).iter().filter(|k| *k == "finished").count();
        assert_eq!(ends, 2);
    }

    #[test]
    fn test_failed_run_is_an_error() {
        let t = t();
        let r = t
            .eng
            .start("conf", &t.b.proj, "fail", StartArgs::default())
            .unwrap();
        assert!(t.eng.wait(&r.id, 30.0));
        assert_eq!(t.get(&r.id).status, Status::Error);
    }

    /// A start that fails after T3 made the thread (a timeout) finds it by title and start time, so
    /// the record still gets its session and the turn goes on; one T3 thread, one row. Without a
    /// title there is nothing safe to match, so the start is an error.
    #[test]
    fn test_lost_start_is_found_by_title_and_time() {
        let t = t();
        let titled = StartArgs {
            options: json!({"title": "Lost start"}).as_object().cloned(),
            ..StartArgs::default()
        };
        let r = t.eng.start("conf", &t.b.proj, "lost one", titled).unwrap();
        assert!(t.eng.wait(&r.id, 30.0));
        let done = t.get(&r.id);
        assert_eq!(done.status, Status::Idle, "{done:?}");
        assert!(
            done.session
                .as_deref()
                .is_some_and(|s| s.starts_with("fake-"))
        );
        assert_eq!(done.last_agent, "echo: lost one");
        let r2 = t
            .eng
            .start("conf", &t.b.proj, "lost two", StartArgs::default())
            .unwrap();
        assert!(t.eng.wait(&r2.id, 30.0));
        let bad = t.get(&r2.id);
        assert_eq!(bad.status, Status::Error);
        assert!(bad.session.is_none());
    }

    /// The record carries the T3 thread id as its session; provider, model and title reach
    /// `t3 thread start`.
    #[test]
    fn test_session_is_the_t3_thread_and_options_reach_argv() {
        let t = t();
        let args = StartArgs {
            model: Some("gpt-x".into()),
            options: json!({"provider": "codex", "title": "Docs pass"})
                .as_object()
                .cloned(),
            ..StartArgs::default()
        };
        let r = t.eng.start("conf", &t.b.proj, "hello", args).unwrap();
        assert!(t.eng.wait(&r.id, 30.0));
        let done = t.get(&r.id);
        let session = done.session.clone().unwrap();
        assert!(session.starts_with("fake-"), "{session}");
        assert_eq!(done.model.as_deref(), Some("gpt-x"));
        let log = std::fs::read_to_string(format!("{}/t3.log", t.b.root_str())).unwrap();
        let start = log
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|v| v["argv"][1] == json!("start"))
            .unwrap();
        assert_eq!(
            start["argv"],
            json!([
                "thread",
                "start",
                done.project.path,
                "-",
                "--provider",
                "codex",
                "--model",
                "gpt-x",
                "--title",
                "Docs pass",
                "--json"
            ])
        );
    }
}
