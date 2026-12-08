//! Port of cli/tests/test_sessions.py plus the HookMerge and SidechainEdits parse checks from
//! test_review_fixes.py.

mod common;

use awaito_sessions::models::{CommandRun, CommandStatus, SessionRecord, status_for_exit};
use awaito_sessions::paths::{AgentFolders, claude_project_slug, normalize_cwd};
use awaito_sessions::sessions::{
    self, FindOptions, SessionHit, codex_output_exit, detect_agent, extract_claims, find_sessions_with,
    merge_session_with_hooks, parse_claude_session, parse_codex_session, parse_hook_log, patch_files,
    read_latest_session, read_latest_session_with, read_session_in, ts_value,
};
use awaito_sessions::time::iso_from_ms;
use common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

// ---------------------------------------------------------------- Claude Code

struct Claude {
    _tmp: tempfile::TempDir,
    rec: SessionRecord,
}

fn claude() -> Claude {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_jsonl(&tmp.path().join("sess-1.jsonl"), &claude_rows());
    let rec = parse_claude_session(&path).unwrap();
    Claude { _tmp: tmp, rec }
}

fn cmd<'a>(rec: &'a SessionRecord, text: &str) -> &'a CommandRun {
    rec.commands.iter().find(|c| c.command == text).unwrap_or_else(|| panic!("no command {text}"))
}

fn base(p: &str) -> &str {
    p.rsplit('/').next().unwrap()
}

#[test]
fn claude_meta() {
    let r = claude().rec;
    assert_eq!((r.agent.as_str(), r.session_id.as_str(), r.cwd.as_deref(), r.branch.as_deref()),
               ("claude", "sess-1", Some(CWD), Some("feat/x")));
    assert_eq!(r.started_at, s("2026-12-01T10:00:00.000Z"));
    assert_eq!(r.updated_at, s("2026-12-01T10:06:30.000Z"));
    assert!(r.raw_event_count > 20);
}

#[test]
fn claude_bash_passed() {
    let r = claude().rec;
    let c = cmd(&r, "npm test");
    assert_eq!((c.exit_code, c.status), (Some(0), CommandStatus::Passed));
    assert_eq!((c.started_at.clone(), c.ended_at.clone()),
               (s("2026-12-01T10:00:01.000Z"), s("2026-12-01T10:00:05.000Z")));
    assert_eq!(c.tool_id, s("t1"));
    assert!(c.output_excerpt.contains("12 passing"));
}

#[test]
fn claude_bash_failed_exit_code() {
    let r = claude().rec;
    let c = cmd(&r, "npm run lint");
    assert_eq!((c.exit_code, c.status), (Some(2), CommandStatus::Failed));
}

#[test]
fn claude_bash_unknown_cases() {
    let r = claude().rec;
    for text in ["grep -r TODO src", "npm run e2e", "rm -rf build", "npm run build"] {
        let c = cmd(&r, text);
        assert_eq!(c.exit_code, None, "{text}");
        assert_eq!(c.status, CommandStatus::Unknown, "{text}");
    }
    assert!(cmd(&r, "grep -r TODO src").output_excerpt.contains("No matches found"));
    assert_eq!(cmd(&r, "npm run build").ended_at, None);
}

#[test]
fn claude_structured_exit_code() {
    let r = claude().rec;
    let c = cmd(&r, "make check");
    assert_eq!((c.exit_code, c.status), (Some(3), CommandStatus::Failed));
}

#[test]
fn claude_sidechain_skipped() {
    assert!(!claude().rec.commands.iter().any(|c| c.command == "echo sidechain"));
}

#[test]
fn claude_edits() {
    let r = claude().rec;
    let mut kinds: Vec<(&str, &str)> = r.edits.iter().map(|e| (base(&e.path), e.kind.as_str())).collect();
    kinds.sort();
    // failed edit of b.js excluded
    assert_eq!(kinds, vec![("a.js", "edit"), ("c.js", "multiedit"), ("n.ipynb", "notebook"), ("new.js", "create")]);
    let a = r.edits.iter().find(|e| e.path.ends_with("a.js")).unwrap();
    assert_eq!(a.timestamp, s("2026-12-01T10:01:01.000Z"));
}

