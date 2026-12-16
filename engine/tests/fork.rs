//! Forking a thread (`Engine::fork`) on the fake adapter: which events the new thread gets, its
//! view fields, the cut point handed to the adapter, and the refusals.
mod common;

use std::sync::Arc;

use awaito_engine::fake::{Call, FakeAdapter};
use awaito_engine::{
    Access, Adapter, AdapterError, Availability, Branch, Emit, Engine, EngineError, ErrorCode,
    ForkPoint, Patch, Record, RunSpec, SendArgs, StartArgs, Status,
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
    assert_eq!(
        f.forked_from,
        Some(json!({"threadId": r.id, "at": at, "mode": "native"}))
    );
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
    assert_eq!(
        f.forked_from,
        Some(json!({"threadId": r.id, "at": null, "mode": "native"}))
    );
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
fn busy_source_only_branches_at_finished_replies() {
    for mode in ["checkpoint", "transcript"] {
        let t = T::with_fork(mode);
        let r = t.thread(&["one", "two"], StartArgs::default());
        let at = t.text_seq(&r.id, "echo: two");
        t.eng.send(&r.id, "sleep:10", SendArgs::default()).unwrap();
        t.b.store
            .append(&r.id, json!({"kind":"text", "text":"partial"}))
            .unwrap();
        let partial = t.text_seq(&r.id, "partial");
        assert_eq!(
            code(t.eng.fork(&r.id, Some(partial), None)),
            ErrorCode::Busy
        );
        let f = t.eng.fork(&r.id, Some(at), None).unwrap();
        assert_eq!(t.user_texts(&f.id), ["one", "two"]);
        assert_eq!(f.last_agent, "echo: two");
        assert_eq!(f.status, Status::Idle);
        assert_eq!(t.get(&r.id).status, Status::Running);
        t.eng.stop(&r.id, None).unwrap();
        t.wait(&r.id);
    }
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

#[test]
fn a_transcript_fork_starts_fresh_with_the_conversation_once() {
    let t = T::with_fork("transcript");
    let args = StartArgs::default()
        .model("fake-large")
        .access(Access::Full);
    let r = t.thread(&["one", "tool:Grep two", "three"], args);
    let at = t.text_seq(&r.id, "echo: tool:Grep two");
    let f = t.eng.fork(&r.id, Some(at), None).unwrap();
    assert_eq!(
        f.forked_from,
        Some(json!({"threadId": r.id, "at": at, "mode": "transcript"}))
    );
    assert_eq!(f.session, None);
    assert_eq!(f.agent, r.agent);
    assert_eq!(f.model.as_deref(), Some("fake-large"));
    assert_eq!(f.access, Access::Full);
    assert!(t.fork_calls().is_empty(), "no native fork for a transcript");
    assert_eq!(t.events(&f.id).last().unwrap()["mode"], "transcript");

    t.eng.send(&f.id, "after", SendArgs::default()).unwrap();
    let f2 = t.wait(&f.id);
    assert!(f2.session.as_deref().is_some_and(|s| !s.is_empty()));
    let starts: Vec<Call> = t
        .fake
        .calls()
        .into_iter()
        .filter(|c| matches!(c, Call::Start { thread, .. } if *thread == f.id))
        .collect();
    let [Call::Start { prompt, model, .. }] = &starts[..] else {
        panic!("one fresh start, got {starts:?}");
    };
    assert_eq!(model.as_deref(), Some("fake-large"));
    assert!(prompt.starts_with("This thread is a fork"), "{prompt}");
    assert!(prompt.contains("User: one\nAgent: echo: one"), "{prompt}");
    assert!(prompt.contains("[tool Grep: Running Grep]"), "{prompt}");
    assert!(!prompt.contains("three"), "the cut drops turn 3: {prompt}");
    assert!(prompt.ends_with("New message:\nafter"), "{prompt}");
    // the log keeps only what the person wrote
    assert_eq!(t.user_texts(&f.id), ["one", "tool:Grep two", "after"]);

    // later turns resume the new session with the plain message
    t.eng.send(&f.id, "again", SendArgs::default()).unwrap();
    t.wait(&f.id);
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
            prompt: "again".into(),
            session: f2.session.clone(),
        }
    );
}

