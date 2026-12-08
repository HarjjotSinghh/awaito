//! Capture hooks: Claude Code `PostToolUse`/`Stop` and Codex `notify` append one compact JSONL line per
//! event to `<awaito data>/handoff/sessions/<agent>-<session id>.jsonl`. Port of `cli/awaito_cli/hooks.py`.
//!
//! A hook must never break the agent: every handler swallows its own errors and returns 0. Nothing here
//! stores command output, diffs or file contents; only the command line, file path, exit code, cwd,
//! branch and head sha.

use crate::paths::{atomic_write_text, claude_config_dir, codex_sessions_dir, hook_sessions_dir, resolve_lenient};
use crate::pyjson::{NULL, get, head_chars, or, or_chain, truthy};
use crate::time::now_iso;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Tools the Claude Code `PostToolUse` hook listens to.
pub const CLAUDE_MATCHER: &str = "Bash|Edit|Write|MultiEdit|NotebookEdit";
/// Identifies Awaito's own entry in settings.json (together with "awaito").
pub const MARKER: &str = "hook claude";
/// Longest command line kept per event (characters).
pub const COMMAND_MAX: usize = 2000;

static UNSAFE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_.-]").expect("valid"));
static SHA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{40,64}$").expect("valid"));
static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^refs/[A-Za-z0-9._/-]+$").expect("valid"));
static EXIT_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:Error:\s*)?Exit code[:\s]+(-?\d+)").expect("valid"));
static PLAIN_ARG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_./:=+-]+$").expect("valid"));

fn safe_id(v: &Value) -> String {
    let s = v.as_str().filter(|s| !s.is_empty()).unwrap_or("unknown");
    let r = UNSAFE_ID.replace_all(s, "_");
    head_chars(&r, 128).to_string()
}

fn append(path: &Path, obj: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(obj).map_err(io::Error::other)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line.as_bytes())
}

// ---------------------------------------------------------------- fast git reads (no subprocess)

fn read_trimmed(p: &Path) -> io::Result<String> {
    let bytes = std::fs::read(p)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

/// (git dir, common dir) for the repo holding `start`; handles worktrees (`.git` file with `gitdir:`).
fn git_dir(start: &str) -> Option<(PathBuf, PathBuf)> {
    let p = resolve_lenient(Path::new(start));
    for d in p.ancestors() {
        let g = d.join(".git");
        if g.is_dir() {
            return Some((g.clone(), g));
        }
        if g.is_file() {
            let text = read_trimmed(&g).ok()?;
            if let Some(rest) = text.strip_prefix("gitdir:") {
                let mut gd = PathBuf::from(rest.trim());
                if !gd.is_absolute() {
                    gd = resolve_lenient(&d.join(gd));
                }
                let mut common = gd.clone();
                let cf = gd.join("commondir");
                if cf.is_file() {
                    let c = PathBuf::from(read_trimmed(&cf).ok()?);
                    common = if c.is_absolute() { c } else { resolve_lenient(&gd.join(c)) };
                }
                return Some((gd, common));
            }
        }
    }
    None
}

/// The common git dir of the repo that holds `start` (the `.git` folder of the main checkout, shared by its
/// linked worktrees), read without running git. None when `start` is not in a repo.
pub fn common_git_dir(start: &str) -> Option<PathBuf> {
    git_dir(start).map(|(_, common)| resolve_lenient(&common))
}

/// Every checkout of the repo that holds `start`: the main checkout and each linked worktree (`git worktree
/// add`, which T3 Code, Conductor and Cursor use), read from `<common git dir>/worktrees/*/gitdir` without
/// running git. Only folders that still exist are returned, main checkout first. Empty when `start` is not in
/// a repo.
pub fn repo_checkouts(start: &str) -> Vec<PathBuf> {
    let Some((_, common)) = git_dir(start) else { return Vec::new() };
    let common = resolve_lenient(&common);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        let p = resolve_lenient(&p);
        if p.is_dir() && !out.contains(&p) {
            out.push(p);
        }
    };
    if common.file_name().is_some_and(|n| n == ".git")
        && let Some(main) = common.parent()
    {
        add(main.to_path_buf());
    }
    if let Ok(rd) = std::fs::read_dir(common.join("worktrees")) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for e in entries {
            let Ok(text) = read_trimmed(&e.join("gitdir")) else { continue };
            let dotgit = PathBuf::from(text);
            let dotgit = if dotgit.is_absolute() { dotgit } else { e.join(dotgit) };
            if let Some(wt) = dotgit.parent() {
                add(wt.to_path_buf());
            }
        }
    }
    out
}

