//! Fixture builders shared by the integration tests. Shapes copy real Claude Code (2.1.x) and Codex
//! (0.15x) files, with made-up content.
#![allow(dead_code)]

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const CWD: &str = "/Users/dev/repo";
pub const HEAD: &str = "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0";

/// A row is either a JSON value or a raw line (for garbage lines).
pub enum Row {
    J(Value),
    Raw(&'static str),
}

impl From<Value> for Row {
    fn from(v: Value) -> Self {
        Row::J(v)
    }
}

pub fn write_jsonl(path: &Path, rows: &[Row]) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = std::fs::File::create(path).unwrap();
    for r in rows {
        let line = match r {
            Row::J(v) => serde_json::to_string(v).unwrap(),
            Row::Raw(s) => s.to_string(),
        };
        writeln!(f, "{line}").unwrap();
    }
    path.to_path_buf()
}

pub fn values(rows: Vec<Value>) -> Vec<Row> {
    rows.into_iter().map(Row::J).collect()
}

fn merge(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Value::Object(e)) = (base.as_object_mut(), extra) {
        for (k, v) in e {
            b.insert(k, v);
        }
    }
    base
}

pub fn c_base(ts: &str, typ: &str, extra: Value) -> Value {
    let d = json!({"type": typ, "timestamp": ts, "sessionId": "sess-1", "cwd": CWD, "gitBranch": "feat/x",
                   "isSidechain": false, "uuid": format!("u-{ts}")});
    merge(d, extra)
}

pub fn c_tool(ts: &str, tid: &str, name: &str, inp: Value) -> Value {
    c_base(ts, "assistant", json!({"message": {"role": "assistant", "content": [
        {"type": "tool_use", "id": tid, "name": name, "input": inp}]}}))
}

pub fn c_tool_side(ts: &str, tid: &str, name: &str, inp: Value) -> Value {
    merge(c_tool(ts, tid, name, inp), json!({"isSidechain": true}))
}

pub fn c_text(ts: &str, text: &str) -> Value {
    c_base(ts, "assistant", json!({"message": {"role": "assistant", "content": [{"type": "text", "text": text}]}}))
}

pub fn c_result(ts: &str, tid: &str, content: &str, is_error: bool, tur: Option<Value>) -> Value {
    let mut d = c_base(ts, "user", json!({"message": {"role": "user", "content": [
        {"tool_use_id": tid, "type": "tool_result", "content": content, "is_error": is_error}]}}));
    if let Some(t) = tur {
        d.as_object_mut().unwrap().insert("toolUseResult".into(), t);
    }
    d
}

pub fn bash_ok(stdout: &str) -> Value {
    json!({"stdout": stdout, "stderr": "", "interrupted": false, "isImage": false, "noOutputExpected": false})
}

pub fn with(base: Value, extra: Value) -> Value {
    merge(base, extra)
}

