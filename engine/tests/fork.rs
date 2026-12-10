//! Forking a thread (`Engine::fork`) on the fake adapter: which events the new thread gets, its
//! view fields, the cut point handed to the adapter, and the refusals.
mod common;

use std::sync::Arc;

use awaito_engine::fake::{Call, FakeAdapter};
use awaito_engine::{
    Access, Engine, EngineError, ErrorCode, ForkPoint, Patch, Record, SendArgs, StartArgs, Status,
};
use common::{Base, dyn_a, fake};
use serde_json::{Value, json};

struct T {
    b: Base,
    fake: Arc<FakeAdapter>,
    eng: Engine,
}

impl T {
    /// The fake with its `fork` capability set to `fork`.
    fn with_fork(fork: &str) -> T {
        let b = Base::new();
        let fake = fake("fake");
        fake.caps.lock().unwrap()["fork"] = json!(fork);
        let eng = Engine::new(b.store.clone(), vec![dyn_a(&fake)]).unwrap();
        T { b, fake, eng }
    }

    fn new() -> T {
        T::with_fork("checkpoint")
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn wait(&self, tid: &str) -> Record {
        assert!(self.eng.wait(tid, 5.0), "turn did not end");
        self.get(tid)
    }

    /// A thread with one finished turn per prompt.
    fn thread(&self, prompts: &[&str], args: StartArgs) -> Record {
        let r = self
            .eng
            .start("fake", &self.b.proj, prompts[0], args)
            .unwrap();
        self.wait(&r.id);
        for p in &prompts[1..] {
            self.eng.send(&r.id, p, SendArgs::default()).unwrap();
            self.wait(&r.id);
        }
        self.get(&r.id)
    }

    fn events(&self, tid: &str) -> Vec<Value> {
        self.b.store.events(tid, None, None).unwrap()
    }

    /// The seq of the agent text event that says `text`.
    fn text_seq(&self, tid: &str, text: &str) -> i64 {
        self.events(tid)
            .into_iter()
            .find(|e| e["kind"] == "text" && e["text"] == text)
            .and_then(|e| e["seq"].as_i64())
            .unwrap_or_else(|| panic!("no text {text:?}"))
    }

    fn user_texts(&self, tid: &str) -> Vec<String> {
        self.events(tid)
            .into_iter()
            .filter(|e| e["kind"] == "user")
            .map(|e| e["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn fork_calls(&self) -> Vec<Call> {
        self.fake
            .calls()
            .into_iter()
            .filter(|c| c.kind() == "fork")
            .collect()
    }
}

fn code<T: std::fmt::Debug>(r: Result<T, EngineError>) -> ErrorCode {
    r.expect_err("an EngineError").code
}

#[test]
fn a_fork_mid_thread_copies_the_turns_up_to_that_message() {
    let t = T::new();
    let args = StartArgs::default()
        .title("Pricing page")
        .model("fake-large")
        .effort("high")
        .access(Access::Full);
    let r = t.thread(&["one", "two", "three"], args);
    let at = t.text_seq(&r.id, "echo: two");
    let f = t.eng.fork(&r.id, Some(at), None).unwrap();

    assert_ne!(f.id, r.id);
    assert_eq!(f.title, "Fork of Pricing page");
    assert_eq!(f.status, Status::Idle);
    assert_eq!(f.agent, r.agent);
    assert_eq!(f.project, r.project);
    assert_eq!(f.model.as_deref(), Some("fake-large"));
    assert_eq!(f.effort.as_deref(), Some("high"));
    assert_eq!(f.access, Access::Full);
    assert_eq!(f.turns, 2);
    assert_eq!(f.last_agent, "echo: two");
    assert_eq!(f.forked_from, Some(json!({"threadId": r.id, "at": at})));
    assert!(f.session.as_deref().unwrap().starts_with("fake-fork-"));
    let view = serde_json::to_value(&f).unwrap();
    assert_eq!(view["forkedFrom"]["threadId"], r.id.as_str());

    assert_eq!(t.user_texts(&f.id), ["one", "two"]);
    let evs = t.events(&f.id);
    assert!(!evs.iter().any(|e| e["text"] == "echo: three"));
    let last = evs.last().unwrap();
    assert_eq!(last["kind"], "forked");
    assert_eq!(last["from"], r.id.as_str());
    // the copied events end with turn 2's finish
    assert_eq!(evs[evs.len() - 2]["kind"], "finished");

    // the source is untouched
    assert_eq!(t.user_texts(&r.id), ["one", "two", "three"]);
    assert_eq!(t.get(&r.id).forked_from, None);

    let calls = t.fork_calls();
    assert_eq!(
        calls,
        [Call::Fork {
            thread: r.id.clone(),
            session: r.session.clone().unwrap(),
            at: Some(ForkPoint {
                seq: at,
                kept: 2,
                dropped: 1,
                next_prompt: Some("three".into()),
            }),
        }]
    );
}

#[test]
fn a_fork_at_the_tip_or_in_the_last_turn_keeps_everything() {
    let t = T::new();
    let r = t.thread(&["one", "two"], StartArgs::default());
    let f = t.eng.fork(&r.id, None, None).unwrap();
    assert_eq!(t.user_texts(&f.id), ["one", "two"]);
    assert_eq!(f.forked_from, Some(json!({"threadId": r.id, "at": null})));
    let at = t.text_seq(&r.id, "echo: two");
    let g = t.eng.fork(&r.id, Some(at), None).unwrap();
    assert_eq!(t.user_texts(&g.id), ["one", "two"]);
    // both reach the adapter as tip forks
    assert!(
        t.fork_calls()
            .iter()
            .all(|c| matches!(c, Call::Fork { at: None, .. }))
    );
}

#[test]
fn the_fork_takes_its_own_turns() {
    let t = T::new();
    let r = t.thread(&["one", "two"], StartArgs::default());
    let at = t.text_seq(&r.id, "echo: one");
    let f = t.eng.fork(&r.id, Some(at), None).unwrap();
    t.eng.send(&f.id, "after", SendArgs::default()).unwrap();
    let f2 = t.wait(&f.id);
    assert_eq!(f2.status, Status::Idle);
    assert_eq!(f2.last_agent, "echo: after");
    assert_eq!(t.user_texts(&f.id), ["one", "after"]);
    let send = t
        .fake
        .calls()
        .into_iter()
        .rfind(|c| c.kind() == "send")
        .unwrap();
    assert_eq!(
        send,
        Call::Send {
            thread: f.id.clone(),
            prompt: "after".into(),
            session: f.session.clone(),
        }
    );
    assert_eq!(t.user_texts(&r.id), ["one", "two"]);
}

#[test]
fn a_repeated_command_id_returns_the_same_fork() {
    let t = T::new();
    let r = t.thread(&["one"], StartArgs::default());
    let a = t.eng.fork(&r.id, None, Some("fork-1")).unwrap();
    let b = t.eng.fork(&r.id, None, Some("fork-1")).unwrap();
    assert_eq!(a.id, b.id);
    assert_eq!(t.fork_calls().len(), 1);
    let c = t.eng.fork(&r.id, None, Some("fork-2")).unwrap();
    assert_ne!(c.id, a.id);
}

#[test]
fn refusals() {
    let t = T::new();
    let r = t.thread(&["one", "two"], StartArgs::default());
    // a seq that is not there, and one that is not an agent message
    assert_eq!(
        code(t.eng.fork(&r.id, Some(9999), None)),
        ErrorCode::BadRequest
    );
    let user = t
        .events(&r.id)
        .into_iter()
        .find(|e| e["kind"] == "user")
        .and_then(|e| e["seq"].as_i64())
        .unwrap();
    assert_eq!(
        code(t.eng.fork(&r.id, Some(user), None)),
        ErrorCode::BadRequest
    );
    // a turn in flight
    t.eng.send(&r.id, "sleep:5 x", SendArgs::default()).unwrap();
    assert_eq!(code(t.eng.fork(&r.id, None, None)), ErrorCode::Busy);
    t.eng.stop(&r.id, None).unwrap();
    t.wait(&r.id);
    // a session that runs outside Awaito
    let ro = t.thread(&["one"], StartArgs::default());
    t.b.store
        .update(
            &ro.id,
            Patch {
                read_only: Some(true),
                ..Patch::default()
            },
        )
        .unwrap();
    assert_eq!(code(t.eng.fork(&ro.id, None, None)), ErrorCode::ReadOnly);
    assert!(t.fork_calls().is_empty());
}

#[test]
fn agents_without_fork_or_with_tip_only_refuse() {
    let none = T::with_fork("none");
    let r = none.thread(&["one"], StartArgs::default());
    assert_eq!(
        code(none.eng.fork(&r.id, None, None)),
        ErrorCode::BadRequest
    );

    let tip = T::with_fork("tip");
    let r = tip.thread(&["one", "two"], StartArgs::default());
    let early = tip.text_seq(&r.id, "echo: one");
    assert_eq!(
        code(tip.eng.fork(&r.id, Some(early), None)),
        ErrorCode::BadRequest
    );
    let f = tip.eng.fork(&r.id, None, None).unwrap();
    assert_eq!(tip.user_texts(&f.id), ["one", "two"]);
}
