//! Port of the evidence parts of `cli/tests/test_review_fixes.py`: masked exit codes (the shell splitter),
//! overlapping runs, sidechain edits, HEAD drift and CI passes on a dirty tree.

mod common;

use std::cell::RefCell;

use awaito_card::types::{CiCheck, PrInfo};
use awaito_cli::evidence::{
    ExpectedCheck, GitInfo, HandoffEvidence, build_evidence_with, code_changed_since, command_check, exit_code_note,
    shell_split_ops,
};
use awaito_sessions::SessionRecord;
use common::*;
use serde_json::{Value, json};

fn pkg() -> Value {
    json!({"scripts": {"test": "vitest run", "lint": "eslint ."}})
}

fn rf_git() -> GitInfo {
    let mut g = git_info();
    g.changed_files = strings(&["src/a.ts"]);
    g
}

fn rf_build(sess: &SessionRecord, pr_info: Option<&PrInfo>, expected: Option<Vec<ExpectedCheck>>, git: GitInfo) -> HandoffEvidence {
    build(sess, pr_info, git, expected.unwrap_or_else(|| expected_for(&pkg())))
}

fn note(c: &str) -> Option<String> {
    command_check(c, &[]).and_then(|m| m.note)
}

// ---------------------------------------------------------------- 1. masked exit codes

const MASKED: [&str; 5] = [
    "npm test; echo done",
    "npm test || echo failed",
    "npm test &",
    "if pytest; then echo ok; fi",
    "npm test | tee log; echo $?",
];

#[test]
fn masked_commands_are_flagged() {
    for c in MASKED {
        let m = command_check(c, &[]).unwrap_or_else(|| panic!("{c} is a check"));
        assert!(m.note.is_some(), "{c}");
    }
}

#[test]
fn masked_commands_never_count_as_passed() {
    for c in MASKED {
        let e = rf_build(&session(vec![run(c, Some(0), "2026-12-04T14:20:00Z")], None), None, None, rf_git());
        assert!(e.ran.is_empty(), "{c}");
        assert_eq!(e.unverified.len(), 1, "{c}");
    }
}

#[test]
fn only_pipefail_clears_the_pipe() {
    assert_eq!(note("set -o pipefail; npm test | tee log"), None);
    assert_eq!(note("set -euo pipefail\nnpm test 2>&1 | tail -5"), None);
    assert!(note("npm test | tee log").is_some());
    // pipefail fixes the pipe, but a trailing `;` or `||` still hides the exit code
    assert!(note("set -o pipefail; npm test | tee log; echo $?").is_some());
    assert!(note("set -o pipefail; npm test | tee log || true").is_some());
}

#[test]
fn plain_and_chained_runs_stay_trusted() {
    for c in ["npm test", "cd app && npm test", "npm test && echo done", "npm test > out.log 2>&1", "npm test; "] {
        assert_eq!(note(c), None, "{c}");
    }
}

#[test]
fn masked_exit_messages() {
    let cases = [
        ("npm test; echo done", "`echo` runs after it (`;`), so the exit code is `echo`'s"),
        ("npm test; exit 0", "`; exit 0` hides the exit code"),
        ("npm test || echo failed", "`|| echo` runs when it fails, so the exit code may be `echo`'s"),
        ("npm test || true", "`|| true` hides the exit code"),
        ("npm test &", "runs in the background (`&`), so there is no exit code"),
        ("if pytest; then echo ok; fi", "used as an `if` condition, so its exit code is not the command's"),
        ("! npm test", "negated with `!`, so the exit code is flipped"),
        ("false || npm test", "runs only when the command before it fails (`||`), so it may not have run"),
        ("npm test | tee log", "output piped to `tee`, so the exit code may be `tee`'s"),
    ];
    for (c, want) in cases {
        assert_eq!(note(c).as_deref(), Some(want), "{c}");
    }
}

// ---------------------------------------------------------------- shell splitter

fn split(c: &str) -> (Vec<String>, Vec<String>) {
    shell_split_ops(c)
}

#[test]
fn shell_split_ops_basic_operators() {
    let (segs, ops) = split("a && b || c; d | e & f");
    assert_eq!(segs, ["a", "b", "c", "d", "e", "f"]);
    assert_eq!(ops, ["&&", "||", ";", "|", "&", ""]);
}

#[test]
fn shell_split_ops_keeps_quotes_redirects_and_groups() {
    let (segs, ops) = split("echo 'a && b' \"c | d\" 2>&1 &> log >| x; (cd x && make) | tail");
    assert_eq!(segs, ["echo 'a && b' \"c | d\" 2>&1 &> log >| x", "(cd x && make)", "tail"]);
    assert_eq!(ops, [";", "|", ""]);
}

