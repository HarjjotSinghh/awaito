//! A fake `claude` for the Claude adapter tests. No model call, no network.
//!
//! It speaks the stream-json protocol from docs/SPIKE-STDIO.md:
//! - `--version` prints a version line.
//! - With `FAKE_CLAUDE_FIXTURE=<file.jsonl>` it replays a recorded wire fixture first. Each "out"
//!   row is a line it expects on stdin: type and subtype (and answer shape) must match, ids may
//!   differ. Each "in" row is written to stdout, with our request ids and the session id swapped in.
//!   A mismatch is logged and the process exits 3.
//! - After the fixture (or without one) it runs a tiny script per user line, like the fake adapter:
//!   `tool:<Name>` (a thinking block, then the tool), `sleep:<s>`, `ask:permission` (Write), `ask:bash <command>`, `ask:question`,
//!   `ask:questions` (two, the second multiSelect), `recall`, `limitblock`, `crash`, `stream:<ms>`
//!   (three sentences, `<ms>` apart), or echo. With `--include-partial-messages` the echo, the
//!   thinking and `stream:` blocks are streamed as `stream_event` lines first, like claude 2.1.339.
//! - `bg:<secs>` starts a background task (a subagent run with `run_in_background`) and ends the
//!   turn. The task asks for Bash `<secs>` after the `result` (0: before it, so the ask is open when
//!   the turn ends), waits for the answer, reports back with `task_notification` and runs a turn
//!   of its own (`system/init` .. `result`) with no user line, like claude does. A user line while
//!   the task waits gets an echo turn. When stdin closes
//!   while the task waits, it logs `stream_closed` (claude's "Tool permission request failed:
//!   AbortError: Stream closed") and exits.
//! - `bgwork:<secs>:<end>` starts a background subagent that asks nothing and ends the turn. The
//!   subagent reports a `Read` (its tool line carries `parent_tool_use_id`), works `<secs>`, then
//!   ends by `<end>`: `turn` (`task_notification` completed, then claude's own turn), `quiet`
//!   (completed, no turn), `failed` or `killed` (that status, no turn), or `die` (the process exits
//!   with no notification). User lines while it works get an echo turn.
//! - `workers:<secs>` splits the turn into three subagents in one assistant message, with the
//!   line shapes claude 2.1 writes: `chat routing` runs in the foreground and its `tool_result` ends
//!   it inside the turn; `marketing` and `season page` run in the background (`Async agent
//!   launched`). The turn ends; `<secs>` later `marketing` reports `completed`, and `<secs>` after
//!   that `season page` reports `failed`. No turn of claude's own follows.
//! - `wire: <json> ||| <json> ...` writes each JSON line as given (with `session_id` added), for
//!   tests of line shapes the scripts above do not cover (api_retry, compact_boundary, sidechain
//!   frames). Ends with an echo `result` unless one of the lines is a `result`.
//! - Allow answers with `updatedPermissions` are kept like claude keeps session rules: a later ask
//!   that a rule (or `setMode acceptEdits`) covers runs without asking and replies `auto-allowed`.
//! - `FAKE_CLAUDE_SESSIONS=1` writes a session file per session under
//!   `$CLAUDE_CONFIG_DIR/projects/<slug>/<id>.jsonl`. `--resume <id> --fork-session [--session-id
//!   <new>]` copies it into the new id; with `--resume-session-at <uuid>` it copies only the lines
//!   up to and including that line. `recall` replies with every earlier prompt of the session.
//! - `set_model`, `apply_flag_settings` and `set_permission_mode` control requests are answered at any time, mid-turn
//!   too, like claude 2.1.332: success, with the model reported as `claude-<model>-fake` from then
//!   on. `FAKE_CLAUDE_SWITCH=error` refuses them (an error `control_response`); `=silent` never
//!   answers (a CLI that predates them). Each is logged as `switch`.
//! - `FAKE_CLAUDE_LOG=<file>` gets one line per event: `argv`, `got`, `switch`, `mismatch`,
//!   `replay_ok`.

use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn log(what: &str, v: &Value) {
    if let Ok(path) = std::env::var("FAKE_CLAUDE_LOG")
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(
            f,
            "{}",
            json!({"pid": std::process::id(), "what": what, "v": v})
        );
    }
}

fn out(v: &Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

fn s<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_str()
}

