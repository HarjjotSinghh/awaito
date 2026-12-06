//! Port of cli/tests/test_hooks.py plus GitHeadTraversal and HookArgv from test_review_fixes.py.
//! Handlers run through their `_in` variants so no test touches the real data folder or env.

use awaito_sessions::hooks::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

struct Env {
    tmp: tempfile::TempDir,
    logdir: PathBuf,
    codex: PathBuf,
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let logdir = tmp.path().join("aw").join("handoff").join("sessions");
    let codex = tmp.path().join("codex").join("sessions");
    Env { tmp, logdir, codex }
}

impl Env {
    fn lines(&self, name: &str) -> Vec<Value> {
        std::fs::read_to_string(self.logdir.join(name)).unwrap().lines()
            .map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn claude(&self, payload: &str) -> i32 {
        handle_claude_hook_in(&self.logdir, payload)
    }

    fn codex(&self, args: &[String], stdin: &str) -> i32 {
        handle_codex_hook_in(&self.logdir, &self.codex, args, stdin)
    }

    fn make_repo(&self) -> PathBuf {
        let repo = self.tmp.path().join("repo");
        let heads = repo.join(".git").join("refs").join("heads");
        std::fs::create_dir_all(heads.join("feat")).unwrap();
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        std::fs::write(heads.join("feat").join("x"), "a".repeat(40) + "\n").unwrap();
        repo
    }
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

// ---------------------------------------------------------------- Claude Code hook

#[test]
fn claude_post_tool_use_bash() {
    let e = env();
    let repo = e.make_repo();
    let payload = json!({"session_id": "abc-123", "transcript_path": "/t.jsonl", "cwd": repo.to_string_lossy(),
        "hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": "toolu_1",
        "tool_input": {"command": "npm test"},
        "tool_response": {"stdout": "ok", "stderr": "", "interrupted": false, "exitCode": 0}});
    assert_eq!(e.claude(&payload.to_string()), 0);
    let evs = e.lines("claude-abc-123.jsonl");
    assert_eq!(evs.len(), 1);
    let ev = &evs[0];
    assert_eq!((&ev["event"], &ev["tool"], &ev["command"], &ev["exit_code"]),
               (&json!("PostToolUse"), &json!("Bash"), &json!("npm test"), &json!(0)));
    assert_eq!((&ev["branch"], &ev["head"]), (&json!("feat/x"), &json!("a".repeat(40))));
    assert_eq!(ev["tool_use_id"], "toolu_1");
    assert!(!ev.to_string().contains("stdout")); // no output stored
}

#[test]
fn claude_edit_and_stop() {
    let e = env();
    e.claude(&json!({"session_id": "s2", "hook_event_name": "PostToolUse", "tool_name": "Edit",
                     "tool_input": {"file_path": "C:\\r\\a.py"}}).to_string());
    e.claude(&json!({"session_id": "s2", "hook_event_name": "Stop"}).to_string());
    let evs = e.lines("claude-s2.jsonl");
    assert_eq!(evs[0]["file_path"], "C:\\r\\a.py");
    assert!(evs[0].get("exit_code").is_none());
    assert_eq!(evs[1]["event"], "Stop");
}

#[test]
fn claude_malformed_never_fails() {
    let e = env();
    for bad in ["", "   ", "{not json", "[1,2]", "null", "\u{0}\u{ff}", &json!({"session_id": 5}).to_string()] {
        assert_eq!(e.claude(bad), 0, "{bad:?}");
    }
    // the log folder is a file: append fails, handler still returns 0
    let blocked = e.tmp.path().join("blocked");
    std::fs::write(&blocked, "x").unwrap();
    assert_eq!(handle_claude_hook_in(&blocked, &json!({"session_id": "x"}).to_string()), 0);
}

#[test]
fn claude_session_id_is_sanitised() {
    let e = env();
    e.claude(&json!({"session_id": "../../evil", "hook_event_name": "Stop"}).to_string());
    assert!(e.logdir.join("claude-.._.._evil.jsonl").is_file());
}

#[test]
fn claude_event_caps_command() {
    let long = "x".repeat(COMMAND_MAX + 50);
    let ev = claude_event(&json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
                                  "tool_input": {"command": long}}));
    assert_eq!(ev["command"].as_str().unwrap().chars().count(), COMMAND_MAX);
}

#[test]
fn git_head_worktree_and_packed() {
    let e = env();
    let gd = e.tmp.path().join("main").join(".git");
    let wtd = gd.join("worktrees").join("wt");
    std::fs::create_dir_all(&wtd).unwrap();
    std::fs::write(gd.join("packed-refs"), format!("# pack-refs\n{} refs/heads/side\n", "b".repeat(40))).unwrap();
    std::fs::write(wtd.join("HEAD"), "ref: refs/heads/side\n").unwrap();
    std::fs::write(wtd.join("commondir"), "../..\n").unwrap();
    let wt = e.tmp.path().join("wt");
    std::fs::create_dir(&wt).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wtd.display())).unwrap();
    assert_eq!(git_head(Some(&wt.to_string_lossy())), (s("side"), Some("b".repeat(40))));
    assert_eq!(git_head(Some(&e.tmp.path().join("nope").to_string_lossy())), (None, None));
    assert_eq!(git_head(None), (None, None));
}

