//! A stand-in for `agy acp` in tests: it answers `initialize`, the session calls and
//! `session/set_config_option`, then replays a recorded turn from tests/fixtures/agy/1.5.28 on each
//! `session/prompt`.
//!
//! The fixture is picked by the prompt: "approve" replays `acp_approval`, "count" or "sleep"
//! replays `acp_interrupt`, "limit" answers the prompt with a usage-limit error, "think" replays
//! `acp_thinking` (thought chunks before a tool call and before the reply), anything else replays
//! `acp_ok`. A server request in the fixture waits for the client's answer;
//! `{"fake":"wait_cancel"}` waits for `session/cancel`; `{"fake":"result"}` is the prompt's reply.
//! A session id containing "missing" cannot be resumed or loaded. Every call and answer goes to
//! `$FAKE_AGY_LOG` as one JSON line. `--version` prints `1.5.28`.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};

use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/agy/1.5.28");
const SESSION: &str = "d8e62d28-9b52-45f5-acfd-ec168d01e808";

fn log(what: &str, v: Value) {
    let Ok(path) = std::env::var("FAKE_AGY_LOG") else {
        return;
    };
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", json!({"what": what, "v": v}));
    }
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
    Cancel,
}

struct Replay {
    lines: Vec<Value>,
    at: usize,
    wait: Wait,
    /// The `session/prompt` request id, for the `{"fake":"result"}` line.
    prompt_id: Value,
    /// `session/cancel` already arrived.
    cancelled: bool,
}

