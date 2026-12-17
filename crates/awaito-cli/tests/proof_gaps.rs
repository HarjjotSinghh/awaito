//! M1.5 card gaps: a script that prints a failure but exits 0, test wrappers known by their words or
//! their output, and read-only sessions that changed nothing.

mod common;

use awaito_cli::evidence::{command_check, printed_failure, writes};
use common::*;

fn with_output(cmd: &str, code: i64, out: &str) -> awaito_sessions::CommandRun {
    let mut r = run(cmd, Some(code), "2026-12-04T14:10:00Z");
    r.output_excerpt = out.into();
    r
}

#[test]
fn printed_failures_are_recognised() {
    assert!(printed_failure("running 3 tests\ntest result: FAILED. 2 passed; 1 failed"));
    assert!(printed_failure("FAIL src/a.test.ts\n  x renders"));
    assert!(printed_failure("not ok 3 - parses dates"));
    assert!(printed_failure("Summary: 2 failed, 10 passed"));
    assert!(printed_failure("check FAILED"));
    assert!(!printed_failure("PASS Chromium file links\n12 passed, 0 failed"));
    assert!(!printed_failure("FAILED: 0\nPASSED: 12"));
    assert!(!printed_failure("asserts that a bad run is marked failed"));
}

#[test]
fn a_script_that_printed_a_failure_but_exited_zero_is_unverified() {
    let sess = session(vec![with_output("node app/tests/a.js", 0, "ok 1\nFAILED: thread opens\n1 failed")], None);
    let e = build(&sess, None, git_info(), Vec::new());
    assert!(e.ran.is_empty(), "{:?}", e.ran);
    assert_eq!(e.unverified.len(), 1);
    assert!(e.unverified[0].reason.as_deref().unwrap_or("").contains("printed a failure but exited 0"));
    // a zero count is not a failure
    let sess = session(vec![with_output("node app/tests/a.js", 0, "PASSED: 4\nFAILED: 0")], None);
    assert_eq!(build(&sess, None, git_info(), Vec::new()).ran.len(), 1);
}

#[test]
fn wrapper_scripts_count_by_their_words() {
    let kind = |c: &str| command_check(c, &[]).map(|m| m.kind);
    assert_eq!(kind("python3 -I tools/local-engine.py --test").as_deref(), Some("test"));
    assert_eq!(kind("bash scripts/run-tests.sh").as_deref(), Some("test"));
    assert_eq!(kind("./scripts/qa.sh all").as_deref(), Some("test"));
    assert_eq!(kind("sh app/tests/ui.sh engine-views").as_deref(), Some("test"));
    assert_eq!(kind("bash \"$Q/ui.sh\" engine-views"), None);
    assert_eq!(kind("node scripts/build-icons.js"), None);
    assert_eq!(kind("python3 tools/fetch.py --out x"), None);
}

#[test]
fn wrapper_scripts_count_by_their_output() {
    let sess = session(
        vec![
            with_output("bash \"$Q/ui.sh\" engine-views", 0, "PASS Chromium engine views\nPASS WebKit engine views"),
            // a script that printed nothing like a test report is not a check
            with_output("bash \"$Q/deploy.sh\" staging", 0, "uploaded 3 files"),
        ],
        None,
    );
    let e = build(&sess, None, git_info(), Vec::new());
    assert_eq!(e.ran.len(), 1, "{:?}", e.ran);
    assert_eq!(e.ran[0].kind.as_deref(), Some("test"));
}

#[test]
fn read_only_sessions_list_no_unrun_checks() {
    let pkg = serde_json::json!({"scripts": {"test": "vitest run", "lint": "eslint ."}});
    let looked = session(
        vec![
            run("git status --short", Some(0), "2026-12-04T14:00:00Z"),
            run("rg -n foo src > /tmp/hits.txt", Some(0), "2026-12-04T14:01:00Z"),
        ],
        None,
    );
    let e = build(&looked, None, git_info(), expected_for(&pkg));
    assert!(e.read_only);
    assert!(e.not_run.is_empty(), "{:?}", e.not_run);

    // an edit, or a command that writes, keeps the list
    let edited = session(vec![run("git status", Some(0), "2026-12-04T14:00:00Z")], Some("2026-12-04T14:05:00Z"));
    let e = build(&edited, None, git_info(), expected_for(&pkg));
    assert!(!e.read_only);
    assert!(!e.not_run.is_empty());
    let wrote = session(vec![run("sed -i '' s/a/b/ src/a.ts", Some(0), "2026-12-04T14:00:00Z")], None);
    assert!(!build(&wrote, None, git_info(), expected_for(&pkg)).read_only);
}

#[test]
fn writes_spots_file_changes() {
    assert!(writes("cat a > notes.txt"));
    assert!(writes("git commit -m x"));
    assert!(writes("npm install left-pad"));
    assert!(!writes("node app/tests/a.js > /tmp/a.log 2>&1"));
    assert!(!writes("git status 2>/dev/null"));
    assert!(!writes("rg -n 'rm' src"));
}

