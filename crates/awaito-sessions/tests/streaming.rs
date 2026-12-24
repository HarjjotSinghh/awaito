//! What the streaming reader must not change: lines are read field by field, tool results are cut down when
//! they arrive, and only the two ends of a long output are masked.

mod common;

use awaito_sessions::models::{CommandRun, CommandStatus, SessionRecord};
use awaito_sessions::sessions::{
    EXCERPT_MAX, detect_agent, excerpt_n, parse_claude_session, parse_codex_session, redact,
};
use common::*;
use serde_json::{Value, json};

fn parse_with(
    rows: &[Row],
    f: impl Fn(&std::path::Path) -> std::io::Result<SessionRecord>,
) -> SessionRecord {
    let tmp = tempfile::tempdir().unwrap();
    f(&write_jsonl(&tmp.path().join("s.jsonl"), rows)).unwrap()
}

fn claude(rows: &[Row]) -> SessionRecord {
    parse_with(rows, |p| parse_claude_session(p))
}

fn codex(rows: &[Row]) -> SessionRecord {
    parse_with(rows, |p| parse_codex_session(p))
}

fn t(second: usize) -> String {
    format!("2026-12-01T10:00:{second:02}.000Z")
}

fn commands(r: &SessionRecord) -> Vec<(&str, Option<i64>)> {
    r.commands
        .iter()
        .map(|c| (c.command.as_str(), c.exit_code))
        .collect()
}

fn edits(r: &SessionRecord) -> Vec<(&str, &str)> {
    r.edits
        .iter()
        .map(|e| (e.path.as_str(), e.kind.as_str()))
        .collect()
}

fn only(r: &SessionRecord) -> &CommandRun {
    assert_eq!(r.commands.len(), 1, "{:?}", r.commands);
    &r.commands[0]
}

/// `row` as text, with the raw JSON `value` in a new field at the start of its first `at` object.
fn raw_field(row: Value, at: &str, value: &str) -> Row {
    let line = row.to_string();
    let open = format!("{at}{{");
    assert!(line.contains(&open), "{line}");
    Row::Raw(Box::leak(
        line.replacen(&open, &format!("{open}\"ignored\":{value},"), 1)
            .into_boxed_str(),
    ))
}

#[test]
fn a_fault_in_an_unread_field_drops_the_whole_line() {
    let deep = |n: usize| "[".repeat(n) + &"]".repeat(n);
    let good = [
        r#""\ud83d\ude00""#.to_string(),
        "1e308".into(),
        r#"{"type":"tool_use","type":2}"#.into(),
        deep(100),
    ];
    let bad = [
        r#""\ud800""#.to_string(),
        r#"{"\udc00":1}"#.into(),
        "1e999".into(),
        "01".into(),
        "[1,]".into(),
        deep(130),
        "\"\u{7}\"".into(),
    ];
    for (values, count) in [(&good[..], 1), (&bad[..], 0)] {
        for v in values {
            let run = || c_tool(&t(1), "t1", "Bash", json!({"command": "npm test"}));
            for at in ["", "\"message\":", "\"input\":"] {
                let r = claude(&[raw_field(run(), at, v)]);
                assert_eq!(
                    (r.commands.len(), r.raw_event_count),
                    (count, count as u64),
                    "claude {at} {v}"
                );
            }
            let run = || {
                x(
                    &t(1),
                    "event_msg",
                    json!({"type": "item_completed", "item": {
                "type": "CommandExecution", "id": "e", "command": "npm test", "exit_code": 0}}),
                )
            };
            for at in ["", "\"payload\":", "\"item\":"] {
                let r = codex(&[raw_field(run(), at, v)]);
                assert_eq!(
                    (r.commands.len(), r.raw_event_count),
                    (count, count as u64),
                    "codex {at} {v}"
                );
            }
        }
    }
}

#[test]
fn a_repeated_field_reads_as_its_last_value() {
    let line = r#"{"type":"user","type":"assistant","message":{"content":"x"},"message":{"content":[{"type":"tool_use","id":"a","id":"b","name":"Bash","input":{"command":"one"},"input":{"comm\u0061nd":"two"}}]}}"#;
    let r = claude(&[Row::Raw(line)]);
    assert_eq!(
        (only(&r).command.as_str(), only(&r).tool_id.as_deref()),
        ("two", Some("b"))
    );
}