pub fn claude_rows() -> Vec<Row> {
    let cwd = CWD;
    let mut rows: Vec<Row> = values(vec![
        c_base("2026-12-01T10:00:00.000Z", "user", json!({"message": {"role": "user", "content": "fix the total"}})),
        // passed: is_error false, finished
        c_tool("2026-12-01T10:00:01.000Z", "t1", "Bash", json!({"command": "npm test", "description": "run tests"})),
        c_result("2026-12-01T10:00:05.000Z", "t1", "12 passing", false, Some(bash_ok("12 passing"))),
        // failed: Claude Code puts "Exit code N" first and sets is_error
        c_tool("2026-12-01T10:00:06.000Z", "t2", "Bash", json!({"command": "npm run lint"})),
        c_result("2026-12-01T10:00:08.000Z", "t2", "Exit code 2\nlint error in a.js", true,
                 Some(json!("Error: Exit code 2\nlint error in a.js"))),
        // unknown: grep with no match
        c_tool("2026-12-01T10:00:09.000Z", "t3", "Bash", json!({"command": "grep -r TODO src"})),
        c_result("2026-12-01T10:00:09.500Z", "t3", "", false,
                 Some(with(bash_ok(""), json!({"returnCodeInterpretation": "No matches found"})))),
        // unknown: moved to background
        c_tool("2026-12-01T10:00:10.000Z", "t4", "Bash", json!({"command": "npm run e2e", "run_in_background": true})),
        c_result("2026-12-01T10:00:10.200Z", "t4", "Command running in background with ID: b1.", false,
                 Some(with(bash_ok(""), json!({"backgroundTaskId": "b1"})))),
        // unknown: denied by the user
        c_tool("2026-12-01T10:00:11.000Z", "t5", "Bash", json!({"command": "rm -rf build"})),
        c_result("2026-12-01T10:00:12.000Z", "t5", "The user doesn't want to proceed with this tool use.", true, None),
        // structured exit code wins
        c_tool("2026-12-01T10:00:13.000Z", "t6", "Bash", json!({"command": "make check"})),
        c_result("2026-12-01T10:00:14.000Z", "t6", "ok", false, Some(with(bash_ok("ok"), json!({"exitCode": 3})))),
        // edits
        c_tool("2026-12-01T10:01:00.000Z", "e1", "Edit",
               json!({"file_path": format!("{cwd}/a.js"), "old_string": "a", "new_string": "b"})),
        c_result("2026-12-01T10:01:01.000Z", "e1", "The file has been updated successfully.", false,
                 Some(json!({"filePath": format!("{cwd}/a.js")}))),
        c_tool("2026-12-01T10:02:00.000Z", "e2", "Write", json!({"file_path": format!("{cwd}/new.js"), "content": "x"})),
        c_result("2026-12-01T10:02:01.000Z", "e2", "File created successfully", false,
                 Some(json!({"type": "create", "filePath": format!("{cwd}/new.js")}))),
        c_tool("2026-12-01T10:02:30.000Z", "e3", "Edit", json!({"file_path": format!("{cwd}/b.js")})),
        c_result("2026-12-01T10:02:31.000Z", "e3", "<tool_use_error>String not found</tool_use_error>", true, None),
        c_tool("2026-12-01T10:03:00.000Z", "e4", "MultiEdit", json!({"file_path": format!("{cwd}/c.js"), "edits": []})),
        c_result("2026-12-01T10:03:01.000Z", "e4", "Applied 2 edits", false,
                 Some(json!({"filePath": format!("{cwd}/c.js")}))),
        c_tool("2026-12-01T10:03:30.000Z", "e5", "NotebookEdit", json!({"notebook_path": format!("{cwd}/n.ipynb")})),
        c_result("2026-12-01T10:03:31.000Z", "e5", "Updated cell", false, None),
        // todos: last TodoWrite wins
        c_tool("2026-12-01T10:04:00.000Z", "td1", "TodoWrite", json!({"todos": [
            {"content": "Fix total", "status": "in_progress", "activeForm": "Fixing"}]})),
        c_tool("2026-12-01T10:04:10.000Z", "td2", "TodoWrite", json!({"todos": [
            {"content": "Fix total", "status": "completed", "activeForm": "Fixing"},
            {"content": "Add test", "status": "pending", "activeForm": "Adding"}]})),
        // still running at the end of the file
        c_tool("2026-12-01T10:05:00.000Z", "t7", "Bash", json!({"command": "npm run build"})),
        // claims
        c_text("2026-12-01T10:05:30.000Z", "Fixed the total. I'll run the e2e suite next. All 12 tests pass. \
Should I push?\n\n```\nnpm test passes\n```"),
        // subagent turn: ignored
        c_tool_side("2026-12-01T10:06:00.000Z", "s1", "Bash", json!({"command": "echo sidechain"})),
    ]);
    rows.push(Row::Raw("{not json"));
    rows.push(Row::J(c_base("2026-12-01T10:06:30.000Z", "attachment",
                            json!({"attachment": {"stdout": "", "exitCode": 0}}))));
    rows
}

pub fn x(ts: &str, typ: &str, payload: Value) -> Value {
    json!({"timestamp": ts, "type": typ, "payload": payload})
}

pub fn codex_modern_rows(cwd: &str) -> Vec<Row> {
    values(vec![
        x("2026-12-01T04:12:10.891Z", "session_meta", json!({"id": "01aa-modern", "timestamp": "2026-12-01T04:12:10.000Z",
                                                             "cwd": cwd, "git": {"branch": "main", "commit_hash": "ab"}})),
        x("2026-12-01T04:12:11.000Z", "turn_context", json!({"cwd": cwd, "model": "m"})),
        x("2026-12-01T04:12:12.000Z", "response_item", json!({"type": "custom_tool_call", "name": "exec", "call_id": "js1",
                                                              "input": "tools.exec_command({cmd:'npm test'})"})),
        x("2026-12-01T04:12:15.000Z", "event_msg", json!({
            "type": "item_completed", "thread_id": "01aa-modern", "started_at_ms": 1796098332000_i64,
            "completed_at_ms": 1796098335000_i64,
            "item": {"type": "CommandExecution", "id": "exec-1", "command": ["/bin/zsh", "-lc", "npm test"],
                     "cwd": format!("file://{cwd}"), "status": "completed", "exit_code": 0, "aggregated_output": "ok 3"}})),
        x("2026-12-01T04:12:20.000Z", "event_msg", json!({
            "type": "item_completed", "started_at_ms": 1796098338000_i64, "completed_at_ms": 1796098340000_i64,
            "item": {"type": "CommandExecution", "id": "exec-2", "command": ["/bin/zsh", "-lc", "cat missing"],
                     "status": "failed", "exit_code": 1, "aggregated_output": "No such file"}})),
        x("2026-12-01T04:12:21.000Z", "event_msg", json!({
            "type": "item_completed", "started_at_ms": 1796098336000_i64, "completed_at_ms": 1796098341000_i64,
            "item": {"type": "CommandExecution", "id": "exec-3", "command": ["/bin/zsh", "-lc", "server --watch"],
                     "status": "failed", "exit_code": -1, "aggregated_output": ""}})),
        x("2026-12-01T04:12:30.000Z", "event_msg", json!({
            "type": "item_completed", "completed_at_ms": 1796098350000_i64,
            "item": {"type": "FileChange", "id": "exec-4", "status": "completed",
                     "changes": {format!("{cwd}/checkout.js"): {"type": "update", "unified_diff": "@@"}}}})),
        x("2026-12-01T04:12:31.000Z", "event_msg", json!({
            "type": "item_completed", "completed_at_ms": 1796098351000_i64,
            "item": {"type": "FileChange", "id": "exec-5", "status": "failed",
                     "changes": {format!("{cwd}/bad.js"): {"type": "update"}}}})),
        x("2026-12-01T04:12:40.000Z", "response_item", json!({"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": "Fixed checkout, GOAT."}]})),
        x("2026-12-01T04:12:41.000Z", "event_msg", json!({"type": "item_completed", "item": {
            "type": "AgentMessage", "content": [{"type": "Text", "text": "Fixed checkout, GOAT."}]}})),
        x("2026-12-01T04:12:42.000Z", "event_msg", json!({"type": "task_complete", "last_agent_message":
                                                          "`node checkout.test.js` passes.", "completed_at": 1796098362_i64})),
    ])
}

