//! Integration tests that run the compiled `awaito` binary.
//!
//! Every run points HOME, USERPROFILE, CLAUDE_CONFIG_DIR, CODEX_HOME and AWAITO_HOME at a temp folder,
//! so nothing touches the real machine's agent settings or captured sessions.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

struct Env {
    home: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Self { home: tempfile::tempdir().unwrap() }
    }

    fn awaito_home(&self) -> PathBuf {
        self.home.path().join("awaito-data")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_awaito"));
        let h = self.home.path();
        c.args(args)
            .env("HOME", h)
            .env("USERPROFILE", h)
            .env("CLAUDE_CONFIG_DIR", h.join(".claude"))
            .env("CODEX_HOME", h.join(".codex"))
            .env("AWAITO_HOME", self.awaito_home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self.cmd(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn git_available() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A git repo on `feat/x` with one commit past `main` and an npm test script.
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    git(d, &["config", "commit.gpgsign", "false"]);
    std::fs::write(d.join("package.json"), json!({"scripts": {"test": "vitest run"}}).to_string()).unwrap();
    git(d, &["add", "."]);
    git(d, &["commit", "-q", "-m", "init"]);
    git(d, &["checkout", "-q", "-b", "feat/x"]);
    std::fs::write(d.join("a.ts"), "export const a = 1;\n").unwrap();
    git(d, &["add", "."]);
    git(d, &["commit", "-q", "-m", "Add a"]);
    tmp
}

fn row(ts: &str, typ: &str, cwd: &str, extra: Value) -> Value {
    let mut d = json!({"type": typ, "timestamp": ts, "sessionId": "sess-1", "cwd": cwd, "gitBranch": "feat/x",
                       "isSidechain": false, "uuid": format!("u-{ts}")});
    if let (Value::Object(m), Value::Object(e)) = (&mut d, extra) {
        m.extend(e);
    }
    d
}

/// A small Claude Code session log: a prompt, an edit, then `npm test` passing.
fn claude_session(dir: &Path, cwd: &str) -> PathBuf {
    let tool = |ts: &str, id: &str, name: &str, input: Value| {
        row(ts, "assistant", cwd, json!({"message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": name, "input": input}]}}))
    };
    let result = |ts: &str, id: &str, content: &str| {
        row(ts, "user", cwd, json!({"message": {"role": "user", "content": [
            {"tool_use_id": id, "type": "tool_result", "content": content, "is_error": false}]}}))
    };
    let rows = [
        row("2026-12-04T14:00:00.000Z", "user", cwd, json!({"message": {"role": "user", "content": "add a"}})),
        tool("2026-12-04T14:01:00.000Z", "e1", "Edit", json!({"file_path": format!("{cwd}/a.ts"), "old_string": "0", "new_string": "1"})),
        result("2026-12-04T14:01:01.000Z", "e1", "ok"),
        tool("2026-12-04T14:02:00.000Z", "t1", "Bash", json!({"command": "npm test"})),
        result("2026-12-04T14:02:05.000Z", "t1", "12 passing"),
        row("2026-12-04T14:03:00.000Z", "assistant", cwd, json!({"message": {"role": "assistant", "content": [
            {"type": "text", "text": "Added a. All tests pass."}]}})),
    ];
    let p = dir.join("sess-1.jsonl");
    let text: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
    std::fs::write(&p, text.join("\n") + "\n").unwrap();
    p
}

const SHA: &str = "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0";
const NEW: &str = "f0e1d2c3b4a5f6e7d8c9b0a1f2e3d4c5b6a7f8e9";

fn card_body() -> String {
    format!(
        "<!-- awaito:handoff-card v=1 sha={SHA} posted_at=2026-12-04T15:00:00Z -->\n\
         ### Awaito handoff card\n\
         <!-- awaito:banner:start -->\n> **Proof is for commit `a1b2c3d`**, drafted 4 Dec 15:00 UTC.\n\
         <!-- awaito:banner:end -->\n\n**State:** In review\n\n\
         **Evidence age:** <!-- awaito:age:start -->Fresh (matches HEAD a1b2c3d)<!-- awaito:age:end -->\n"
    )
}

// ---------------------------------------------------------------- top level

#[test]
fn version_flag() {
    let o = Env::new().run(&["--version"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o).trim(), "awaito 0.1.0");
}

