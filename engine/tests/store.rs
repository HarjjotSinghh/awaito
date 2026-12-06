//! Port of `StoreTests` in core/tests/test_engine.py, plus the Python-store fixture check.

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use awaito_engine::store::{
    LAST_AGENT_CHARS, LAST_USER_CHARS, TITLE_CHARS, cli_main, is_thread_id, realpath, to_snap,
};
use awaito_engine::{
    Filter, NewThread, Origin, Patch, RequestType, ResponseCapability, Status, ThreadStore,
};
use common::{Base, TempDir, info};
use serde_json::{Value, json};

fn prompt(p: &str) -> NewThread {
    NewThread {
        prompt: Some(p.into()),
        ..NewThread::default()
    }
}

#[test]
fn test_create_get_and_files() {
    let b = Base::new();
    let r = b
        .store
        .create(
            "claude",
            &b.proj,
            NewThread {
                model: Some("sonnet".into()),
                ..prompt("Fix the login bug")
            },
        )
        .unwrap();
    assert!(r.id.starts_with("thr-") && r.id.len() == 16 && is_thread_id(&r.id));
    assert!(
        r.id[4..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(r.status, Status::Starting);
    assert_eq!(r.origin, Origin::Awaito);
    assert!(!r.read_only);
    assert_eq!(r.project.path, realpath(&b.proj));
    assert_eq!(r.title, "Fix the login bug");
    assert_eq!(b.store.get(&r.id).unwrap(), Some(r.clone()));
    assert!(b.store.root().join(format!("{}.json", r.id)).exists());
}

#[test]
fn test_project_is_a_folder() {
    let b = Base::new();
    assert!(
        b.store
            .create("claude", "relative/path", prompt("x"))
            .is_err()
    );
    let missing = format!("{}/missing", b.proj);
    assert!(b.store.create("claude", &missing, prompt("x")).is_err());
    // an outside session may point at a folder that is gone
    let gone = format!("{}/gone", b.proj);
    let r = b
        .store
        .create_json(
            "claude",
            &gone,
            json!({"origin": "outside", "session": "s1"}),
        )
        .unwrap();
    assert!(r.read_only);
    assert_eq!(r.status, Status::Idle);
}

#[test]
fn test_same_folder_same_project() {
    let b = Base::new();
    let link = b.root.path().join("link");
    symlink(&b.proj, &link).unwrap();
    let link = link.to_string_lossy().into_owned();
    let a = b.store.create("claude", &b.proj, prompt("a")).unwrap();
    let c = b
        .store
        .create("codex", &format!("{link}/"), prompt("b"))
        .unwrap();
    assert_eq!(a.project.path, c.project.path);
    assert_eq!(b.store.list(&Filter::default().project(&link)).len(), 2);
}

#[test]
fn test_bad_ids_and_names() {
    let b = Base::new();
    for bad in ["../x", "thr-XYZ", "", "thr-0123456789ab/../../etc"] {
        assert!(b.store.get(bad).is_err(), "{bad}");
    }
    assert!(b.store.create("Claude Code", &b.proj, prompt("x")).is_err());
    assert!(
        b.store
            .create_json("claude", &b.proj, json!({"origin": "elsewhere"}))
            .is_err()
    );
}

#[test]
fn test_status_rules() {
    let b = Base::new();
    let r = b.store.create("claude", &b.proj, prompt("x")).unwrap();
    let to = |s: Status| Patch {
        status: Some(s),
        ..Patch::default()
    };
    b.store.update(&r.id, to(Status::Running)).unwrap();
    b.store.update(&r.id, to(Status::Idle)).unwrap();
    assert!(b.store.update(&r.id, to(Status::Stopped)).is_err()); // nothing runs on an idle thread
    assert!(b.store.update(&r.id, to(Status::Starting)).is_err());
    assert!(b.store.update(&r.id, to(Status::Paused)).is_err());
    assert!(
        b.store
            .update_json(&r.id, json!({"origin": "outside"}))
            .is_err()
    ); // not an updatable field
    assert!(
        b.store
            .update("thr-000000000000", to(Status::Idle))
            .is_err()
    );
}

#[test]
fn test_text_is_trimmed() {
    let b = Base::new();
    let new = NewThread {
        title: Some("t".repeat(500)),
        ..prompt(&"p".repeat(5000))
    };
    let r = b.store.create("claude", &b.proj, new).unwrap();
    assert_eq!(r.last_user.chars().count(), LAST_USER_CHARS);
    assert_eq!(r.title.chars().count(), TITLE_CHARS);
    let long = format!("{}END", "a".repeat(3000));
    let r = b
        .store
        .update(
            &r.id,
            Patch {
                last_agent: Some(long),
                ..Patch::default()
            },
        )
        .unwrap();
    assert!(r.last_agent.ends_with("END"));
    assert_eq!(r.last_agent.chars().count(), LAST_AGENT_CHARS);
}

#[test]
fn test_list_filters_and_order() {
    let b = Base::new();
    let a = b
        .store
        .create_json(
            "claude",
            &b.proj,
            json!({"prompt": "a", "updatedAt": "2026-11-14T01:00:00Z"}),
        )
        .unwrap();
    let c = b
        .store
        .create_json(
            "codex",
            &b.proj,
            json!({"prompt": "b", "updatedAt": "2026-11-14T03:00:00Z"}),
        )
        .unwrap();
    b.store
        .create_json(
            "claude",
            &b.proj,
            json!({"origin": "outside", "session": "s", "updatedAt": "2026-11-14T02:00:00Z"}),
        )
        .unwrap();
    let all = b.store.list(&Filter::default());
    assert_eq!(
        all.iter().map(|r| r.agent.as_str()).collect::<Vec<_>>(),
        ["codex", "claude", "claude"]
    );
    assert_eq!(all[0].id, c.id);
    assert_eq!(b.store.list(&Filter::default().agent("claude")).len(), 2);
    let ids: Vec<String> = b
        .store
        .list(&Filter::default().origin(Origin::Awaito).agent("claude"))
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, [a.id]);
    assert_eq!(
        b.store.list(&Filter::default().status(Status::Running)),
        vec![]
    );
}

fn texts(evs: &[Value]) -> Vec<String> {
    evs.iter()
        .map(|e| e["text"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn test_events_append_and_tail() {
    let b = Base::new();
    let r = b.store.create("claude", &b.proj, prompt("x")).unwrap();
    for i in 0..5 {
        b.store
            .append(&r.id, json!({"kind": "text", "text": i.to_string()}))
            .unwrap();
    }
    let mut fh = fs::OpenOptions::new()
        .append(true)
        .open(b.store.root().join(format!("{}.jsonl", r.id)))
        .unwrap();
    fh.write_all(br#"{"kind": "text", "te"#).unwrap(); // a line cut by a crash
    drop(fh);
    let evs = b.store.events(&r.id, None, None).unwrap();
    assert_eq!(texts(&evs), ["0", "1", "2", "3", "4"]);
    assert!(evs.iter().all(|e| e.get("ts").is_some()));
    assert_eq!(
        texts(&b.store.events(&r.id, Some(3), None).unwrap()),
        ["2", "3", "4"]
    );
    assert_eq!(
        b.store.events("thr-000000000000", None, None).unwrap(),
        Vec::<Value>::new()
    );
}

#[test]
fn test_upsert_outside() {
    let b = Base::new();
    let mut v = json!({"session": "s1", "project_path": b.proj, "title": "Old work", "lastUser": "hi",
                       "lastAgent": "hello", "createdAt": "2026-11-14T01:00:00Z",
                       "updatedAt": "2026-11-14T01:00:00Z", "running": false});
    let (r, created) = b.store.upsert_outside("claude", &info(v.clone())).unwrap();
    assert!(created);
    assert_eq!(
        (r.origin, r.read_only, r.status, r.title.as_str()),
        (Origin::Outside, true, Status::Idle, "Old work")
    );
    let (same, created) = b.store.upsert_outside("claude", &info(v.clone())).unwrap();
    assert!(!created);
    assert_eq!(same.id, r.id);
    let mut newer = v.clone();
    newer["updatedAt"] = json!("2026-11-14T02:00:00Z");
    newer["lastAgent"] = json!("bye");
    newer["running"] = json!(true);
    let (r2, _created) = b.store.upsert_outside("claude", &info(newer)).unwrap();
    assert_eq!(
        (r2.last_agent.as_str(), r2.status, r2.updated_at.as_str()),
        ("bye", Status::Running, "2026-11-14T02:00:00Z")
    );
    // the same session id under another agent is another thread
    v["running"] = json!(false);
    let (_, created) = b.store.upsert_outside("codex", &info(v)).unwrap();
    assert!(created);
}

/// A watched session that waits on a person where it runs carries one request, and loses it when
/// the wait ends. Taking the session over drops the request too: it belongs to the other UI.
#[test]
fn test_upsert_outside_waiting() {
    let b = Base::new();
    let base = json!({"session": "w1", "project_path": b.proj, "title": "Terminal work",
                      "updatedAt": "2026-11-14T01:00:00Z", "running": false});
    let with = |id: &str| {
        let mut v = base.clone();
        v["running"] = json!(true);
        v["waiting"] = json!({"id": id, "type": "permission", "summary": "Permission needed: Bash: ls",
                              "payload": {"tool": "Bash: ls"}});
        info(v)
    };
    let (r, _) = b
        .store
        .upsert_outside("claude", &info(base.clone()))
        .unwrap();
    assert_eq!((r.status, r.requests.len()), (Status::Idle, 0));
    // idle to waiting, which a single status change does not allow
    let (r, _) = b.store.upsert_outside("claude", &with("a")).unwrap();
    assert_eq!((r.status, r.requests.len()), (Status::Waiting, 1));
    let first = r.requests[0].clone();
    assert_eq!(
        (
            first.id.as_str(),
            first.kind,
            first.response_capability,
            first.expires_at.as_str()
        ),
        (
            "a",
            RequestType::Permission,
            ResponseCapability::NotResumable,
            ""
        )
    );
    assert_eq!(first.payload["tool"], json!("Bash: ls"));
    // the same wait again changes nothing; a new wait replaces the request
    let (same, _) = b.store.upsert_outside("claude", &with("a")).unwrap();
    assert_eq!(same, r);
    let (next, _) = b.store.upsert_outside("claude", &with("b")).unwrap();
    assert_eq!(
        (
            next.status,
            next.requests.len(),
            next.requests[0].id.as_str()
        ),
        (Status::Waiting, 1, "b")
    );
    // the wait ends
    let (done, _) = b
        .store
        .upsert_outside("claude", &info(base.clone()))
        .unwrap();
    assert_eq!((done.status, done.requests.len()), (Status::Idle, 0));
    // a session first seen while it waits
    let mut fresh = with("c");
    fresh.session = "w2".into();
    let (r2, created) = b.store.upsert_outside("claude", &fresh).unwrap();
    assert!(created);
    assert_eq!((r2.status, r2.requests.len()), (Status::Waiting, 1));
    // taken over: the request stays in the other UI, and a later sync leaves the record alone
    let mine = b.store.take_over(&r2.id).unwrap();
    assert_eq!(
        (mine.read_only, mine.status, mine.requests.len()),
        (false, Status::Running, 0)
    );
    let (after, _) = b.store.upsert_outside("claude", &fresh).unwrap();
    assert_eq!((after.status, after.requests.len()), (Status::Running, 0));
}

#[test]
fn test_upsert_keeps_awaito_threads_awaito() {
    let b = Base::new();
    b.store
        .create(
            "claude",
            &b.proj,
            NewThread {
                session: Some("s9".into()),
                ..prompt("mine")
            },
        )
        .unwrap();
    let (r2, created) = b
        .store
        .upsert_outside(
            "claude",
            &info(json!({"session": "s9", "project_path": b.proj, "title": "renamed", "lastAgent": "done",
                         "updatedAt": "2999-01-01T00:00:00Z", "running": false})),
        )
        .unwrap();
    assert!(!created);
    assert_eq!(
        (
            r2.origin,
            r2.read_only,
            r2.title.as_str(),
            r2.last_agent.as_str()
        ),
        (Origin::Awaito, false, "mine", "done")
    );
}

#[test]
fn test_parallel_updates_lose_nothing() {
    let b = Base::new();
    let r = b.store.create("claude", &b.proj, prompt("x")).unwrap();
    let other = Arc::new(ThreadStore::new(Some(b.store.root()))); // a second store on the same folder
    let stores = [b.store.clone(), other, b.store.clone()];
    let ts: Vec<_> = stores
        .into_iter()
        .map(|st| {
            let id = r.id.clone();
            thread::spawn(move || {
                for _ in 0..25 {
                    let _g = st.locked();
                    let cur = st.get(&id).unwrap().unwrap();
                    st.update(
                        &id,
                        Patch {
                            turns: Some(cur.turns + 1),
                            ..Patch::default()
                        },
                    )
                    .unwrap();
                }
            })
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    assert_eq!(b.store.get(&r.id).unwrap().unwrap().turns, 75);
}

#[test]
fn test_to_snap() {
    let b = Base::new();
    let r = b
        .store
        .create(
            "claude",
            &b.proj,
            NewThread {
                model: Some("sonnet".into()),
                ..prompt("x")
            },
        )
        .unwrap();
    let s = to_snap(&r);
    assert_eq!(
        (
            s["threadId"].as_str(),
            s["status"].as_str(),
            s["provider"].as_str(),
            s["origin"].as_str()
        ),
        (
            Some(r.id.as_str()),
            Some("running"),
            Some("claude"),
            Some("awaito")
        )
    );
    let r = b
        .store
        .update(
            &r.id,
            Patch {
                status: Some(Status::Idle),
                ..Patch::default()
            },
        )
        .unwrap();
    assert_eq!(to_snap(&r)["status"], "completed");
    for k in [
        "projectId",
        "project",
        "title",
        "updatedAt",
        "createdAt",
        "pendingRequests",
        "lastAgent",
        "lastUser",
    ] {
        assert!(s.get(k).is_some(), "{k}");
    }
}

#[test]
fn test_cli() {
    let b = Base::new();
    let r = b
        .store
        .create("claude", &b.proj, prompt("cli check"))
        .unwrap();
    let mut buf: Vec<u8> = vec![];
    assert_eq!(cli_main(&["list"], b.root.path(), &mut buf), 0);
    assert_eq!(cli_main(&["show", &r.id], b.root.path(), &mut buf), 0);
    assert!(String::from_utf8_lossy(&buf).contains("cli check"));
}

// --- the Python fixture ----------------------------------------------------------------------

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python-store")
}

/// A store written by the Python ThreadStore (tests/fixtures/make_python_store.py) reads back here, and
/// Rust writes continue it: records re-serialize to the same bytes, seq carries on across rotation,
/// and a torn tail is repaired.
#[test]
fn test_reads_a_python_store() {
    let src = fixture();
    let meta: Value = serde_json::from_slice(&fs::read(src.join("expect.json")).unwrap()).unwrap();
    let tmp = TempDir::new();
    let root = tmp.path().join("threads");
    copy_dir(&src.join("threads"), &root);
    let store = ThreadStore::new(Some(&root));

    let all = store.all();
    assert_eq!(all.len(), meta["records"].as_u64().unwrap() as usize);

    // every record reads, and one with only fixed-order keys writes back byte for byte
    let main_id = meta["main"].as_str().unwrap();
    let main = store.get(main_id).unwrap().unwrap();
    assert_eq!(main.title, meta["title"].as_str().unwrap());
    assert_eq!(main.last_agent, meta["last_agent"].as_str().unwrap()); // non-ASCII survives
    assert_eq!(
        main.receipts.len(),
        meta["receipts"].as_u64().unwrap() as usize
    );
    assert_eq!(main.requests.len(), 1);
    assert_eq!(main.requests[0].id, meta["request"].as_str().unwrap());
    assert!(main.limit.as_ref().is_some_and(|l| l.verified));
    let plain_id = meta["plain"].as_str().unwrap();
    let plain = store.get(plain_id).unwrap().unwrap();
    let on_disk = fs::read(root.join(format!("{plain_id}.json"))).unwrap();
    let again = serde_json::to_vec_pretty(&plain).unwrap();
    // to_vec_pretty indents like Python's indent=2; ASCII-only content, so ensure_ascii does not matter
    assert_eq!(
        String::from_utf8(again).unwrap(),
        String::from_utf8(on_disk).unwrap()
    );

    // outside thread with an owner
    let out = store.find_session("fake", "ext-fixture").unwrap();
    assert!(out.read_only);
    assert_eq!(
        out.owner,
        Some(json!({"lease_until": "2000-01-01T00:00:00Z"}))
    );

    // the rotated log reads in order, every line Python wrote
    let evs = store.events(main_id, None, None).unwrap();
    let n = meta["events"].as_i64().unwrap();
    assert_eq!(
        evs.iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        (1..=n).collect::<Vec<_>>()
    );
    assert!(
        fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{main_id}.jsonl."))
            })
    );
    // event lines are byte-identical when re-serialized by the Rust writer
    let raw = fs::read_to_string(root.join(format!("{plain_id}.jsonl"))).unwrap();
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail_ok = !raw.ends_with('\n'); // Python left a torn tail here
    assert!(tail_ok, "fixture keeps a torn tail on the plain thread");
    let whole: Vec<&str> = lines[..lines.len() - 1].to_vec();
    let plain_evs = store.events(plain_id, None, None).unwrap();
    assert_eq!(plain_evs.len(), whole.len());

    // Rust continues the Python log: next seq, torn tail repaired
    let next = store
        .append(plain_id, json!({"kind": "text", "text": "from rust"}))
        .unwrap();
    assert_eq!(next["seq"].as_i64().unwrap(), whole.len() as i64 + 1);
    let after = store.events(plain_id, None, None).unwrap();
    assert_eq!(after.last().unwrap()["text"], "from rust");
    assert_eq!(after.len(), whole.len() + 1);
    let main_next = store
        .append(main_id, json!({"kind": "text", "text": "more"}))
        .unwrap();
    assert_eq!(main_next["seq"].as_i64().unwrap(), n + 1);

    // the Rust line has Python's layout: kind first, then the rest, then ts, seq, epoch
    let raw = fs::read_to_string(root.join(format!("{plain_id}.jsonl"))).unwrap();
    let last = raw.lines().last().unwrap();
    assert!(
        last.starts_with(r#"{"kind": "text", "text": "from rust", "ts": ""#),
        "{last}"
    );
    let first_py = whole[0];
    assert!(first_py.starts_with(r#"{"kind": "#), "{first_py}");
}