#[test]
fn an_old_record_with_fork_none_uses_the_agents_transcript_fork() {
    let t = T::with_fork("transcript");
    let r = t.thread(&["one"], StartArgs::default());
    // the record kept the capabilities of an older adapter
    let mut caps = r.capabilities.clone().unwrap_or_else(|| json!({}));
    caps["fork"] = json!("none");
    t.b.store
        .update(
            &r.id,
            Patch {
                capabilities: Some(Some(caps)),
                ..Patch::default()
            },
        )
        .unwrap();
    let f = t.eng.fork(&r.id, None, None).unwrap();
    assert_eq!(f.forked_from.unwrap()["mode"], "transcript");
}

#[test]
fn the_preamble_keeps_the_newest_turns_within_the_cap() {
    use awaito_engine::engine::fork_preamble;
    let ev = |kind: &str, text: &str| json!({"kind": kind, "text": text});
    let mut events = vec![];
    for i in 0..5 {
        events.push(ev("user", &format!("question {i}")));
        events.push(json!({"kind": "tool", "name": "Bash", "summary": "ls\n  -la"}));
        events.push(json!({"kind": "text", "text": "sub", "parent": "task-1"}));
        events.push(ev("text", &format!("answer {i} {}", "x".repeat(50))));
        events.push(json!({"kind": "finished"}));
    }
    let all = fork_preamble(&events, 60_000);
    assert!(all.contains("User: question 0\n[tool Bash: ls -la]\nAgent: answer 0"));
    assert!(!all.contains("sub"), "subagent text stays out");
    assert!(!all.contains("cut"), "{all}");
    assert!(all.ends_with("</conversation>\n\nNew message:\n"));

    let turn = all.find("User: question 4").map(|i| &all[i..]).unwrap();
    let one_turn = turn.find("</conversation>").unwrap();
    let small = fork_preamble(&events, one_turn * 2 + 4);
    assert!(small.contains("[3 older turns were cut"), "{small}");
    assert!(small.contains("question 3") && small.contains("question 4"));
    assert!(!small.contains("question 2"));

    let tiny = fork_preamble(&events, 20);
    assert!(tiny.contains("[4 older turns were cut"), "{tiny}");
    assert!(tiny.contains("[...] "), "{tiny}");
    assert!(
        !tiny.contains("question 4"),
        "only the newest turn's end: {tiny}"
    );

    assert_eq!(fork_preamble(&[json!({"kind": "finished"})], 100), "");
}

/// A stand-in for T3 Code: a fake whose threads run on another agent's session.
struct Wrapper {
    inner: Arc<FakeAdapter>,
    branch: Option<Branch>,
    /// the session `find_session` hands back when the first prompt is "one"
    found: Option<String>,
    seen: std::sync::Mutex<Vec<(Vec<String>, String)>>,
}

impl Adapter for Wrapper {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn capabilities(&self) -> Value {
        self.inner.capabilities()
    }
    fn available(&self) -> Result<Availability, AdapterError> {
        self.inner.available()
    }
    fn start(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.inner.start(spec, emit)
    }
    fn send(&self, spec: RunSpec, emit: Emit) -> Result<(), AdapterError> {
        self.inner.send(spec, emit)
    }
    fn stop(&self, thread_id: &str, session: Option<&str>) -> Result<bool, AdapterError> {
        self.inner.stop(thread_id, session)
    }
    fn is_running(&self, thread_id: &str) -> bool {
        self.inner.is_running(thread_id)
    }
    fn forker(&self) -> Option<&dyn awaito_engine::Fork> {
        self.inner.forker()
    }
    fn steerer(&self) -> Option<&dyn awaito_engine::Steer> {
        self.inner.steerer()
    }
    fn interrupter(&self) -> Option<&dyn awaito_engine::Interrupt> {
        self.inner.interrupter()
    }
    fn responder(&self) -> Option<&dyn awaito_engine::Respond> {
        self.inner.responder()
    }
    fn lister(&self) -> Option<&dyn awaito_engine::Sessions> {
        self.inner.lister()
    }
    fn branch(&self, _thread_id: &str, _session: &str, _project_path: &str) -> Option<Branch> {
        self.branch.clone()
    }
    fn find_session(&self, dirs: &[String], first_prompt: &str) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .push((dirs.to_vec(), first_prompt.to_string()));
        self.found.clone().filter(|_| first_prompt == "one")
    }
}

struct Backed {
    b: Base,
    t3: Arc<FakeAdapter>,
    native: Arc<FakeAdapter>,
    finder: Arc<Wrapper>,
    eng: Engine,
}