// ---------------------------------------------------------------- git HEAD traversal (review fixes)

struct Repo {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
}

fn repo() -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git").join("refs").join("heads")).unwrap();
    Repo { _tmp: tmp, repo }
}

impl Repo {
    fn head(&self, text: &str) -> Option<String> {
        std::fs::write(self.repo.join(".git").join("HEAD"), text).unwrap();
        git_head(Some(&self.repo.to_string_lossy())).1
    }

    fn main_ref(&self, text: &str) {
        std::fs::write(self.repo.join(".git").join("refs").join("heads").join("main"), text).unwrap();
    }
}

#[test]
fn traversal_dotdot_ref_gives_none() {
    assert_eq!(repo().head("ref: refs/heads/../../../../etc/passwd\n"), None);
}

#[test]
fn traversal_ref_escaping_git_dir_is_not_read() {
    let r = repo();
    std::fs::write(r.repo.join("outside"), "b".repeat(40) + "\n").unwrap();
    assert_eq!(r.head("ref: refs/../../outside\n"), None);
}

#[test]
fn traversal_non_refs_and_bad_sha() {
    let r = repo();
    r.main_ref("not-a-sha\n");
    assert_eq!(r.head("ref: refs/heads/main\n"), None);
    assert_eq!(r.head("ref: /etc/passwd\n"), None);
    assert_eq!(r.head("zzzz\n"), None);
}

#[test]
fn traversal_valid_ref_and_detached_head() {
    let r = repo();
    r.main_ref(&("c".repeat(40) + "\n"));
    assert_eq!(r.head("ref: refs/heads/main\n"), Some("c".repeat(40)));
    assert_eq!(r.head(&("d".repeat(40) + "\n")), Some("d".repeat(40)));
}

// ---------------------------------------------------------------- Codex notify hook

fn arg(v: Value) -> Vec<String> {
    vec![v.to_string()]
}

#[test]
fn codex_notify_argv() {
    let e = env();
    let roll = e.codex.join("2026").join("12").join("01");
    std::fs::create_dir_all(&roll).unwrap();
    let f = roll.join("rollout-2026-12-01T09-00-00-th-1.jsonl");
    std::fs::write(&f, "{}\n").unwrap();
    let payload = json!({"type": "agent-turn-complete", "thread-id": "th-1", "turn-id": "tu-1",
        "cwd": e.tmp.path().to_string_lossy(), "input-messages": ["x"], "last-assistant-message": "done"});
    assert_eq!(e.codex(&arg(payload), ""), 0);
    let ev = &e.lines("codex-th-1.jsonl")[0];
    assert_eq!((&ev["event"], &ev["turn_id"]), (&json!("agent-turn-complete"), &json!("tu-1")));
    assert_eq!(ev["transcript_path"], json!(f.to_string_lossy()));
    assert!(ev.get("last-assistant-message").is_none());
    assert!(!ev.to_string().contains("done"));
}

#[test]
fn codex_notify_stdin_and_malformed() {
    let e = env();
    let stdin = json!({"type": "agent-turn-complete", "thread-id": "th-2"}).to_string();
    assert_eq!(e.codex(&[], &stdin), 0);
    assert_eq!(e.lines("codex-th-2.jsonl")[0]["session_id"], "th-2");
    let cases: [(Vec<String>, &str); 4] =
        [(vec![], ""), (vec!["{bad".into()], ""), (vec!["notjson".into()], "[]"), (vec![], "{x")];
    for (args, stdin) in cases {
        assert_eq!(e.codex(&args, stdin), 0, "{args:?} {stdin:?}");
    }
}

#[test]
fn codex_rollout_lookup() {
    let e = env();
    assert_eq!(find_codex_rollout_in(&e.codex, "th-9", 14), None); // missing root
    let day = e.codex.join("2026").join("12").join("02");
    std::fs::create_dir_all(&day).unwrap();
    let f = day.join("rollout-2026-12-02T01-00-00-th-9.jsonl");
    std::fs::write(&f, "{}\n").unwrap();
    assert_eq!(find_codex_rollout_in(&e.codex, "th-9", 14), Some(f));
    assert_eq!(find_codex_rollout_in(&e.codex, "other", 14), None);
}

// ---------------------------------------------------------------- install

const CMD: &str = "\"C:/Program Files/Python39/python.exe\" -m awaito_cli hook claude";

struct Inst {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    settings: PathBuf,
}

