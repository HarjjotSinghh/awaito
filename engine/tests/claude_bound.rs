//! A Claude thread with a desktop tool binding (`ProviderPolicy` gives it `--mcp-config`). Its
//! own test binary: the policy is a process-wide `OnceLock`.
//!
//! Stavell 18 Dec: every follow-up in a bound thread restarted claude, and a follow-up sent while
//! subagents ran was refused with "Wait for background work before attaching tools", shown as
//! "Session ended unexpectedly". The child is restarted only when the binding changes, and never
//! under running background work.
mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use awaito_engine::adapter::{PROVIDER_POLICY, ProviderPolicy};
use awaito_engine::{
    Adapter, ClaudeAdapter, ClaudeConfig, Engine, EngineConfig, Record, SendArgs, StartArgs, Status,
};
use common::{Base, until};
use serde_json::{Value, json};

/// The MCP config each test binds, by project path (tests run in parallel).
static BOUND: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());
/// Extra host keys per project path (appendPrompt, env).
static EXTRA: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

fn same(a: &str, b: &str) -> bool {
    let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    canon(a) == canon(b)
}

fn install_policy() {
    let _ = PROVIDER_POLICY.set(ProviderPolicy {
        scope: Box::new(|rec| {
            let bound = BOUND.lock().unwrap();
            bound
                .iter()
                .find(|(p, _)| same(p, &rec.project.path))
                .map(|(p, f)| {
                    let mut scope = json!({"claudeConfig": f});
                    if let Some((_, extra)) = EXTRA.lock().unwrap().iter().find(|(q, _)| q == p) {
                        for (k, v) in extra.as_object().unwrap() {
                            scope[k] = v.clone();
                        }
                    }
                    scope
                })
        }),
        matches_account: |_, _| true,
    });
}

struct C {
    b: Base,
    eng: Engine,
    log: PathBuf,
    config: PathBuf,
}