#[test]
fn claude_last_edit_at_ordering() {
    let r = claude().rec;
    assert_eq!(r.last_edit_at, s("2026-12-01T10:03:31.000Z"));
    let stamps: Vec<f64> = r.edits.iter().map(|e| ts_value(e.timestamp.as_deref().unwrap()).unwrap()).collect();
    let mut sorted = stamps.clone();
    sorted.sort_by(f64::total_cmp);
    assert_eq!(stamps, sorted);
}

#[test]
fn claude_todos() {
    let r = claude().rec;
    let got: Vec<(&str, &str)> = r.todos.iter().map(|t| (t.text.as_str(), t.status.as_str())).collect();
    assert_eq!(got, vec![("Fix total", "completed"), ("Add test", "pending")]);
}

#[test]
fn claude_claims() {
    let r = claude().rec;
    let texts: Vec<&str> = r.claims.iter().map(|c| c.text.as_str()).collect();
    assert!(texts.contains(&"Fixed the total."));
    assert!(texts.contains(&"All 12 tests pass."));
    assert!(!texts.iter().any(|t| t.contains("I'll") || t.contains("Should") || t.contains("npm test passes")));
    assert_eq!(r.claims[0].timestamp, s("2026-12-01T10:05:30.000Z"));
}

#[test]
fn claude_unreadable_file_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(parse_claude_session(tmp.path().join("missing.jsonl")).is_err());
}

// ---------------------------------------------------------------- claims

#[test]
fn claims_conservative() {
    let input = [
        ("I ran `pytest` and all 40 tests pass.", Some("t1")),
        ("Let me run the tests now.", Some("t2")),
        ("The build is not verified yet.", Some("t3")),
        ("Ok.", Some("t4")),
        ("I verified the fix in the browser. Did you want a PR?", Some("t5")),
        ("The render has completed three of eight passes.", Some("t6")),
        ("The token is sk-abcdefghijklmnopqrstuv and I checked it.", Some("t7")),
    ];
    let got: Vec<String> = extract_claims(input, 25).into_iter().map(|c| c.text).collect();
    assert_eq!(got[0], "I ran `pytest` and all 40 tests pass.");
    assert!(got.iter().any(|g| g == "I verified the fix in the browser."));
    assert!(!got.iter().any(|g| g.contains("Let me") || g.contains("not verified")
        || (g.contains("passes.") && g.contains("three"))));
    assert!(got.iter().any(|g| g.contains("[redacted]")));
    assert!(!got.iter().any(|g| g.contains("sk-abc")));
}

#[test]
fn claims_dedupe_and_limit() {
    let fixed: Vec<String> = (0..40).map(|i| format!("I fixed bug {i}.")).collect();
    let mut input: Vec<(&str, Option<&str>)> = vec![("Tests pass.", None); 3];
    input.extend(fixed.iter().map(|t| (t.as_str(), None)));
    let got = extract_claims(input, 5);
    assert_eq!(got.len(), 5);
    assert_eq!(got.last().unwrap().text, "I fixed bug 39.");
}

// ---------------------------------------------------------------- Codex

struct Codex {
    _tmp: tempfile::TempDir,
    modern: SessionRecord,
    old: SessionRecord,
}

fn codex() -> Codex {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let modern = parse_codex_session(write_jsonl(&d.join("rollout-2026-12-01T09-42-10-01aa.jsonl"),
                                                 &codex_modern_rows(CWD))).unwrap();
    let old = parse_codex_session(write_jsonl(&d.join("rollout-2025-06-01T10-00-00-0197.jsonl"),
                                              &codex_old_rows(CWD))).unwrap();
    Codex { _tmp: tmp, modern, old }
}

#[test]
fn codex_modern_meta() {
    let r = codex().modern;
    assert_eq!((r.agent.as_str(), r.session_id.as_str(), r.cwd.as_deref(), r.branch.as_deref()),
               ("codex", "01aa-modern", Some(CWD), Some("main")));
}

#[test]
fn codex_modern_commands() {
    let r = codex().modern;
    let got: Vec<(&str, Option<i64>, CommandStatus)> =
        r.commands.iter().map(|c| (c.command.as_str(), c.exit_code, c.status)).collect();
    // sorted by start time; JS wrapper call ignored; -1 is "no exit code"
    assert_eq!(got, vec![("npm test", Some(0), CommandStatus::Passed),
                         ("server --watch", None, CommandStatus::Failed),
                         ("cat missing", Some(1), CommandStatus::Failed)]);
    let c = &r.commands[0];
    assert_eq!(c.started_at, iso_from_ms(1796098332000.0));
    assert_eq!(c.ended_at, iso_from_ms(1796098335000.0));
    assert_eq!(c.tool_id, s("exec-1"));
}

