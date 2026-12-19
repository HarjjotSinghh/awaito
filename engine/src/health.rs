//! Thread health signals: why a turn failed, how full the context is, compactions, and loops.
//!
//! Pure helpers shared by the adapters and the engine. Every field they add to events, records and
//! views is optional, so older clients and older records read the same as before.
//!
//! Error kinds (`error_info`): usage_limit, rate_limit, overloaded, api_error, context_overflow,
//! auth, network, budget, crash, session_ended, unknown. A failed tool, build or test is never one
//! of these: only the agent's own run fails.

use std::collections::VecDeque;

use serde_json::{Map, Value, json};

/// Every kind `error_info` may carry.
pub const ERROR_KINDS: [&str; 11] = [
    "usage_limit",
    "rate_limit",
    "overloaded",
    "api_error",
    "context_overflow",
    "auth",
    "network",
    "budget",
    "crash",
    "session_ended",
    "unknown",
];

/// The context window used when the agent never says how big it is.
pub const WINDOW_ASSUMED: u64 = 200_000;
/// Claude compacts on its own this many tokens before the window is full.
pub const CLAUDE_AUTOCOMPACT_BUFFER: u64 = 33_000;
/// Compactions kept on a record, oldest dropped first.
pub const COMPACTIONS_MAX: usize = 16;

/// A tool may run this long without output before the thread counts as quiet (3x the model's).
pub const TOOL_QUIET_AFTER: f64 = 270.0;
/// ... and this long before it counts as stalled.
pub const TOOL_STALLED_AFTER: f64 = 900.0;

/// The same call with the same result this many times in a row is a loop.
pub const LOOP_REPEAT: usize = 3;
/// A, B, A, B with unchanged results: this many calls.
pub const LOOP_ALTERNATION: usize = 4;
/// The same call this many times among the last `LOOP_DENSE_WINDOW` calls.
pub const LOOP_DENSE: usize = 4;
pub const LOOP_DENSE_WINDOW: usize = 8;

/// Two compactions this close together (seconds) ...
pub const COMPACT_LOOP_WINDOW: f64 = 600.0;
/// ... where the context refilled past this share of the window before the second one.
pub const COMPACT_LOOP_FILL: f64 = 0.6;
/// This many automatic compactions in one turn is a compaction loop on its own.
pub const COMPACT_LOOP_PER_TURN: usize = 3;

/// What is known about one failure, for `classify`.
#[derive(Debug, Default, Clone)]
pub struct Failure<'a> {
    /// HTTP status of the API error, when the agent reports one.
    pub status: Option<u64>,
    /// The agent's own error code (`authentication_failed`, `prompt_too_long`,
    /// `usageLimitExceeded`, `httpConnectionFailed`, ...).
    pub code: Option<&'a str>,
    pub message: &'a str,
    /// A usage window (5 hour, weekly) is exhausted.
    pub blocked: bool,
    /// The agent process exited before the turn ended.
    pub exited: bool,
}

/// The kind of one failure. Rules run in order: a blocked usage window, then the agent's own code,
/// then the HTTP status, then a process exit, then the message text.
pub fn classify(f: &Failure) -> &'static str {
    if f.blocked {
        return "usage_limit";
    }
    if let Some(k) = f.code.and_then(code_kind) {
        return k;
    }
    if let Some(k) = f.status.and_then(status_kind) {
        return k;
    }
    if f.exited {
        return "crash";
    }
    classify_text(f.message)
}

/// Claude and Codex error codes.
fn code_kind(code: &str) -> Option<&'static str> {
    Some(match code {
        "usageLimitExceeded" => "usage_limit",
        "rate_limit" => "rate_limit",
        "authentication_failed" | "unauthorized" | "Unauthorized" => "auth",
        "billing_error" | "error_max_budget_usd" | "budget_exhausted" => "budget",
        "prompt_too_long" | "contextWindowExceeded" | "ContextWindowExceeded" => "context_overflow",
        "rapid_refill_breaker" => "context_overflow",
        "serverOverloaded" | "overloaded_error" => "overloaded",
        "server_error" | "internalServerError" | "api_error" => "api_error",
        "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => "network",
        _ => return None,
    })
}