#[test]
fn claude_results_pair_up_in_any_order() {
    let run = |s, id: &str, cmd: &str| Row::J(c_tool(&t(s), id, "Bash", json!({"command": cmd})));
    let result =
        |s, id: &str, out: &str, err| Row::J(c_result(&t(s), id, out, err, Some(bash_ok(out))));
    let r = claude(&[
        result(1, "early", "before its call", false),
        run(2, "early", "early"),
        run(3, "twice", "twice"),
        result(4, "twice", "Exit code 3\nfirst", true),
        result(5, "twice", "second", false),
        // one id used by two calls: both show the last call and the last result
        run(6, "same", "old"),
        run(7, "same", "new"),
        result(8, "same", "out", false),
        run(9, "none", "none"),
        result(10, "stranger", "x", false),
    ]);
    let got: Vec<_> = r
        .commands
        .iter()
        .map(|c| (c.command.as_str(), c.exit_code, c.output_excerpt.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("early", Some(0), "before its call"),
            ("twice", Some(0), "second"),
            ("new", Some(0), "out"),
            ("new", Some(0), "out"),
            ("none", None, "")
        ]
    );
    assert_eq!(r.commands[1].ended_at, Some(t(5)));
}

#[test]
fn claude_edit_kind_comes_from_the_result() {
    let edit = |s, id: &str, name: &str, path: &str| {
        Row::J(c_tool(
            &t(s),
            id,
            name,
            json!({"file_path": path, "content": "big"}),
        ))
    };
    let result = |s, id: &str, err, tur: Value| Row::J(c_result(&t(s), id, "done", err, Some(tur)));
    let r = claude(&[
        edit(1, "a", "Write", "/r/a"),
        result(
            2,
            "a",
            false,
            json!({"type": "create", "filePath": "/r/a", "originalFile": null}),
        ),
        edit(3, "b", "Write", "/r/b"),
        result(
            4,
            "b",
            false,
            json!({"type": "update", "structuredPatch": [{"lines": ["+x"]}]}),
        ),
        edit(5, "c", "Write", "/r/c"),
        result(6, "c", false, json!({"type": "text"})),
        edit(7, "d", "Edit", "/r/d"),
        result(8, "d", true, json!("Error: no match")),
    ]);
    assert_eq!(
        edits(&r),
        [("/r/a", "create"), ("/r/b", "update"), ("/r/c", "write")]
    );
    assert_eq!(r.last_edit_at, Some(t(6)));
}

#[test]
fn the_time_range_is_by_time_not_by_text_or_place() {
    let at =
        |ts: &str| Row::J(json!({"type": "user", "timestamp": ts, "message": {"content": "x"}}));
    let r = claude(&[
        at("soon"),
        at("2026-12-01T12:00:00+05:00"),
        at("2026-12-01T08:00:00Z"),
        at(""),
        at("2026-12-01T08:00:00.000Z"),
        at("2026-12-01T07:30:00Z"),
        at("never"),
    ]);
    assert_eq!(
        (r.started_at.as_deref(), r.updated_at.as_deref()),
        (Some("soon"), Some("2026-12-01T08:00:00Z"))
    );
    let r = claude(&[at("2026-12-01T08:00:00Z"), at("2026-12-01T12:00:00+05:00")]);
    assert_eq!(
        (r.started_at.as_deref(), r.updated_at.as_deref()),
        (
            Some("2026-12-01T12:00:00+05:00"),
            Some("2026-12-01T08:00:00Z")
        )
    );
}

#[test]
fn codex_payload_at_the_top_level() {
    let r = codex(&values(vec![
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}),
        json!({"type": "function_call", "name": "shell", "call_id": "c", "arguments": "{\"command\":[\"bash\",\"-lc\",\"make\"]}"}),
        json!({"type": "reasoning", "summary": [], "encrypted_content": "zz"}),
        json!({"type": "function_call_output", "call_id": "c", "output": "{\"output\":\"no rule\",\"metadata\":{\"exit_code\":2}}"}),
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I ran make and it failed."}]}),
    ]));
    assert_eq!(commands(&r), [("make", Some(2))]);
    assert_eq!(only(&r).output_excerpt, "no rule");
    assert_eq!(r.claims.len(), 1);
}