#[test]
fn shell_split_ops_comments_continuations_and_trailing_semicolon() {
    let (segs, ops) = split("npm test # runs && everything\n");
    assert_eq!(segs, ["npm test"]);
    assert_eq!(ops, [""]);
    let (segs, ops) = split("npm \\\n  test &&\n\n  echo ok;");
    assert_eq!(segs, ["npm    test", "echo ok"]);
    assert_eq!(ops, ["&&", ""]);
    let (segs, ops) = split("a |& b");
    assert_eq!((segs.len(), ops[0].as_str()), (2, "|"));
    let (segs, _) = split("echo a#b");
    assert_eq!(segs, ["echo a#b"]);
}

#[test]
fn shell_split_ops_escaped_quote_inside_double_quotes() {
    let (segs, _) = split(r#"echo "a \" && b" && npm test"#);
    assert_eq!(segs, [r#"echo "a \" && b""#, "npm test"]);
}

#[test]
fn exit_code_note_wraps_like_python_at_index_zero() {
    // `a | b && c`: the pipe after the check at index 0 looks back at ops[-1] (Python wraps to the end).
    let segs = strings(&["npm test", "tee log"]);
    let ops = strings(&["|", ""]);
    let (n, last) = exit_code_note(&segs, &ops, 0);
    assert!(n.unwrap().contains("piped to `tee`"));
    assert_eq!(last, 1);
}

// ---------------------------------------------------------------- 3. overlapping runs

#[test]
fn edit_during_run_is_unverified() {
    let s = session(
        vec![run_full("npm test", Some(0), "2026-12-04T14:02:00Z", Some("2026-12-04T14:00:00Z"), None)],
        Some("2026-12-04T14:01:00Z"),
    );
    let e = rf_build(&s, None, None, rf_git());
    assert!(e.ran.is_empty());
    assert_eq!(e.unverified[0].reason.as_deref(), Some("ran 14:00 to 14:02, code changed 14:01"));
    assert_eq!(e.evidence_age, "Unverified: code changed after the last check run");
}

#[test]
fn edit_before_start_is_fine() {
    let s = session(
        vec![run_full("npm test", Some(0), "2026-12-04T14:02:00Z", Some("2026-12-04T14:00:30Z"), None)],
        Some("2026-12-04T14:00:00Z"),
    );
    assert_eq!(rf_build(&s, None, None, rf_git()).ran.len(), 1);
}

// ---------------------------------------------------------------- 4. sidechain edits

fn c_base(ts: &str, typ: &str, sidechain: bool, extra: Value) -> Value {
    let mut d = json!({"type": typ, "timestamp": ts, "sessionId": "sess-1", "cwd": "/repo", "gitBranch": "feat/x",
                       "isSidechain": sidechain, "uuid": format!("u-{ts}")});
    if let (Value::Object(m), Value::Object(e)) = (&mut d, extra) {
        m.extend(e);
    }
    d
}

fn c_tool(ts: &str, tid: &str, name: &str, inp: Value, sidechain: bool) -> Value {
    c_base(
        ts,
        "assistant",
        sidechain,
        json!({"message": {"role": "assistant", "content": [{"type": "tool_use", "id": tid, "name": name, "input": inp}]}}),
    )
}

fn c_result(ts: &str, tid: &str, content: &str, is_error: bool, sidechain: bool) -> Value {
    c_base(
        ts,
        "user",
        sidechain,
        json!({"message": {"role": "user", "content": [
            {"tool_use_id": tid, "type": "tool_result", "content": content, "is_error": is_error}]}}),
    )
}

fn sidechain_rows(side_error: bool) -> Vec<Value> {
    vec![
        c_base("2026-12-04T14:00:00.000Z", "user", false, json!({"message": {"role": "user", "content": "fix it"}})),
        c_tool("2026-12-04T14:00:01.000Z", "t1", "Bash", json!({"command": "npm test"}), false),
        c_result("2026-12-04T14:00:05.000Z", "t1", "12 passing", false, false),
        c_tool(
            "2026-12-04T14:05:00.000Z",
            "s1",
            "Edit",
            json!({"file_path": "/repo/src/a.ts", "old_string": "a", "new_string": "b"}),
            true,
        ),
        c_result("2026-12-04T14:05:01.000Z", "s1", if side_error { "error" } else { "ok" }, side_error, true),
        c_tool("2026-12-04T14:06:00.000Z", "s2", "Bash", json!({"command": "npm test"}), true),
    ]
}

fn parse_rows(rows: &[Value]) -> (tempfile::TempDir, SessionRecord) {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("sess-1.jsonl");
    let text: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
    std::fs::write(&p, text.join("\n") + "\n").unwrap();
    let rec = awaito_sessions::parse_claude_session(&p).unwrap();
    (tmp, rec)
}

#[test]
fn sidechain_edit_moves_last_edit() {
    let (_tmp, rec) = parse_rows(&sidechain_rows(false));
    assert_eq!(rec.last_edit_at.as_deref(), Some("2026-12-04T14:05:01.000Z"));
    assert!(rec.edits.iter().any(|e| e.source == "claude:sidechain"));
    let cmds: Vec<&str> = rec.commands.iter().map(|c| c.command.as_str()).collect();
    assert_eq!(cmds, ["npm test"]); // sidechain command is not evidence
    let e = rf_build(&rec, None, None, rf_git());
    assert!(e.ran.is_empty());
    assert!(e.unverified[0].reason.as_deref().unwrap().contains("code changed 14:05"));
}

#[test]
fn failed_sidechain_edit_is_ignored() {
    let (_tmp, rec) = parse_rows(&sidechain_rows(true));
    assert!(!rec.edits.iter().any(|e| e.source == "claude:sidechain"));
    assert_eq!(rf_build(&rec, None, None, rf_git()).ran.len(), 1);
}

// ---------------------------------------------------------------- 4b. HEAD drift

fn build_drift(sess: &SessionRecord, changed: &dyn Fn(Option<&str>, &str) -> bool) -> HandoffEvidence {
    build_evidence_with("/repo", Some(sess), None, Some(rf_git()), Some(expected_for(&pkg())), Some(NOW), changed)
}

#[test]
fn run_at_older_head_with_changes_is_unverified() {
    let s = session(vec![run_full("npm test", Some(0), "2026-12-04T14:20:00Z", None, Some(OLD))], None);
    let calls: RefCell<Vec<(Option<String>, String)>> = RefCell::new(Vec::new());
    let changed = |root: Option<&str>, sha: &str| {
        calls.borrow_mut().push((root.map(String::from), sha.to_string()));
        true
    };
    let e = build_drift(&s, &changed);
    assert_eq!(*calls.borrow(), [(Some("/repo".to_string()), OLD.to_string())]);
    assert!(e.ran.is_empty());
    assert_eq!(e.unverified[0].reason, Some(format!("ran at {}, HEAD is now {}", &OLD[..7], &HEAD[..7])));
}

#[test]
fn run_at_older_head_without_changes_is_fine() {
    let s = session(vec![run_full("npm test", Some(0), "2026-12-04T14:20:00Z", None, Some(OLD))], None);
    assert_eq!(build_drift(&s, &|_, _| false).ran.len(), 1);
}

#[test]
fn same_head_skips_git() {
    let s = session(vec![run_full("npm test", Some(0), "2026-12-04T14:20:00Z", None, Some(HEAD))], None);
    let calls = RefCell::new(0);
    let changed = |_: Option<&str>, _: &str| {
        *calls.borrow_mut() += 1;
        true
    };
    assert_eq!(build_drift(&s, &changed).ran.len(), 1);
    assert_eq!(*calls.borrow(), 0);
}

#[test]
fn no_repo_root_counts_as_changed() {
    assert!(code_changed_since(None, OLD));
}

// ---------------------------------------------------------------- 5. CI pass on a dirty tree

fn setup_ci() -> (Vec<ExpectedCheck>, PrInfo) {
    let mut exp = expected_for(&pkg());
    for x in exp.iter_mut() {
        if x.kind == "test" {
            x.ci_names = strings(&["test"]);
        }
    }
    let p = PrInfo {
        number: 1,
        url: "u".into(),
        title: "t".into(),
        state: "OPEN".into(),
        head_sha: s(HEAD),
        head_ref: s("feat/x"),
        base_ref: s("main"),
        owner_repo: s("acme/app"),
        checks: vec![CiCheck {
            name: "test".into(),
            status: "completed".into(),
            conclusion: s("success"),
            ..Default::default()
        }],
        ..Default::default()
    };
    (exp, p)
}

#[test]
fn ci_pass_with_dirty_tree_is_unverified() {
    let (exp, p) = setup_ci();
    let mut g = rf_git();
    g.dirty_files = strings(&["src/a.ts", "src/b.ts"]);
    let e = rf_build(&session(vec![], None), Some(&p), Some(exp), g);
    assert!(!e.ran.iter().any(|r| r.name == "Tests (npm test)"));
    let entry = e.unverified.iter().find(|u| u.name == "Tests (npm test)").unwrap();
    assert_eq!(entry.origin, "ci");
    assert!(entry.reason.as_deref().unwrap().contains("2 uncommitted local files"));
}

#[test]
fn ci_pass_with_clean_tree_is_ran() {
    let (exp, p) = setup_ci();
    let e = rf_build(&session(vec![], None), Some(&p), Some(exp), rf_git());
    let entry = e.ran.iter().find(|r| r.name == "Tests (npm test)").unwrap();
    assert_eq!((entry.origin.as_str(), entry.reason.as_deref()), ("ci", Some("not run locally")));
}