/// A symbolic ref Awaito will follow: `refs/...` of safe characters, no `.`/`..` or empty path parts.
fn valid_ref(r: &str) -> bool {
    REF.is_match(r) && r.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn inside(child: &Path, parent: &Path) -> bool {
    resolve_lenient(child).starts_with(resolve_lenient(parent))
}

fn sha_or_none(s: &str) -> Option<String> {
    SHA.is_match(s).then(|| s.to_string())
}

/// (branch, head sha) read straight from .git files; (None, None) when not a repo or unreadable.
///
/// The HEAD file is untrusted input: a symbolic ref must look like `refs/<safe chars>` with no `..` part
/// and resolve inside the git dir, and a sha must be 40 to 64 hex digits. Anything else gives no sha.
pub fn git_head(cwd: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(cwd) = cwd.filter(|c| !c.is_empty()) else { return (None, None) };
    let Some((gd, common)) = git_dir(cwd) else { return (None, None) };
    let Ok(head) = read_trimmed(&gd.join("HEAD")) else { return (None, None) };
    let Some(rest) = head.strip_prefix("ref:") else { return (None, sha_or_none(&head)) };
    let r = rest.trim();
    if !valid_ref(r) {
        return (None, None);
    }
    let branch = Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string());
    for base in [&gd, &common] {
        let rf = base.join(r);
        if rf.is_file() && inside(&rf, base)
            && let Ok(sha) = read_trimmed(&rf) {
                return (branch, sha_or_none(&sha));
            }
    }
    for base in [&common, &gd] {
        let Ok(bytes) = std::fs::read(base.join("packed-refs")) else { continue };
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Some((sha, name)) = line.trim().split_once(' ')
                && name == r {
                    return (branch, sha_or_none(sha));
                }
        }
    }
    (branch, None)
}

// ---------------------------------------------------------------- Claude Code

fn exit_from_response(resp: &Value) -> Option<i64> {
    match resp {
        Value::Object(_) => ["exitCode", "exit_code", "returnCode", "return_code", "code"]
            .iter()
            .find_map(|k| get(resp, k).as_i64()),
        Value::String(s) => EXIT_LINE.captures(s).and_then(|c| c[1].parse().ok()),
        _ => None,
    }
}

