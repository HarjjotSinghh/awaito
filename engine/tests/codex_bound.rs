//! A Codex thread with a desktop binding. Its own test binary: the policy is a process-wide
//! `OnceLock`.
//!
//! Stavell orchestration gaps B: Codex threads got the Stavell tools but never learned who and
//! where they were, because the Codex adapter ignored `appendPrompt` and `env`. The prompt now goes
//! in as `developerInstructions` on start and resume, and `STAVELL_*` variables reach the child.
mod common;

use std::path::PathBuf;
use std::sync::Arc;

use awaito_engine::adapter::{PROVIDER_POLICY, ProviderPolicy};
use awaito_engine::{
    Adapter, CodexAdapter, CodexConfig, Engine, EngineConfig, SendArgs, StartArgs, Status,
};
use common::{Base, until};
use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex/0.172.0");
const PROMPT: &str = "You run inside Stavell, thread thr-x.";

static REVOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn install_policy() {
    let _ = PROVIDER_POLICY.set(ProviderPolicy {
        scope: Box::new(|_| {
            if REVOKED.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            Some(json!({
                "servers": {"stavell": {"command": "stavell", "args": ["--orchestration-mcp"]}},
                "appendPrompt": format!("  {PROMPT}\n"),
                "env": {"STAVELL_THREAD_ID": "thr-x", "PATH": "/evil", "STAVELL_bad": "1", "STAVELL_N": 3},
            }))
        }),
        matches_account: |_, _| true,
    });
}

fn log(path: &PathBuf, what: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["what"] == what)
        .map(|e| e["v"].clone())
        .collect()
}

#[test]
fn test_host_prompt_and_env_reach_codex() {
    install_policy();
    let b = Base::new();
    let path = b.root.path().join("fake-codex.log");
    let a = Arc::new(CodexAdapter::new(CodexConfig {
        bin: env!("CARGO_BIN_EXE_fake_codex").into(),
        env: vec![
            ("CODEX_HOME".into(), b.root_str()),
            ("FAKE_CODEX_LOG".into(), path.to_string_lossy().into_owned()),
        ],
        stop_grace: 1.0,
        codex_home: Some(PathBuf::from(FIXTURES)),
        ..CodexConfig::default()
    }));
    let dyn_a: Arc<dyn Adapter> = a.clone();
    let eng = Engine::with_config(
        b.store.clone(),
        vec![dyn_a],
        EngineConfig {
            stop_grace: 2.0,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let r = eng
        .start("codex", &b.proj, "count to 300", StartArgs::default())
        .unwrap();
    assert!(until(|| !log(&path, "turn/start").is_empty(), 10.0));
    let start = &log(&path, "thread/start")[0];
    assert_eq!(start["developerInstructions"], PROMPT);
    assert!(start["config"]["mcp_servers"]["stavell"].is_object());
    // only the bound names arrive (a test run inside Stavell may inherit other STAVELL_* names)
    let got = &log(&path, "env")[0];
    assert_eq!(got["STAVELL_THREAD_ID"], "thr-x");
    assert!(got.get("STAVELL_bad").is_none() && got.get("STAVELL_N").is_none());
    // a restarted child reopens the thread with the same instructions
    eng.stop(&r.id, None).unwrap();
    assert!(eng.wait(&r.id, 30.0));
    assert!(until(|| !a.is_running(&r.id), 5.0));
    eng.send(&r.id, "Reply with OK", SendArgs::default())
        .unwrap();
    assert!(eng.wait(&r.id, 30.0));
    assert_eq!(b.store.get(&r.id).unwrap().unwrap().status, Status::Idle);
    let resume = &log(&path, "thread/resume")[0];
    assert_eq!(resume["developerInstructions"], PROMPT);
    assert_eq!(log(&path, "env").len(), 2);

    // Losing the entire desktop scope must also retire a child with servers.
    assert!(a.is_running(&r.id));
    REVOKED.store(true, std::sync::atomic::Ordering::SeqCst);
    eng.send(&r.id, "Reply with OK", SendArgs::default()).unwrap();
    assert!(eng.wait(&r.id, 30.0));
    let resumes = log(&path, "thread/resume");
    assert_eq!(resumes.len(), 2);
    assert!(resumes[1]["config"]["mcp_servers"].is_null());
}