/// Replace every string equal to `from` with `to`, anywhere in `v`.
fn swap(v: &mut Value, from: &str, to: &str) {
    match v {
        Value::String(x) if x == from => *x = to.to_string(),
        Value::Array(a) => a.iter_mut().for_each(|x| swap(x, from, to)),
        Value::Object(m) => m.values_mut().for_each(|x| swap(x, from, to)),
        _ => {}
    }
}

/// The line we got is shape-compatible with the recorded one.
fn same_shape(want: &Value, got: &Value) -> Result<(), String> {
    let t = s(want, &["type"]);
    if t != s(got, &["type"]) {
        return Err(format!("type {:?}, want {:?}", s(got, &["type"]), t));
    }
    match t {
        Some("control_request") => {
            let w = s(want, &["request", "subtype"]);
            if w != s(got, &["request", "subtype"]) {
                return Err(format!("request subtype, want {w:?}"));
            }
        }
        Some("control_response") => {
            let (w, g) = (&want["response"], &got["response"]);
            if s(w, &["subtype"]) != s(g, &["subtype"]) {
                return Err("response subtype differs".into());
            }
            // claude's own request ids pass through the adapter unchanged
            if s(w, &["request_id"]) != s(g, &["request_id"]) {
                return Err(format!(
                    "answers {:?}, want {:?}",
                    s(g, &["request_id"]),
                    s(w, &["request_id"])
                ));
            }
            let (wr, gr) = (&w["response"], &g["response"]);
            if s(wr, &["behavior"]) != s(gr, &["behavior"]) {
                return Err(format!(
                    "behavior {:?}, want {:?}",
                    s(gr, &["behavior"]),
                    s(wr, &["behavior"])
                ));
            }
            if wr.get("updatedInput").is_some() && gr.get("updatedInput") != wr.get("updatedInput")
            {
                return Err(format!("updatedInput {}", gr["updatedInput"]));
            }
            if s(wr, &["behavior"]) == Some("deny") && s(gr, &["message"]).is_none() {
                return Err("deny without a message".into());
            }
        }
        Some("user") => {
            let c = s(got, &["message", "content"]).unwrap_or("");
            if s(got, &["message", "role"]) != Some("user") || c.is_empty() {
                return Err("user line without text".into());
            }
        }
        _ => {}
    }
    Ok(())
}

struct Fake {
    rx: Receiver<Value>,
    session: String,
    total: f64,
    /// Session rules from `updatedPermissions`: (tool, rule content).
    rules: Vec<(String, Option<String>)>,
    mode: String,
    /// The session file, when FAKE_CLAUDE_SESSIONS=1.
    file: Option<std::path::PathBuf>,
    /// The model `system/init` reports.
    model: String,
    /// `--include-partial-messages`: script blocks stream as `stream_event` lines first.
    partial: bool,
}

/// `$CLAUDE_CONFIG_DIR/projects/<slug of the cwd>/<id>.jsonl`, like claude.
fn session_path(id: &str) -> Option<std::path::PathBuf> {
    if std::env::var("FAKE_CLAUDE_SESSIONS").as_deref() != Ok("1") {
        return None;
    }
    let conf = std::env::var("CLAUDE_CONFIG_DIR").ok()?;
    let cwd = std::fs::canonicalize(std::env::current_dir().ok()?).ok()?;
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    Some(
        std::path::Path::new(&conf)
            .join("projects")
            .join(slug)
            .join(format!("{id}.jsonl")),
    )
}