fn status_kind(status: u64) -> Option<&'static str> {
    Some(match status {
        429 => "rate_limit",
        529 | 503 => "overloaded",
        401 | 403 => "auth",
        413 => "context_overflow",
        500..=599 => "api_error",
        _ => return None,
    })
}

/// The kind from a message alone: the fallback when an agent gives nothing structured.
pub fn classify_text(msg: &str) -> &'static str {
    let m = msg.to_ascii_lowercase();
    let has = |ws: &[&str]| ws.iter().any(|w| m.contains(w));
    if has(&[
        "out of credits",
        "insufficient credits",
        "payment required",
        "balance exhausted",
    ]) {
        "budget"
    } else if has(&[
        "usage limit",
        "limit reached",
        "hit your limit",
        "individual quota reached",
    ]) {
        "usage_limit"
    } else if has(&["429", "rate limit", "rate_limit", "too many requests"]) {
        "rate_limit"
    } else if has(&["529", "503", "overloaded"]) {
        "overloaded"
    } else if has(&[
        "401",
        "unauthorized",
        "authentication",
        "invalid api key",
        "/login",
    ]) {
        "auth"
    } else if has(&[
        "prompt is too long",
        "prompt_too_long",
        "context window",
        "context_length",
    ]) {
        "context_overflow"
    } else if has(&["interrupted: awaito"]) {
        "session_ended"
    } else if has(&["exited (code", "exited before", "process exited"]) {
        "crash"
    } else if has(&[
        "econnreset",
        "econnrefused",
        "etimedout",
        "fetch failed",
        "network",
        "connection",
        "timed out",
    ]) {
        "network"
    } else if has(&[
        "api error",
        "api_error",
        "500",
        "502",
        "internal server error",
    ]) {
        "api_error"
    } else {
        "unknown"
    }
}

/// Kinds that clear up on their own after a wait.
pub fn retryable(kind: &str) -> bool {
    matches!(kind, "rate_limit" | "overloaded" | "api_error" | "network")
}

/// The `errorInfo` object of a `finished` or `error` event:
/// `{kind, message, retryable, status?, code?}`.
pub fn error_info(f: &Failure) -> Value {
    let kind = classify(f);
    let mut v = json!({"kind": kind, "message": cut(f.message, 500), "retryable": retryable(kind)});
    if let Some(s) = f.status {
        v["status"] = json!(s);
    }
    if let Some(c) = f.code.filter(|c| !c.is_empty()) {
        v["code"] = json!(c);
    }
    v
}

/// The share of the window a context event counts as full (`used / window`), 0 to 1.
pub fn fill(used: u64, window: u64) -> f64 {
    if window == 0 {
        0.0
    } else {
        (used as f64 / window as f64).min(1.0)
    }
}

/// Claude's context in use after one assistant message: its input, cache write and cache read
/// tokens (the output is not in the window until the next call). None for the `<synthetic>` model,
/// whose usage is all zeros.
pub fn claude_used(message: &Value) -> Option<u64> {
    if message.get("model").and_then(Value::as_str) == Some("<synthetic>") {
        return None;
    }
    let u = message.get("usage")?;
    // a message with server-side tool iterations reports each; the last plain message is the one
    let u = u
        .get("iterations")
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter()
                .rev()
                .find(|i| i.get("type").and_then(Value::as_str) == Some("message"))
        })
        .unwrap_or(u);
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let used = n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens");
    (used > 0).then_some(used)
}

/// The `context` event: `{kind: context, used, window, threshold?, source}` with source `wire` when
/// the agent named the window, else `assumed`.
pub fn context_event(used: u64, window: Option<u64>, threshold: Option<u64>) -> Value {
    let mut v = json!({
        "kind": "context",
        "used": used,
        "window": window.unwrap_or(WINDOW_ASSUMED),
        "source": if window.is_some() { "wire" } else { "assumed" },
    });
    if let Some(t) = threshold {
        v["threshold"] = json!(t);
    }
    v
}