#[test]
fn help_lists_commands() {
    let o = Env::new().run(&["--help"]);
    assert_eq!(o.status.code(), Some(0));
    let out = stdout(&o);
    for c in ["card", "hook", "init", "inspect", "stale-check"] {
        assert!(out.contains(c), "{c}");
    }
}

#[test]
fn no_command_and_unknown_command_exit_2() {
    let env = Env::new();
    assert_eq!(env.run(&[]).status.code(), Some(2));
    let o = env.run(&["frobnicate"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("awaito: error:"));
}

#[test]
fn bad_agent_choice_exits_2() {
    let o = Env::new().run(&["inspect", "--agent", "cursor"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("invalid choice"), "{}", stderr(&o));
}

// ---------------------------------------------------------------- init

#[test]
fn init_writes_hook_and_workflow() {
    if !git_available() {
        return;
    }
    let env = Env::new();
    let r = repo();
    let cwd = r.path().to_string_lossy().into_owned();
    let o = env.run(&["init", "--cwd", &cwd]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("Claude Code hook: installed in"), "{out}");
    assert!(out.contains("GitHub Action: wrote"), "{out}");
    assert!(out.contains("notify = [\""), "{out}");
    let settings = r.path().join(".claude").join("settings.local.json");
    let text = std::fs::read_to_string(&settings).unwrap();
    assert!(text.contains("hook claude"), "{text}");
    assert!(r.path().join(".github").join("workflows").join("awaito-stale.yml").is_file());

    // A second run keeps the workflow and reports it as up to date.
    let again = stdout(&env.run(&["init", "--cwd", &cwd]));
    assert!(again.contains("is already up to date"), "{again}");
}

#[test]
fn init_no_hook_no_workflow() {
    if !git_available() {
        return;
    }
    let env = Env::new();
    let r = repo();
    let o = env.run(&["init", "--cwd", &r.path().to_string_lossy(), "--no-hook", "--no-workflow"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(!r.path().join(".claude").exists());
    assert!(!r.path().join(".github").exists());
}

// ---------------------------------------------------------------- inspect

#[test]
fn inspect_session_file() {
    let env = Env::new();
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let sess = claude_session(tmp.path(), &cwd);
    let o = env.run(&["inspect", "--cwd", &cwd, "--session", &sess.to_string_lossy()]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(stdout(&o).contains("npm test"), "{}", stdout(&o));

    let j = env.run(&["inspect", "--cwd", &cwd, "--session", &sess.to_string_lossy(), "--json"]);
    assert_eq!(j.status.code(), Some(0));
    let v: Value = serde_json::from_str(&stdout(&j)).unwrap();
    assert_eq!(v["agent"], "claude");
    assert_eq!(v["commands"][0]["command"], "npm test");
    assert_eq!(v["commands"][0]["exit_code"], 0);
}

#[test]
fn inspect_missing_session_fails() {
    let env = Env::new();
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("nope.jsonl");
    let o = env.run(&["inspect", "--cwd", &tmp.path().to_string_lossy(), "--session", &missing.to_string_lossy()]);
    assert_ne!(o.status.code(), Some(0));
    assert!(stderr(&o).starts_with("awaito: "), "{}", stderr(&o));
}

// ---------------------------------------------------------------- card

#[test]
fn card_dry_run_from_session() {
    if !git_available() {
        return;
    }
    let env = Env::new();
    let r = repo();
    let cwd = r.path().to_string_lossy().into_owned();
    let logs = tempfile::tempdir().unwrap();
    let sess = claude_session(logs.path(), &cwd);
    let o = env.run(&["card", "--dry-run", "--cwd", &cwd, "--session", &sess.to_string_lossy()]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("<!-- awaito:handoff-card v=1 sha="), "{out}");
    assert!(out.contains("Awaito handoff card"), "{out}");
    assert!(out.contains("npm test"), "{out}");
    assert!(out.contains("feat/x"), "{out}");
    assert!(!out.contains('\u{2014}') && !out.contains('\u{2013}'), "card has an em or en dash");

    let j = env.run(&["card", "--json", "--cwd", &cwd, "--session", &sess.to_string_lossy()]);
    assert_eq!(j.status.code(), Some(0), "{}", stderr(&j));
    let v: Value = serde_json::from_str(&stdout(&j)).unwrap();
    assert!(v.is_object());
    assert!(stdout(&j).contains("\"branch\": \"feat/x\""));
}

#[test]
fn card_output_file_is_not_posted() {
    if !git_available() {
        return;
    }
    let env = Env::new();
    let r = repo();
    let cwd = r.path().to_string_lossy().into_owned();
    let logs = tempfile::tempdir().unwrap();
    let sess = claude_session(logs.path(), &cwd);
    let target = logs.path().join("card.md");
    let o = env.run(&["card", "--cwd", &cwd, "--session", &sess.to_string_lossy(), "--output", &target.to_string_lossy()]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(stdout(&o).contains("(not posted)"));
    assert!(std::fs::read_to_string(&target).unwrap().contains("awaito:handoff-card"));
}

// ---------------------------------------------------------------- stale-check

#[test]
fn stale_check_marks_new_commits() {
    let env = Env::new();
    let tmp = tempfile::tempdir().unwrap();
    let body = tmp.path().join("body.md");
    std::fs::write(&body, card_body()).unwrap();
    let b = body.to_string_lossy().into_owned();
    let o = env.run(&["stale-check", "--body-file", &b, "--head-sha", NEW, "--commits", "2"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("Stale: 2 new commits"), "{out}");
    assert!(out.starts_with(&format!("<!-- awaito:handoff-card v=1 sha={SHA} ")));

    // Same commit: unchanged, with a note on stderr.
    let same = env.run(&["stale-check", "--body-file", &b, "--head-sha", SHA]);
    assert_eq!(same.status.code(), Some(0));
    assert!(stderr(&same).contains("card unchanged"));

    // In place.
    let ip = env.run(&["stale-check", "--body-file", &b, "--head-sha", NEW, "--in-place"]);
    assert_eq!(ip.status.code(), Some(0));
    assert!(stdout(&ip).starts_with("Marked stale: "));
    assert!(std::fs::read_to_string(&body).unwrap().contains("Stale"));
}

#[test]
fn stale_check_errors() {
    let env = Env::new();
    let o = env.run(&["stale-check"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("the following arguments are required: --body-file, --head-sha"));

    let tmp = tempfile::tempdir().unwrap();
    let body = tmp.path().join("plain.md");
    std::fs::write(&body, "no marker here\n").unwrap();
    let b = body.to_string_lossy().into_owned();
    let o = env.run(&["stale-check", "--body-file", &b, "--head-sha", NEW]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("has no Awaito card marker"));

    let o = env.run(&["stale-check", "--body-file", &b, "--head-sha", NEW, "--commits", "two"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("invalid int value: 'two'"));
}

// ---------------------------------------------------------------- hook

#[test]
fn hook_claude_appends_event() {
    let env = Env::new();
    let tmp = tempfile::tempdir().unwrap();
    let payload = json!({"session_id": "abc123", "hook_event_name": "Stop", "cwd": tmp.path().to_string_lossy(),
                         "transcript_path": "/x/abc123.jsonl"});
    let o = env.run_stdin(&["hook", "claude"], &payload.to_string());
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let f = env.awaito_home().join("handoff").join("sessions").join("claude-abc123.jsonl");
    let text = std::fs::read_to_string(&f).unwrap();
    let rec: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!((rec["agent"].as_str(), rec["event"].as_str()), (Some("claude"), Some("Stop")));
    assert_eq!(rec["transcript_path"], "/x/abc123.jsonl");
}

#[test]
fn hook_claude_never_fails_on_bad_input() {
    let env = Env::new();
    assert_eq!(env.run_stdin(&["hook", "claude"], "not json").status.code(), Some(0));
    assert_eq!(env.run_stdin(&["hook", "claude"], "[1, 2]").status.code(), Some(0));
    assert_eq!(env.run(&["hook", "claude"]).status.code(), Some(0));
}

#[test]
fn hook_codex_and_help() {
    let env = Env::new();
    let payload = json!({"type": "agent-turn-complete", "thread-id": "t-1", "cwd": "/repo"});
    assert_eq!(env.run(&["hook", "codex", &payload.to_string()]).status.code(), Some(0));
    let h = env.run(&["hook"]);
    assert_eq!(h.status.code(), Some(0));
    assert!(stdout(&h).contains("usage: awaito hook"));
    assert_eq!(env.run(&["hook", "nope"]).status.code(), Some(2));
}

#[test]
fn hook_install_local() {
    if !git_available() {
        return;
    }
    let env = Env::new();
    let r = repo();
    let o = env.run(&["hook", "install", "--cwd", &r.path().to_string_lossy()]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(stdout(&o).contains("Claude Code hook installed in"));
    assert!(r.path().join(".claude").join("settings.local.json").is_file());
}