impl Fake {
    /// Append one transcript line to the session file.
    fn record(&self, kind: &str, text: &str) {
        let Some(path) = &self.file else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned());
        let line = json!({"type": kind, "sessionId": self.session, "cwd": cwd.unwrap_or_default(),
                          "uuid": uuid::Uuid::new_v4().to_string(),
                          "message": {"role": kind, "content": text}});
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Every user prompt in the session file, oldest first.
    fn prompts(&self) -> Vec<String> {
        let Some(path) = &self.file else {
            return vec![];
        };
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| s(v, &["type"]) == Some("user"))
            .filter_map(|v| s(&v, &["message", "content"]).map(String::from))
            .collect()
    }

    /// A session rule (or the mode) already allows this call.
    fn covered(&self, tool: &str, input: &Value) -> bool {
        if self.mode == "acceptEdits" && matches!(tool, "Write" | "Edit") {
            return true;
        }
        let cmd = s(input, &["command"]);
        self.rules
            .iter()
            .any(|(t, c)| t == tool && (c.is_none() || c.as_deref() == cmd))
    }

    /// Keep the rules of an allow answer for the rest of the session.
    fn keep(&mut self, perms: &Value) {
        for p in perms.as_array().into_iter().flatten() {
            match s(p, &["type"]) {
                Some("addRules") => {
                    for r in p["rules"].as_array().into_iter().flatten() {
                        if let Some(t) = s(r, &["toolName"]) {
                            let c = s(r, &["ruleContent"]).map(String::from);
                            self.rules.push((t.into(), c));
                        }
                    }
                }
                Some("setMode") => {
                    if let Some(m) = s(p, &["mode"]) {
                        self.mode = m.into();
                    }
                }
                _ => {}
            }
        }
    }

    /// The next stdin line. Model and effort switches are answered here and skipped.
    fn next(&mut self, timeout: f64) -> Result<Value, RecvTimeoutError> {
        let end = Instant::now() + Duration::from_secs_f64(timeout);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let v = self.rx.recv_timeout(left)?;
            log("got", &v);
            if !self.switch(&v) {
                return Ok(v);
            }
        }
    }

    /// Answer a `set_model` or `apply_flag_settings` request (see the module docs). False for any
    /// other line.
    fn switch(&mut self, v: &Value) -> bool {
        let sub = s(v, &["request", "subtype"]);
        if s(v, &["type"]) != Some("control_request")
            || !matches!(
                sub,
                Some("set_model" | "apply_flag_settings" | "set_permission_mode")
            )
        {
            return false;
        }
        let rid = s(v, &["request_id"]).unwrap_or("");
        let how = std::env::var("FAKE_CLAUDE_SWITCH").unwrap_or_default();
        log("switch", &json!({"how": how, "request": v["request"]}));
        match how.as_str() {
            "silent" => {}
            "error" => out(
                &json!({"type": "control_response", "response": {"subtype": "error",
                        "request_id": rid, "error": "Unsupported control request subtype"}}),
            ),
            _ => {
                let mut response = json!({});
                if let Some(m) = s(v, &["request", "model"]) {
                    self.model = format!("claude-{m}-fake");
                    response = json!({"model": self.model});
                }
                let mut r = json!({"subtype": "success", "request_id": rid});
                if sub == Some("set_model") {
                    r["response"] = response;
                }
                out(&json!({"type": "control_response", "response": r}));
            }
        }
        true
    }

    fn init_reply(&self, req: &Value) {
        let rid = s(req, &["request_id"]).unwrap_or("");
        out(
            &json!({"type": "control_response", "response": {"subtype": "success", "request_id": rid,
            "response": {"claude_code_version": "0.0.0-fake", "pid": std::process::id(),
                         "account": {"email": "user@example.com", "subscriptionType": "fake"}}}}),
        );
    }

    fn system_init(&self) {
        out(
            &json!({"type": "system", "subtype": "init", "session_id": self.session,
                    "model": self.model, "cwd": "/WORK", "permissionMode": "default",
                    "claude_code_version": "0.0.0-fake"}),
        );
    }

    /// One text or thinking block the way claude 2.1.339 streams it with
    /// `--include-partial-messages`: `content_block_start`, a delta per piece (`gap_ms` apart), the
    /// whole block as an assistant line, then `content_block_stop`. Without the flag, only the
    /// assistant line.
    fn block(&self, kind: &str, pieces: &[&str], gap_ms: u64) {
        let text: String = pieces.concat();
        let mut whole = json!({"type": kind});
        whole[kind] = json!(text);
        if kind == "thinking" {
            whole["signature"] = json!("fake");
        }
        if !self.partial {
            return self.assistant(json!([whole]));
        }
        let ev = |e: Value| {
            out(
                &json!({"type": "stream_event", "event": e, "parent_tool_use_id": null,
                        "session_id": self.session}),
            );
        };
        ev(json!({"type": "message_start", "message": {"role": "assistant", "content": []}}));
        let mut start = json!({"type": kind});
        start[kind] = json!("");
        ev(json!({"type": "content_block_start", "index": 0, "content_block": start}));
        for (i, piece) in pieces.iter().enumerate() {
            if i > 0 && gap_ms > 0 {
                std::thread::sleep(Duration::from_millis(gap_ms));
            }
            let mut d = json!({"type": format!("{kind}_delta")});
            d[kind] = json!(piece);
            ev(json!({"type": "content_block_delta", "index": 0, "delta": d}));
        }
        self.assistant(json!([whole]));
        ev(json!({"type": "content_block_stop", "index": 0}));
        ev(json!({"type": "message_delta", "delta": {"stop_reason": null}}));
        ev(json!({"type": "message_stop"}));
    }

    fn assistant(&self, content: Value) {
        out(
            &json!({"type": "assistant", "parent_tool_use_id": null, "session_id": self.session,
                    "message": {"role": "assistant", "model": "claude-fake", "content": content}}),
        );
    }

    fn tool_result(&self, text: &str) {
        out(&json!({"type": "user", "session_id": self.session,
                    "message": {"role": "user", "content": [{"type": "tool_result", "content": text}]}}));
    }

    fn result(&mut self, subtype: &str, is_error: bool, text: &str) {
        self.total += 0.001;
        out(
            &json!({"type": "result", "subtype": subtype, "is_error": is_error, "result": text,
                    "session_id": self.session, "total_cost_usd": self.total,
                    "usage": {"input_tokens": 10, "output_tokens": 5}}),
        );
    }

    fn interrupted(&mut self, interrupt: &Value) {
        let rid = s(interrupt, &["request_id"]).unwrap_or("");
        out(
            &json!({"type": "control_response", "response": {"subtype": "success", "request_id": rid,
                    "response": {"still_queued": []}}}),
        );
        self.tool_result("The user doesn't want to proceed with this tool use.");
        out(
            &json!({"type": "user", "session_id": self.session, "message": {"role": "user",
                    "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}}),
        );
        self.result("error_during_execution", true, "");
    }

    /// Wait up to `secs` for a line that ends the wait. Returns the interrupt request if one came,
    /// or the matching control response; other lines (steers) are noted and skipped.
    fn wait_for(&mut self, secs: f64, answer_id: Option<&str>) -> Option<Value> {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            let left = end.saturating_duration_since(Instant::now()).as_secs_f64();
            match self.next(left.max(0.001)) {
                Ok(v) => {
                    if s(&v, &["request", "subtype"]) == Some("interrupt") {
                        return Some(v);
                    }
                    if answer_id.is_some() && s(&v, &["response", "request_id"]) == answer_id {
                        return Some(v);
                    }
                }
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
            }
        }
    }

    fn ask(&mut self, tool: &str, input: Value, suggestions: Value) {
        let rid = uuid::Uuid::new_v4().to_string();
        self.assistant(
            json!([{"type": "tool_use", "id": "toolu_fake", "name": tool, "input": input}]),
        );
        if tool != "AskUserQuestion" && self.covered(tool, &input) {
            self.tool_result("ran");
            self.assistant(json!([{"type": "text", "text": "auto-allowed"}]));
            return self.result("success", false, "auto-allowed");
        }
        out(
            &json!({"type": "control_request", "request_id": rid, "request": {"subtype": "can_use_tool",
                    "tool_name": tool, "display_name": tool, "input": input, "tool_use_id": "toolu_fake",
                    "permission_suggestions": suggestions}}),
        );
        let Some(v) = self.wait_for(60.0, Some(&rid)) else {
            self.result("error_during_execution", true, "nobody answered");
            return;
        };
        if s(&v, &["type"]) == Some("control_request") {
            out(&json!({"type": "control_cancel_request", "request_id": rid}));
            self.interrupted(&v);
            return;
        }
        let r = v["response"]["response"].clone();
        let text = if s(&r, &["behavior"]) == Some("allow") {
            self.keep(&r["updatedPermissions"]);
            match r["updatedInput"].get("answers").and_then(Value::as_object) {
                Some(a) => {
                    // in question order, like claude's "Your questions have been answered" line
                    let picks: Vec<&str> = input["questions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|q| s(q, &["question"]))
                        .filter_map(|q| a.get(q).and_then(Value::as_str))
                        .collect();
                    format!("answer: {}", picks.join(" / "))
                }
                None => "allowed".into(),
            }
        } else {
            "denied".into()
        };
        self.tool_result(&text);
        self.assistant(json!([{"type": "text", "text": text}]));
        self.result("success", false, &text);
    }

    /// One scripted turn for a user line.
    fn turn(&mut self, prompt: &str) {
        let word = prompt.split_whitespace().next().unwrap_or("");
        if prompt.starts_with("crash") {
            eprintln!("fake claude: crashed on purpose");
            std::process::exit(1);
        }
        self.system_init();
        let earlier = self.prompts();
        self.record("user", prompt);
        if word == "recall" {
            let text = format!("recall: {}", earlier.join(" | "));
            self.record("assistant", &text);
            self.assistant(json!([{"type": "text", "text": text}]));
            return self.result("success", false, &text);
        }
        if prompt.starts_with("limitblock") {
            let reset = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
                + 3600) as f64;
            out(
                &json!({"type": "rate_limit_event", "session_id": self.session, "rate_limit_info":
                        {"status": "rejected", "resetsAt": reset, "rateLimitType": "five_hour"}}),
            );
            let text = "Claude AI usage limit reached";
            self.assistant(json!([{"type": "text", "text": text}]));
            self.result("success", true, text);
            return;
        }
        if let Some(body) = prompt.strip_prefix("wire:") {
            let mut ended = false;
            for part in body.split("|||") {
                let Ok(mut v) = serde_json::from_str::<Value>(part.trim()) else {
                    continue;
                };
                if v.get("session_id").is_none() {
                    v["session_id"] = json!(self.session);
                }
                ended |= v.get("type").and_then(Value::as_str) == Some("result");
                out(&v);
            }
            if !ended {
                self.result("success", false, "wired");
            }
            return;
        }
        if let Some(name) = word.strip_prefix("tool:") {
            // a thinking block first, the way claude sends one with showThinkingSummaries on
            let n = format!("{name} on x.");
            self.block("thinking", &["I'll use ", &n], 0);
            self.assistant(
                json!([{"type": "tool_use", "id": "toolu_fake", "name": name,
                                   "input": {"file_path": "/WORK/x"}}]),
            );
            self.tool_result("ok");
        }
        if word == "ask:permission" {
            let sug = json!([{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]);
            return self.ask(
                "Write",
                json!({"file_path": "/WORK/x.txt", "content": "x"}),
                sug,
            );
        }
        if word == "ask:bash" {
            let cmd = prompt.split_once(' ').map_or("", |(_, c)| c).trim();
            let sug = json!([{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": cmd}],
                              "behavior": "allow", "destination": "localSettings"}]);
            return self.ask("Bash", json!({"command": cmd}), sug);
        }
        if word == "ask:question" {
            let q = json!({"questions": [{"question": "Go on?", "header": "Go",
                           "options": [{"label": "Yes"}, {"label": "No"}], "multiSelect": false}]});
            return self.ask("AskUserQuestion", q, json!([]));
        }
        if word == "ask:questions" {
            let q = json!({"questions": [
                {"question": "Which language?", "header": "Lang", "multiSelect": false,
                 "options": [{"label": "Rust"}, {"label": "Go"}]},
                {"question": "Which features?", "header": "Features", "multiSelect": true,
                 "options": [{"label": "Logging"}, {"label": "Metrics"}, {"label": "Tracing"}]}]});
            return self.ask("AskUserQuestion", q, json!([]));
        }
        if let Some(secs) = word.strip_prefix("bg:").and_then(|x| x.parse::<f64>().ok()) {
            return self.background(secs);
        }
        if let Some(secs) = word
            .strip_prefix("workers:")
            .and_then(|x| x.parse::<f64>().ok())
        {
            return self.workers(secs);
        }
        if let Some((secs, end)) = word
            .strip_prefix("bgwork:")
            .and_then(|x| x.split_once(':'))
            .and_then(|(a, b)| Some((a.parse::<f64>().ok()?, b.to_string())))
        {
            return self.background_work(secs, &end);
        }
        if let Some(secs) = word
            .strip_prefix("sleep:")
            .and_then(|x| x.parse::<f64>().ok())
        {
            self.assistant(
                json!([{"type": "tool_use", "id": "toolu_fake", "name": "Bash",
                                   "input": {"command": format!("ping -c {secs} 127.0.0.1")}}]),
            );
            if let Some(int) = self.wait_for(secs, None) {
                return self.interrupted(&int);
            }
            self.tool_result("done");
        }
        if let Some(ms) = word
            .strip_prefix("stream:")
            .and_then(|x| x.parse::<u64>().ok())
        {
            // `stream:<ms>`: three sentences streamed `<ms>` apart, for the live block
            let pieces = ["First sentence here.", " Second one.", " Third bit."];
            self.block("text", &pieces, ms);
            return self.result("success", false, &pieces.concat());
        }
        let text = format!("echo: {prompt}");
        self.record("assistant", &text);
        // the echo streams in two pieces (one when it is a single character)
        let cut = text.char_indices().nth(6).map_or(text.len(), |(i, _)| i);
        self.block("text", &[&text[..cut], &text[cut..]], 0);
        self.result("success", false, &text);
    }

    /// The `bg:<secs>` script: see the module docs.
    fn background(&mut self, secs: f64) {
        let task = "bgtask1";
        self.assistant(
            json!([{"type": "tool_use", "id": "toolu_agent", "name": "Agent",
                               "input": {"description": "worker", "run_in_background": true}}]),
        );
        out(
            &json!({"type": "system", "subtype": "task_started", "task_id": task,
                    "tool_use_id": "toolu_agent", "description": "worker", "is_backgrounded": true,
                    "task_type": "local_agent", "session_id": self.session}),
        );
        self.tool_result("Async agent launched");
        let rid = uuid::Uuid::new_v4().to_string();
        let ask = json!({"type": "control_request", "request_id": rid, "request": {
            "subtype": "can_use_tool", "tool_name": "Bash", "display_name": "Bash",
            "input": {"command": "echo bg"}, "tool_use_id": "toolu_bg",
            "description": "background bash", "permission_suggestions": []}});
        if secs <= 0.0 {
            out(&ask);
        }
        self.assistant(json!([{"type": "text", "text": "started a background worker"}]));
        self.result("success", false, "started a background worker");
        // the task keeps working: stdin closing now fails its ask, as it does in claude
        let gone = |rid: &str| -> ! {
            log("stream_closed", &json!(rid));
            eprintln!("Tool permission request failed: AbortError: Stream closed");
            std::process::exit(0)
        };
        if secs > 0.0 {
            let end = Instant::now() + Duration::from_secs_f64(secs);
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match self.next(left.as_secs_f64().max(0.001)) {
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => gone(&rid),
                }
            }
            out(&ask);
        }
        let end = Instant::now() + Duration::from_secs(60);
        let answer = loop {
            let left = end.saturating_duration_since(Instant::now()).as_secs_f64();
            match self.next(left.max(0.001)) {
                Ok(v) if s(&v, &["response", "request_id"]) == Some(rid.as_str()) => break v,
                Ok(v) if s(&v, &["type"]) == Some("user") => {
                    // the main session takes a new turn while the task still waits
                    let p = s(&v, &["message", "content"]).unwrap_or("").to_string();
                    self.system_init();
                    let text = format!("echo: {p}");
                    self.assistant(json!([{"type": "text", "text": text}]));
                    self.result("success", false, &text);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break Value::Null,
                Err(RecvTimeoutError::Disconnected) => gone(&rid),
            }
        };
        let behavior = s(&answer, &["response", "response", "behavior"]).unwrap_or("none");
        let text = format!("background: {behavior}");
        out(
            &json!({"type": "system", "subtype": "task_notification", "task_id": task,
                    "tool_use_id": "toolu_agent", "status": "completed", "summary": text,
                    "session_id": self.session}),
        );
        self.system_init();
        self.assistant(json!([{"type": "text", "text": text}]));
        self.result("success", false, &text);
    }

    /// The `workers:<secs>` script: see the module docs. Lines as recorded from claude 2.1 (ids and
    /// texts shortened).
    fn workers(&mut self, secs: f64) {
        let sid = self.session.clone();
        self.assistant(json!([
            {"type": "text", "text": "Splitting this into three workers."},
            {"type": "tool_use", "id": "toolu_w1", "name": "Agent",
             "input": {"description": "chat routing", "subagent_type": "general-purpose",
                       "prompt": "Fix the chat routing."}},
            {"type": "tool_use", "id": "toolu_w2", "name": "Agent",
             "input": {"description": "marketing", "prompt": "Draft the launch post.",
                       "run_in_background": true}},
            {"type": "tool_use", "id": "toolu_w3", "name": "Task",
             "input": {"description": "season page", "subagent_type": "Explore",
                       "prompt": "Build the season page.", "run_in_background": true}}]));
        for (n, (id, desc)) in [("toolu_w2", "marketing"), ("toolu_w3", "season page")]
            .into_iter()
            .enumerate()
        {
            out(
                &json!({"type": "system", "subtype": "task_started", "task_id": format!("wtask{}", n + 2),
                        "tool_use_id": id, "description": desc, "is_backgrounded": true,
                        "task_type": "local_agent", "session_id": sid}),
            );
            out(
                &json!({"type": "user", "parent_tool_use_id": null, "session_id": sid,
                        "message": {"role": "user", "content": [{"tool_use_id": id, "type": "tool_result",
                            "content": [{"type": "text", "text": format!(
                                "Async agent launched successfully.\nagentId: a{n} (internal ID - do not mention to user.)")}]}]}}),
            );
        }
        out(
            &json!({"type": "assistant", "parent_tool_use_id": "toolu_w1", "session_id": sid,
                    "message": {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "toolu_w1a", "name": "Read",
                         "input": {"file_path": "/WORK/smp.js"}}]}}),
        );
        out(
            &json!({"type": "user", "parent_tool_use_id": "toolu_w1", "session_id": sid,
                    "message": {"role": "user", "content": [{"tool_use_id": "toolu_w1a",
                        "type": "tool_result", "content": "1 line"}]}}),
        );
        out(
            &json!({"type": "user", "parent_tool_use_id": null, "session_id": sid,
                    "message": {"role": "user", "content": [{"tool_use_id": "toolu_w1", "type": "tool_result",
                        "content": [{"type": "text", "text": "Chat routing fixed."}]}]}}),
        );
        self.assistant(
            json!([{"type": "text", "text": "Routing done, two workers still running."}]),
        );
        self.result("success", false, "Routing done, two workers still running.");
        for (task, id, status) in [
            ("wtask2", "toolu_w2", "completed"),
            ("wtask3", "toolu_w3", "failed"),
        ] {
            let until = Instant::now() + Duration::from_secs_f64(secs);
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match self.next(left.as_secs_f64().max(0.001)) {
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
                }
            }
            out(
                &json!({"type": "system", "subtype": "task_notification", "task_id": task,
                        "tool_use_id": id, "status": status, "output_file": "", "summary": id,
                        "session_id": sid}),
            );
        }
    }

    /// The `bgwork:<secs>:<end>` script: see the module docs.
    fn background_work(&mut self, secs: f64, end: &str) {
        let task = "bgwork1";
        self.assistant(
            json!([{"type": "tool_use", "id": "toolu_agent", "name": "Agent",
                               "input": {"description": "visual QA", "run_in_background": true}}]),
        );
        out(
            &json!({"type": "system", "subtype": "task_started", "task_id": task,
                    "tool_use_id": "toolu_agent", "description": "visual QA", "is_backgrounded": true,
                    "task_type": "local_agent", "session_id": self.session}),
        );
        self.tool_result("Async agent launched");
        self.assistant(json!([{"type": "text", "text": "visual QA still running"}]));
        self.result("success", false, "visual QA still running");
        out(
            &json!({"type": "assistant", "parent_tool_use_id": "toolu_agent",
                    "session_id": self.session, "message": {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "toolu_sub", "name": "Read",
                         "input": {"file_path": "/WORK/d1280_02.png"}}]}}),
        );
        let until = Instant::now() + Duration::from_secs_f64(secs);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match self.next(left.as_secs_f64().max(0.001)) {
                Ok(v) if s(&v, &["type"]) == Some("user") => {
                    let p = s(&v, &["message", "content"]).unwrap_or("").to_string();
                    self.system_init();
                    let text = format!("echo: {p}");
                    self.assistant(json!([{"type": "text", "text": text}]));
                    self.result("success", false, &text);
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
            }
        }
        if end == "die" {
            eprintln!("fake claude: died with a background task running");
            std::process::exit(1);
        }
        let status = match end {
            "failed" | "killed" => end,
            _ => "completed",
        };
        out(
            &json!({"type": "system", "subtype": "task_notification", "task_id": task,
                    "tool_use_id": "toolu_agent", "status": status, "summary": "visual QA",
                    "session_id": self.session}),
        );
        if end == "turn" {
            self.system_init();
            self.assistant(json!([{"type": "text", "text": "background: done"}]));
            self.result("success", false, "background: done");
        }
    }

    /// Strict replay of a recorded fixture.
    fn replay(&mut self, path: &str) {
        let body = std::fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("fake claude: cannot read {path}: {e}");
            std::process::exit(2)
        });
        let rows: Vec<Value> = body
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let recorded = rows
            .iter()
            .find_map(|r| s(&r["line"], &["session_id"]).filter(|x| !x.is_empty()))
            .unwrap_or("")
            .to_string();
        let mut ids: Vec<(String, String)> = vec![]; // (recorded request id, ours)
        for (i, row) in rows.iter().enumerate() {
            let line = &row["line"];
            if s(row, &["dir"]) == Some("out") {
                let got = match self.next(30.0) {
                    Ok(v) => v,
                    Err(_) => fail(i, "stdin closed or silent", line),
                };
                if let Err(why) = same_shape(line, &got) {
                    fail(i, &why, &json!({"want": line, "got": got}));
                }
                if let (Some(a), Some(b)) = (s(line, &["request_id"]), s(&got, &["request_id"])) {
                    ids.push((a.into(), b.into()));
                }
            } else {
                let mut l = line.clone();
                if !recorded.is_empty() {
                    swap(&mut l, &recorded, &self.session);
                }
                if let Some(rid) = l.get_mut("response").and_then(|r| r.get_mut("request_id"))
                    && let Some((_, ours)) = ids.iter().find(|(a, _)| rid.as_str() == Some(a))
                {
                    *rid = json!(ours);
                }
                if let Some(t) = line.get("total_cost_usd").and_then(Value::as_f64) {
                    self.total = t;
                }
                out(&l);
            }
        }
        log("replay_ok", &json!(path));
    }
}