fn inst() -> Inst {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let settings = root.join(".claude").join("settings.local.json");
    Inst { _tmp: tmp, root, settings }
}

impl Inst {
    fn read(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.settings).unwrap()).unwrap()
    }

    fn install(&self) -> std::io::Result<()> {
        install_claude_hook_with(CMD, &self.settings)
    }

    fn write(&self, text: &str) {
        std::fs::create_dir_all(self.settings.parent().unwrap()).unwrap();
        std::fs::write(&self.settings, text).unwrap();
    }
}

fn ours(data: &Value, event: &str) -> usize {
    data["hooks"][event].as_array().unwrap().iter()
        .flat_map(|g| g["hooks"].as_array().unwrap().iter())
        .filter(|h| h["command"].as_str().unwrap().contains("awaito"))
        .count()
}

#[test]
fn install_fresh() {
    let i = inst();
    assert_eq!(claude_settings_path(Some(&i.root), false), i.settings);
    i.install().unwrap();
    let d = i.read();
    assert_eq!(d["hooks"]["PostToolUse"],
               json!([{"matcher": CLAUDE_MATCHER, "hooks": [{"type": "command", "command": CMD}]}]));
    assert_eq!(d["hooks"]["Stop"], json!([{"hooks": [{"type": "command", "command": CMD}]}]));
    assert!(std::fs::read_to_string(&i.settings).unwrap().ends_with("}\n"));
}

#[test]
fn install_preserves_and_is_idempotent() {
    let i = inst();
    let existing = json!({"permissions": {"allow": ["Bash(npm test)"]}, "model": "x",
        "hooks": {"PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "lint.sh"}]}],
                  "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.py"}]}],
                  "Stop": [{"hooks": [{"type": "command", "command": "notify.sh"}]}]}});
    i.write(&existing.to_string());
    i.install().unwrap();
    let first = i.read();
    let first_text = std::fs::read_to_string(&i.settings).unwrap();
    i.install().unwrap();
    let second = i.read();
    assert_eq!(first, second);
    assert_eq!(first_text, std::fs::read_to_string(&i.settings).unwrap());
    assert_eq!(second["permissions"], existing["permissions"]);
    assert_eq!(second["model"], "x");
    assert_eq!(second["hooks"]["PreToolUse"], existing["hooks"]["PreToolUse"]);
    assert!(second["hooks"]["PostToolUse"].as_array().unwrap()
        .contains(&json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "lint.sh"}]})));
    assert!(second["hooks"]["Stop"].as_array().unwrap()
        .contains(&json!({"hooks": [{"type": "command", "command": "notify.sh"}]})));
    assert_eq!(ours(&second, "PostToolUse"), 1);
    assert_eq!(ours(&second, "Stop"), 1);
}

#[test]
fn install_updates_command_and_drops_duplicates() {
    let i = inst();
    let old = "/old/python -m awaito_cli hook claude";
    i.write(&json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": old}]},
                                       {"hooks": [{"type": "command", "command": old}]}]}}).to_string());
    i.install().unwrap();
    assert_eq!(i.read()["hooks"]["Stop"], json!([{"hooks": [{"type": "command", "command": CMD}]}]));
}

#[test]
fn install_invalid_json_untouched() {
    let i = inst();
    i.write("{oops");
    assert_eq!(i.install().unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read_to_string(&i.settings).unwrap(), "{oops");
    i.write("[1]");
    assert_eq!(i.install().unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read_to_string(&i.settings).unwrap(), "[1]");
}

#[test]
fn install_global_path() {
    let p = claude_settings_path(None, true);
    assert_eq!(p.file_name().unwrap(), "settings.json");
    assert!(claude_settings_path(Some(Path::new("/r")), false).ends_with(Path::new(".claude").join("settings.local.json")));
}

#[test]
fn hook_command_forms() {
    assert_eq!(hook_command_with("claude", true, "/ignored"), "awaito hook claude");
    let cmd = hook_command_with("claude", false, "C:\\Program Files\\awaito\\awaito.exe");
    assert_eq!(cmd, "\"C:/Program Files/awaito/awaito.exe\" hook claude");
    assert!(!cmd.contains('\\'));
    assert_eq!(hook_command_with("claude", false, "/usr/local/bin/awaito"), "/usr/local/bin/awaito hook claude");
}

#[test]
fn hook_argv_forms() {
    assert_eq!(hook_argv_with("codex", true, "/x/awaito"), vec!["awaito", "hook", "codex"]);
    let exe = "C:\\Program Files\\awaito\\awaito.exe";
    assert_eq!(hook_argv_with("codex", false, exe), vec![exe, "hook", "codex"]);
    let live = hook_argv("codex");
    assert_eq!(live[1..], ["hook", "codex"]);
}

#[test]
fn quote_forms() {
    assert_eq!(quote("plain"), "plain");
    assert_eq!(quote("has space"), "\"has space\"");
}
