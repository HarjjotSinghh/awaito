//! A fake `t3` command line for the T3 adapter tests. No T3 server, no agent, no network.
//!
//! State lives in `$FAKE_T3_DIR`: one folder per thread with `meta.json` and one file per run, so
//! two sends never write the same file. Runs play back on a clock: run i starts when it was queued
//! or when run i-1 ended, whichever is later, so a send to a busy thread is its next turn.
//! - `--version` prints a version line.
//! - `thread start <project> - [--provider P --model M] [--title T] --json` reads the prompt from
//!   stdin and prints `{threadId, projectId, runId}`. A prompt starting `crash` exits 1 with "boom".
//! - `thread send <id> - --json` prints `{runId, delivery}`. A prompt starting `crash` exits 1.
//! - `thread show <id> --messages N --json` prints `{thread, messages}` as of now.
//! - `thread list --json` prints every thread: `[{threadId, projectId, title, createdAt}]`.
//! - A start prompt starting `lost` makes the thread and its run, then exits 1 with "timed out", as
//!   a start that times out after T3 made the thread.
//! - Per prompt: `sleep:<s>` runs s seconds; `ask:<anything>` waits 1.5 s on a person (status
//!   `waiting`, `pendingRequestCount` 1) and then runs 0.3 s; `fail` ends `failed`; anything else
//!   runs 0.3 s and replies `echo: <prompt>`. `bg:<s>` and `tw:<s>` run 0.3 s and reply, then
//!   stay `waiting` for s seconds with `pendingBackgroundTasks` (one item) or `blockedOnThreadWait`
//!   true, as T3 does while a background task or a thread wait runs after the reply.
//! - `FAKE_T3_LOG=<file>` gets one JSON line per call with its argv.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::exit;

use awaito_engine::time::{iso, now};
use serde_json::{Value, json};

const RUN: f64 = 0.3;
const WAIT: f64 = 1.5;

fn log(argv: &[String]) {
    if let Ok(path) = std::env::var("FAKE_T3_LOG")
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(f, "{}", json!({"pid": std::process::id(), "argv": argv}));
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    exit(1)
}

fn root() -> PathBuf {
    match std::env::var("FAKE_T3_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => fail("FAKE_T3_DIR is not set"),
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Positional arguments: everything that is not a flag or a flag's value.
fn positional(args: &[String]) -> Vec<String> {
    let with_value = [
        "--provider",
        "--model",
        "--title",
        "--messages",
        "--project",
    ];
    let mut out = vec![];
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
        } else if with_value.contains(&a.as_str()) {
            skip = true;
        } else if !a.starts_with("--") {
            out.push(a.clone());
        }
    }
    out
}

fn stdin_text() -> String {
    let mut s = String::new();
    let _ = std::io::stdin().read_to_string(&mut s);
    s.trim().to_string()
}