#[test]
fn codex_modern_edits() {
    let r = codex().modern;
    let got: Vec<(String, &str)> = r.edits.iter().map(|e| (e.path.clone(), e.kind.as_str())).collect();
    assert_eq!(got, vec![(format!("{CWD}/checkout.js"), "update")]);
    assert_eq!(r.last_edit_at, iso_from_ms(1796098350000.0));
}

#[test]
fn codex_modern_claims() {
    let r = codex().modern;
    let texts: Vec<&str> = r.claims.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(texts.iter().filter(|t| **t == "Fixed checkout, GOAT.").count(), 1);
    assert!(texts.contains(&"`node checkout.test.js` passes."));
}

#[test]
fn codex_old_commands() {
    let r = codex().old;
    let got = |text: &str| {
        let c = cmd(&r, text);
        (c.exit_code, c.status)
    };
    assert_eq!(got("pytest -q"), (Some(1), CommandStatus::Failed));
    assert_eq!(got("ruff check ."), (Some(0), CommandStatus::Passed));
    assert_eq!(got("npm run build"), (Some(0), CommandStatus::Passed));
    assert_eq!(got("sleep 100"), (None, CommandStatus::Unknown));
    assert_eq!(r.commands.len(), 4);
}

#[test]
fn codex_old_edits() {
    let r = codex().old;
    let mut got: Vec<(String, String)> = r.edits.iter().map(|e| (e.path.clone(), e.kind.clone())).collect();
    got.sort();
    let mut want = vec![(format!("{CWD}/src/app.py"), "update".to_string()),
                        (format!("{CWD}/src/new.py"), "add".to_string()),
                        (format!("{CWD}/README.md"), "update".to_string())];
    want.sort();
    assert_eq!(got, want);
    assert_eq!(r.last_edit_at, s("2025-06-01T10:00:31.000Z"));
}

#[test]
fn codex_old_claims() {
    let r = codex().old;
    let texts: Vec<&str> = r.claims.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(texts, vec!["I fixed the parser and verified it with pytest."]);
}

#[test]
fn codex_patch_files() {
    let got = patch_files("*** Update File: a.py\n*** Move to: b.py\n*** Delete File: c.py");
    let want: Vec<(String, String)> = [("a.py", "update"), ("c.py", "delete"), ("b.py", "move")]
        .iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    assert_eq!(got, want);
}

#[test]
fn codex_output_exit_parsing() {
    assert_eq!(codex_output_exit(&json!("Exit code: 2\nWall time: 1s")).0, Some(2));
    assert_eq!(codex_output_exit(&json!({"output": "x", "metadata": {"exit_code": 0}})).0, Some(0));
    assert_eq!(codex_output_exit(&json!("no code here")).0, None);
}

// ---------------------------------------------------------------- hooks merge

#[test]
fn hook_merge_fills_gaps_only() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut rows = values(vec![
        json!({"ts": "2026-12-01T10:05:09.000Z", "agent": "claude", "event": "PostToolUse", "tool": "Bash",
               "tool_use_id": "t7", "command": "npm run build", "exit_code": 0, "cwd": CWD, "branch": "feat/x",
               "head": "abc"}),
        json!({"ts": "2026-12-01T10:00:08.000Z", "agent": "claude", "event": "PostToolUse", "tool": "Bash",
               "tool_use_id": "t2", "command": "npm run lint", "exit_code": 0}),
        json!({"ts": "2026-12-01T10:07:00.000Z", "agent": "claude", "event": "PostToolUse", "tool": "Write",
               "file_path": format!("{CWD}/late.js")}),
        json!({"ts": "2026-12-01T10:08:00.000Z", "agent": "claude", "event": "Stop"}),
    ]);
    rows.push(Row::Raw("\"garbage\""));
    let hp = write_jsonl(&d.join("claude-sess-1.jsonl"), &rows);
    let hook = parse_hook_log(&hp).unwrap();
    assert_eq!((hook.agent.as_str(), hook.session_id.as_str()), ("claude", "sess-1"));
    assert_eq!(hook.commands.len(), 2);
    let sp = write_jsonl(&d.join("sess-1.jsonl"), &claude_rows());
    let rec = merge_session_with_hooks(parse_claude_session(&sp).unwrap(), Some(&hook));
    let build = cmd(&rec, "npm run build");
    assert_eq!((build.exit_code, build.status, build.ended_at.clone()),
               (Some(0), CommandStatus::Passed, s("2026-12-01T10:05:09.000Z")));
    assert!(build.source.contains("hook"));
    assert_eq!(cmd(&rec, "npm run lint").exit_code, Some(2)); // transcript evidence is never overridden
    assert_eq!(rec.last_edit_at, s("2026-12-01T10:07:00.000Z"));
    assert_eq!(rec.updated_at, s("2026-12-01T10:08:00.000Z"));
}