/// The compact record for one Claude Code hook payload.
pub fn claude_event(data: &Value) -> Value {
    let ev = or_chain(&[get(data, "hook_event_name"), get(data, "hookEventName")]);
    let ev = if truthy(ev) { ev.clone() } else { Value::from("unknown") };
    let cwd = get(data, "cwd").as_str();
    let (branch, head) = git_head(cwd);
    let mut rec = Map::new();
    rec.insert("ts".into(), Value::from(now_iso()));
    rec.insert("agent".into(), Value::from("claude"));
    rec.insert("event".into(), ev.clone());
    rec.insert("session_id".into(), get(data, "session_id").clone());
    rec.insert("cwd".into(), cwd.map_or(Value::Null, Value::from));
    rec.insert("branch".into(), branch.map_or(Value::Null, Value::from));
    rec.insert("head".into(), head.map_or(Value::Null, Value::from));
    if let Some(t) = get(data, "transcript_path").as_str() {
        rec.insert("transcript_path".into(), Value::from(t));
    }
    let tool = get(data, "tool_name");
    if truthy(tool) {
        rec.insert("tool".into(), tool.clone());
    }
    if let Some(t) = get(data, "tool_use_id").as_str() {
        rec.insert("tool_use_id".into(), Value::from(t));
    }
    let inp = get(data, "tool_input");
    let inp = if inp.is_object() { inp } else { &NULL };
    if let Some(c) = get(inp, "command").as_str() {
        rec.insert("command".into(), Value::from(head_chars(c, COMMAND_MAX)));
    }
    for k in ["file_path", "notebook_path"] {
        if let Some(p) = get(inp, k).as_str() {
            rec.insert("file_path".into(), Value::from(p));
            break;
        }
    }
    let resp = get(data, "tool_response");
    if let Some(code) = exit_from_response(resp) {
        rec.insert("exit_code".into(), Value::from(code));
    }
    if resp.is_object() && get(resp, "interrupted") == &Value::Bool(true) {
        rec.insert("interrupted".into(), Value::Bool(true));
    }
    let err = get(data, "error").as_str().is_some_and(|e| !e.is_empty());
    if ev.as_str() == Some("PostToolUseFailure") || err {
        rec.insert("failed".into(), Value::Bool(true));
    }
    Value::Object(rec)
}

/// Record one Claude Code hook event in [`hook_sessions_dir`]. Always returns 0, even for bad input.
pub fn handle_claude_hook(stdin_text: &str) -> i32 {
    handle_claude_hook_in(&hook_sessions_dir(), stdin_text)
}

/// [`handle_claude_hook`] writing into `dir`.
pub fn handle_claude_hook_in(dir: &Path, stdin_text: &str) -> i32 {
    let data = if stdin_text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_str::<Value>(stdin_text) {
            Ok(v) => v,
            Err(_) => return 0,
        }
    };
    if !data.is_object() {
        return 0;
    }
    let rec = claude_event(&data);
    let path = dir.join(format!("claude-{}.jsonl", safe_id(get(&rec, "session_id"))));
    let _ = append(&path, &rec); // a hook must never fail the agent
    0
}

// ---------------------------------------------------------------- Codex

fn subdirs_newest_first(d: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(d)?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    out.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    Ok(out)
}

fn newest_day_dirs(root: &Path, max_days: usize) -> io::Result<Vec<PathBuf>> {
    let mut days = Vec::new();
    for y in subdirs_newest_first(root)? {
        for m in subdirs_newest_first(&y)? {
            for d in subdirs_newest_first(&m)? {
                days.push(d);
                if days.len() >= max_days {
                    return Ok(days);
                }
            }
        }
    }
    Ok(days)
}

/// The rollout file under `root` whose name holds `thread_id`, searching the newest `max_days` day folders.
pub fn find_codex_rollout_in(root: &Path, thread_id: &str, max_days: usize) -> Option<PathBuf> {
    if thread_id.is_empty() || !root.is_dir() {
        return None;
    }
    for d in newest_day_dirs(root, max_days).ok()? {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let f = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.contains(thread_id) && f.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                return Some(f);
            }
        }
    }
    None
}

/// [`find_codex_rollout_in`] over [`codex_sessions_dir`], newest 14 days.
pub fn find_codex_rollout(thread_id: &str) -> Option<PathBuf> {
    find_codex_rollout_in(&codex_sessions_dir(), thread_id, 14)
}

/// Record one Codex `notify` call (JSON as the last argv item, else on stdin). Always returns 0.
pub fn handle_codex_hook(args: &[String], stdin_text: &str) -> i32 {
    handle_codex_hook_in(&hook_sessions_dir(), &codex_sessions_dir(), args, stdin_text)
}