/// `record.compactions` after one `compaction` event (`state`: running, done, failed or stopped).
/// A running entry is finished by the next done, failed or stopped; a done with no running entry
/// is added whole. Entries: `{state, trigger, before?, after?, at}`.
pub fn compactions(cur: Option<&Value>, ev: &Map<String, Value>, at: &str) -> Option<Value> {
    let state = ev.get("state").and_then(Value::as_str)?;
    if !matches!(state, "running" | "done" | "failed" | "stopped") {
        return None;
    }
    let mut list: Vec<Value> = cur.and_then(Value::as_array).cloned().unwrap_or_default();
    let open = list
        .last()
        .is_some_and(|l| l.get("state").and_then(Value::as_str) == Some("running"));
    if state == "running" && open {
        return None; // claude repeats the status line
    }
    if !(state != "running" && open) {
        list.push(json!({"state": "running", "trigger": "auto", "at": at}));
    }
    let last = list.last_mut()?;
    last["state"] = json!(state);
    if let Some(t) = ev.get("trigger").and_then(Value::as_str) {
        last["trigger"] = json!(t);
    }
    for k in ["before", "after"] {
        if let Some(n) = ev.get(k).and_then(Value::as_u64) {
            last[k] = json!(n);
        }
    }
    if state != "running" {
        last["endedAt"] = json!(at);
    }
    let drop = list.len().saturating_sub(COMPACTIONS_MAX);
    list.drain(..drop);
    Some(Value::Array(list))
}

/// A compaction loop in `list` (record.compactions after the latest change), or None:
/// - `refill`: two automatic compactions this turn within `COMPACT_LOOP_WINDOW` seconds where the second
///   started with more than `COMPACT_LOOP_FILL` of the window in use;
/// - `per_turn`: `COMPACT_LOOP_PER_TURN` automatic compactions since `turn_start`.
///
/// Claude's own breaker (`rapid_refill_breaker`) is reported by the adapter as an error kind.
pub fn compact_loop(
    list: &Value,
    window: u64,
    turn_start: Option<f64>,
    parse: impl Fn(&str) -> Option<f64>,
) -> Option<Value> {
    let entries = list.as_array()?;
    let latest = entries.last()?;
    let at = |c: &Value| c.get("at").and_then(Value::as_str).and_then(&parse);
    let automatic = |c: &Value| {
        c["state"] == "done"
            && c["trigger"] != "manual"
            && c.get("turn") == latest.get("turn")
            && turn_start.is_none_or(|start| at(c).is_some_and(|t| t >= start))
    };
    // A running, failed or manual compaction cannot retrigger an old warning.
    if !automatic(latest) {
        return None;
    }
    let done: Vec<_> = entries.iter().filter(|c| automatic(c)).collect();
    if let [.., a, b] = done.as_slice()
        && let (Some(ta), Some(tb)) = (at(a), at(b))
        && (0.0..=COMPACT_LOOP_WINDOW).contains(&(tb - ta))
        && let Some(before) = b.get("before").and_then(Value::as_u64)
        && fill(before, window) > COMPACT_LOOP_FILL
    {
        return Some(json!({"kind": "compact", "rule": "refill", "count": 2}));
    }
    if turn_start.is_some() && done.len() >= COMPACT_LOOP_PER_TURN {
        return Some(json!({"kind": "compact", "rule": "per_turn", "count": done.len()}));
    }
    None
}

/// A tool call's signature: its name and its input with object keys sorted, so the same call
/// always gives the same string.
pub fn signature(name: &str, input: &Value) -> String {
    fn norm(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                let mut out = Map::new();
                for k in keys {
                    out.insert(k.clone(), norm(&m[k]));
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(norm).collect()),
            Value::String(s) => Value::String(s.trim().to_string()),
            x => x.clone(),
        }
    }
    let body = norm(input).to_string();
    format!("{name}:{:016x}", fnv(&body))
}

/// FNV-1a, 64 bit: a short stable digest for signatures and results.
pub fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// One main-thread tool call the loop detector saw.
#[derive(Debug, Clone)]
struct Call {
    id: String,
    tool: String,
    sig: String,
    result: Option<String>,
}

/// Loop detection over the main thread's tool calls in one turn (subagent calls are ignored by the
/// caller). Feed `call` on each tool start and `result` on each tool result.
#[derive(Debug, Default, Clone)]
pub struct Loops {
    calls: VecDeque<Call>,
}

