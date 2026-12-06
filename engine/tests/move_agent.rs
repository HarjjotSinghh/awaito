//! Moving a thread to another agent (ROADMAP M2): `Engine::move_to` against the fake `claude`
//! (src/bin/fake_claude.rs) and the fake `codex app-server` (src/bin/fake_codex.rs). No live call.
mod common;

use std::path::PathBuf;
use std::sync::Arc;

use awaito_engine::{
    Adapter, ClaudeAdapter, ClaudeConfig, CodexAdapter, CodexConfig, Engine, EngineConfig,
    ErrorCode, Patch, Record, StartArgs, Status,
};
use common::Base;
use serde_json::Value;

const CODEX_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex/0.172.0");

struct M {
    b: Base,
    eng: Engine,
}

impl M {
    /// Both agents; `claude_bin` replaces the fake claude (a missing binary makes it unavailable).
    fn new(claude_bin: Option<&str>) -> M {
        let b = Base::new();
        let claude = ClaudeConfig {
            bin: claude_bin
                .map(PathBuf::from)
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_fake_claude").into()),
            env: vec![
                ("CLAUDE_CONFIG_DIR".into(), b.root_str()),
                (
                    "FAKE_CLAUDE_LOG".into(),
                    b.root
                        .path()
                        .join("fake-claude.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            ],
            stop_grace: 1.0,
            ..ClaudeConfig::default()
        };
        let codex = CodexConfig {
            bin: env!("CARGO_BIN_EXE_fake_codex").into(),
            env: vec![
                ("CODEX_HOME".into(), b.root_str()),
                (
                    "FAKE_CODEX_LOG".into(),
                    b.root
                        .path()
                        .join("fake-codex.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            ],
            stop_grace: 1.0,
            codex_home: Some(PathBuf::from(CODEX_FIXTURES)),
            ..CodexConfig::default()
        };
        let adapters: Vec<Arc<dyn Adapter>> = vec![
            Arc::new(ClaudeAdapter::new(claude)),
            Arc::new(CodexAdapter::new(codex)),
        ];
        let config = EngineConfig {
            stop_grace: 2.0,
            ..EngineConfig::default()
        };
        let eng = Engine::with_config(b.store.clone(), adapters, config).unwrap();
        M { b, eng }
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn wait(&self, tid: &str) -> Record {
        assert!(self.eng.wait(tid, 30.0), "turn did not end");
        self.get(tid)
    }

    fn first_user(&self, tid: &str) -> String {
        self.b
            .store
            .events(tid, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e["kind"] == "user")
            .and_then(|e| e["text"].as_str().map(String::from))
            .unwrap_or_default()
    }
}

fn link(v: &Option<Value>) -> (String, String) {
    let v = v.as_ref().expect("a link");
    (
        v["id"].as_str().unwrap_or("").into(),
        v["agent"].as_str().unwrap_or("").into(),
    )
}

#[test]
fn a_thread_at_its_usage_limit_moves_to_claude_and_both_link() {
    let m = M::new(None);
    let r = m
        .eng
        .start(
            "codex",
            &m.b.proj,
            "hit the limit",
            StartArgs::default().title("Ship the pricing page"),
        )
        .unwrap();
    let r = m.wait(&r.id);
    assert_eq!(r.status, Status::Paused);
    assert_eq!(
        r.limit.as_ref().unwrap().info.as_ref().unwrap()["reason"],
        "usage_limit"
    );
    m.b.store
        .update(
            &r.id,
            Patch {
                auto_resume: Some(true),
                ..Patch::default()
            },
        )
        .unwrap();

    let summary = "You pick up a thread that started in Codex.\n\nNext step: fix the rounding.";
    let (old, new) = m
        .eng
        .move_to(&r.id, "claude", Some(summary), Some("mv-1"))
        .unwrap();
    assert_eq!(new.agent, "claude");
    assert_eq!(new.project.path, old.project.path);
    assert_eq!(new.title, "Ship the pricing page");
    assert_eq!(link(&old.moved_to), (new.id.clone(), "claude".into()));
    assert_eq!(link(&new.moved_from), (old.id.clone(), "codex".into()));
    assert_eq!(
        old.status,
        Status::Idle,
        "a paused thread is no longer paused once it moved"
    );
    assert!(
        !old.auto_resume && old.resume_at.is_none(),
        "the old thread never resumes on its own"
    );
    assert_eq!(
        m.first_user(&new.id),
        summary,
        "the new thread starts on the summary"
    );

    let new = m.wait(&new.id);
    assert_eq!(new.status, Status::Idle);
    assert!(
        new.last_agent.contains("fix the rounding"),
        "{}",
        new.last_agent
    );
    assert!(new.moved_from.is_some(), "the link survives the turn");
    assert!(m.get(&old.id).moved_to.is_some());

    // the same command again returns the same pair; another move is refused
    let (_, again) = m
        .eng
        .move_to(&r.id, "claude", Some(summary), Some("mv-1"))
        .unwrap();
    assert_eq!(again.id, new.id);
    let e = m
        .eng
        .move_to(&r.id, "claude", Some(summary), Some("mv-2"))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BadRequest);
    assert!(e.message.contains("already moved"), "{}", e.message);
}

#[test]
fn a_busy_thread_stops_before_the_move_and_a_missing_summary_is_built() {
    let m = M::new(None);
    let r = m
        .eng
        .start(
            "codex",
            &m.b.proj,
            "count to 300",
            StartArgs::default().title("Count"),
        )
        .unwrap();
    assert!(common::until(
        || m.get(&r.id).status == Status::Running,
        10.0
    ));
    let (old, new) = m.eng.move_to(&r.id, "claude", None, None).unwrap();
    assert_eq!(new.agent, "claude");
    assert!(old.moved_to.is_some());
    let old = m.wait(&old.id);
    assert_eq!(old.status, Status::Stopped, "the running turn was stopped");
    let first = m.first_user(&new.id);
    assert!(
        first.starts_with("You pick up a thread that started in codex: \"Count\"."),
        "{first}"
    );
    assert!(first.contains("The request: count to 300"), "{first}");
    m.wait(&new.id);
}

#[test]
fn a_move_is_refused_for_the_same_agent_an_unknown_one_and_a_read_only_session() {
    let m = M::new(None);
    let r = m
        .eng
        .start("claude", &m.b.proj, "hello", StartArgs::default())
        .unwrap();
    let r = m.wait(&r.id);
    let same = m.eng.move_to(&r.id, "claude", Some("x"), None).unwrap_err();
    assert_eq!(same.code, ErrorCode::BadRequest);
    let unknown = m.eng.move_to(&r.id, "gemini", Some("x"), None).unwrap_err();
    assert_eq!(unknown.code, ErrorCode::UnknownAgent);
    let missing = m
        .eng
        .move_to("thr-000000000000", "codex", Some("x"), None)
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    m.b.store
        .update(
            &r.id,
            Patch {
                read_only: Some(true),
                ..Patch::default()
            },
        )
        .unwrap();
    let ro = m.eng.move_to(&r.id, "codex", Some("x"), None).unwrap_err();
    assert_eq!(ro.code, ErrorCode::ReadOnly);
    assert!(
        m.get(&r.id).moved_to.is_none(),
        "a refused move links nothing"
    );
    assert_eq!(
        m.b.store.list(&Default::default()).len(),
        1,
        "and starts nothing"
    );
}

#[test]
fn a_move_to_an_agent_that_is_not_available_is_refused() {
    let m = M::new(Some("/nonexistent/awaito-test/claude"));
    let r = m
        .eng
        .start("codex", &m.b.proj, "hit the limit", StartArgs::default())
        .unwrap();
    let r = m.wait(&r.id);
    let e = m.eng.move_to(&r.id, "claude", Some("x"), None).unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable, "{}", e.message);
    let r = m.get(&r.id);
    assert!(r.moved_to.is_none());
    assert_eq!(r.status, Status::Paused, "the thread stays as it was");
}