/// [`handle_codex_hook`] writing into `dir` and looking for rollouts under `codex_root`.
pub fn handle_codex_hook_in(dir: &Path, codex_root: &Path, args: &[String], stdin_text: &str) -> i32 {
    let raw = args.iter().rev().find(|a| a.trim().starts_with('{')).map_or(stdin_text, |a| a.as_str());
    let data = if raw.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_str::<Value>(raw) {
            Ok(v) => v,
            Err(_) => return 0,
        }
    };
    if !data.is_object() {
        return 0;
    }
    let tid = or_chain(&[get(&data, "thread-id"), get(&data, "thread_id"), get(&data, "session_id"), get(&data, "session-id")]);
    let cwd = get(&data, "cwd").as_str();
    let (branch, head) = git_head(cwd);
    let typ = get(&data, "type");
    let mut rec = Map::new();
    rec.insert("ts".into(), Value::from(now_iso()));
    rec.insert("agent".into(), Value::from("codex"));
    rec.insert("event".into(), if truthy(typ) { typ.clone() } else { Value::from("notify") });
    rec.insert("session_id".into(), tid.clone());
    rec.insert("turn_id".into(), or(get(&data, "turn-id"), get(&data, "turn_id")).clone());
    rec.insert("cwd".into(), cwd.map_or(Value::Null, Value::from));
    rec.insert("branch".into(), branch.map_or(Value::Null, Value::from));
    rec.insert("head".into(), head.map_or(Value::Null, Value::from));
    if let Some(t) = tid.as_str()
        && let Some(rp) = find_codex_rollout_in(codex_root, t, 14) {
            rec.insert("transcript_path".into(), Value::from(rp.to_string_lossy().into_owned()));
        }
    let path = dir.join(format!("codex-{}.jsonl", safe_id(tid)));
    let _ = append(&path, &Value::Object(rec));
    0
}

// ---------------------------------------------------------------- install

/// Double-quote for the shell Claude Code runs hooks in (sh/bash, Git Bash on Windows, or cmd).
pub fn quote(s: &str) -> String {
    if PLAIN_ARG.is_match(s) {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('"', "\\\""))
}

/// `name` on PATH (with PATHEXT on Windows), like Python's `shutil.which`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let exts: Vec<String> = {
        let pe = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut v: Vec<String> = vec![String::new()];
        v.extend(pe.split(';').filter(|e| !e.is_empty()).map(|e| e.to_string()));
        v
    };
    #[cfg(not(windows))]
    let exts: Vec<String> = vec![String::new()];
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let cand = dir.join(format!("{name}{ext}"));
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

fn current_exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "awaito".into())
}

/// The argv that runs the hook, for configs that take a list (Codex `notify = [...]`).
pub fn hook_argv(agent: &str) -> Vec<String> {
    hook_argv_with(agent, which("awaito").is_some(), &current_exe())
}

/// [`hook_argv`] with "is `awaito` on PATH" and the running executable given.
pub fn hook_argv_with(agent: &str, on_path: bool, exe: &str) -> Vec<String> {
    let first = if on_path { "awaito" } else { exe };
    vec![first.to_string(), "hook".to_string(), agent.to_string()]
}

/// Command line Claude Code runs for the hook: `awaito hook <agent>` when awaito is on PATH, else the
/// running executable (forward slashes, quoted when needed).
pub fn hook_command(agent: &str) -> String {
    hook_command_with(agent, which("awaito").is_some(), &current_exe())
}

/// [`hook_command`] with "is `awaito` on PATH" and the running executable given.
pub fn hook_command_with(agent: &str, on_path: bool, exe: &str) -> String {
    if on_path {
        return format!("awaito hook {agent}");
    }
    format!("{} hook {agent}", quote(&exe.replace('\\', "/")))
}

fn is_ours(h: &Value) -> bool {
    h.get("command").and_then(Value::as_str).is_some_and(|c| c.contains("awaito") && c.contains(MARKER))
}