#[test]
fn hook_merge_none() {
    let r = SessionRecord::new("claude", "s", "p");
    assert_eq!(merge_session_with_hooks(r.clone(), None), r);
}

fn run(command: &str, code: Option<i64>, ts: Option<&str>, tool_id: Option<&str>, head: Option<&str>) -> CommandRun {
    CommandRun {
        command: command.into(),
        exit_code: code,
        status: status_for_exit(code),
        started_at: None,
        ended_at: ts.map(String::from),
        output_excerpt: String::new(),
        source: "test".into(),
        tool_id: tool_id.map(String::from),
        head: head.map(String::from),
    }
}

fn session(commands: Vec<CommandRun>) -> SessionRecord {
    let mut r = SessionRecord::new("claude", "s1", "/tmp/s1.jsonl");
    r.cwd = s("/repo");
    r.branch = s("feat/x");
    r.started_at = s("2026-12-04T13:00:00Z");
    r.updated_at = s("2026-12-04T15:00:00Z");
    r.commands = commands;
    r
}

fn hook_rec(commands: Vec<CommandRun>) -> SessionRecord {
    let mut r = SessionRecord::new("claude", "s1", "/h.jsonl");
    r.commands = commands;
    r
}

#[test]
fn review_running_second_npm_test_does_not_inherit_exit_code() {
    let first = run("npm test", None, Some("2026-12-04T14:00:05Z"), Some("t1"), None);
    let second = run("npm test", None, None, Some("t2"), None); // still running
    let hook = hook_rec(vec![run("npm test", Some(0), Some("2026-12-04T14:00:05Z"), Some("t1"), Some(HEAD))]);
    let merged = merge_session_with_hooks(session(vec![first, second]), Some(&hook));
    assert_eq!((merged.commands[0].exit_code, merged.commands[0].head.as_deref()), (Some(0), Some(HEAD)));
    assert_eq!(merged.commands[1].exit_code, None);
    assert_eq!(merged.commands[1].status, CommandStatus::Unknown);
}

#[test]
fn review_tool_id_matches_only_its_own_record() {
    let c = run("npm test", None, Some("2026-12-04T14:00:05Z"), Some("t9"), None);
    let hook = hook_rec(vec![run("npm test", Some(0), Some("2026-12-04T14:00:05Z"), Some("t1"), None)]);
    let merged = merge_session_with_hooks(session(vec![c]), Some(&hook));
    assert_eq!(merged.commands[0].exit_code, None);
}

#[test]
fn review_text_fallback_needs_both_end_times() {
    let done = run("npm test", None, Some("2026-12-04T14:00:05Z"), None, None);
    let running = run("npm test", None, None, None, None);
    let hook = hook_rec(vec![run("npm test", Some(0), Some("2026-12-04T14:00:06Z"), None, None)]);
    let merged = merge_session_with_hooks(session(vec![running, done]), Some(&hook));
    assert_eq!(merged.commands[0].exit_code, None);
    assert_eq!(merged.commands[1].exit_code, Some(0));
}

#[test]
fn review_text_fallback_skips_hook_record_without_end_time() {
    let c = run("npm test", None, Some("2026-12-04T14:00:05Z"), None, None);
    let hook = hook_rec(vec![run("npm test", Some(0), None, None, None)]);
    let merged = merge_session_with_hooks(session(vec![c]), Some(&hook));
    assert_eq!(merged.commands[0].exit_code, None);
}