impl Loops {
    /// A tool call started.
    pub fn call(&mut self, id: &str, tool: &str, sig: &str) {
        self.calls.push_back(Call {
            id: id.into(),
            tool: tool.into(),
            sig: sig.into(),
            result: None,
        });
        while self.calls.len() > LOOP_DENSE_WINDOW.max(LOOP_REPEAT).max(LOOP_ALTERNATION) {
            self.calls.pop_front();
        }
    }

    /// Refine an existing call in place when a provider supplies its input late.
    pub fn refine(&mut self, id: &str, sig: &str) {
        if let Some(call) = self.calls.iter_mut().rev().find(|c| c.id == id) {
            call.sig = sig.into();
        }
    }

    /// A tool call's result arrived (`digest` of its output and error flag). Returns the loop it
    /// completes, or None: `{kind: tool, rule: repeat|alternation|dense, tool, signature, count}`.
    pub fn result(&mut self, id: &str, digest: &str) -> Option<Value> {
        let c = self.calls.iter_mut().rev().find(|c| c.id == id)?;
        c.result = Some(digest.into());
        self.check()
    }

    fn check(&self) -> Option<Value> {
        let all: Vec<&Call> = self.calls.iter().collect();
        let hit = |rule: &str, c: &Call, n: usize| {
            Some(
                json!({"kind": "tool", "rule": rule, "tool": c.tool, "signature": c.sig,
                        "count": n}),
            )
        };
        let same =
            |a: &Call, b: &Call| a.sig == b.sig && a.result.is_some() && a.result == b.result;
        // repeat: the last LOOP_REPEAT calls are one call with one result
        if all.len() >= LOOP_REPEAT {
            let tail = &all[all.len() - LOOP_REPEAT..];
            if tail.windows(2).all(|w| same(w[0], w[1])) {
                return hit("repeat", tail[0], LOOP_REPEAT);
            }
        }
        // alternation: A B A B, each pair unchanged
        if all.len() >= LOOP_ALTERNATION {
            let tail = &all[all.len() - LOOP_ALTERNATION..];
            let two = tail[0].sig != tail[1].sig;
            if two && (2..tail.len()).all(|i| same(tail[i - 2], tail[i])) {
                return hit("alternation", tail[0], LOOP_ALTERNATION);
            }
        }
        // dense: one call LOOP_DENSE times among the last LOOP_DENSE_WINDOW, result unchanged
        let start = all.len().saturating_sub(LOOP_DENSE_WINDOW);
        // counted back from the newest call: a different result for the same call is progress,
        // so nothing before it counts
        let last = *all.last()?;
        let mut n = 0;
        for c in all[start..].iter().rev() {
            if same(c, last) {
                n += 1;
            } else if c.sig == last.sig && c.result.is_some() {
                break;
            }
        }
        if n >= LOOP_DENSE {
            return hit("dense", last, n);
        }
        None
    }
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(msg: &str) -> Failure<'_> {
        Failure {
            message: msg,
            ..Failure::default()
        }
    }

    #[test]
    fn classify_follows_the_rule_order() {
        let blocked = Failure {
            blocked: true,
            status: Some(429),
            ..f("x")
        };
        assert_eq!(classify(&blocked), "usage_limit");
        assert_eq!(classify_text("Internal error: Out of Credits"), "budget");
        assert_eq!(
            classify(&Failure {
                status: Some(429),
                ..f("x")
            }),
            "rate_limit"
        );
        assert_eq!(
            classify(&Failure {
                status: Some(529),
                ..f("x")
            }),
            "overloaded"
        );
        assert_eq!(
            classify(&Failure {
                status: Some(503),
                ..f("x")
            }),
            "overloaded"
        );
        assert_eq!(
            classify(&Failure {
                status: Some(500),
                ..f("x")
            }),
            "api_error"
        );
        assert_eq!(
            classify(&Failure {
                code: Some("authentication_failed"),
                ..f("x")
            }),
            "auth"
        );
        assert_eq!(
            classify(&Failure {
                code: Some("prompt_too_long"),
                ..f("x")
            }),
            "context_overflow"
        );
        assert_eq!(
            classify(&Failure {
                code: Some("httpConnectionFailed"),
                ..f("x")
            }),
            "network"
        );
        assert_eq!(
            classify(&Failure {
                exited: true,
                ..f("boom")
            }),
            "crash"
        );
        assert_eq!(classify(&f("API Error: 529 overloaded")), "overloaded");
        assert_eq!(
            classify(&f("interrupted: Awaito restarted while this turn ran")),
            "session_ended"
        );
        assert_eq!(classify(&f("fetch failed: ECONNRESET")), "network");
        assert_eq!(classify(&f("something odd")), "unknown");
        let info = error_info(&Failure {
            status: Some(529),
            ..f("API Error: 529")
        });
        assert_eq!(info["kind"], "overloaded");
        assert_eq!(info["retryable"], true);
        assert_eq!(info["status"], 529);
    }

    #[test]
    fn claude_used_sums_input_and_cache_and_skips_synthetic() {
        let m = json!({"model": "claude-opus", "usage": {"input_tokens": 10,
            "cache_creation_input_tokens": 200, "cache_read_input_tokens": 3000, "output_tokens": 50}});
        assert_eq!(claude_used(&m), Some(3210));
        let syn = json!({"model": "<synthetic>", "usage": {"input_tokens": 0}});
        assert_eq!(claude_used(&syn), None);
        let it = json!({"model": "m", "usage": {"input_tokens": 1, "iterations": [
            {"type": "message", "input_tokens": 5, "cache_read_input_tokens": 5},
            {"type": "server_tool", "input_tokens": 99}]}});
        assert_eq!(claude_used(&it), Some(10));
    }

    fn ev(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn compactions_pair_running_with_done() {
        let a = compactions(None, &ev(json!({"state": "running"})), "t1").unwrap();
        assert!(compactions(Some(&a), &ev(json!({"state": "running"})), "t1b").is_none());
        let b = compactions(
            Some(&a),
            &ev(json!({"state": "done", "trigger": "auto", "before": 170000, "after": 20000})),
            "t2",
        )
        .unwrap();
        assert_eq!(b.as_array().unwrap().len(), 1);
        assert_eq!(b[0]["state"], "done");
        assert_eq!(b[0]["at"], "t1");
        assert_eq!(b[0]["after"], 20000);
        let c = compactions(
            Some(&b),
            &ev(json!({"state": "done", "trigger": "manual"})),
            "t3",
        )
        .unwrap();
        assert_eq!(c.as_array().unwrap().len(), 2);
        assert_eq!(c[1]["trigger"], "manual");
        let mut cur = c;
        for i in 0..40 {
            cur = compactions(Some(&cur), &ev(json!({"state": "done"})), &format!("x{i}")).unwrap();
        }
        assert_eq!(cur.as_array().unwrap().len(), COMPACTIONS_MAX);
    }

    fn secs(s: &str) -> Option<f64> {
        s.parse().ok()
    }

    #[test]
    fn refill_requires_two_automatic_compactions_in_the_current_turn() {
        let mut list = json!([
            {"state":"done", "at":"1000", "before":199032, "after":84394},
            {"state":"done", "at":"1370", "before":200165, "after":84441}
        ]);
        let detect = |l: &Value| compact_loop(l, 258_400, Some(1230.0), secs);
        assert!(detect(&list).is_none());
        list[0]["at"] = json!("1230");
        list[0]["trigger"] = json!("manual");
        assert!(detect(&list).is_none());
        list[0]["trigger"] = json!("auto");
        assert_eq!(detect(&list).unwrap()["rule"], "refill");
        list[1]["trigger"] = json!("manual");
        assert!(detect(&list).is_none());
        list[1]["trigger"] = json!("auto");
        list[0]["turn"] = json!(1);
        list[1]["turn"] = json!(2);
        assert!(detect(&list).is_none());
        list[0]["turn"] = json!(2);
        assert_eq!(detect(&list).unwrap()["rule"], "refill");
    }

    #[test]
    fn compact_loop_refill_and_per_turn() {
        // 9.4 test 6: two compactions 5 minutes apart, the second at 85% of the window
        let l = json!([
            {"state": "done", "at": "1000", "before": 170000, "after": 20000},
            {"state": "done", "at": "1300", "before": 170000, "after": 20000}]);
        assert_eq!(
            compact_loop(&l, 200_000, None, secs).unwrap()["rule"],
            "refill"
        );
        // far apart: no loop
        let l = json!([
            {"state": "done", "at": "1000", "before": 170000},
            {"state": "done", "at": "5000", "before": 170000}]);
        assert!(compact_loop(&l, 200_000, None, secs).is_none());
        // low refill: no loop
        let l = json!([
            {"state": "done", "at": "1000", "before": 170000},
            {"state": "done", "at": "1100", "before": 50000}]);
        assert!(compact_loop(&l, 200_000, None, secs).is_none());
        // three automatic ones in one turn
        let l = json!([
            {"state": "done", "at": "100", "before": 10},
            {"state": "done", "at": "2000", "before": 10},
            {"state": "done", "at": "4000", "before": 10},
            {"state": "done", "at": "6000", "before": 10}]);
        assert!(compact_loop(&l, 200_000, Some(3000.0), secs).is_none());
        assert_eq!(
            compact_loop(&l, 200_000, Some(1000.0), secs).unwrap()["rule"],
            "per_turn"
        );
    }

    fn run(l: &mut Loops, calls: &[(&str, &str, &str)]) -> Option<Value> {
        let mut last = None;
        for (i, (sig, res, tool)) in calls.iter().enumerate() {
            let id = format!("c{i}");
            l.call(&id, tool, sig);
            last = l.result(&id, res);
            if last.is_some() {
                return last;
            }
        }
        last
    }

    #[test]
    fn loop_repeat_needs_identical_results() {
        // 9.4 test 1: three identical calls with identical results
        let hit = run(&mut Loops::default(), &[("a", "r", "Bash"); 3]).unwrap();
        assert_eq!(hit["rule"], "repeat");
        assert_eq!(hit["tool"], "Bash");
        // 9.4 test 2: a changed result resets it (a retried build that fails differently)
        assert!(
            run(
                &mut Loops::default(),
                &[
                    ("a", "r1", "Bash"),
                    ("a", "r2", "Bash"),
                    ("a", "r3", "Bash")
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn loop_alternation_and_dense() {
        let hit = run(
            &mut Loops::default(),
            &[
                ("a", "x", "Read"),
                ("b", "y", "Edit"),
                ("a", "x", "Read"),
                ("b", "y", "Edit"),
            ],
        )
        .unwrap();
        assert_eq!(hit["rule"], "alternation");
        let hit = run(
            &mut Loops::default(),
            &[
                ("a", "x", "Read"),
                ("b", "1", "Grep"),
                ("a", "x", "Read"),
                ("c", "2", "Glob"),
                ("a", "x", "Read"),
                ("d", "3", "Grep"),
                ("a", "x", "Read"),
            ],
        )
        .unwrap();
        assert_eq!(hit["rule"], "dense");
        assert_eq!(hit["count"], 4);
        // a changed result in between is progress: r r new r r is not a dense loop
        let calls = [
            ("a", "r", "Read"),
            ("b", "1", "Grep"),
            ("a", "r", "Read"),
            ("c", "2", "Glob"),
            ("a", "new", "Read"),
            ("d", "3", "Grep"),
            ("a", "r", "Read"),
            ("e", "4", "Glob"),
            ("a", "r", "Read"),
        ];
        assert!(run(&mut Loops::default(), &calls).is_none());
        // varied work: nothing
        let calls: Vec<(String, String)> = (0..10)
            .map(|i| (format!("s{i}"), format!("r{i}")))
            .collect();
        let calls: Vec<(&str, &str, &str)> = calls
            .iter()
            .map(|(s, r)| (s.as_str(), r.as_str(), "Bash"))
            .collect();
        assert!(run(&mut Loops::default(), &calls).is_none());
    }

    #[test]
    fn signature_ignores_key_order_and_padding() {
        let a = signature("Bash", &json!({"command": "ls ", "timeout": 5}));
        let b = signature("Bash", &json!({"timeout": 5, "command": "ls"}));
        assert_eq!(a, b);
        assert_ne!(a, signature("Bash", &json!({"command": "pwd"})));
    }
}