fn merge_event(hooks: &mut Map<String, Value>, event: &str, matcher: Option<&str>, command: &str) {
    let mut groups: Vec<Value> = match hooks.get(event) {
        Some(Value::Array(g)) => g.clone(),
        _ => Vec::new(),
    };
    let mut placed = false;
    for g in groups.iter_mut() {
        let Some(obj) = g.as_object_mut() else { continue };
        let Some(Value::Array(list)) = obj.get("hooks") else { continue };
        if !list.iter().any(is_ours) {
            continue;
        }
        let list = list.clone();
        if placed {
            // duplicate from an older install: drop it
            let rest: Vec<Value> = list.into_iter().filter(|h| !is_ours(h)).collect();
            obj.insert("hooks".into(), Value::Array(rest));
            continue;
        }
        let mut kept_first = false;
        let mut next = Vec::with_capacity(list.len());
        for mut h in list {
            if !is_ours(&h) {
                next.push(h);
                continue;
            }
            if kept_first {
                continue;
            }
            if let Some(m) = h.as_object_mut() {
                m.insert("command".into(), Value::from(command));
                m.entry("type").or_insert_with(|| Value::from("command"));
            }
            next.push(h);
            kept_first = true;
        }
        let single = next.len() == 1;
        obj.insert("hooks".into(), Value::Array(next));
        if let (Some(m), true) = (matcher, single) {
            obj.insert("matcher".into(), Value::from(m));
        }
        placed = true;
    }
    groups.retain(|g| !(g.is_object() && g.get("hooks") == Some(&Value::Array(Vec::new()))));
    if !placed {
        let entry = json!({"type": "command", "command": command});
        let group = match matcher {
            Some(m) => json!({"matcher": m, "hooks": [entry]}),
            None => json!({"hooks": [entry]}),
        };
        groups.push(group);
    }
    hooks.insert(event.to_string(), Value::Array(groups));
}

/// Where [`install_claude_hook`] writes: `<claude config>/settings.json` for a global install, else
/// `<project>/.claude/settings.local.json` (`project_root: None` means the current directory).
pub fn claude_settings_path(project_root: Option<&Path>, global: bool) -> PathBuf {
    if global {
        return claude_config_dir().join("settings.json");
    }
    let root = project_root.map(Path::to_path_buf).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    root.join(".claude").join("settings.local.json")
}

/// Merge Awaito's PostToolUse and Stop hooks into Claude Code settings and return the file written.
/// See [`install_claude_hook_with`].
pub fn install_claude_hook(project_root: Option<&Path>, global: bool) -> io::Result<PathBuf> {
    let path = claude_settings_path(project_root, global);
    install_claude_hook_with(&hook_command("claude"), &path)?;
    Ok(path)
}

/// Merge the hook `command` into the settings file at `settings_path`. Non-destructive (other settings
/// and hooks stay as they are) and idempotent (a second run updates the existing entry instead of adding
/// one). A settings file that is not a valid JSON object is left untouched: `InvalidData`.
pub fn install_claude_hook_with(command: &str, settings_path: &Path) -> io::Result<()> {
    let mut data = Map::new();
    if settings_path.is_file() {
        let bytes = std::fs::read(settings_path)?;
        let text = String::from_utf8_lossy(&bytes);
        if !text.trim().is_empty() {
            let v: Value = serde_json::from_str(&text).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is not valid JSON; fix it first ({e})", settings_path.display()),
                )
            })?;
            match v {
                Value::Object(m) => data = m,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{} does not hold a JSON object", settings_path.display()),
                    ));
                }
            }
        }
    }
    let mut hooks = match data.get("hooks") {
        Some(Value::Object(h)) => h.clone(),
        _ => Map::new(),
    };
    merge_event(&mut hooks, "PostToolUse", Some(CLAUDE_MATCHER), command);
    merge_event(&mut hooks, "Stop", None, command);
    data.insert("hooks".into(), Value::Object(hooks));
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(data)).map_err(io::Error::other)?;
    text.push('\n');
    atomic_write_text(settings_path, &text)
}
