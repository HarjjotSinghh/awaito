//! awaito_ask items for engine threads (src/items.rs, M1 step 5): an open item written by
//! core/mcp_server.py for one of the engine's threads becomes a `question` request with
//! `response_capability: "message"`; the answer closes the item and reaches the agent through the
//! adapter that started the thread.
mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use awaito_engine::fake::{Call, FakeAdapter, FakeOptions};
use awaito_engine::{Answer, Engine, EngineConfig, Record, Source, StartArgs, Status};
use common::{Base, dyn_a, until};
use serde_json::{Value, json};

struct T {
    b: Base,
    fake: Arc<FakeAdapter>,
    eng: Engine,
    items: PathBuf,
    clock: Arc<Mutex<f64>>,
}

impl T {
    fn new(o: FakeOptions) -> T {
        let b = Base::new();
        let items = b.root.path().join("items");
        std::fs::create_dir_all(&items).unwrap();
        let fake = Arc::new(FakeAdapter::with("fake", o));
        let clock = Arc::new(Mutex::new(awaito_engine::time::now()));
        let c = clock.clone();
        let config = EngineConfig {
            items_dir: Some(items.clone()),
            clock: Some(Arc::new(move || *c.lock().unwrap())),
            stop_grace: 0.5,
            ..EngineConfig::default()
        };
        let eng = Engine::with_config(b.store.clone(), vec![dyn_a(&fake)], config).unwrap();
        T {
            b,
            fake,
            eng,
            items,
            clock,
        }
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn idle_thread(&self) -> String {
        let r = self
            .eng
            .start("fake", &self.b.proj, "hello", StartArgs::default())
            .unwrap();
        assert!(self.eng.wait(&r.id, 5.0));
        r.id
    }

    /// An item as core/mcp_server.py writes it for an engine thread.
    fn ask(&self, id: &str, thread_ref: &str, via: Option<&str>) {
        let mut item = json!({
            "id": id, "source": "mcp", "agent": "Claude Code: deck", "title": "Paint",
            "ask": "Pick a colour", "options": [{"n": 1, "text": "red"}, {"n": 2, "text": "blue"}],
            "contextUrl": "", "threadRef": thread_ref, "status": "open",
            "createdAt": awaito_engine::time::iso(*self.clock.lock().unwrap()),
            "answer": null, "answeredAt": null,
        });
        if let Some(v) = via {
            item["via"] = json!(v);
        }
        write(&self.items, id, &item);
    }

    fn item(&self, id: &str) -> Value {
        read(&self.items, id)
    }

    fn decline(&self, tid: &str, id: &str) {
        self.eng
            .respond(
                tid,
                id,
                &Answer::new(awaito_engine::Decision::Decline),
                Source::Human,
                None,
            )
            .unwrap();
    }

    /// The prompts the fake adapter got through `send`.
    fn sends(&self) -> Vec<String> {
        self.fake
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Send { prompt, .. } => Some(prompt),
                _ => None,
            })
            .collect()
    }
}

fn write(dir: &Path, id: &str, v: &Value) {
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_string_pretty(v).unwrap(),
    )
    .unwrap();
}

fn read(dir: &Path, id: &str) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json"))).unwrap()).unwrap()
}

const ITEM: &str = "itm-0123456789ab";

#[test]
fn an_open_item_becomes_a_message_question() {
    let t = T::new(FakeOptions::default());
    let tid = t.idle_thread();
    t.ask(ITEM, &tid, Some("engine"));
    t.eng.tick(None, None);
    let r = t.get(&tid);
    assert_eq!(r.requests.len(), 1);
    let q = &r.requests[0];
    assert_eq!(
        (
            q.id.as_str(),
            q.kind.as_str(),
            q.response_capability.as_str(),
            q.summary.as_str()
        ),
        (ITEM, "question", "message", "Pick a colour")
    );
    assert_eq!(
        q.options,
        vec![
            json!({"id": "red", "label": "red"}),
            json!({"id": "blue", "label": "blue"})
        ]
    );
    assert_eq!(q.payload["itemId"], ITEM);
    assert_eq!(r.status, Status::Idle, "an idle thread stays idle");
    // the next tick does not add it twice
    t.eng.tick(None, None);
    assert_eq!(t.get(&tid).requests.len(), 1);
}