impl Backed {
    fn new(branch: Option<Branch>, found: Option<&str>) -> Backed {
        let b = Base::new();
        let t3 = fake("t3");
        t3.caps.lock().unwrap()["fork"] = json!("transcript");
        let native = fake("fake");
        let w3 = Arc::new(Wrapper {
            inner: t3.clone(),
            branch,
            found: None,
            seen: Default::default(),
        });
        let finder = Arc::new(Wrapper {
            inner: native.clone(),
            branch: None,
            found: found.map(String::from),
            seen: Default::default(),
        });
        let eng = Engine::new(
            b.store.clone(),
            vec![w3 as Arc<dyn Adapter>, finder.clone() as Arc<dyn Adapter>],
        )
        .unwrap();
        Backed {
            b,
            t3,
            native,
            finder,
            eng,
        }
    }

    fn thread(&self, prompts: &[&str]) -> Record {
        let r = self
            .eng
            .start("t3", &self.b.proj, prompts[0], StartArgs::default())
            .unwrap();
        assert!(self.eng.wait(&r.id, 5.0));
        for p in &prompts[1..] {
            self.eng.send(&r.id, p, SendArgs::default()).unwrap();
            assert!(self.eng.wait(&r.id, 5.0));
        }
        self.b.store.get(&r.id).unwrap().unwrap()
    }

    fn seq_of(&self, tid: &str, text: &str) -> i64 {
        self.b
            .store
            .events(tid, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e["kind"] == "text" && e["text"] == text)
            .and_then(|e| e["seq"].as_i64())
            .unwrap()
    }
}

#[test]
fn a_t3_thread_on_a_forkable_agent_forks_that_agents_session() {
    let native = Branch::Native {
        agent: "fake".into(),
        dirs: vec!["/work/tree".into()],
    };
    let t = Backed::new(Some(native), Some("native-1"));
    let r = t.thread(&["one", "two"]);
    let at = t.seq_of(&r.id, "echo: one");
    let f = t.eng.fork(&r.id, Some(at), None).unwrap();
    assert_eq!(f.agent, "fake");
    assert!(f.session.as_deref().unwrap().starts_with("fake-fork-"));
    assert_eq!(
        f.forked_from,
        Some(json!({"threadId": r.id, "at": at, "mode": "native"}))
    );
    assert_eq!(f.turns, 1);
    assert_eq!(
        t.finder.seen.lock().unwrap()[..],
        [(vec!["/work/tree".to_string()], "one".to_string())]
    );
    let forks: Vec<Call> = t
        .native
        .calls()
        .into_iter()
        .filter(|c| c.kind() == "fork")
        .collect();
    assert_eq!(
        forks,
        [Call::Fork {
            thread: r.id.clone(),
            session: "native-1".into(),
            at: Some(ForkPoint {
                seq: at,
                kept: 1,
                dropped: 1,
                next_prompt: Some("two".into()),
            }),
        }]
    );
    assert!(!t.t3.calls().iter().any(|c| c.kind() == "fork"));
    // the fork's turns run on that agent, in Awaito
    t.eng.send(&f.id, "after", SendArgs::default()).unwrap();
    assert!(t.eng.wait(&f.id, 5.0));
    assert!(
        t.native
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Send { thread, .. } if *thread == f.id))
    );
}

#[test]
fn a_t3_thread_without_a_native_session_falls_back_to_the_transcript() {
    let native = Branch::Native {
        agent: "fake".into(),
        dirs: vec![],
    };
    // no session file matches the thread's first prompt
    let t = Backed::new(Some(native), None);
    let r = t.thread(&["one"]);
    let f = t.eng.fork(&r.id, None, None).unwrap();
    assert_eq!(f.agent, "t3");
    assert_eq!(f.session, None);
    assert_eq!(f.forked_from.unwrap()["mode"], "transcript");
    assert!(!t.native.calls().iter().any(|c| c.kind() == "fork"));

    // another provider: a transcript fork that keeps the provider for its first start
    let mut options = serde_json::Map::new();
    options.insert("provider".into(), json!("gemini"));
    let t = Backed::new(Some(Branch::Transcript { options }), None);
    let r = t.thread(&["one"]);
    let f = t.eng.fork(&r.id, None, None).unwrap();
    assert_eq!(
        f.forked_from,
        Some(json!({"threadId": r.id, "at": null, "mode": "transcript",
                    "options": {"provider": "gemini"}}))
    );
}