impl C {
    fn new() -> C {
        install_policy();
        let b = Base::new();
        let log = b.root.path().join("fake-claude.log");
        let config = b.root.path().join("mcp.json");
        std::fs::write(&config, r#"{"mcpServers":{"stavell":{"command":"a"}}}"#).unwrap();
        BOUND.lock().unwrap().push((b.proj.clone(), config.clone()));
        let cfg = ClaudeConfig {
            bin: env!("CARGO_BIN_EXE_fake_claude").into(),
            env: vec![
                ("CLAUDE_CONFIG_DIR".into(), b.root_str()),
                ("FAKE_CLAUDE_LOG".into(), log.to_string_lossy().into_owned()),
            ],
            stop_grace: 1.0,
            ..ClaudeConfig::default()
        };
        let a: Arc<dyn Adapter> = Arc::new(ClaudeAdapter::new(cfg));
        let config_e = EngineConfig {
            stop_grace: 2.0,
            ..EngineConfig::default()
        };
        let eng = Engine::with_config(b.store.clone(), vec![a], config_e).unwrap();
        C {
            b,
            eng,
            log,
            config,
        }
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

    fn argvs(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["what"] == "argv")
            .map(|e| serde_json::from_value(e["v"].clone()).unwrap_or_default())
            .collect()
    }

    fn wait(&self, tid: &str) -> Record {
        assert!(self.eng.wait(tid, 30.0), "turn did not end");
        self.get(tid)
    }
}

fn mcp_arg(argv: &[String]) -> Option<&String> {
    argv.iter().find(|a| a.starts_with("--mcp-config="))
}

fn share(c: &C) {
    EXTRA.lock().unwrap().push((
        c.b.proj.clone(),
        json!({"sharedMcpConfig":"shared.json", "sharedMcpRevision":["v1"]}),
    ));
}

fn revoke(c: &C) {
    EXTRA.lock().unwrap().retain(|(p, _)| p != &c.b.proj);
}

#[test]
fn test_shared_tools_coexist_and_revoke_on_resume() {
    let c = C::new();
    share(&c);
    let r = c
        .eng
        .start("claude", &c.b.proj, "hi", StartArgs::default())
        .unwrap();
    c.wait(&r.id);
    revoke(&c);
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    c.wait(&r.id);
    let args = c.argvs();
    assert_eq!(args.len(), 2);
    for (i, argv) in args.iter().enumerate() {
        assert!(argv.contains(&format!("--mcp-config={}", c.config.display())));
        assert_eq!(
            argv.contains(&"--mcp-config=shared.json".to_string()),
            i == 0
        );
    }
}

#[test]
fn test_revoked_shared_tools_block_followup_during_background_work() {
    let c = C::new();
    share(&c);
    let r = c
        .eng
        .start("claude", &c.b.proj, "bg:0", StartArgs::default())
        .unwrap();
    assert!(until(|| c.get(&r.id).status == Status::Waiting, 10.0));
    revoke(&c);
    assert!(c.eng.send(&r.id, "hi", SendArgs::default()).is_err());
    assert_eq!(c.argvs().len(), 1);
}

#[test]
fn test_bound_thread_keeps_its_child_across_turns() {
    let c = C::new();
    let r = c
        .eng
        .start("claude", &c.b.proj, "hello", StartArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.last_agent, "echo: hello");
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    let r = c.wait(&r.id);
    assert_eq!(r.last_agent, "echo: again");
    let argvs = c.argvs();
    assert_eq!(
        argvs.len(),
        1,
        "an unchanged binding must not restart claude"
    );
    assert!(mcp_arg(&argvs[0]).is_some(), "{argvs:?}");
}

#[test]
fn test_changed_binding_restarts_an_idle_child() {
    let c = C::new();
    let r = c
        .eng
        .start("claude", &c.b.proj, "hello", StartArgs::default())
        .unwrap();
    let r = c.wait(&r.id);
    std::fs::write(&c.config, r#"{"mcpServers":{"stavell":{"command":"b"}}}"#).unwrap();
    c.eng.send(&r.id, "again", SendArgs::default()).unwrap();
    let r2 = c.wait(&r.id);
    assert_eq!(r2.last_agent, "echo: again");
    let argvs = c.argvs();
    assert_eq!(argvs.len(), 2, "the new tools need a new child");
    assert!(mcp_arg(&argvs[1]).is_some());
    assert!(argvs[1].iter().any(|a| a == "--resume"), "{argvs:?}");
}

/// The reported case: subagents still run after the turn, the user sends a follow-up.
#[test]
fn test_follow_up_with_background_work_is_sent() {
    let c = C::new();
    let r = c
        .eng
        .start("claude", &c.b.proj, "bg:0", StartArgs::default())
        .unwrap();
    assert!(
        until(|| c.get(&r.id).status == Status::Waiting, 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    c.eng
        .send(&r.id, "still there?", SendArgs::default())
        .unwrap();
    assert!(
        until(|| c.get(&r.id).last_agent == "echo: still there?", 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    assert_eq!(c.argvs().len(), 1, "the child running subagents stays");
    assert!(
        !c.kinds(&r.id).iter().any(|k| k == "error"),
        "{:?}",
        c.kinds(&r.id)
    );
}

/// A binding that changes while subagents run waits for the next child instead of refusing.
#[test]
fn test_changed_binding_waits_for_background_work() {
    let c = C::new();
    let r = c
        .eng
        .start("claude", &c.b.proj, "bg:0", StartArgs::default())
        .unwrap();
    assert!(
        until(|| c.get(&r.id).status == Status::Waiting, 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    std::fs::write(&c.config, r#"{"mcpServers":{"stavell":{"command":"b"}}}"#).unwrap();
    c.eng.send(&r.id, "hi", SendArgs::default()).unwrap();
    assert!(
        until(|| c.get(&r.id).last_agent == "echo: hi", 10.0),
        "{:?}",
        c.kinds(&r.id)
    );
    assert_eq!(c.argvs().len(), 1);
    assert!(
        !c.kinds(&r.id).iter().any(|k| k == "error"),
        "{:?}",
        c.kinds(&r.id)
    );
}

/// Stavell orchestration v2 B: the desktop tells the agent who and where it is, once, through
/// `--append-system-prompt`, and hands `STAVELL_*` variables to the child (nothing else).
#[test]
fn test_host_prompt_and_env_reach_claude() {
    let c = C::new();
    EXTRA.lock().unwrap().push((
        c.b.proj.clone(),
        json!({"appendPrompt": "You run inside Stavell, thread thr-x.",
               "env": {"STAVELL_THREAD_ID": "thr-x", "PATH": "/evil", "STAVELL_bad": "1", "STAVELL_N": 3}}),
    ));
    let r = c
        .eng
        .start("claude", &c.b.proj, "hello", StartArgs::default())
        .unwrap();
    c.wait(&r.id);
    let argv = &c.argvs()[0];
    let prompts: Vec<_> = argv
        .iter()
        .filter(|a| a.starts_with("--append-system-prompt="))
        .collect();
    assert_eq!(prompts.len(), 1, "{argv:?}");
    assert!(prompts[0].ends_with("You run inside Stavell, thread thr-x."));
    let env: Vec<Value> = std::fs::read_to_string(&c.log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["what"] == "env")
        .map(|e| e["v"].clone())
        .collect();
    // only the bound names arrive (a test run inside Stavell may inherit other STAVELL_* names)
    let got = &env[0];
    assert_eq!(got["STAVELL_THREAD_ID"], "thr-x");
    assert!(got.get("STAVELL_bad").is_none() && got.get("STAVELL_N").is_none());
}