impl Replay {
    /// Write lines until one needs the client, or the end.
    fn run(&mut self) {
        while self.at < self.lines.len() {
            let v = self.lines[self.at].clone();
            self.at += 1;
            match v.get("fake").and_then(Value::as_str) {
                Some("wait_cancel") => {
                    if !self.cancelled {
                        self.wait = Wait::Cancel;
                        return;
                    }
                    continue;
                }
                Some("result") => {
                    out(&json!({"jsonrpc": "2.0", "id": self.prompt_id,
                                "result": v.get("result")}));
                    continue;
                }
                Some(_) => continue,
                None => {}
            }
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

fn fixture(prompt: &str) -> &'static str {
    let p = prompt.to_lowercase();
    if p.contains("approve") {
        "acp_approval"
    } else if p.contains("count") || p.contains("sleep") {
        "acp_interrupt"
    } else if p.contains("think") {
        "acp_thinking"
    } else {
        "acp_ok"
    }
}

/// The session reply: the recorded `session/new` result with the current settings.
fn session_result(sid: &str, cfg: &[(String, String)]) -> Value {
    let raw = fs::read_to_string(format!("{FIXTURES}/session_new.json")).unwrap_or_default();
    let mut r: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    r["sessionId"] = json!(sid);
    config(&mut r, cfg);
    r
}

fn config(r: &mut Value, cfg: &[(String, String)]) {
    if let Some(opts) = r.get_mut("configOptions").and_then(Value::as_array_mut) {
        for o in opts {
            let id = o
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some((_, v)) = cfg.iter().find(|(k, _)| *k == id) {
                o["currentValue"] = json!(v);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--version") {
        println!("1.5.28");
        return;
    }
    if args.first().map(String::as_str) == Some("models") {
        println!("gemini-4-neon-high\tGemini 4 Neon (High)");
        println!("gemini-4-neon-low\tGemini 4 Neon (Low)");
        println!("claude-sonnet-5-5-medium\tClaude Sonnet 5.5 (Medium)");
        return;
    }
    let opencode = args.iter().any(|a| a == "--pure");
    if opencode {
        assert_eq!(
            std::env::var("OPENCODE_PERMISSION").unwrap(),
            r#"{"*":"ask"}"#
        );
    }
    log("argv", json!(args));
    let stavell: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(k, _)| k.starts_with("STAVELL_"))
        .map(|(k, v)| (k, json!(v)))
        .collect();
    log("env", Value::Object(stavell));
    let mut replay: Option<Replay> = None;
    let mut sid = SESSION.to_string();
    let mut cfg: Vec<(String, String)> = vec![
        ("model".into(), "gemini-4-neon".into()),
        ("thought_level".into(), "high".into()),
        ("mode".into(), "default".into()),
    ];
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
                    "initialize" => json!({"protocolVersion": 1,
                        "agentCapabilities": {"loadSession": true},
                        "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.28"},
                        "authMethods": []}),
                    "session/new" => session_result(&sid, &cfg),
                    "session/resume" | "session/load" => {
                        let want = params["sessionId"].as_str().unwrap_or("").to_string();
                        if want.contains("missing") {
                            out(
                                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603,
                                "message": format!("Failed to read session {want}")}}),
                            );
                            continue;
                        }
                        sid = want;
                        if opencode {
                            assert_eq!(m, "session/load");
                            out(
                                &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,
                                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old history"}}}}),
                            );
                            json!({"configOptions":[]})
                        } else {
                            session_result(&sid, &cfg)
                        }
                    }
                    "session/set_config_option" => {
                        let key = params["configId"].as_str().unwrap_or("").to_string();
                        let val = params["value"].as_str().unwrap_or("").to_string();
                        match cfg.iter_mut().find(|(k, _)| *k == key) {
                            Some(slot) => slot.1 = val,
                            None => {
                                out(&json!({"jsonrpc": "2.0", "id": id, "error":
                                    {"code": -32602, "message": "unknown config option"}}));
                                continue;
                            }
                        }
                        let mut r = session_result(&sid, &cfg);
                        json!({"configOptions": r["configOptions"].take()})
                    }
                    "session/prompt" => {
                        let prompt = params["prompt"][0]["text"].as_str().unwrap_or("");
                        if prompt.to_lowercase().contains("limit") {
                            out(
                                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603,
                                "message": "You have reached your usage limit. Try again later."}}),
                            );
                            continue;
                        }
                        if prompt == "show task progress" {
                            for update in [
                                json!({"sessionUpdate":"tool_call","toolCallId":"tasks",
                                    "kind":"other","title":"Run update_steps"}),
                                json!({"sessionUpdate":"tool_call_update","toolCallId":"tasks",
                                    "rawInput":{"steps":[{"title":"Verify","status":"in_progress"}]}}),
                                json!({"sessionUpdate":"tool_call_update","toolCallId":"tasks",
                                    "status":"completed"}),
                                json!({"sessionUpdate":"plan",
                                    "entries":[{"content":"Verify","status":"completed"}]}),
                            ] {
                                out(&json!({"jsonrpc":"2.0","method":"session/update",
                                    "params":{"sessionId":sid,"update":update}}));
                            }
                        }
                        let name = fixture(prompt);
                        let lines: Vec<Value> =
                            fs::read_to_string(format!("{FIXTURES}/{name}.jsonl"))
                                .unwrap_or_default()
                                .lines()
                                .filter_map(|l| serde_json::from_str(l).ok())
                                .collect();
                        let mut r = Replay {
                            lines,
                            at: 0,
                            wait: Wait::Nothing,
                            prompt_id: id,
                            cancelled: false,
                        };
                        r.run();
                        replay = Some(r);
                        continue;
                    }
                    _ => {
                        out(&json!({"jsonrpc": "2.0", "id": id,
                                    "error": {"code": -32601, "message": "unknown"}}));
                        continue;
                    }
                };
                out(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            (Some(m), None) => {
                log(m, params);
                if m == "session/cancel"
                    && let Some(r) = replay.as_mut()
                {
                    r.cancelled = true;
                    if matches!(r.wait, Wait::Cancel) {
                        r.run();
                    }
                }
            }
            (None, Some(id)) => {
                // the client's answer to a server request
                log(
                    "answer",
                    json!({"id": id, "result": v.get("result"), "error": v.get("error")}),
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