pub fn codex_old_rows(cwd: &str) -> Vec<Row> {
    let patch = "*** Begin Patch\n*** Update File: src/app.py\n@@\n-a\n+b\n*** Add File: src/new.py\n+x\n*** End Patch";
    let s = |v: Value| serde_json::to_string(&v).unwrap();
    values(vec![
        x("2025-06-01T10:00:00.000Z", "session_meta", json!({"id": "0197-old", "cwd": cwd, "git": {"branch": "dev"}})),
        x("2025-06-01T10:00:01.000Z", "response_item", json!({"type": "function_call", "name": "shell", "call_id": "c1",
            "arguments": s(json!({"command": ["bash", "-lc", "pytest -q"], "workdir": cwd}))})),
        x("2025-06-01T10:00:05.000Z", "response_item", json!({"type": "function_call_output", "call_id": "c1",
            "output": s(json!({"output": "3 failed", "metadata": {"exit_code": 1}}))})),
        x("2025-06-01T10:00:06.000Z", "response_item", json!({"type": "function_call", "name": "exec_command",
            "call_id": "c2", "arguments": s(json!({"cmd": "ruff check ."}))})),
        x("2025-06-01T10:00:07.000Z", "response_item", json!({"type": "function_call_output", "call_id": "c2",
            "output": "Chunk ID: 1\nWall time: 0.4s\nProcess exited with code 0\nOutput:\nAll checks passed!"})),
        x("2025-06-01T10:00:08.000Z", "event_msg", json!({"type": "exec_command_begin", "call_id": "c3",
            "command": ["bash", "-lc", "npm run build"]})),
        x("2025-06-01T10:00:12.000Z", "event_msg", json!({"type": "exec_command_end", "call_id": "c3", "exit_code": 0,
            "stdout": "built", "stderr": ""})),
        x("2025-06-01T10:00:13.000Z", "response_item", json!({"type": "function_call", "name": "shell", "call_id": "c4",
            "arguments": s(json!({"command": ["sleep", "100"]}))})),
        x("2025-06-01T10:00:20.000Z", "response_item", json!({"type": "custom_tool_call", "name": "apply_patch",
            "call_id": "p1", "input": patch})),
        x("2025-06-01T10:00:21.000Z", "response_item", json!({"type": "custom_tool_call_output", "call_id": "p1",
            "output": s(json!({"output": "Success. Updated the following files:\nM src/app.py\nA src/new.py",
                               "metadata": {"exit_code": 0}}))})),
        x("2025-06-01T10:00:30.000Z", "event_msg", json!({"type": "patch_apply_begin", "call_id": "p2",
            "changes": {format!("{cwd}/README.md"): {"update": {"unified_diff": ""}}}})),
        x("2025-06-01T10:00:31.000Z", "event_msg", json!({"type": "patch_apply_end", "call_id": "p2", "success": true})),
        x("2025-06-01T10:00:32.000Z", "event_msg", json!({"type": "patch_apply_begin", "call_id": "p3",
            "changes": {format!("{cwd}/fail.md"): {"add": {}}}})),
        x("2025-06-01T10:00:33.000Z", "event_msg", json!({"type": "patch_apply_end", "call_id": "p3", "success": false})),
        x("2025-06-01T10:00:40.000Z", "event_msg", json!({"type": "agent_message",
            "message": "I fixed the parser and verified it with pytest."})),
    ])
}