#[test]
fn the_answer_closes_the_item_and_is_the_next_message() {
    let t = T::new(FakeOptions::default());
    let tid = t.idle_thread();
    t.ask(ITEM, &tid, Some("engine"));
    t.eng.tick(None, None);
    t.eng
        .respond(&tid, ITEM, &Answer::option("blue"), Source::Human, None)
        .unwrap();
    assert!(t.eng.wait(&tid, 5.0));
    let r = t.get(&tid);
    assert_eq!(
        (
            r.requests.len(),
            r.last_user.as_str(),
            r.last_agent.as_str()
        ),
        (0, "blue", "echo: blue")
    );
    assert!(matches!(
        t.fake.calls().last().unwrap(),
        Call::Send { thread, prompt, .. } if thread == &tid && prompt == "blue"
    ));
    let item = t.item(ITEM);
    assert_eq!(
        (item["status"].as_str(), item["answer"].as_str()),
        (Some("answered"), Some("blue"))
    );
    assert!(
        item["answeredAt"]
            .as_str()
            .is_some_and(|a| a.ends_with('Z'))
    );
    // answered items are never asked again
    t.eng.tick(None, None);
    assert!(t.get(&tid).requests.is_empty());
}

#[test]
fn a_busy_thread_takes_the_answer_as_a_steer() {
    let t = T::new(FakeOptions {
        send_modes: vec!["steer"],
        ..FakeOptions::default()
    });
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:5 working", StartArgs::default())
        .unwrap();
    assert!(until(|| t.get(&r.id).status == Status::Running, 5.0));
    t.ask(ITEM, &r.id, Some("engine"));
    t.eng.tick(None, Some(&r.id));
    assert_eq!(t.get(&r.id).status, Status::Waiting);
    t.eng
        .respond(&r.id, ITEM, &Answer::text("go left"), Source::Human, None)
        .unwrap();
    let now = t.get(&r.id);
    assert_eq!((now.status, now.requests.len()), (Status::Running, 0));
    assert!(matches!(
        t.fake.calls().last().unwrap(),
        Call::Steer { prompt, .. } if prompt == "go left"
    ));
    assert_eq!(t.item(ITEM)["status"], "answered");
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

#[test]
fn decline_and_expiry_close_the_item_and_tell_an_idle_agent() {
    let t = T::new(FakeOptions::default());
    let tid = t.idle_thread();
    t.ask(ITEM, &tid, Some("engine"));
    t.eng.tick(None, None);
    t.decline(&tid, ITEM);
    assert_eq!(t.item(ITEM)["status"], "cancelled");
    assert_eq!(
        t.sends(),
        vec!["No answer to your question \"Pick a colour\": the user declined it.".to_string()]
    );
    assert!(t.eng.wait(&tid, 5.0));

    let late = "itm-0000000000ff";
    t.ask(late, &tid, Some("engine"));
    t.eng.tick(None, None);
    assert_eq!(t.get(&tid).requests.len(), 1);
    *t.clock.lock().unwrap() += 4000.0;
    assert_eq!(t.eng.tick(None, None).expired, vec![late.to_string()]);
    assert_eq!(t.item(late)["status"], "expired");
    assert_eq!(
        t.sends().last().unwrap(),
        "No answer to your question \"Pick a colour\": it expired."
    );
    assert!(t.eng.wait(&tid, 5.0));
    t.eng.tick(None, None);
    assert!(t.get(&tid).requests.is_empty());
    assert_eq!(t.sends().len(), 2);
}

#[test]
fn a_busy_agent_is_not_told_about_a_decline() {
    let t = T::new(FakeOptions {
        send_modes: vec!["steer"],
        ..FakeOptions::default()
    });
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:5 working", StartArgs::default())
        .unwrap();
    assert!(until(|| t.get(&r.id).status == Status::Running, 5.0));
    t.ask(ITEM, &r.id, Some("engine"));
    t.eng.tick(None, Some(&r.id));
    t.decline(&r.id, ITEM);
    assert_eq!(t.item(ITEM)["status"], "cancelled");
    assert!(
        t.fake
            .calls()
            .iter()
            .all(|c| !matches!(c.kind(), "send" | "steer")),
        "{:?}",
        t.fake.calls()
    );
    t.eng.stop(&r.id, None).unwrap();
    assert!(t.eng.wait(&r.id, 5.0));
}

#[cfg(unix)]
#[test]
fn a_failed_close_is_logged_and_never_asked_again() {
    use std::os::unix::fs::PermissionsExt;
    let t = T::new(FakeOptions::default());
    let tid = t.idle_thread();
    t.ask(ITEM, &tid, Some("engine"));
    t.eng.tick(None, None);
    let mode = |m| std::fs::set_permissions(&t.items, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555); // the close cannot be written
    t.decline(&tid, ITEM);
    mode(0o755);
    assert_eq!(t.item(ITEM)["status"], "open", "the write failed");
    let failed: Vec<Value> =
        t.b.store
            .events(&tid, None, None)
            .unwrap()
            .into_iter()
            .filter(|e| e["kind"] == "item_settle_failed")
            .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        (&failed[0]["id"], &failed[0]["status"]),
        (&json!(ITEM), &json!("cancelled"))
    );
    assert!(t.eng.wait(&tid, 5.0));
    for _ in 0..3 {
        t.eng.tick(None, None);
    }
    assert!(
        t.get(&tid).requests.is_empty(),
        "the user is not asked again"
    );
}