#[test]
fn codex_change_kind_is_the_first_key() {
    let begin = |changes: Value| {
        Row::J(x(
            &t(1),
            "event_msg",
            json!({"type": "patch_apply_begin", "call_id": "p", "changes": changes}),
        ))
    };
    let end = Row::J(x(
        &t(2),
        "event_msg",
        json!({"type": "patch_apply_end", "call_id": "p", "success": true}),
    ));
    let r = codex(&[
        begin(
            json!({"/r/z": {"move": {"to": "/r/y"}, "add": {"content": "x"}}, "/r/a": {"type": "add"}, "/r/m": {}, "/r/n": "text"}),
        ),
        end,
    ]);
    assert_eq!(
        edits(&r),
        [
            ("/r/z", "move"),
            ("/r/a", "type"),
            ("/r/m", "update"),
            ("/r/n", "update")
        ]
    );
}

/// Several rows can describe one command: the order is of the first, the output of the preferred one.
#[test]
fn codex_rows_of_one_command_merge() {
    let call = |s, id: &str, cmd: &str| {
        Row::J(x(
            &t(s),
            "response_item",
            json!({"type": "function_call", "name": "exec_command", "call_id": id,
        "arguments": json!({"cmd": cmd}).to_string()}),
        ))
    };
    let output = |s, id: &str, text: &str| {
        Row::J(x(
            &t(s),
            "response_item",
            json!({"type": "function_call_output", "call_id": id, "output": text}),
        ))
    };
    let end = |s, id: &str, out: &str, code: i64| {
        Row::J(x(
            &t(s),
            "event_msg",
            json!({"type": "exec_command_end", "call_id": id,
        "command": ["bash", "-lc", format!("{id} from event")], "exit_code": code, "aggregated_output": out}),
        ))
    };
    let r = codex(&[
        call(1, "a", "a from call"),
        call(2, "b", "b from call"),
        end(3, "b", "event output", 4),
        output(4, "b", "Process exited with code 0\nlate output"),
        output(5, "a", "Process exited with code 7\ncall output"),
        end(6, "a", "", 7),
        output(7, "unknown", "Process exited with code 1"),
    ]);
    let got: Vec<_> = r
        .commands
        .iter()
        .map(|c| {
            (
                c.command.as_str(),
                c.exit_code,
                c.output_excerpt.as_str(),
                c.ended_at.clone(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                "a from event",
                Some(7),
                "Process exited with code 7\ncall output",
                Some(t(6))
            ),
            ("b from event", Some(4), "event output", Some(t(4)))
        ]
    );
}

/// The same message is logged by two rows; the claim has the time of the last one.
#[test]
fn codex_repeated_message_keeps_its_last_time() {
    let event = |s, text: &str| {
        Row::J(x(
            &t(s),
            "event_msg",
            json!({"type": "agent_message", "message": text}),
        ))
    };
    let item = |s, text: &str| {
        Row::J(x(
            &t(s),
            "response_item",
            json!({"type": "message", "role": "assistant", "content": [{"text": text}]}),
        ))
    };
    let user = |s| {
        Row::J(x(
            &t(s),
            "event_msg",
            json!({"type": "user_message", "message": "next"}),
        ))
    };
    let r = codex(&[
        event(1, "I ran the tests."),
        item(2, "I ran the tests."),
        user(3),
        event(4, "Thinking."),
        item(5, "Thinking."),
    ]);
    let got: Vec<_> = r
        .claims
        .iter()
        .map(|c| (c.text.as_str(), c.timestamp.clone()))
        .collect();
    assert_eq!(got, [("I ran the tests.", Some(t(2)))]);
}

/// [`excerpt_n`] by its definition: mask the whole text, then cut it.
fn excerpt_by_definition(text: &str, n: usize) -> String {
    let hidden = redact(&text.replace("\r\n", "\n"));
    let chars: Vec<char> = hidden.trim().chars().collect();
    if chars.len() <= n {
        return chars.into_iter().collect();
    }
    let head: String = chars[..n / 3].iter().collect();
    let tail: String = chars[chars.len() - n.saturating_sub(n / 3 + 5)..]
        .iter()
        .collect();
    format!("{}\n...\n{}", head.trim_end(), tail.trim_start())
}

#[test]
fn excerpts_mask_as_if_the_whole_text_was_read() {
    let secrets = [
        "token=abcdefgh",
        "Password : hunter22",
        "api_key  =\n  zzzzzzzz",
        "secret:\r\n\r\nqwertyuiop",
        "token =\nabcdefgh",
        "secret= abcdefgh",
        "sk-a1B2a1B2a1B2a1B2a1B2",
        "ghp_Z9Z9Z9Z9Z9Z9Z9Z9Z9Z9Z9Z9",
        "AKIAABCD1234ABCD1234",
        "to\u{212a}en=\u{2003}abcdefg",
        "pa\u{17f}\u{17f}word=\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
    ];
    let long = format!("token={}", "p".repeat(300));
    let fills = [
        "ok line\n",
        "a",
        "a b=c: d ",
        "\u{e9} \u{65e5}\n",
        " \n",
        "x\r\n",
        "= : ",
    ];
    let (mut cut, mut masked) = (0, 0);
    for n in [0, 1, 5, 30, 90] {
        for fill in fills {
            for secret in secrets.iter().copied().chain([long.as_str()]) {
                // slide the secret over both cut points
                for before in (0..n + 12).step_by(if n == 90 { 5 } else { 1 }) {
                    let pad = |len: usize| fill.chars().cycle().take(len).collect::<String>();
                    for (a, b) in [(before, 2 * n + 9), (2 * n + 9, before), (before, before)] {
                        let text = format!("{}{secret}{}", pad(a), pad(b));
                        let want = excerpt_by_definition(&text, n);
                        assert_eq!(excerpt_n(&text, n), want, "n {n}, text {text:?}");
                        cut += usize::from(want.contains("\n...\n"));
                        masked += usize::from(want.contains("[redacted]"));
                    }
                }
            }
        }
    }
    assert!(cut > 10_000 && masked > 5_000, "{cut} cut, {masked} masked");
}

#[test]
fn long_outputs_show_both_ends_masked() {
    let out = format!(
        "start token=abcdefgh\n{}secret=qwertyuiop end",
        "a line of output\n".repeat(5000)
    );
    let r = claude(&[
        Row::J(c_tool(&t(1), "t", "Bash", json!({"command": "x"}))),
        Row::J(c_result(&t(2), "t", &out, false, Some(bash_ok(&out)))),
    ]);
    let shown = &only(&r).output_excerpt;
    assert_eq!(*shown, excerpt_by_definition(&out, EXCERPT_MAX));
    assert!(
        shown.starts_with("start [redacted]\n")
            && shown.contains("\n...\n")
            && shown.ends_with("[redacted] end"),
        "{shown}"
    );
    assert!(!shown.contains("abcdefgh") && !shown.contains("qwertyuiop"));
}

#[test]
fn codex_exit_code_far_from_both_ends_is_not_read() {
    let code = "Process exited with code 5\n";
    let pad = "word ".repeat(1000);
    for (output, want) in [
        (format!("{code}{pad}"), Some(5)),
        (format!("{pad}{code}"), Some(5)),
        (format!("{pad}{code}{pad}"), None),
        (format!("{code}{pad}Process exited with code 6\n"), Some(5)),
    ] {
        let r = codex(&values(vec![
            x(
                &t(1),
                "response_item",
                json!({"type": "function_call", "name": "exec_command", "call_id": "c", "arguments": "{\"cmd\":\"go\"}"}),
            ),
            x(
                &t(2),
                "response_item",
                json!({"type": "function_call_output", "call_id": "c", "output": output}),
            ),
        ]));
        assert_eq!(only(&r).exit_code, want);
        assert_eq!(only(&r).status == CommandStatus::Unknown, want.is_none());
    }
}

#[test]
fn detection_skips_bad_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("s.jsonl");
    let id = |v: &str| format!("{{\"type\":\"user\",\"sessionId\":{v}}}\n");
    std::fs::write(
        &path,
        format!(
            "{}{{\"type\":\"session_meta\",\"payload\":{{}}}}\n",
            id("1e999")
        ),
    )
    .unwrap();
    assert_eq!(detect_agent(&path), "codex");
    std::fs::write(
        &path,
        format!(
            "{}{{\"type\":\"session_meta\",\"payload\":{{}}}}\n",
            id("\"\\ud83d\\ude00\"")
        ),
    )
    .unwrap();
    assert_eq!(detect_agent(&path), "claude");
}