#[test]
fn review_hook_log_keeps_tool_id_and_valid_head() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_jsonl(&tmp.path().join("claude-s1.jsonl"), &values(vec![
        json!({"ts": "2026-12-04T14:00:05Z", "event": "PostToolUse", "tool": "Bash", "command": "npm test",
               "exit_code": 0, "tool_use_id": "t1", "head": HEAD}),
        json!({"ts": "2026-12-04T14:01:05Z", "event": "PostToolUse", "tool": "Bash", "command": "npm test",
               "exit_code": 0, "tool_use_id": "", "head": "../../etc"}),
    ]));
    let rec = parse_hook_log(&p).unwrap();
    let got: Vec<(Option<&str>, Option<&str>)> =
        rec.commands.iter().map(|c| (c.tool_id.as_deref(), c.head.as_deref())).collect();
    assert_eq!(got, vec![(Some("t1"), Some(HEAD)), (None, None)]);
}

// ---------------------------------------------------------------- sidechain edits (review fixes)

fn sidechain_rows(side_error: bool) -> Vec<Row> {
    values(vec![
        c_base("2026-12-04T14:00:00.000Z", "user", json!({"message": {"role": "user", "content": "fix it"}})),
        c_tool("2026-12-04T14:00:01.000Z", "t1", "Bash", json!({"command": "npm test"})),
        c_result("2026-12-04T14:00:05.000Z", "t1", "12 passing", false, None),
        c_tool_side("2026-12-04T14:05:00.000Z", "s1", "Edit",
                    json!({"file_path": "/repo/src/a.ts", "old_string": "a", "new_string": "b"})),
        with(c_result("2026-12-04T14:05:01.000Z", "s1", if side_error { "error" } else { "ok" }, side_error, None),
             json!({"isSidechain": true})),
        c_tool_side("2026-12-04T14:06:00.000Z", "s2", "Bash", json!({"command": "npm test"})),
    ])
}

fn parse_rows(rows: &[Row]) -> SessionRecord {
    let tmp = tempfile::tempdir().unwrap();
    parse_claude_session(write_jsonl(&tmp.path().join("sess-1.jsonl"), rows)).unwrap()
}

#[test]
fn review_sidechain_edit_moves_last_edit() {
    let rec = parse_rows(&sidechain_rows(false));
    assert_eq!(rec.last_edit_at, s("2026-12-04T14:05:01.000Z"));
    assert!(rec.edits.iter().any(|e| e.source == "claude:sidechain"));
    let cmds: Vec<&str> = rec.commands.iter().map(|c| c.command.as_str()).collect();
    assert_eq!(cmds, vec!["npm test"]); // sidechain command is not evidence
}

#[test]
fn review_failed_sidechain_edit_is_ignored() {
    let rec = parse_rows(&sidechain_rows(true));
    assert!(!rec.edits.iter().any(|e| e.source == "claude:sidechain"));
    assert_eq!(rec.commands.len(), 1);
}

// ---------------------------------------------------------------- discovery

struct Disc {
    tmp: tempfile::TempDir,
    repo: PathBuf,
    cfg: PathBuf,
    codex: PathBuf,
    c_old: PathBuf,
    c_new: PathBuf,
    x_hit: PathBuf,
}

fn set_mtime(p: &Path, ago_secs: u64) {
    let f = std::fs::File::options().write(true).open(p).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(ago_secs)).unwrap();
}

fn disc() -> Disc {
    let tmp = tempfile::tempdir().unwrap();
    let b = tmp.path().to_path_buf();
    let repo = b.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    let repo_n = normalize_cwd(&repo.to_string_lossy());
    let cfg = b.join("claude");
    let proj = cfg.join("projects").join(claude_project_slug(&repo_n));
    let c_old = write_jsonl(&proj.join("old.jsonl"), &claude_rows());
    let c_new = write_jsonl(&proj.join("new.jsonl"), &claude_rows());
    write_jsonl(&cfg.join("projects").join("-elsewhere").join("x.jsonl"), &claude_rows());
    let codex = b.join("codex").join("sessions");
    let day = codex.join("2026").join("12").join("01");
    let x_hit = write_jsonl(&day.join("rollout-2026-12-01T09-00-00-aaa.jsonl"), &codex_modern_rows(&format!("{repo_n}/sub")));
    write_jsonl(&day.join("rollout-2026-12-01T09-00-01-bbb.jsonl"), &codex_modern_rows("/somewhere/else"));
    set_mtime(&c_old, 300);
    set_mtime(&x_hit, 100);
    set_mtime(&c_new, 10);
    Disc { tmp, repo, cfg, codex, c_old, c_new, x_hit }
}

