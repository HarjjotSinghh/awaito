//! A stand-in for `codex app-server` in tests: it answers the handshake and thread calls, then
//! replays a recorded turn from tests/fixtures/codex/0.172.0 on each `turn/start`.
//!
//! The fixture is picked by the prompt: "approve" replays `app_approval`, "count" replays
//! `app_interrupt`, "limit" replays `app_usage_limit`, "think" replays the 0.173.0
//! `app_reasoning` (reasoning summaries before a command), anything else `app_ok`. A server request in
//! the fixture waits for the client's answer; `{"fake":"wait_interrupt"}` waits for
//! `turn/interrupt`. Before each completed `agentMessage` or `reasoning` item it streams the item's
//! text as deltas, the way codex 0.173 does. Every call and answer goes to `$FAKE_CODEX_LOG` as one
//! JSON line.
//! `--version` prints `codex-cli 0.172.0`.
//!
//! Each `turn/start` also records its prompt in `$CODEX_HOME/fake-turns/<thread>.jsonl` (turn ids
//! `turn-1`, `turn-2`, ...). `thread/read` returns those turns, and `thread/fork` copies them, up
//! to and including `lastTurnId`, into a new thread.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};

use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex/0.172.0");
const THREAD: &str = "01a22f66-0bc7-75e0-b180-7482547e584d";

fn log(what: &str, v: Value) {
    let Ok(path) = std::env::var("FAKE_CODEX_LOG") else {
        return;
    };
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", json!({"what": what, "v": v}));
    }
}

fn turns_path(home: &str, thread: &str) -> String {
    format!("{home}/fake-turns/{thread}.jsonl")
}

