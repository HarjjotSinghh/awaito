//! Changing a thread's project folder (`Engine::set_project`) on the fake adapter: the record and
//! log after a move, the next turn's folder, the no-op, the refusals, the lost-session fallback and
//! two callers at once.
mod common;

use std::sync::Arc;

use awaito_engine::fake::{Call, FakeAdapter};
use awaito_engine::store::realpath;
use awaito_engine::{Engine, ErrorCode, Patch, Record, SendArgs, StartArgs};
use common::{Base, TempDir, dyn_a, fake};
use serde_json::{Value, json};

struct T {
    b: Base,
    fake: Arc<FakeAdapter>,
    eng: Arc<Engine>,
    /// A second, empty project folder.
    other: TempDir,
}

impl T {
    fn new() -> T {
        let b = Base::new();
        let fake = fake("fake");
        let eng = Arc::new(Engine::new(b.store.clone(), vec![dyn_a(&fake)]).unwrap());
        T {
            b,
            fake,
            eng,
            other: TempDir::new(),
        }
    }

    fn get(&self, tid: &str) -> Record {
        self.b.store.get(tid).unwrap().unwrap()
    }

    fn wait(&self, tid: &str) -> Record {
        assert!(self.eng.wait(tid, 5.0), "turn did not end");
        self.get(tid)
    }

    /// A thread with one finished turn.
    fn idle(&self, prompt: &str) -> Record {
        let r = self
            .eng
            .start("fake", &self.b.proj, prompt, StartArgs::default())
            .unwrap();
        self.wait(&r.id)
    }

    fn events(&self, tid: &str, kind: &str) -> Vec<Value> {
        self.b
            .store
            .events(tid, None, None)
            .unwrap()
            .into_iter()
            .filter(|e| e["kind"] == kind)
            .collect()
    }

    fn rehomes(&self) -> Vec<Call> {
        self.fake
            .calls()
            .into_iter()
            .filter(|c| c.kind() == "rehome")
            .collect()
    }

    fn send(&self, tid: &str, text: &str) -> Record {
        self.eng.send(tid, text, SendArgs::default()).unwrap();
        self.wait(tid)
    }
}

#[test]
fn an_idle_thread_moves_and_its_next_turn_runs_in_the_new_folder() {
    let t = T::new();
    let r = t.idle("one");
    let to = t.other.str();
    let rec = t.eng.set_project(&r.id, &to, None, None).unwrap();
    let real = realpath(&to);
    assert_eq!(rec.project.path, real);
    assert_eq!(
        rec.project.title,
        t.other.path().file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(rec.session, r.session, "the session follows the thread");
    let rh = rec.rehomed.clone().unwrap();
    assert_eq!(rh["from"], json!(r.project.path));
    assert_eq!(rh["to"], json!(real));
    assert_eq!(rh["mode"], "native");
    assert!(rh["at"].is_string());
    assert_eq!(
        t.rehomes(),
        [Call::Rehome {
            thread: r.id.clone(),
            session: r.session.clone().unwrap(),
            from: r.project.path.clone(),
            to: real.clone(),
        }]
    );
    let ev = t.events(&r.id, "project_set");
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["from"], json!(r.project.path));
    assert_eq!(ev[0]["to"], json!(real));
    assert_eq!(ev[0]["mode"], "native");
    // the view carries the new project
    let v = t.eng.view(&r.id).unwrap();
    assert_eq!(
        serde_json::to_value(&v).unwrap()["project"]["path"],
        json!(real)
    );
    // the next turn resumes the same session in the new folder
    let after = t.send(&r.id, "pwd");
    assert_eq!(after.last_agent, format!("cwd: {real}"));
    assert!(t.fake.calls().iter().any(|c| matches!(c,
        Call::Send { prompt, session, .. } if prompt == "pwd" && *session == r.session)));
}

#[test]
fn a_title_names_the_project() {
    let t = T::new();
    let r = t.idle("one");
    let rec = t
        .eng
        .set_project(&r.id, &t.other.str(), Some("Shop"), None)
        .unwrap();
    assert_eq!(rec.project.title, "Shop");
    // a new title for the same folder renames only: no adapter call, no event
    let again = t
        .eng
        .set_project(&r.id, &t.other.str(), Some("Shop front"), None)
        .unwrap();
    assert_eq!(again.project.title, "Shop front");
    assert_eq!(t.rehomes().len(), 1);
    assert_eq!(t.events(&r.id, "project_set").len(), 1);
}

/// Edge 10: the folder the thread already has changes nothing.
#[test]
fn the_same_folder_is_a_no_op() {
    let t = T::new();
    let r = t.idle("one");
    let rec = t.eng.set_project(&r.id, &t.b.proj, None, None).unwrap();
    assert_eq!(rec.project, r.project);
    assert_eq!(rec.rehomed, None);
    assert_eq!(rec.updated_at, r.updated_at);
    assert!(t.rehomes().is_empty());
    assert!(t.events(&r.id, "project_set").is_empty());
}

/// Edge 8: a running turn is `busy`, and nothing changes.
#[test]
fn a_running_turn_is_busy() {
    let t = T::new();
    let r = t
        .eng
        .start("fake", &t.b.proj, "sleep:3 long", StartArgs::default())
        .unwrap();
    let e = t
        .eng
        .set_project(&r.id, &t.other.str(), None, None)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Busy);
    let now = t.get(&r.id);
    assert_eq!(now.project, r.project);
    assert_eq!(now.rehomed, None);
    assert!(t.rehomes().is_empty());
    t.eng.stop(&r.id, None).unwrap();
    t.wait(&r.id);
}