impl Disc {
    fn find(&self, cwd: &Path, agent: &str, limit: usize) -> Vec<SessionHit> {
        let opts = FindOptions { codex_roots: Some(vec![self.codex.clone()]), claude_config_dirs: Some(vec![self.cfg.clone()]),
                                 codex_scan: 400 };
        find_sessions_with(&cwd.to_string_lossy(), agent, limit, &opts)
    }
}

fn name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

#[test]
fn discovery_newest_first_both_agents() {
    let d = disc();
    let got = d.find(&d.repo, "auto", 10);
    let names: Vec<String> = got.iter().map(|g| name(&g.path)).collect();
    assert_eq!(names, vec!["new.jsonl".to_string(), name(&d.x_hit), "old.jsonl".to_string()]);
    let agents: Vec<&str> = got.iter().map(|g| g.agent.as_str()).collect();
    assert_eq!(agents, vec!["claude", "codex", "claude"]);
    assert_eq!(name(&d.c_old), "old.jsonl");
}

#[test]
fn search_reads_extra_agent_folders() {
    // A Claude Code config folder and a Codex home outside the defaults, as CLAUDE_CONFIG_DIR and CODEX_HOME
    // would name them.
    let d = disc();
    let b = d.tmp.path();
    let repo_n = normalize_cwd(&d.repo.to_string_lossy());
    let extra_cfg = b.join("custom-claude");
    let c_extra = write_jsonl(
        &extra_cfg.join("projects").join(claude_project_slug(&repo_n)).join("extra.jsonl"),
        &claude_rows(),
    );
    let extra_home = b.join("custom-codex");
    let x_extra = write_jsonl(
        &extra_home.join("sessions").join("2026").join("12").join("02").join("rollout-2026-12-02T09-00-00-ccc.jsonl"),
        &codex_modern_rows(&repo_n),
    );
    set_mtime(&c_extra, 5);
    set_mtime(&x_extra, 50);
    let base = AgentFolders { claude: vec![d.cfg.clone()], codex: vec![b.join("codex")] };
    let only_base = find_sessions_with(&repo_n, "auto", 0, &FindOptions::in_folders(&base));
    assert_eq!(only_base.len(), 3);
    let all = AgentFolders {
        claude: vec![d.cfg.clone(), extra_cfg.clone()],
        codex: vec![b.join("codex"), extra_home.clone()],
    };
    let hits = find_sessions_with(&repo_n, "auto", 0, &FindOptions::in_folders(&all));
    let names: Vec<String> = hits.iter().map(|g| name(&g.path)).collect();
    assert_eq!(names, vec!["extra.jsonl".to_string(), "new.jsonl".into(), name(&x_extra), name(&d.x_hit), "old.jsonl".into()]);
    // The latest session comes from the extra Claude Code folder.
    let rec = read_latest_session_with(&repo_n, "auto", None, &FindOptions::in_folders(&all)).unwrap();
    assert_eq!(name(Path::new(&rec.path)), "extra.jsonl");
}

#[test]
fn discovery_subfolder_uses_repo_root() {
    let d = disc();
    assert_eq!(d.find(&d.repo.join("sub"), "claude", 10).len(), 2);
}

#[test]
fn discovery_agent_filter_and_limit() {
    let d = disc();
    let agents: Vec<String> = d.find(&d.repo, "codex", 10).into_iter().map(|g| g.agent).collect();
    assert_eq!(agents, vec!["codex"]);
    assert_eq!(d.find(&d.repo, "auto", 1).len(), 1);
}