/// The turns recorded for `thread`: `{"id", "prompt"}`.
fn turns_of(home: &str, thread: &str) -> Vec<Value> {
    fs::read_to_string(turns_path(home, thread))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn save_turns(home: &str, thread: &str, turns: &[Value]) {
    let _ = fs::create_dir_all(format!("{home}/fake-turns"));
    let body: String = turns.iter().map(|t| format!("{t}\n")).collect();
    let _ = fs::write(turns_path(home, thread), body);
}

fn out(v: &Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

/// What the replay is blocked on.
enum Wait {
    Nothing,
    Answer(Value),
    Interrupt,
}

struct Replay {
    lines: Vec<Value>,
    at: usize,
    wait: Wait,
    /// The thread id this client was given; deltas carry it.
    thread: String,
}

impl Replay {
    /// Write lines until one needs the client, or the end.
    fn run(&mut self) {
        while self.at < self.lines.len() {
            let v = self.lines[self.at].clone();
            self.at += 1;
            if v.get("fake").and_then(Value::as_str) == Some("wait_interrupt") {
                self.wait = Wait::Interrupt;
                return;
            }
            deltas(&v, &self.thread);
            out(&v);
            if v.get("method").is_some()
                && let Some(id) = v.get("id")
            {
                self.wait = Wait::Answer(id.clone());
                return;
            }
        }
        self.wait = Wait::Nothing;
        log("replay_ok", json!(null));
    }
}

/// The deltas codex streams before a completed `agentMessage` or `reasoning` item (the recorded
/// fixtures dropped them): its text in two pieces, as `item/agentMessage/delta`, or each summary
/// part as `item/reasoning/summaryPartAdded` and two `item/reasoning/summaryTextDelta`.
fn deltas(v: &Value, thread: &str) {
    if v.get("method").and_then(Value::as_str) != Some("item/completed") {
        return;
    }
    let p = &v["params"];
    let item = &p["item"];
    let id = item["id"].as_str().unwrap_or("");
    let base = json!({"threadId": thread, "turnId": p["turnId"], "itemId": id});
    let halves = |t: &str| {
        let cut = t
            .char_indices()
            .nth(t.chars().count() / 2)
            .map_or(t.len(), |(i, _)| i);
        (t[..cut].to_string(), t[cut..].to_string())
    };
    let send = |method: &str, extra: Value| {
        let mut params = base.clone();
        for (k, x) in extra.as_object().into_iter().flatten() {
            params[k] = x.clone();
        }
        out(&json!({"method": method, "params": params}));
    };
    match item["type"].as_str() {
        Some("agentMessage") => {
            let (a, b) = halves(item["text"].as_str().unwrap_or(""));
            send("item/agentMessage/delta", json!({"delta": a}));
            send("item/agentMessage/delta", json!({"delta": b}));
        }
        Some("reasoning") => {
            for (i, part) in item["summary"].as_array().into_iter().flatten().enumerate() {
                send(
                    "item/reasoning/summaryPartAdded",
                    json!({"summaryIndex": i}),
                );
                let (a, b) = halves(part.as_str().unwrap_or(""));
                send(
                    "item/reasoning/summaryTextDelta",
                    json!({"summaryIndex": i, "delta": a}),
                );
                send(
                    "item/reasoning/summaryTextDelta",
                    json!({"summaryIndex": i, "delta": b}),
                );
            }
        }
        _ => {}
    }
}

fn fixture(prompt: &str) -> &'static str {
    let p = prompt.to_lowercase();
    if p.contains("approve") {
        "app_approval"
    } else if p.contains("count") {
        "app_interrupt"
    } else if p.contains("limit") {
        "app_usage_limit"
    } else if p.contains("think") {
        "../0.173.0/app_reasoning"
    } else {
        "app_ok"
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--version") {
        println!("codex-cli 0.172.0");
        return;
    }
    log("argv", json!(args));
    let stavell: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(k, _)| k.starts_with("STAVELL_"))
        .map(|(k, v)| (k, json!(v)))
        .collect();
    log("env", Value::Object(stavell));
    let home = std::env::var("CODEX_HOME").unwrap_or_else(|_| "/tmp/fake-codex".into());
    let mut replay: Option<Replay> = None;
    let mut model = "gpt-6.2-sol".to_string();
    let mut thread = THREAD.to_string();
    for line in BufReader::new(std::io::stdin())
        .lines()
        .map_while(Result::ok)
    {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = v.get("method").and_then(Value::as_str);
        let id = v.get("id").cloned();
        let params = v.get("params").cloned().unwrap_or(json!({}));
        match (method, id) {
            (Some(m), Some(id)) => {
                log(m, params.clone());
                let result = match m {
                    "initialize" => json!({"userAgent": "codex_fake/0.172.0", "codexHome": home}),
                    "thread/start" | "thread/resume" => {
                        if std::path::Path::new(&home).join("delay-thread").exists() {
                            std::thread::sleep(std::time::Duration::from_millis(450));
                        }
                        if let Some(x) = params.get("model").and_then(Value::as_str) {
                            model = x.to_string();
                        }
                        let tid = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or(THREAD);
                        thread = tid.to_string();
                        let path = format!("{home}/sessions/2026/12/01/rollout-{tid}.jsonl");
                        json!({"thread": {"id": tid, "path": path, "cliVersion": "0.172.0",
                                          "cwd": params.get("cwd")},
                               "model": model, "reasoningEffort": "medium"})
                    }
                    "thread/fork" => {
                        if let Some(x) = params.get("model").and_then(Value::as_str) {
                            model = x.to_string();
                        }
                        let src = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                        let mut turns = turns_of(&home, src);
                        if let Some(last) = params.get("lastTurnId").and_then(Value::as_str) {
                            match turns.iter().position(|t| t["id"] == last) {
                                Some(i) => turns.truncate(i + 1),
                                None => {
                                    out(&json!({"id": id, "error": {"code": -32600,
                                                                    "message": "unknown turn"}}));
                                    continue;
                                }
                            }
                        }
                        let nanos = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        let tid = format!("0f0f0f0f-0000-7000-8000-{:012x}", nanos % (1 << 48));
                        save_turns(&home, &tid, &turns);
                        thread = tid.clone();
                        let path = format!("{home}/sessions/2026/12/01/rollout-{tid}.jsonl");
                        json!({"thread": {"id": tid, "path": path, "cliVersion": "0.172.0",
                                          "cwd": params.get("cwd")},
                               "model": model, "reasoningEffort": "medium"})
                    }
                    "thread/read" => {
                        let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                        let turns: Vec<Value> = turns_of(&home, tid)
                            .iter()
                            .map(|t| {
                                json!({"id": t["id"], "items": [{"type": "userMessage",
                                    "content": [{"type": "text", "text": t["prompt"]}]}]})
                            })
                            .collect();
                        json!({"thread": {"id": tid, "turns": turns}})
                    }
                    "turn/start" => {
                        let prompt = params["input"][0]["text"].as_str().unwrap_or("");
                        let mut turns = turns_of(&home, &thread);
                        turns.push(json!({"id": format!("turn-{}", turns.len() + 1),
                                          "prompt": prompt}));
                        save_turns(&home, &thread, &turns);
                        let name = fixture(prompt);
                        let mut lines: Vec<Value> =
                            fs::read_to_string(format!("{FIXTURES}/{name}.jsonl"))
                                .unwrap_or_default()
                                .lines()
                                .filter_map(|l| serde_json::from_str(l).ok())
                                .collect();
                        // Replays on a fork must finish on its new ID. Leave child IDs alone.
                        if let Some(source) = lines
                            .iter()
                            .find(|l| l["method"] == "turn/started")
                            .and_then(|l| l.pointer("/params/threadId").cloned())
                        {
                            for line in &mut lines {
                                if line["params"]["threadId"] == source {
                                    line["params"]["threadId"] = json!(thread);
                                }
                            }
                        }
                        let turn = lines
                            .iter()
                            .find(|l| l["method"] == "turn/started")
                            .and_then(|l| l["params"]["turn"]["id"].as_str())
                            .unwrap_or("turn-1")
                            .to_string();
                        out(&json!({"id": id, "result": {"turn": {"id": turn,
                                                                    "status": "inProgress"}}}));
                        if prompt == "[workspace-denied]" {
                            out(&json!({"method":"turn/completed","params":{
                                "threadId":thread,"turn":{"id":turn,"status":"failed",
                                "error":{"message":"failed to load workspace requirements: permission denied",
                                         "codexErrorInfo":"other"}}}}));
                            continue;
                        }
                        let mut r = Replay {
                            lines,
                            at: 0,
                            wait: Wait::Nothing,
                            thread: thread.clone(),
                        };
                        r.run();
                        replay = Some(r);
                        continue;
                    }
                    "turn/interrupt" => {
                        out(&json!({"id": id, "result": {}}));
                        if let Some(r) = replay.as_mut()
                            && matches!(r.wait, Wait::Interrupt)
                        {
                            r.run();
                        }
                        continue;
                    }
                    "turn/steer" => json!({"turnId": params.get("expectedTurnId")}),
                    _ => {
                        out(&json!({"id": id, "error": {"code": -32601, "message": "unknown"}}));
                        continue;
                    }
                };
                out(&json!({"id": id, "result": result}));
            }
            (Some(m), None) => log(m, params),
            (None, Some(id)) => {
                // the client's answer to a server request
                log(
                    "answer",
                    json!({"id": id, "result": v.get("result"),
                                     "error": v.get("error")}),
                );
                if let Some(r) = replay.as_mut()
                    && matches!(&r.wait, Wait::Answer(w) if *w == id)
                {
                    r.run();
                }
            }
            (None, None) => {}
        }
    }
    log("eof", json!(null));
}
