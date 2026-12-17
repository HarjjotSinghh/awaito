//! Card fixes found on real Stavell sessions: test files run directly, `sh -c` wrappers, loop headers,
//! one row per check with a run count, clean reruns replacing piped ones, and claims from the latest turn.

mod common;

use awaito_cli::evidence::{cd_base, check_identity, command_check, covers, display_command, script_gone};
use awaito_sessions::parse_claude_session;
use common::*;

fn check(c: &str) -> (String, Option<String>, String) {
    let m = command_check(c, &[]).unwrap_or_else(|| panic!("{c} is a check"));
    (m.kind, m.note, m.shown)
}

#[test]
fn test_files_run_directly_are_tests() {
    for c in [
        "node app/tests/markdown-test.js",
        "cd /repo && node app/tests/engine-views.js > /tmp/r.log 2>&1",
        "bun src/foo.test.ts",
        "python3 tests/test_api.py",
    ] {
        assert_eq!(check(c).0, "test", "{c}");
    }
    assert!(command_check("node scripts/build-icons.js", &[]).is_none());
}

#[test]
fn shell_c_wrappers_are_unwrapped() {
    let (kind, note, shown) = check(
        "cd /repo && agent-browser-mcp --script -- sh -c 'STAVELL_CHROMIUM=$X node app/tests/proof-card.js' > /tmp/r.log 2>&1",
    );
    assert_eq!(kind, "test");
    assert_eq!(note, None);
    assert_eq!(shown, "STAVELL_CHROMIUM=$X node app/tests/proof-card.js");

    let (_, note, _) = check("bash -lc 'node app/tests/a.js | tail -3'");
    assert!(note.unwrap().contains("piped to `tail`"));
}

#[test]
fn loop_headers_are_not_checks() {
    let (kind, note, shown) = check("for t in app-smoke image-zoom; do node app/tests/$t.js; done");
    assert_eq!(kind, "test");
    assert_eq!(shown, "node app/tests/$t.js");
    assert_eq!(note.as_deref(), Some("runs in a loop, so only the last run's exit code counts"));
    assert!(command_check("for t in smoke verify; do echo $t; done", &[]).is_none());
}

#[test]
fn closing_an_if_keeps_the_exit_code() {
    let (_, note, _) = check("if [ -d app ]; then cargo test; fi");
    assert_eq!(note, None);
    let (_, note, _) = check("cargo test; true");
    assert!(note.unwrap().starts_with("`true` runs after it"));
}