#[test]
fn background_work_is_busy() {
    let t = T::new();
    let r = t.idle("one");
    t.b.store
        .update(
            &r.id,
            Patch {
                background_pending: Some(true),
                ..Patch::default()
            },
        )
        .unwrap();
    let e = t
        .eng
        .set_project(&r.id, &t.other.str(), None, None)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Busy);
    assert_eq!(t.get(&r.id).project, r.project);
}

#[test]
fn a_missing_or_relative_folder_is_refused() {
    let t = T::new();
    let r = t.idle("one");
    let gone = t.other.path().join("nope").to_string_lossy().into_owned();
    for p in [gone.as_str(), "relative/dir", ""] {
        let e = t.eng.set_project(&r.id, p, None, None).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest, "{p}");
    }
    let e = t
        .eng
        .set_project("thr-000000000000", &t.other.str(), None, None)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    assert_eq!(t.get(&r.id).project, r.project);
}

#[test]
fn an_outside_session_is_read_only() {
    let t = T::new();
    let r = t.idle("one");
    t.b.store
        .update(
            &r.id,
            Patch {
                read_only: Some(true),
                ..Patch::default()
            },
        )
        .unwrap();
    let e = t
        .eng
        .set_project(&r.id, &t.other.str(), None, None)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ReadOnly);
}

#[test]
fn a_repeated_command_id_returns_the_thread_as_it_is() {
    let t = T::new();
    let r = t.idle("one");
    let third = TempDir::new();
    let a = t
        .eng
        .set_project(&r.id, &t.other.str(), None, Some("c1"))
        .unwrap();
    let b = t
        .eng
        .set_project(&r.id, &third.str(), None, Some("c1"))
        .unwrap();
    assert_eq!(a.project, b.project);
    assert_eq!(t.get(&r.id).project.path, realpath(&t.other.str()));
    assert_eq!(t.rehomes().len(), 1);
}

/// Edges 9 and 19: a session that cannot follow is dropped, and the next turn starts a new one
/// that opens with the conversation as text. A second move before that turn keeps it pending.
#[test]
fn a_lost_session_falls_back_to_the_transcript() {
    let t = T::new();
    let r = t.idle("remember PLUM-42");
    *t.fake.rehome_lost.lock().unwrap() = true;
    let rec = t
        .eng
        .set_project(&r.id, &t.other.str(), None, None)
        .unwrap();
    assert_eq!(rec.session, None);
    let rh = rec.rehomed.clone().unwrap();
    assert_eq!(rh["mode"], "transcript");
    assert_eq!(rh["session"], json!(r.session));
    assert_eq!(t.events(&r.id, "project_set")[0]["mode"], "transcript");

    // moved again before any turn: still lost, still names the first session
    let third = TempDir::new();
    let rec = t.eng.set_project(&r.id, &third.str(), None, None).unwrap();
    let rh = rec.rehomed.clone().unwrap();
    assert_eq!(rh["mode"], "transcript");
    assert_eq!(rh["session"], json!(r.session));
    assert_eq!(t.rehomes().len(), 1, "no session to rehome the second time");

    let after = t.send(&r.id, "pwd");
    assert_eq!(after.project.path, realpath(&third.str()));
    assert!(
        after
            .session
            .is_some_and(|s| Some(&s) != r.session.as_ref())
    );
    let start = t
        .fake
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::Start { prompt, .. } => Some(prompt),
            _ => None,
        })
        .last()
        .unwrap();
    assert!(start.contains("remember PLUM-42"), "{start}");
    assert!(
        start.starts_with("This conversation moved to another folder"),
        "{start}"
    );
    assert!(start.ends_with("pwd"), "{start}");
    // the log keeps only the message
    let users = t.events(&r.id, "user");
    assert_eq!(users.last().unwrap()["text"], "pwd");
    // from now on a plain resume
    t.send(&r.id, "three");
    assert!(matches!(t.fake.calls().last(), Some(Call::Send { .. })));
}

/// Edge 15: two callers at once never interleave; the record ends on the last one applied.
#[test]
fn two_callers_at_once_are_serialised() {
    let t = T::new();
    let r = t.idle("one");
    let third = TempDir::new();
    let mut hs = vec![];
    for p in [t.other.str(), third.str()] {
        let (eng, id) = (t.eng.clone(), r.id.clone());
        hs.push(std::thread::spawn(move || {
            eng.set_project(&id, &p, None, None)
        }));
    }
    for h in hs {
        h.join().unwrap().unwrap();
    }
    let ev = t.events(&r.id, "project_set");
    assert_eq!(ev.len(), 2);
    assert_eq!(
        ev[1]["from"], ev[0]["to"],
        "the second move starts where the first ended"
    );
    let rec = t.get(&r.id);
    assert_eq!(json!(rec.project.path), ev[1]["to"]);
    assert_eq!(rec.rehomed.unwrap()["to"], ev[1]["to"]);
}

/// A send and a move race: either the move is refused as busy, or it lands before the turn.
#[test]
fn a_move_never_lands_inside_a_turn() {
    for _ in 0..5 {
        let t = T::new();
        let r = t.idle("one");
        let (eng, id, p) = (t.eng.clone(), r.id.clone(), t.other.str());
        let h = std::thread::spawn(move || eng.set_project(&id, &p, None, None));
        t.eng
            .send(&r.id, "sleep:0.3 pwd", SendArgs::default())
            .unwrap();
        let moved = h.join().unwrap();
        let after = t.wait(&r.id);
        match moved {
            Ok(_) => assert_eq!(after.project.path, realpath(&t.other.str())),
            Err(e) => {
                assert_eq!(e.code, ErrorCode::Busy);
                assert_eq!(after.project.path, r.project.path);
            }
        }
    }
}
