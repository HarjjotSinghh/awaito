//! Fixtures shared by the evidence tests (ports of the helpers in `cli/tests/test_evidence.py`).
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use awaito_card::types::PrInfo;
use awaito_cli::evidence::{ExpectedCheck, GitInfo, HandoffEvidence, build_evidence, detect_expected_checks};
use awaito_sessions::{AgentClaim, CommandRun, SessionRecord, TodoItem, status_for_exit};

pub const HEAD: &str = "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0";
pub const OLD: &str = "0123456789abcdef0123456789abcdef01234567";
pub const NOW: &str = "2026-12-04T15:00:00Z";

pub fn pr_head() -> String {
    format!("ffffeeee{}", "0".repeat(32))
}

pub fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

pub fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

pub fn run(cmd: &str, code: Option<i64>, ts: &str) -> CommandRun {
    run_full(cmd, code, ts, None, None)
}

pub fn run_full(cmd: &str, code: Option<i64>, ts: &str, started: Option<&str>, head: Option<&str>) -> CommandRun {
    CommandRun {
        command: cmd.into(),
        exit_code: code,
        status: status_for_exit(code),
        started_at: started.map(String::from),
        ended_at: Some(ts.into()),
        output_excerpt: String::new(),
        source: "test".into(),
        tool_id: None,
        head: head.map(String::from),
    }
}

pub fn session(commands: Vec<CommandRun>, last_edit: Option<&str>) -> SessionRecord {
    session_full(commands, last_edit, &[], &[])
}

pub fn session_full(
    commands: Vec<CommandRun>,
    last_edit: Option<&str>,
    claims: &[&str],
    todos: &[(&str, &str)],
) -> SessionRecord {
    let mut r = SessionRecord::new("claude", "s1", "/tmp/s1.jsonl");
    r.cwd = s("/repo");
    r.branch = s("feat/x");
    r.started_at = s("2026-12-04T13:00:00Z");
    r.updated_at = s("2026-12-04T15:00:00Z");
    r.commands = commands;
    r.claims = claims.iter().map(|c| AgentClaim { text: c.to_string(), timestamp: None }).collect();
    r.todos = todos.iter().map(|(t, st)| TodoItem { text: t.to_string(), status: st.to_string() }).collect();
    r.last_edit_at = last_edit.map(String::from);
    r
}

pub fn git_info() -> GitInfo {
    GitInfo {
        is_repo: true,
        repo_root: s("/repo"),
        branch: s("feat/x"),
        head_sha: s(HEAD),
        short_sha: s(&HEAD[..7]),
        base_branch: s("main"),
        base_ref: s("origin/main"),
        upstream: s("origin/feat/x"),
        ahead_of_upstream: Some(0),
        changed_files: strings(&["src/a.ts", "src/b.ts"]),
        dirty_files: Vec::new(),
        commit_subjects: strings(&["Add rate limit"]),
        commits_since_base: 1,
        latest_dirty_mtime_iso: None,
        latest_dirty_file: None,
    }
}

pub fn pr() -> PrInfo {
    PrInfo {
        number: 142,
        url: "https://github.com/acme/app/pull/142".into(),
        title: "Rate limiting on /api/orders".into(),
        state: "OPEN".into(),
        is_draft: false,
        head_sha: s(HEAD),
        head_ref: s("feat/x"),
        base_ref: s("main"),
        owner_repo: s("acme/app"),
        requested_reviewers: strings(&["reviewer"]),
        ..Default::default()
    }
}

pub fn write(root: &Path, rel: &str, text: &str) -> PathBuf {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, text).unwrap();
    p
}

/// Expected checks for a temp repo holding only this package.json.
pub fn expected_for(pkg: &serde_json::Value) -> Vec<ExpectedCheck> {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "package.json", &pkg.to_string());
    detect_expected_checks(tmp.path(), None)
}

pub fn build(
    sess: &SessionRecord,
    pr_info: Option<&PrInfo>,
    git: GitInfo,
    expected: Vec<ExpectedCheck>,
) -> HandoffEvidence {
    build_evidence("/repo", Some(sess), pr_info, Some(git), Some(expected), Some(NOW))
}