#[test]
fn identity_ignores_env_redirects_and_pipes() {
    let a = check_identity("PATH=$HOME/.cargo/bin:$PATH cargo test --quiet > /tmp/r.log 2>&1");
    let b = check_identity("cargo test --quiet | tail -5");
    let c = check_identity("cargo test --quiet 2>&1");
    assert_eq!(a, "cargo test");
    assert_eq!(a, b);
    assert_eq!(a, c);
    assert_eq!(check_identity("timeout 300 node app/tests/a.js 2>&1"), "node app/tests/a.js");
    assert_eq!(check_identity("agent-browser-mcp --script -- node app/tests/a.js | tail"), "node app/tests/a.js");
    assert_eq!(check_identity("cargo test -- --nocapture"), "cargo test");
    assert_eq!(check_identity("cargo test --test card live -- --ignored --nocapture"), "cargo test --test card live -- --ignored");
    // quoting styles of one path are one check
    assert_eq!(check_identity(r#"codesign --verify "/a b/c.app""#), check_identity(r"codesign --verify /a\ b/c.app"));
    assert_eq!(check_identity(r#"codesign "$B""#), "codesign $B");
}

#[test]
fn clean_rerun_supersedes_piped_runs() {
    let sess = session(
        vec![
            run("node app/tests/a.js | tail -3", Some(0), "2026-12-04T14:10:00Z"),
            run("node app/tests/a.js 2>&1 | tail -3", Some(0), "2026-12-04T14:11:00Z"),
            run("node app/tests/a.js > /tmp/a.log 2>&1", Some(0), "2026-12-04T14:20:00Z"),
            run("node app/tests/b.js | tail -3", Some(0), "2026-12-04T14:21:00Z"),
        ],
        None,
    );
    let e = build(&sess, None, git_info(), Vec::new());
    assert_eq!(e.ran.len(), 1, "{:?}", e.ran);
    assert_eq!(e.ran[0].runs, 3);
    assert_eq!(e.ran[0].command.as_deref(), Some("node app/tests/a.js"));
    assert_eq!(e.ran[0].rerun.as_deref(), Some("node app/tests/a.js > /tmp/a.log 2>&1"));
    assert_eq!(e.unverified.len(), 1);
    assert_eq!(e.unverified[0].runs, 1);
}

#[test]
fn piped_run_still_unverified_without_a_clean_one() {
    let sess = session(
        vec![
            run("cargo test | tail", Some(0), "2026-12-04T14:10:00Z"),
            run("cargo test | tail -20", Some(0), "2026-12-04T14:12:00Z"),
        ],
        None,
    );
    let e = build(&sess, None, git_info(), Vec::new());
    assert!(e.ran.is_empty());
    assert_eq!(e.unverified.len(), 1);
    assert_eq!(e.unverified[0].runs, 2);
}

#[test]
fn claims_come_from_the_latest_turn_with_claims() {
    let tmp = tempfile::tempdir().unwrap();
    let line = |typ: &str, ts: &str, content: serde_json::Value| {
        serde_json::json!({"type": typ, "timestamp": ts, "sessionId": "s1", "message": {"role": typ, "content": content}})
            .to_string()
    };
    let text = |t: &str| serde_json::json!([{"type": "text", "text": t}]);
    let lines = [
        line("user", "2026-12-04T10:00:00Z", serde_json::json!("fix the header")),
        line("assistant", "2026-12-04T10:05:00Z", text("Fixed the header. All tests pass.")),
        line("user", "2026-12-04T11:00:00Z", serde_json::json!("now the footer")),
        line("assistant", "2026-12-04T11:05:00Z", text("Fixed the footer.\nNext step: rerun the checks without pipes.\nCan I edit Awaito?")),
        line("user", "2026-12-04T12:00:00Z", serde_json::json!("thanks")),
        line("assistant", "2026-12-04T12:01:00Z", text("You're welcome.")),
    ];
    let p = write(tmp.path(), "s1.jsonl", &lines.join("\n"));
    let rec = parse_claude_session(&p).unwrap();
    let says: Vec<&str> = rec.claims.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(says, ["Fixed the footer."]);
}

#[test]
fn rows_show_the_check_and_rerun_runs_it_alone() {
    let c = "cd /repo && B=/tmp/x.app && agent-browser-mcp --script -- sh -c 'STAVELL_CHROMIUM=$X node app/tests/proof-card.js' > /tmp/r.log 2>&1; echo exit=$?";
    let m = command_check(c, &[]).unwrap();
    assert_eq!(
        m.rerun.as_deref(),
        Some("cd /repo && B=/tmp/x.app && agent-browser-mcp --script -- sh -c 'STAVELL_CHROMIUM=$X node app/tests/proof-card.js' > /tmp/r.log 2>&1")
    );
    assert_eq!(display_command(&m.shown), "node app/tests/proof-card.js");
    assert_eq!(display_command("STV_SHOTS='/a/Stavell QA' X=1 node t.js"), "node t.js");
    assert_eq!(display_command("cargo clippy --all-targets > /tmp/c.log 2>&1"), "cargo clippy --all-targets");
    assert_eq!(display_command("cargo test 2>&1 | tail -5"), "cargo test | tail -5");
    let two = command_check("cd /repo && cd app/src-tauri && cargo test --quiet > /tmp/t.log 2>&1", &[]).unwrap();
    assert_eq!(two.cds, ["/repo", "app/src-tauri"]);
    assert_eq!(cd_base(&two.cds, std::path::Path::new("/x")).unwrap(), std::path::Path::new("/repo/app/src-tauri"));
    assert_eq!(two.rerun.as_deref(), Some("cd /repo && cd app/src-tauri && cargo test --quiet > /tmp/t.log 2>&1"));
    let loop_body = command_check("for t in a b; do node app/tests/$t.js; done", &[]).unwrap();
    assert_eq!(loop_body.rerun, None);
}

#[test]
fn quoted_variables_with_spaces_do_not_split_the_identity() {
    assert_eq!(check_identity("STV_SHOTS='/Users/h/Movies/Stavell QA/m1' STAVELL_CHROMIUM=$X node app/tests/proof-card.js"), "node app/tests/proof-card.js");
}

#[test]
fn gone_scripts_are_detected() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "app/tests/kept.js", "");
    write(tmp.path(), "Cargo.toml", "[workspace]");
    write(tmp.path(), "crates/cli/tests/kept_rs.rs", "");
    assert!(!script_gone("node app/tests/kept.js", tmp.path()));
    assert!(script_gone("node app/tests/zz-measure.js", tmp.path()));
    assert!(!script_gone("cargo test -p cli --test kept_rs", tmp.path()));
    assert!(script_gone("cargo test -p cli --test zz_probe -- --nocapture", tmp.path()));
    assert!(!script_gone("node app/tests/$t.js", tmp.path()));
    assert!(!script_gone("node app/tests/zz.js", &tmp.path().join("missing")));
}

#[test]
fn wider_runs_cover_narrower_ones() {
    assert!(covers("cargo test --quiet", "cargo test --lib proof"));
    assert!(covers("cargo test --quiet", "cargo test --test proof_card live -- --ignored --nocapture"));
    assert!(covers("cargo clippy --all-targets", "cargo clippy --quiet"));
    assert!(covers("cargo test -p a -p b -p c", "cargo test -p c -p a"));
    assert!(!covers("cargo test -p a", "cargo test -p a -p b"));
    assert!(!covers("cargo test --lib proof", "cargo test --quiet"));
    assert!(!covers("cargo test", "cargo build"));
}

#[test]
fn passing_wide_run_supersedes_older_narrow_unverified_runs() {
    let sess = session(
        vec![
            run("cd /r && cargo test --lib proof 2>&1 | grep -E error", Some(0), "2026-12-04T14:10:00Z"),
            run("cd /r && cargo test --test card 2>&1 | tail", Some(0), "2026-12-04T14:11:00Z"),
            run("cd /other && cargo test --lib x | tail", Some(0), "2026-12-04T14:12:00Z"),
            run("cd /r && cargo test --quiet > /tmp/t.log 2>&1", Some(0), "2026-12-04T14:20:00Z"),
            run("cd /r && cargo test --lib late | tail", Some(0), "2026-12-04T14:30:00Z"),
        ],
        None,
    );
    let e = build(&sess, None, git_info(), Vec::new());
    assert_eq!(e.ran.len(), 1);
    let left: Vec<&str> = e.unverified.iter().filter_map(|u| u.command.as_deref()).collect();
    assert_eq!(left, ["cargo test --lib x | tail", "cargo test --lib late | tail"], "other folder and later runs stay");
}

#[test]
fn script_checks_are_named_by_file() {
    let e = build(&session(vec![run("node app/tests/engine-views.js", Some(0), "2026-12-04T14:10:00Z")], None), None, git_info(), Vec::new());
    assert_eq!(e.ran[0].name, "Tests · engine-views.js");
}

#[test]
fn rerun_keeps_the_assignments_its_variables_need() {
    let r = |c: &str| command_check(c, &[]).and_then(|m| m.rerun);
    // a value from command substitution is kept when the check uses it
    assert_eq!(
        r("B=$(ls -d /tmp/c/*/X.app) && echo $B && /usr/bin/codesign --verify --strict \"$B\"; sleep 1").as_deref(),
        Some("B=$(ls -d /tmp/c/*/X.app) && /usr/bin/codesign --verify --strict \"$B\"")
    );
    // nothing in the command sets $B (it came from an earlier shell): no rerun rather than a broken one
    assert_eq!(r("cd /r && export PATH=\"$HOME/.cargo/bin:$PATH\" && /usr/bin/codesign --verify --strict \"$B\"; sleep 1"), None);
    // a chain: the check uses $APP, which is built from $DIR
    assert_eq!(
        r("DIR=$(mktemp -d) && APP=\"$DIR/X.app\" && ls && codesign --verify --strict \"$APP\"").as_deref(),
        Some("DIR=$(mktemp -d) && APP=\"$DIR/X.app\" && codesign --verify --strict \"$APP\"")
    );
    // single-quoted text is the inner shell's business
    assert!(r("agent-browser-mcp --script -- sh -c 'STAVELL_CHROMIUM=$AGENT_BROWSER_EXECUTABLE node app/tests/a.js'").is_some());
    // HOME and PATH come from the environment
    assert!(r("PATH=$HOME/.cargo/bin:$PATH cargo test --quiet").is_some());
}

#[test]
fn loop_bodies_count_once_per_value() {
    let c = "cd /repo && for t in a b; do node app/tests/$t.js > /tmp/$t.log 2>&1; echo; done";
    let m = command_check(c, &[]).unwrap();
    let each: Vec<(&str, Option<&str>)> = m.each.iter().map(|(s, r)| (s.as_str(), r.as_deref())).collect();
    assert_eq!(
        each,
        [
            ("node app/tests/a.js > /tmp/a.log 2>&1", Some("cd /repo && node app/tests/a.js > /tmp/a.log 2>&1")),
            ("node app/tests/b.js > /tmp/b.log 2>&1", Some("cd /repo && node app/tests/b.js > /tmp/b.log 2>&1")),
        ]
    );
    // a glob or expansion in the list is not expanded
    assert!(command_check("for t in a*; do node app/tests/$t.js; done", &[]).unwrap().each.is_empty());
    let sess = session(
        vec![
            run(c, Some(0), "2026-12-04T14:10:00Z"),
            run("cd /repo && node app/tests/a.js", Some(0), "2026-12-04T14:20:00Z"),
        ],
        None,
    );
    let e = build(&sess, None, git_info(), Vec::new());
    assert_eq!(e.ran.len(), 1, "{:?}", e.ran);
    assert_eq!(e.ran[0].command.as_deref(), Some("node app/tests/a.js"));
    assert_eq!(e.ran[0].runs, 2);
    assert_eq!(e.unverified.len(), 1, "{:?}", e.unverified);
    assert_eq!(e.unverified[0].command.as_deref(), Some("node app/tests/b.js"));
    assert_eq!(e.unverified[0].rerun.as_deref(), Some("cd /repo && node app/tests/b.js > /tmp/b.log 2>&1"));
}

#[test]
fn a_failure_from_an_unset_variable_is_dropped() {
    let sess = session(
        vec![
            run(r#"B=/x/S.app && codesign --verify "$B""#, Some(0), "2026-12-04T14:10:00Z"),
            run(r#"codesign --verify "$B""#, Some(1), "2026-12-04T14:20:00Z"),
            run(r#"codesign --verify "$C""#, Some(1), "2026-12-04T14:21:00Z"),
        ],
        None,
    );
    let e = build(&sess, None, git_info(), Vec::new());
    let ran: Vec<(&str, Option<i64>)> = e.ran.iter().map(|r| (r.command.as_deref().unwrap_or(""), r.exit_code)).collect();
    // `$B` is set by its own runs, so the run without it proves nothing; nothing ever sets `$C`, so it stays
    assert_eq!(ran, [(r#"codesign --verify "$B""#, Some(0)), (r#"codesign --verify "$C""#, Some(1))]);
}

#[test]
fn runs_in_a_gone_folder_count_with_the_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_string_lossy().to_string();
    write(tmp.path(), "app/tests/t.js", "");
    let sess = session(
        vec![
            run("cd /tmp/stv-gone-xyz && node app/tests/t.js | tail", Some(0), "2026-12-04T14:10:00Z"),
            run(&format!("cd {root} && node app/tests/t.js"), Some(0), "2026-12-04T14:20:00Z"),
        ],
        None,
    );
    let mut git = git_info();
    git.repo_root = Some(root.clone());
    let e = awaito_cli::evidence::build_evidence(&root, Some(&sess), None, Some(git), Some(Vec::new()), Some(NOW));
    assert!(e.unverified.is_empty(), "{:?}", e.unverified);
    assert_eq!(e.ran.len(), 1);
    assert_eq!(e.ran[0].runs, 2);
}

#[test]
fn cargo_package_runs_count_across_their_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_string_lossy().to_string();
    write(tmp.path(), "Cargo.toml", "[workspace]\nmembers = [\"crates/cli\"]");
    write(tmp.path(), "crates/cli/Cargo.toml", "[package]\nname = \"cli\"");
    write(tmp.path(), "crates/cli/src/lib.rs", "");
    let sess = session(
        vec![
            run(&format!("cd {root}/crates/cli && cargo build -p cli | grep error"), Some(0), "2026-12-04T14:10:00Z"),
            run(&format!("cd {root} && cargo build -p cli"), Some(0), "2026-12-04T14:20:00Z"),
            // without -p the folder picks the packages, so these stay apart
            run(&format!("cd {root}/crates/cli && cargo test | tail"), Some(0), "2026-12-04T14:21:00Z"),
            run(&format!("cd {root} && cargo test"), Some(0), "2026-12-04T14:22:00Z"),
        ],
        None,
    );
    let mut git = git_info();
    git.repo_root = Some(root.clone());
    let e = awaito_cli::evidence::build_evidence(&root, Some(&sess), None, Some(git), Some(Vec::new()), Some(NOW));
    let ran: Vec<(&str, u32)> = e.ran.iter().map(|r| (r.command.as_deref().unwrap_or(""), r.runs)).collect();
    assert_eq!(ran, [("cargo build -p cli", 2), ("cargo test", 1)], "{:?}", e.unverified);
    let left: Vec<&str> = e.unverified.iter().filter_map(|u| u.command.as_deref()).collect();
    assert_eq!(left, ["cargo test | tail"]);
}
