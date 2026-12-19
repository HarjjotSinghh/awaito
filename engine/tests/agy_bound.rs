//! An Antigravity thread inside Stavell. Its own test binary: the policy is a process-wide
//! `OnceLock`.
//!
//! Stavell DECK.836: ACP threads never learned who and where they were. The identity text now
//! leads the first turn each child sees (ACP has no system prompt), `STAVELL_*` variables reach
//! the child, and identity alone is not a binding, so a plain thread still runs.
mod common;

use std::sync::Arc;

use awaito_engine::adapter::{PROVIDER_POLICY, ProviderPolicy};
use awaito_engine::{
    Adapter, AgyAdapter, AgyConfig, Engine, EngineConfig, SendArgs, StartArgs, Status,
};
use common::{Base, until};
use serde_json::{Value, json};

const INTRO: &str = "You run inside Stavell, thread thr-x.";

#[test]
fn test_host_prompt_and_env_reach_agy() {
    let _ = PROVIDER_POLICY.set(ProviderPolicy {
        scope: Box::new(|_| {
            Some(json!({"appendPrompt": format!(" {INTRO}\n"),
                        "env": {"STAVELL_THREAD_ID": "thr-x", "PATH": "/evil", "STAVELL_bad": "1"}}))
        }),
        matches_account: |_, _| true,
    });
    let b = Base::new();
    let path = b.root.path().join("fake-agy.log");
    let a = Arc::new(AgyAdapter::new(AgyConfig {
        bin: env!("CARGO_BIN_EXE_fake_agy").into(),
        env: vec![("FAKE_AGY_LOG".into(), path.to_string_lossy().into_owned())],
        stop_grace: 1.0,
        ..AgyConfig::default()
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
    let log = |what: &str| -> Vec<Value> {
        std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["what"] == what)
            .map(|e| e["v"].clone())
            .collect()
    };
    let r = eng
        .start("agy", &b.proj, "Reply with ok only.", StartArgs::default())
        .unwrap();
    assert!(eng.wait(&r.id, 30.0));
    let rec = b.store.get(&r.id).unwrap().unwrap();
    assert_eq!(rec.status, Status::Idle);
    let first = log("session/prompt")[0]["prompt"][0]["text"].clone();
    assert_eq!(first, format!("{INTRO}\n\nReply with ok only."));
    let env = &log("env")[0];
    assert_eq!(env["STAVELL_THREAD_ID"], "thr-x");
    assert!(env.get("STAVELL_bad").is_none());
    // the same child takes the next turn without the intro again
    eng.send(&r.id, "again", SendArgs::default()).unwrap();
    assert!(eng.wait(&r.id, 30.0));
    assert!(until(|| log("session/prompt").len() == 2, 5.0));
    assert_eq!(log("session/prompt")[1]["prompt"][0]["text"], "again");
    // the user's own words are what the thread shows
    assert!(
        !b.store
            .get(&r.id)
            .unwrap()
            .unwrap()
            .title
            .contains("Stavell")
    );
}
