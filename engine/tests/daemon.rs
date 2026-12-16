//! `awaito-engined` over its socket, with the fake adapter and a temp home: actions, the change
//! cursor, subscribe, single instance and graceful shutdown.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

static N: AtomicU64 = AtomicU64::new(0);

/// A short temp folder: a Unix socket path must stay under about 100 bytes.
struct Home(PathBuf);

impl Home {
    fn new() -> Home {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = PathBuf::from(format!("/tmp/awd-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("proj")).expect("temp home");
        Home(p)
    }
    fn sock(&self) -> PathBuf {
        self.0.join("engine.sock")
    }
    fn proj(&self) -> String {
        self.0.join("proj").to_string_lossy().into_owned()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn(home: &Path) -> Child {
    spawn_with(home, &[], Stdio::null())
}

/// The daemon with extra flags, stderr going to `err`.
fn spawn_with(home: &Path, extra: &[&str], err: Stdio) -> Child {
    Command::new(env!("CARGO_BIN_EXE_awaito-engined"))
        .args([
            "--home",
            &home.to_string_lossy(),
            "--fake",
            "--no-claude",
            "--no-t3",
            "--no-codex",
            "--no-agy",
            "--tick",
            "0.2",
        ])
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(err)
        .spawn()
        .expect("spawn awaito-engined")
}

fn log_file(home: &Home) -> (PathBuf, Stdio) {
    let p = home.0.join("engine.log");
    let f = std::fs::File::create(&p).expect("log file");
    (p, Stdio::from(f))
}

fn exited(child: &mut Child, secs: f64) -> Option<std::process::ExitStatus> {
    let mut st = None;
    until(secs, || {
        st = child.try_wait().unwrap();
        st.is_some()
    });
    st
}

fn until(secs: f64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

struct Conn {
    w: UnixStream,
    r: BufReader<UnixStream>,
    n: u64,
}

impl Conn {
    fn open(sock: &Path) -> Conn {
        let mut s = None;
        assert!(until(10.0, || {
            s = UnixStream::connect(sock).ok();
            s.is_some()
        }));
        let w = s.unwrap();
        w.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let r = BufReader::new(w.try_clone().unwrap());
        Conn { w, r, n: 0 }
    }

    fn line(&mut self) -> Value {
        let mut s = String::new();
        self.r.read_line(&mut s).expect("reply line");
        serde_json::from_str(&s).expect("reply is JSON")
    }

    fn raw(&mut self, text: &str) -> Value {
        self.w.write_all(text.as_bytes()).unwrap();
        self.line()
    }

    /// The whole reply.
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.n += 1;
        let req = json!({"id": self.n, "method": method, "params": params});
        let r = self.raw(&format!("{req}\n"));
        assert_eq!(r["id"], json!(self.n));
        r
    }

    /// The result; panics on an error reply.
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.rpc(method, params);
        assert!(r.get("error").is_none(), "{method} failed: {r}");
        r["result"].clone()
    }

    fn err_code(&mut self, method: &str, params: Value) -> String {
        let r = self.rpc(method, params);
        r["error"]["code"].as_str().unwrap_or("").to_string()
    }

    fn status_until(&mut self, tid: &str, want: &str) -> Value {
        let mut last = Value::Null;
        let hit = until(10.0, || {
            last = self.ok("thread", json!({"id": tid}));
            last["status"] == json!(want)
        });
        assert!(hit, "thread {tid} never became {want}: {last}");
        last
    }
}

struct Daemon {
    child: Child,
    home: Home,
}

impl Daemon {
    fn new() -> Daemon {
        let home = Home::new();
        let child = spawn(&home.0);
        assert!(until(10.0, || UnixStream::connect(home.sock()).is_ok()));
        Daemon { child, home }
    }
    fn conn(&self) -> Conn {
        Conn::open(&self.home.sock())
    }
    fn start(&self, c: &mut Conn, prompt: &str) -> String {
        let r = c.ok(
            "start",
            json!({"agent": "fake", "project": self.home.proj(), "prompt": prompt}),
        );
        r["id"].as_str().unwrap().to_string()
    }
    fn term(&mut self) -> std::process::ExitStatus {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: sends SIGTERM to our own child.
        unsafe { kill(self.child.id() as i32, 15) };
        let mut st = None;
        assert!(until(15.0, || {
            st = self.child.try_wait().unwrap();
            st.is_some()
        }));
        st.unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn health_and_protocol_errors() {
    let d = Daemon::new();
    let mut c = d.conn();
    let h = c.ok("health", json!({}));
    assert_eq!(h["ok"], json!(true));
    assert_eq!(h["protocol"], json!(1));
    assert_eq!(h["adapters"], json!(["fake"]));
    let mode = std::fs::metadata(d.home.sock())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let dir = std::fs::metadata(&d.home.0).unwrap().permissions().mode();
    assert_eq!(dir & 0o777, 0o700);
    assert_eq!(c.err_code("nope", json!({})), "unknown_method");
    // the app's first-run check asks for the report with the engine's own words
    let prompt = c.ok("prompts", json!({}))["claude"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(prompt, awaito_engine::appended_prompt());
    assert!(prompt.contains("awaito-report"));
    assert_eq!(c.err_code("thread", json!({})), "bad_request");
    assert_eq!(
        c.err_code("thread", json!({"id": "thr-000000000000"})),
        "not_found"
    );
    assert_eq!(
        c.err_code(
            "start",
            json!({"agent": "ghost", "project": "/tmp", "prompt": "x"})
        ),
        "unknown_agent"
    );
    let r = c.raw("not json\n");
    assert_eq!(r["error"]["code"], json!("parse_error"));
    // the connection still works after a bad line
    assert_eq!(
        c.ok("agents", json!({}))["agents"][0]["name"],
        json!("fake")
    );
}

#[test]
fn start_send_view_and_events() {
    let d = Daemon::new();
    let mut c = d.conn();
    let tid = d.start(&mut c, "hello there");
    let v = c.status_until(&tid, "idle");
    assert_eq!(v["lastAgent"], json!("echo: hello there"));
    assert!(v.get("quietFor").is_some(), "view fields: {v}");
    c.ok("send", json!({"id": tid, "text": "again"}));
    let v = c.status_until(&tid, "idle");
    assert_eq!(v["lastAgent"], json!("echo: again"));
    assert_eq!(v["turns"], json!(2));

    let all = c.ok("events", json!({"id": tid}));
    let evs = all["events"].as_array().unwrap();
    let kinds: Vec<&str> = evs.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(
        kinds.contains(&"user") && kinds.contains(&"finished"),
        "{kinds:?}"
    );
    let last = all["last"].as_i64().unwrap();
    assert!(
        evs.iter()
            .all(|e| e["epoch"].is_string() && e["seq"].is_i64())
    );
    let none = c.ok("events", json!({"id": tid, "after": last}));
    assert_eq!(none["events"], json!([]));
    assert_eq!(none["last"], json!(last));
    let tail = c.ok("events", json!({"id": tid, "after": last - 2}));
    assert_eq!(tail["events"].as_array().unwrap().len(), 2);

    let list = c.ok("threads", json!({"agent": "fake"}));
    assert_eq!(list["threads"][0]["id"], json!(tid));
    assert_eq!(
        c.ok("threads", json!({"status": "running"}))["threads"],
        json!([])
    );
    assert_eq!(
        c.err_code("threads", json!({"status": "bogus"})),
        "bad_request"
    );
}

#[test]
fn stop_and_interrupt() {
    let d = Daemon::new();
    let mut c = d.conn();
    let a = d.start(&mut c, "sleep:30 long job");
    c.status_until(&a, "running");
    c.ok("stop", json!({"id": a}));
    c.status_until(&a, "stopped");

    let b = d.start(&mut c, "sleep:30 another");
    c.status_until(&b, "running");
    c.ok("interrupt", json!({"id": b, "level": "soft"}));
    c.status_until(&b, "stopped"); // the fake ends a soft-interrupted turn as stopped
    assert_eq!(
        c.err_code("interrupt", json!({"id": b, "level": "gentle"})),
        "bad_request"
    );
}

#[test]
fn respond_to_a_request() {
    let d = Daemon::new();
    let mut c = d.conn();
    let tid = d.start(&mut c, "ask:permission edit the file");
    let v = c.status_until(&tid, "waiting");
    let rid = v["requests"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        c.err_code(
            "respond",
            json!({"id": tid, "requestId": rid, "decision": "maybe"})
        ),
        "bad_request"
    );
    assert_eq!(
        c.err_code(
            "respond",
            json!({"id": tid, "requestId": "r-none", "decision": "accept"})
        ),
        "stale"
    );
    c.ok(
        "respond",
        json!({"id": tid, "requestId": rid, "decision": "accept"}),
    );
    let v = c.status_until(&tid, "idle");
    assert_eq!(v["requests"], json!([]));
}

#[test]
fn change_cursor_and_long_poll() {
    let d = Daemon::new();
    let mut c = d.conn();
    let first = c.ok("changes", json!({}));
    assert_eq!(first["reset"], json!(true));
    assert_eq!(first["threads"], json!([]));
    let cur = first["cursor"].as_str().unwrap().to_string();

    // a long-poll on a second connection wakes when a thread changes
    let sock = d.home.sock();
    let cur2 = cur.clone();
    let waiter = std::thread::spawn(move || {
        let mut c2 = Conn::open(&sock);
        let t0 = Instant::now();
        let r = c2.ok("changes", json!({"cursor": cur2, "wait": 10}));
        (r, t0.elapsed())
    });
    std::thread::sleep(Duration::from_millis(200));
    let tid = d.start(&mut c, "hi");
    let (r, took) = waiter.join().unwrap();
    assert!(
        took < Duration::from_secs(5),
        "long-poll did not wake: {took:?}"
    );
    assert_eq!(r["reset"], json!(false));
    assert_eq!(r["threads"][0]["id"], json!(tid));
    assert!(r["threads"][0]["seq"].is_i64());

    c.status_until(&tid, "idle");
    let mut cur = c.ok("changes", json!({"cursor": cur}))["cursor"]
        .as_str()
        .unwrap()
        .to_string();
    // nothing new: an empty answer after the wait
    let quiet = c.ok("changes", json!({"cursor": cur, "wait": 0.3}));
    assert_eq!(quiet["threads"], json!([]));
    assert_eq!(quiet["cursor"], json!(cur));
    // a cursor from another daemon (epoch) resets
    let other = c.ok("changes", json!({"cursor": "deadbeef:3"}));
    assert_eq!(other["reset"], json!(true));
    assert_eq!(other["threads"][0]["id"], json!(tid));

    // subscribe streams one line per batch
    let mut s = d.conn();
    s.w.write_all(
        format!(
            "{}\n",
            json!({"id": "sub", "method": "subscribe", "params": {"cursor": cur}})
        )
        .as_bytes(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    c.ok("send", json!({"id": tid, "text": "more"}));
    let got = s.line();
    assert_eq!(got["id"], json!("sub"));
    assert_eq!(got["result"]["threads"][0]["id"], json!(tid));
    cur = got["result"]["cursor"].as_str().unwrap().to_string();
    assert_ne!(cur, "");
}

#[test]
fn second_instance_exits_cleanly() {
    let d = Daemon::new();
    let mut c = d.conn();
    let pid = c.ok("health", json!({}))["pid"].clone();
    let mut second = spawn(&d.home.0);
    let mut st = None;
    assert!(until(10.0, || {
        st = second.try_wait().unwrap();
        st.is_some()
    }));
    assert!(st.unwrap().success());
    assert_eq!(
        c.ok("health", json!({}))["pid"],
        pid,
        "the first daemon still serves"
    );
}

#[test]
fn sigterm_shuts_down_and_removes_the_socket() {
    let mut d = Daemon::new();
    let mut c = d.conn();
    let tid = d.start(&mut c, "sleep:30 still going");
    c.status_until(&tid, "running");
    drop(c);
    let st = d.term();
    assert!(st.success(), "exit status {st:?}");
    assert!(!d.home.sock().exists(), "socket left behind");
    assert!(
        d.home.0.join("threads/.shutdown").exists(),
        "no clean shutdown marker"
    );

    // a new daemon on the same home marks the busy thread interrupted (restart, not crash), then
    // continues it once on its own
    let child = spawn(&d.home.0);
    d.child = child;
    let mut c = d.conn();
    assert_eq!(c.ok("health", json!({}))["cleanStart"], json!(true));
    let v = c.ok("thread", json!({"id": tid}));
    assert_eq!(
        v["lastUser"],
        json!(awaito_engine::engine::AUTO_CONTINUE_TEXT)
    );
    assert!(
        ["starting", "running", "idle"].contains(&v["status"].as_str().unwrap_or_default()),
        "status {}",
        v["status"]
    );
}

#[test]
fn shutdown_method_stops_the_daemon() {
    let mut d = Daemon::new();
    let mut c = d.conn();
    assert_eq!(c.ok("shutdown", json!({})), json!({"ok": true}));
    let mut st = None;
    assert!(until(15.0, || {
        st = d.child.try_wait().unwrap();
        st.is_some()
    }));
    assert!(st.unwrap().success());
    assert!(!d.home.sock().exists());
}

#[test]
fn idle_exit_stops_the_daemon_and_logs_why() {
    let home = Home::new();
    let (log, err) = log_file(&home);
    let mut child = spawn_with(&home.0, &["--idle-exit", "1"], err);
    assert!(until(10.0, || UnixStream::connect(home.sock()).is_ok()));
    let st = exited(&mut child, 10.0).expect("the idle daemon never exited");
    assert!(st.success(), "exit status {st:?}");
    assert!(!home.sock().exists(), "socket left behind");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("exit: idle for 1 s"), "log: {text}");
}

#[test]
fn bad_lifecycle_flags_are_refused() {
    let home = Home::new();
    for extra in [
        &["--idle-exit", "-1"][..],
        &["--parent-pid", "0"][..],
        &["--parent-grace", "0"][..],
    ] {
        let mut child = spawn_with(&home.0, extra, Stdio::null());
        let st = exited(&mut child, 10.0).expect("exits");
        assert_eq!(st.code(), Some(2), "{extra:?}");
    }
}

#[test]
fn parent_gone_keeps_running_agents_then_exits_when_idle() {
    let home = Home::new();
    let (log, err) = log_file(&home);
    let mut parent = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    let pid = parent.id().to_string();
    let args = [
        "--idle-exit",
        "0",
        "--parent-pid",
        &pid,
        "--parent-grace",
        "1",
    ];
    let mut child = spawn_with(&home.0, &args, err);
    let tid = {
        let mut c = Conn::open(&home.sock());
        let r = c.ok(
            "start",
            json!({"agent": "fake", "project": home.proj(), "prompt": "sleep:3 job"}),
        );
        r["id"].as_str().unwrap().to_string()
    };
    parent.kill().unwrap();
    parent.wait().unwrap();
    // past the 1 s grace the agent still runs and the daemon still serves
    std::thread::sleep(Duration::from_millis(1600));
    assert!(
        child.try_wait().unwrap().is_none(),
        "daemon left while an agent ran"
    );
    {
        let mut c = Conn::open(&home.sock());
        assert_eq!(
            c.ok("thread", json!({"id": tid}))["status"],
            json!("running")
        );
    }
    // the turn finishes on its own, then the daemon exits once idle for the grace window
    let st = exited(&mut child, 15.0).expect("daemon never exited after the agent finished");
    assert!(st.success(), "exit status {st:?}");
    let rec: Value =
        serde_json::from_slice(&std::fs::read(home.0.join(format!("threads/{tid}.json"))).unwrap())
            .unwrap();
    assert_eq!(rec["status"], json!("idle"), "the agent was cut short");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains(&format!("parent {pid} is gone")),
        "log: {text}"
    );
    assert!(
        text.contains(&format!("exit: parent {pid} gone")),
        "log: {text}"
    );
}

#[test]
fn t3_adapter_registers_from_the_flag_and_runs_a_turn() {
    let home = Home::new();
    let state = home.0.join("t3state");
    std::fs::create_dir_all(&state).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_awaito-engined"))
        .args([
            "--home",
            &home.0.to_string_lossy(),
            "--no-claude",
            "--no-codex",
            "--no-agy",
        ])
        .args(["--t3", env!("CARGO_BIN_EXE_fake_t3"), "--tick", "0.2"])
        .env("FAKE_T3_DIR", &state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn awaito-engined");
    let mut c = Conn::open(&home.sock());
    assert_eq!(c.ok("health", json!({}))["adapters"], json!(["t3"]));
    let r = c.ok(
        "start",
        json!({"agent": "t3", "project": home.proj(), "prompt": "hello t3"}),
    );
    let tid = r["id"].as_str().unwrap().to_string();
    let mut last = Value::Null;
    // the daemon's adapter polls every 3 s by default
    let idle = until(15.0, || {
        last = c.ok("thread", json!({"id": tid}));
        last["status"] == json!("idle")
    });
    assert!(idle, "never idle: {last}");
    assert_eq!(last["lastAgent"], json!("echo: hello t3"));
    assert!(last["session"].as_str().unwrap().starts_with("fake-"));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn t3_bin_needs_an_executable_file() {
    let home = Home::new();
    let plain = home.0.join("t3-plain");
    std::fs::write(&plain, "#!/bin/sh\n").unwrap();
    assert_eq!(awaito_engine::daemon::t3_bin(Some(&plain), &home.0), None);
    let mut p = std::fs::metadata(&plain).unwrap().permissions();
    p.set_mode(0o755);
    std::fs::set_permissions(&plain, p).unwrap();
    assert_eq!(
        awaito_engine::daemon::t3_bin(Some(&plain), &home.0),
        Some(plain.clone())
    );
    assert_eq!(
        awaito_engine::daemon::t3_bin(Some(&home.0.join("missing")), &home.0),
        None
    );
}

/// A hidden record (the one-time rule-6 cleanup) leaves the thread list but is never deleted: `thread`
/// still reads it. The daemon runs the cleanup once per store and leaves its marker.
#[test]
fn hidden_records_leave_the_list_and_stay_readable() {
    let home = Home::new();
    let threads = home.0.join("threads");
    std::fs::create_dir_all(&threads).unwrap();
    std::fs::set_permissions(&threads, std::fs::Permissions::from_mode(0o700)).unwrap();
    let child = spawn(&home.0);
    assert!(until(10.0, || UnixStream::connect(home.sock()).is_ok()));
    let d = Daemon { child, home };
    let mut c = d.conn();
    let tid = d.start(&mut c, "hide me later");
    c.status_until(&tid, "idle");
    let marker = d
        .home
        .0
        .join("threads")
        .join(awaito_engine::daemon::RULE6_MARKER);
    assert!(
        until(10.0, || marker.is_file()),
        "the cleanup leaves its marker"
    );
    let store = awaito_engine::ThreadStore::new(Some(&d.home.0.join("threads")));
    store
        .update_json(
            &tid,
            json!({"hidden": {"why": "t3-code", "at": "2026-11-16T00:00:00Z"}}),
        )
        .unwrap();
    assert_eq!(c.ok("threads", json!({}))["threads"], json!([]));
    let v = c.ok("thread", json!({"id": tid}));
    assert_eq!(v["hidden"]["why"], json!("t3-code"));
}

/// A cleanup that skipped a record on an error writes no marker and says so in engine.log, so the
/// next start tries again (here: an outside record of an agent this daemon has no adapter for).
#[test]
fn rule6_marker_waits_when_a_record_was_skipped() {
    let home = Home::new();
    let threads = home.0.join("threads");
    std::fs::create_dir_all(&threads).unwrap();
    std::fs::set_permissions(&threads, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = awaito_engine::ThreadStore::new(Some(&threads));
    let info = awaito_engine::SessionInfo {
        session: "codex-old".into(),
        project_path: home.0.to_string_lossy().into_owned(),
        ..Default::default()
    };
    store.upsert_outside("codex", &info).unwrap();
    let (log, err) = log_file(&home);
    let child = spawn_with(&home.0, &[], err);
    assert!(until(10.0, || UnixStream::connect(home.sock()).is_ok()));
    let d = Daemon { child, home };
    assert!(
        until(10.0, || std::fs::read_to_string(&log).is_ok_and(
            |s| s.contains("rule 6: skipped 1 record(s) on an error")
        )),
        "the skip is logged"
    );
    assert!(!threads.join(awaito_engine::daemon::RULE6_MARKER).exists());
    drop(d);
}

#[test]
fn move_answers_over_the_socket_and_refuses_what_it_cannot_do() {
    // only the fake adapter runs here: the engine tests (tests/move_agent.rs) cover a real move
    let d = Daemon::new();
    let mut c = d.conn();
    let id = d.start(&mut c, "hello");
    assert_eq!(
        c.err_code("move", json!({"id": id})),
        "bad_request",
        "agent is required"
    );
    assert_eq!(
        c.err_code("move", json!({"id": id, "agent": "fake"})),
        "bad_request"
    );
    assert_eq!(
        c.err_code("move", json!({"id": id, "agent": "codex", "summary": "x"})),
        "unknown_agent"
    );
    assert_eq!(
        c.err_code("move", json!({"id": "thr-000000000000", "agent": "codex"})),
        "not_found"
    );
}

#[test]
fn fork_answers_over_the_socket() {
    let d = Daemon::new();
    let mut c = d.conn();
    let tid = d.start(&mut c, "one");
    c.status_until(&tid, "idle");
    c.ok("send", json!({"id": tid, "text": "two"}));
    c.status_until(&tid, "idle");
    let evs = c.ok("events", json!({"id": tid}))["events"].clone();
    let at = evs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "text")
        .and_then(|e| e["seq"].as_i64())
        .unwrap();
    let res = c.ok("fork", json!({"threadId": tid, "at": at}));
    let new = res["threadId"].as_str().unwrap().to_string();
    assert_ne!(new, tid);
    let v = c.status_until(&new, "idle");
    assert_eq!(
        v["forkedFrom"],
        json!({"threadId": tid, "at": at, "mode": "native"})
    );
    assert_eq!(v["lastAgent"], json!("echo: one"));
    let tip = c.ok("fork", json!({"threadId": tid}));
    assert!(tip["threadId"].is_string());
    assert_eq!(
        c.err_code("fork", json!({"threadId": tid, "at": 99999})),
        "bad_request"
    );
    assert_eq!(c.err_code("fork", json!({})), "bad_request");
    assert_eq!(
        c.err_code("fork", json!({"threadId": "thr-000000000000"})),
        "not_found"
    );
}

#[test]
fn set_project_answers_over_the_socket() {
    let d = Daemon::new();
    let mut c = d.conn();
    let tid = d.start(&mut c, "one");
    c.status_until(&tid, "idle");
    let to = d.home.0.join("other");
    std::fs::create_dir_all(&to).unwrap();
    let to = to.to_string_lossy().into_owned();
    let real = std::fs::canonicalize(&to)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let v = c.ok(
        "set_project",
        json!({"id": tid, "path": to, "title": "Other", "commandId": "m1"}),
    );
    assert_eq!(v["project"], json!({"path": real, "title": "Other"}));
    assert_eq!(v["rehomed"]["mode"], "native");
    // the same folder again: no change
    let same = c.ok(
        "set_project",
        json!({"id": tid, "path": to, "title": "Other"}),
    );
    assert_eq!(same["rehomed"], v["rehomed"]);
    // the next turn runs in the new folder
    c.ok("send", json!({"id": tid, "text": "pwd"}));
    let after = c.status_until(&tid, "idle");
    assert_eq!(after["lastAgent"], json!(format!("cwd: {real}")));
    // a running turn is busy
    c.ok("send", json!({"id": tid, "text": "sleep:3 long"}));
    assert_eq!(
        c.err_code("set_project", json!({"id": tid, "path": d.home.proj()})),
        "busy"
    );
    c.ok("stop", json!({"id": tid}));
    assert_eq!(
        c.err_code("set_project", json!({"id": tid, "path": "/no/such/folder"})),
        "bad_request"
    );
    assert_eq!(c.err_code("set_project", json!({"id": tid})), "bad_request");
    assert_eq!(
        c.err_code(
            "set_project",
            json!({"id": "thr-000000000000", "path": d.home.proj()})
        ),
        "not_found"
    );
}

#[test]
fn steer_after_completion_never_launches_another_turn() {
    let d = Daemon::new();
    let mut c = d.conn();
    let id = d.start(&mut c, "original");
    let before = c.status_until(&id, "idle");
    assert_eq!(c.err_code("steer", json!({"id":id,"text":"late"})), "bad_request");
    let after = c.ok("thread", json!({"id":id}));
    assert_eq!(after["turns"], before["turns"]);
    assert_eq!(after["lastUser"], "original");
}