fn write_json(path: &Path, v: &Value) {
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, v.to_string()).is_err() || fs::rename(&tmp, path).is_err() {
        fail("cannot write fake t3 state");
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// Queue one run on a thread; returns its id.
fn add_run(dir: &Path, prompt: &str) -> String {
    let t = now();
    let id = format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let name = format!("{:020}-{id}.json", (t * 1e6) as u64);
    write_json(
        &dir.join(name),
        &json!({"id": id, "prompt": prompt, "queued": t}),
    );
    id
}

fn runs(dir: &Path) -> Vec<Value> {
    let mut names: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension().is_some_and(|x| x == "json")
                        && p.file_name().is_some_and(|n| n != "meta.json")
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.iter().filter_map(|p| read_json(p)).collect()
}

/// How long a prompt waits on a person, then runs, and how it ends.
fn shape(prompt: &str) -> (f64, f64, &'static str, Option<String>) {
    if let Some(s) = prompt.strip_prefix("sleep:") {
        let s = s
            .split_whitespace()
            .next()
            .and_then(|w| w.parse::<f64>().ok())
            .unwrap_or(1.0);
        return (0.0, s, "completed", Some(format!("slept {s}")));
    }
    if prompt.starts_with("ask:") {
        return (WAIT, RUN, "completed", Some("answered in T3".into()));
    }
    if prompt.starts_with("fail") {
        return (0.0, RUN, "failed", None);
    }
    (0.0, RUN, "completed", Some(format!("echo: {prompt}")))
}

/// A background task (`bg:`) or a thread wait (`tw:`) after the reply: (seconds, field).
fn tail(prompt: &str) -> (f64, &'static str) {
    for (pre, field) in [("bg:", "bg"), ("tw:", "tw")] {
        if let Some(s) = prompt.strip_prefix(pre) {
            let s = s
                .split_whitespace()
                .next()
                .and_then(|w| w.parse::<f64>().ok())
                .unwrap_or(1.0);
            return (s, field);
        }
    }
    (0.0, "")
}

fn show(id: &str, n: usize) {
    let dir = root().join(id);
    let Some(meta) = read_json(&dir.join("meta.json")) else {
        fail(&format!("thread {id} not found"));
    };
    let t = now();
    let mut msgs = vec![];
    let mut status = "idle";
    let mut pending = 0;
    let mut after = "";
    let mut prev_end = 0.0_f64;
    let all = runs(&dir);
    for r in &all {
        let rid = r["id"].as_str().unwrap_or("");
        let prompt = r["prompt"].as_str().unwrap_or("");
        let start = r["queued"].as_f64().unwrap_or(t).max(prev_end);
        let (wait, run, end_status, reply) = shape(prompt);
        let (extra, field) = tail(prompt);
        let end = start + wait + run + extra;
        prev_end = end;
        if start > t {
            continue; // still queued behind a busy run
        }
        msgs.push(json!({"role": "user", "runId": rid, "text": prompt}));
        if t < start + wait {
            status = "waiting";
            pending = 1;
        } else if t < end - extra {
            status = "running";
        } else if t < end {
            status = "waiting"; // the reply is in; a background task or thread wait still runs
            after = field;
            pending = 0;
            if let Some(text) = reply {
                msgs.push(json!({"role": "assistant", "runId": rid, "text": text}));
            }
        } else {
            status = end_status;
            if let Some(text) = reply {
                msgs.push(json!({"role": "assistant", "runId": rid, "text": text}));
            }
        }
    }
    if prev_end > t && status != "waiting" && after.is_empty() {
        status = "running"; // a queued run is next
    }
    let keep = msgs.len().saturating_sub(n);
    let mut thread = json!({
        "threadId": id,
        "title": meta["title"],
        "status": status,
        "providerInstanceId": meta["provider"],
        "model": meta["model"],
        "pendingRequestCount": pending,
        "runCount": all.len(),
        "itemCount": msgs.len(),
        "updatedAt": iso(t),
        "parentThreadId": null,
        "archived": false,
    });
    match after {
        "bg" => thread["pendingBackgroundTasks"] = json!([{"id": "bg-1", "kind": "command"}]),
        "tw" => thread["blockedOnThreadWait"] = json!(true),
        _ => {}
    }
    println!(
        "{}",
        json!({"thread": thread, "messages": msgs[keep..].to_vec()})
    );
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    log(&argv);
    if argv.first().map(String::as_str) == Some("--version") {
        println!("t3 v0.0.0-fake");
        return;
    }
    let pos = positional(&argv);
    let verb: Vec<&str> = pos.iter().take(2).map(String::as_str).collect();
    match verb.as_slice() {
        ["thread", "start"] => {
            let project = pos.get(2).cloned().unwrap_or_default();
            let prompt = stdin_text();
            if prompt.starts_with("crash") {
                fail("boom");
            }
            let id = format!("fake-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let dir = root().join(&id);
            if fs::create_dir_all(&dir).is_err() {
                fail("cannot write fake t3 state");
            }
            write_json(
                &dir.join("meta.json"),
                &json!({
                    "project": project,
                    "provider": flag(&argv, "--provider"),
                    "model": flag(&argv, "--model"),
                    "title": flag(&argv, "--title"),
                    "createdAt": iso(now()),
                }),
            );
            let run = add_run(&dir, &prompt);
            if prompt.starts_with("lost") {
                fail("timed out");
            }
            println!(
                "{}",
                json!({"threadId": id, "projectId": project, "runId": run})
            );
        }
        ["thread", "send"] => {
            let id = pos.get(2).cloned().unwrap_or_default();
            let dir = root().join(&id);
            if !dir.join("meta.json").exists() {
                fail(&format!("thread {id} not found"));
            }
            let prompt = stdin_text();
            if prompt.starts_with("crash") {
                fail("boom");
            }
            let run = add_run(&dir, &prompt);
            println!("{}", json!({"runId": run, "delivery": "queued"}));
        }
        ["thread", "show"] => {
            let id = pos.get(2).cloned().unwrap_or_default();
            let n = flag(&argv, "--messages")
                .and_then(|s| s.parse().ok())
                .unwrap_or(4);
            show(&id, n);
        }
        ["thread", "list"] => {
            // like the real CLI: without --project it lists the current folder's project only
            let want = flag(&argv, "--project").unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            let mut rows = vec![];
            for d in fs::read_dir(root()).into_iter().flatten().flatten() {
                if let Some(m) = read_json(&d.path().join("meta.json"))
                    && m["project"].as_str() == Some(want.as_str())
                {
                    rows.push(json!({"threadId": d.file_name().to_string_lossy(),
                        "projectId": m["project"], "title": m["title"], "createdAt": m["createdAt"]}));
                }
            }
            println!("{}", Value::Array(rows));
        }
        _ => fail(&format!("unknown command: {}", argv.join(" "))),
    }
}