#[test]
fn discovery_read_session() {
    let d = disc();
    let hits = d.find(&d.repo, "auto", 1);
    let hooks = d.tmp.path().join("aw");
    let rec = read_session_in(&hits[0].path, &hits[0].agent, Some(&hooks)).unwrap();
    assert_eq!(rec.path, d.c_new.to_string_lossy());
    let rec2 = read_session_in(&d.x_hit, "auto", Some(&hooks)).unwrap();
    assert_eq!(rec2.agent, "codex");
    let err = read_latest_session(&d.repo.to_string_lossy(), "auto",
                                  Some(&d.repo.join("nope.jsonl").to_string_lossy())).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn discovery_read_session_merges_hook_log() {
    let d = disc();
    let hooks = d.tmp.path().join("aw");
    write_jsonl(&sessions::hook_log_path_in(&hooks, "claude", "sess-1"), &values(vec![
        json!({"ts": "2026-12-01T10:05:09.000Z", "event": "PostToolUse", "tool": "Bash", "tool_use_id": "t7",
               "command": "npm run build", "exit_code": 0}),
    ]));
    let rec = read_session_in(&d.c_new, "claude", Some(&hooks)).unwrap();
    assert_eq!(cmd(&rec, "npm run build").exit_code, Some(0));
    let bare = read_session_in(&d.c_new, "claude", None).unwrap();
    assert_eq!(cmd(&bare, "npm run build").exit_code, None);
}

#[test]
fn discovery_detect_agent() {
    let d = disc();
    assert_eq!(detect_agent(&d.c_new), "claude");
    assert_eq!(detect_agent(&d.x_hit), "codex");
}

#[test]
fn hook_log_path_is_sanitised() {
    let p = sessions::hook_log_path_in(Path::new("/x"), "claude", "../../evil");
    assert_eq!(name(&p), "claude-.._.._evil.jsonl");
}

#[test]
fn session_record_json_shape() {
    let r = claude().rec;
    let v: Value = r.to_json();
    assert_eq!(v["agent"], "claude");
    assert!(v["commands"].as_array().unwrap().iter().any(|c| c["status"] == "passed"));
}

/// A linked worktree outside the repo folder (how T3 Code, Conductor and Cursor run agents), laid out the way
/// `git worktree add` writes it. Returns the worktree folder.
fn add_worktree(d: &Disc, name: &str) -> PathBuf {
    let wt = d.tmp.path().join("worktrees").join(name);
    std::fs::create_dir_all(&wt).unwrap();
    let meta = d.repo.join(".git").join("worktrees").join(name);
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::write(meta.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
    std::fs::write(meta.join("commondir"), "../..\n").unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", meta.display())).unwrap();
    wt
}

#[test]
fn discovery_includes_linked_worktrees() {
    let d = disc();
    let wt = add_worktree(&d, "feat-a");
    let wt_n = normalize_cwd(&wt.to_string_lossy());
    let wt_claude = write_jsonl(&d.cfg.join("projects").join(claude_project_slug(&wt_n)).join("wt.jsonl"), &claude_rows());
    let day = d.codex.join("2026").join("12").join("01");
    let wt_codex = write_jsonl(&day.join("rollout-2026-12-01T09-00-02-ccc.jsonl"), &codex_modern_rows(&wt_n));

    let from_repo = d.find(&d.repo, "auto", 10);
    let names: Vec<String> = from_repo.iter().map(|g| name(&g.path)).collect();
    assert!(names.contains(&"wt.jsonl".to_string()), "{names:?}");
    assert!(names.contains(&name(&wt_codex)), "{names:?}");
    assert_eq!(from_repo.len(), 5, "3 repo sessions + 2 worktree sessions: {names:?}");
    let hit = from_repo.iter().find(|g| g.path == wt_claude).unwrap();
    assert_eq!(hit.cwd.as_deref(), Some(wt_n.as_str()), "worktree hits say which checkout they came from");

    // Opened from the worktree, the main checkout's sessions count too: one repo, every checkout.
    assert_eq!(d.find(&wt, "auto", 10).len(), 5);

    // A removed worktree folder is skipped, not an error.
    std::fs::remove_dir_all(&wt).unwrap();
    assert_eq!(d.find(&d.repo, "auto", 10).len(), 3);
}

#[test]
fn repo_checkouts_lists_main_and_worktrees() {
    let d = disc();
    let a = add_worktree(&d, "a");
    let b = add_worktree(&d, "b");
    let got = awaito_sessions::hooks::repo_checkouts(&a.to_string_lossy());
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
    let got: Vec<PathBuf> = got.iter().map(|p| canon(p)).collect();
    assert_eq!(got, vec![canon(&d.repo), canon(&a), canon(&b)]);
    assert!(awaito_sessions::hooks::repo_checkouts(&d.tmp.path().join("nope").to_string_lossy()).is_empty());
}