#[test]
fn an_item_for_an_unknown_thread_is_cancelled_after_the_timeout() {
    let t = T::new(FakeOptions::default());
    let orphan = "itm-00000000000b";
    t.ask(orphan, "thr-ffffffffffff", Some("engine"));
    t.eng.tick(None, None);
    assert_eq!(t.item(orphan)["status"], "open");
    *t.clock.lock().unwrap() += 1000.0;
    t.eng.tick(None, None);
    assert_eq!(t.item(orphan)["status"], "open", "not old enough yet");
    *t.clock.lock().unwrap() += 3000.0;
    t.eng.tick(None, None);
    assert_eq!(t.item(orphan)["status"], "cancelled");
    assert!(t.item(orphan)["answer"].is_null());
}

#[test]
fn other_items_are_not_the_engines() {
    let t = T::new(FakeOptions::default());
    let tid = t.idle_thread();
    t.ask("itm-00000000000a", &tid, None); // a T3 board item: no via
    t.ask("itm-00000000000b", "thr-ffffffffffff", Some("engine")); // not a thread of ours
    t.ask("itm-00000000000c", "T3-thread", Some("engine")); // not a thread id
    t.eng.tick(None, None);
    assert!(t.get(&tid).requests.is_empty());
    for id in ["itm-00000000000a", "itm-00000000000b", "itm-00000000000c"] {
        assert_eq!(t.item(id)["status"], "open");
    }
}

#[test]
fn no_items_dir_means_no_scan() {
    let b = Base::new();
    let fake = Arc::new(FakeAdapter::with("fake", FakeOptions::default()));
    let eng = Engine::new(b.store.clone(), vec![dyn_a(&fake)]).unwrap();
    let r = eng
        .start("fake", &b.proj, "hello", StartArgs::default())
        .unwrap();
    assert!(eng.wait(&r.id, 5.0));
    let items = b.root.path().join("items");
    std::fs::create_dir_all(&items).unwrap();
    write(
        &items,
        ITEM,
        &json!({"id": ITEM, "status": "open", "via": "engine", "threadRef": r.id, "ask": "x"}),
    );
    eng.tick(None, None);
    assert!(b.store.get(&r.id).unwrap().unwrap().requests.is_empty());
}