fn fail(row: usize, why: &str, v: &Value) -> ! {
    log("mismatch", &json!({"row": row, "why": why, "detail": v}));
    eprintln!("fake claude: fixture row {row}: {why}");
    std::process::exit(3)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("2.1.323 (Claude Code)");
        return;
    }
    log("argv", &json!(args));
    let stavell: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(k, _)| k.starts_with("STAVELL_"))
        .map(|(k, v)| (k, json!(v)))
        .collect();
    log("env", &Value::Object(stavell));
    let after = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let fork = args.iter().any(|a| a == "--fork-session");
    let session = if fork {
        after("--session-id").unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    } else {
        after("--session-id")
            .or_else(|| after("--resume"))
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    };
    let file = session_path(&session);
    if fork
        && let (Some(from), Some(to)) = (after("--resume").and_then(|p| session_path(&p)), &file)
    {
        // the fork starts as a copy of its parent, under the new id (cut after a line, if asked)
        let mut body = std::fs::read_to_string(&from).unwrap_or_default();
        if let Some(at) = after("--resume-session-at") {
            let mut kept = String::new();
            for l in body.lines() {
                kept.push_str(l);
                kept.push('\n');
                if serde_json::from_str::<Value>(l).is_ok_and(|v| v["uuid"] == at.as_str()) {
                    break;
                }
            }
            body = kept;
        }
        let old = after("--resume").unwrap_or_default();
        if let Some(dir) = to.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(to, body.replace(&old, &session));
    }
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && tx.send(v).is_err()
            {
                break;
            }
        }
    });
    let mut f = Fake {
        rx,
        session,
        total: 0.0,
        rules: vec![],
        mode: "default".into(),
        file,
        model: "claude-fake".into(),
        partial: args.iter().any(|a| a == "--include-partial-messages"),
    };
    if let Ok(path) = std::env::var("FAKE_CLAUDE_FIXTURE") {
        f.replay(&path);
    }
    loop {
        let v = match f.rx.recv() {
            Ok(v) => v,
            Err(_) => return, // stdin closed: exit 0, like claude
        };
        log("got", &v);
        if f.switch(&v) {
            continue;
        }
        match (s(&v, &["type"]), s(&v, &["request", "subtype"])) {
            (Some("control_request"), Some("initialize")) => f.init_reply(&v),
            (Some("control_request"), _) => {
                let rid = s(&v, &["request_id"]).unwrap_or("");
                out(
                    &json!({"type": "control_response", "response": {"subtype": "success",
                            "request_id": rid, "response": {"still_queued": []}}}),
                );
            }
            (Some("user"), _) => {
                let p = s(&v, &["message", "content"]).unwrap_or("").to_string();
                f.turn(&p);
            }
            _ => {}
        }
    }
}
