//! The folders agent sessions are read from: the defaults, the ones the login shell points at
//! (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`) and the ones added in Settings.
//!
//! An app opened from Finder or the Dock does not get the variables a shell profile sets, so the app asks the
//! login shell once per launch, off the UI thread, and keeps the answer for the next launch.

use std::path::{Path, PathBuf};

use awaito_cli::api::ApiError;
use awaito_sessions::paths::{AgentFolders, expand_user, folder_key, is_agent_folder};
use serde::{Deserialize, Serialize};

/// What the login shell said `CLAUDE_CONFIG_DIR` and `CODEX_HOME` are. None when unset, empty or not an
/// absolute path.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellFolders {
    pub claude: Option<String>,
    pub codex: Option<String>,
}

/// A folder added in Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraFolder {
    /// claude | codex
    pub agent: String,
    pub path: String,
}

/// One row in Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderRow {
    pub agent: String,
    pub path: String,
    /// default | shell | added
    pub source: &'static str,
    /// Searched. Default and added folders are always on; a shell folder can be turned off.
    pub on: bool,
    /// The folder holds `projects` (Claude Code) or `sessions` (Codex).
    pub exists: bool,
}

/// Every folder the app knows, defaults first, then shell, then added. A folder listed twice (by its real
/// path) shows once, under the first source.
pub fn folder_rows(defaults: &AgentFolders, shell: &ShellFolders, shell_off: &[String], extra: &[ExtraFolder]) -> Vec<FolderRow> {
    let mut rows: Vec<FolderRow> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut push = |agent: &str, path: PathBuf, source: &'static str, on: bool| {
        let key = format!("{agent}:{}", folder_key(&path));
        if keys.contains(&key) {
            return;
        }
        keys.push(key);
        let exists = is_agent_folder(agent, &path);
        rows.push(FolderRow { agent: agent.into(), path: path.to_string_lossy().into_owned(), source, on, exists });
    };
    for d in &defaults.claude {
        push("claude", d.clone(), "default", true);
    }
    for d in &defaults.codex {
        push("codex", d.clone(), "default", true);
    }
    for (agent, value) in [("claude", &shell.claude), ("codex", &shell.codex)] {
        if let Some(v) = value {
            let off = shell_off.iter().any(|o| o == v);
            push(agent, PathBuf::from(v), "shell", !off);
        }
    }
    for e in extra {
        if e.agent == "claude" || e.agent == "codex" {
            push(&e.agent, PathBuf::from(&e.path), "added", true);
        }
    }
    rows
}

/// The folders to search: every row that is on.
pub fn effective(rows: &[FolderRow]) -> AgentFolders {
    let mut out = AgentFolders::default();
    for r in rows.iter().filter(|r| r.on) {
        let list = if r.agent == "claude" { &mut out.claude } else { &mut out.codex };
        list.push(PathBuf::from(&r.path));
    }
    out
}

/// A folder picked in Settings, checked before it is saved: the right kind of folder and not listed yet.
pub fn check_new_folder(agent: &str, dir: &Path, rows: &[FolderRow]) -> Result<ExtraFolder, ApiError> {
    let marker = match agent {
        "claude" => "projects",
        "codex" => "sessions",
        _ => return Err(ApiError::new("bad_agent", "Pick Claude Code or Codex")),
    };
    // A marker that links out of the picked folder would widen which session files may be read.
    let inside = std::fs::canonicalize(dir)
        .and_then(|d| std::fs::canonicalize(dir.join(marker)).map(|m| m.starts_with(d)))
        .unwrap_or(false);
    if !is_agent_folder(agent, dir) || !inside {
        let kind = if agent == "claude" { "Claude Code config folder" } else { "Codex home folder" };
        return Err(ApiError::new(
            "not_agent_folder",
            format!("This is not a {kind}. It needs a {marker} folder inside it."),
        ));
    }
    let key = folder_key(dir);
    if rows.iter().any(|r| r.agent == agent && folder_key(Path::new(&r.path)) == key) {
        return Err(ApiError::new("already_listed", "This folder is already in the list."));
    }
    let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    Ok(ExtraFolder { agent: agent.into(), path: real.to_string_lossy().into_owned() })
}

// ---------------------------------------------------------------- login shell

/// Marks where the values start, so anything a shell profile prints first is skipped.
#[cfg_attr(not(unix), allow(dead_code))]
const MARK: &str = "awaito-env";

/// The command the login shell runs: a NUL, the mark, then each value ending in a NUL.
#[cfg_attr(not(unix), allow(dead_code))]
pub const SHELL_SCRIPT: &str = r#"printf '\000awaito-env\000%s\000%s\000' "$CLAUDE_CONFIG_DIR" "$CODEX_HOME""#;

/// Read the two values from what the shell printed. None when the mark or the values are missing.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn parse_shell_output(out: &[u8]) -> Option<ShellFolders> {
    let mark = format!("\0{MARK}\0");
    let at = out.windows(mark.len()).position(|w| w == mark.as_bytes())?;
    let mut fields = out[at + mark.len()..].split(|b| *b == 0);
    let claude = fields.next()?;
    let codex = fields.next()?;
    // The last value ends in a NUL too, so a cut-off answer is not read as a shorter path.
    fields.next()?;
    let value = |b: &[u8]| {
        let s = std::str::from_utf8(b).ok()?.trim();
        if s.is_empty() || s.contains('\n') {
            return None;
        }
        let expanded = expand_user(s);
        Path::new(&expanded).is_absolute().then_some(expanded)
    };
    Some(ShellFolders { claude: value(claude), codex: value(codex) })
}

/// True when the app process already has both variables, so there is nothing to learn from the shell.
pub fn env_has_both() -> bool {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    set("CLAUDE_CONFIG_DIR") && set("CODEX_HOME")
}

/// Ask the login shell (`$SHELL`, then zsh, then bash) for the two values. Gives up on a shell after
/// `timeout`. A shell that answers with neither value (one that cannot read them, such as nushell) does not
/// stop the next one. None when no shell answered; empty values when shells answered but set nothing.
#[cfg(unix)]
pub fn read_login_shell(timeout: std::time::Duration) -> Option<ShellFolders> {
    let mut shells: Vec<String> = Vec::new();
    if let Ok(s) = std::env::var("SHELL")
        && Path::new(&s).is_absolute()
    {
        shells.push(s);
    }
    for s in ["/bin/zsh", "/bin/bash"] {
        if !shells.iter().any(|x| x == s) {
            shells.push(s.into());
        }
    }
    let mut answered = false;
    for s in shells.iter().filter(|s| Path::new(s).is_file()) {
        let Some(got) = run_with_timeout(s, &["-ilc", SHELL_SCRIPT], timeout, |b| parse_shell_output(b).is_some())
            .and_then(|out| parse_shell_output(&out))
        else {
            continue;
        };
        if got != ShellFolders::default() {
            return Some(got);
        }
        answered = true;
    }
    answered.then(ShellFolders::default)
}

/// Windows apps get the user's environment from the system, so there is no shell to ask.
#[cfg(not(unix))]
pub fn read_login_shell(_timeout: std::time::Duration) -> Option<ShellFolders> {
    None
}

/// Most a shell may print before it is cut off.
#[cfg(unix)]
const MAX_OUT: usize = 64 * 1024;

/// Run `program` with stdin and stderr closed and return its stdout once `done` says the output is complete
/// or the program closes stdout. None when neither happens in `timeout`. Whatever is still running then (the
/// program and anything it started, such as a daemon from a shell profile) is killed as one process group.
#[cfg(unix)]
pub fn run_with_timeout(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
    done: fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own process group, so an interactive shell never takes over the terminal the app runs in.
        .process_group(0)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        // A daemon that inherits stdout keeps it open after the shell exits, so stop at a full answer
        // instead of waiting for the end of the stream.
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if done(&buf) || buf.len() >= MAX_OUT {
                break;
            }
        }
        let _ = tx.send(buf);
    });
    let got = rx.recv_timeout(timeout).ok();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        // The group id is the child's pid (process_group(0) above); a negative pid kills the whole group.
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
    }
    let _ = child.wait();
    got
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("awaito-desktop-folders-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn shell_output_is_read_after_the_mark() {
        let abs = std::env::temp_dir().join("agents").join("claude-work");
        let abs = abs.to_string_lossy();
        let out = format!("Welcome back!\nmotd line\n\0awaito-env\0{abs}\0\0trailing junk");
        let got = parse_shell_output(out.as_bytes()).unwrap();
        assert_eq!(got.claude.as_deref(), Some(&*abs));
        assert_eq!(got.codex, None, "an empty value is unset");

        let empty = parse_shell_output(b"\0awaito-env\0\0\0").unwrap();
        assert_eq!(empty, ShellFolders::default());
        assert_eq!(parse_shell_output(b"no mark here"), None);
        assert_eq!(parse_shell_output(b""), None);
        assert_eq!(parse_shell_output(b"\0awaito-env\0only-one"), None, "cut off before the second value");
        assert_eq!(parse_shell_output(b"\0awaito-env\0a\0b"), None, "the last value has no end");
        let relative = parse_shell_output(b"\0awaito-env\0relative/dir\0  \0").unwrap();
        assert_eq!(relative, ShellFolders::default(), "relative and blank values are dropped");
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_holding_stdout_does_not_hide_the_answer() {
        let start = std::time::Instant::now();
        let script = r#"sleep 5 & printf '\000awaito-env\000/a\000/b\000'"#;
        let out = run_with_timeout("/bin/sh", &["-c", script], std::time::Duration::from_secs(3), |b| {
            parse_shell_output(b).is_some()
        });
        let got = out.and_then(|o| parse_shell_output(&o)).expect("the answer is read before the daemon exits");
        assert_eq!(got.claude.as_deref(), Some("/a"));
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_shell_is_killed_with_what_it_started() {
        let dir = tmp("group");
        let pidfile = dir.join("pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
        let got = run_with_timeout("/bin/sh", &["-c", &script], std::time::Duration::from_millis(500), |_| false);
        assert_eq!(got, None);
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let alive = std::process::Command::new("/bin/kill").args(["-0", &pid]).status().unwrap().success();
        assert!(!alive, "the shell's child {pid} is still running");
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_that_hangs_is_stopped() {
        let start = std::time::Instant::now();
        let got = run_with_timeout("/bin/sh", &["-c", "sleep 5"], std::time::Duration::from_millis(300), |_| false);
        assert_eq!(got, None);
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "{:?}", start.elapsed());
        assert_eq!(run_with_timeout("/no/such/shell", &[], std::time::Duration::from_millis(300), |_| false), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_noisy_profile_still_gives_the_values() {
        use std::os::unix::fs::PermissionsExt;
        let t = tmp("shell");
        let claude = t.join("claude-work");
        let shell = t.join("fake-shell");
        // A shell whose profile prints before and after the command, like a real one with a banner.
        let script = format!(
            "#!/bin/sh\necho 'profile banner'\nCLAUDE_CONFIG_DIR='{}' CODEX_HOME='' /bin/sh -c \"$2\"\necho 'goodbye'\n",
            claude.display()
        );
        std::fs::write(&shell, script).unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = run_with_timeout(&shell.to_string_lossy(), &["-ilc", SHELL_SCRIPT], std::time::Duration::from_secs(3), |b| {
            parse_shell_output(b).is_some()
        })
        .unwrap();
        let got = parse_shell_output(&out).unwrap();
        assert_eq!(got.claude.as_deref(), Some(&*claude.to_string_lossy()));
        assert_eq!(got.codex, None);
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn rows_are_deduped_and_labelled_by_source() {
        let t = tmp("rows");
        let def_claude = t.join("home").join(".claude");
        let def_codex = t.join("home").join(".codex");
        let work = t.join("claude-work");
        let added = t.join("codex-ci");
        for d in [def_claude.join("projects"), def_codex.join("sessions"), work.join("projects"), added.join("sessions")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let defaults = AgentFolders { claude: vec![def_claude.clone()], codex: vec![def_codex.clone()] };
        // The shell points Codex at the default home by another spelling: listed once, as default.
        let codex_again = def_codex.join("sessions").join("..");
        let shell = ShellFolders {
            claude: Some(work.to_string_lossy().into_owned()),
            codex: Some(codex_again.to_string_lossy().into_owned()),
        };
        let extra = vec![
            ExtraFolder { agent: "codex".into(), path: added.to_string_lossy().into_owned() },
            ExtraFolder { agent: "claude".into(), path: work.to_string_lossy().into_owned() },
            ExtraFolder { agent: "gemini".into(), path: t.to_string_lossy().into_owned() },
        ];
        let rows = folder_rows(&defaults, &shell, &[], &extra);
        let summary: Vec<(&str, &str)> = rows.iter().map(|r| (r.agent.as_str(), r.source)).collect();
        assert_eq!(summary, [("claude", "default"), ("codex", "default"), ("claude", "shell"), ("codex", "added")]);
        assert!(rows.iter().all(|r| r.on && r.exists));
        let all = effective(&rows);
        assert_eq!(all.claude, [def_claude.clone(), work.clone()]);
        assert_eq!(all.codex, [def_codex.clone(), added.clone()]);

        // Turning the shell folder off leaves it listed but not searched.
        let off = folder_rows(&defaults, &shell, &[work.to_string_lossy().into_owned()], &extra);
        assert!(!off[2].on);
        assert_eq!(effective(&off).claude, [def_claude]);
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn a_new_folder_must_be_the_right_kind_and_new() {
        let t = tmp("check");
        let claude = t.join("claude-alt");
        let codex = t.join("codex-alt");
        std::fs::create_dir_all(claude.join("projects")).unwrap();
        std::fs::create_dir_all(codex.join("sessions")).unwrap();
        let rows = folder_rows(&AgentFolders::default(), &ShellFolders::default(), &[], &[]);
        let ok = check_new_folder("claude", &claude, &rows).unwrap();
        assert_eq!(ok.agent, "claude");
        assert_eq!(PathBuf::from(&ok.path), std::fs::canonicalize(&claude).unwrap());
        assert_eq!(check_new_folder("codex", &claude, &rows).unwrap_err().code, "not_agent_folder");
        assert_eq!(check_new_folder("claude", &codex, &rows).unwrap_err().code, "not_agent_folder");
        assert_eq!(check_new_folder("gemini", &claude, &rows).unwrap_err().code, "bad_agent");
        assert_eq!(check_new_folder("claude", &t.join("missing"), &rows).unwrap_err().code, "not_agent_folder");
        let listed = folder_rows(&AgentFolders::default(), &ShellFolders::default(), &[], &[ok]);
        let again = claude.join("projects").join("..");
        assert_eq!(check_new_folder("claude", &again, &listed).unwrap_err().code, "already_listed");
        assert!(check_new_folder("codex", &codex, &listed).is_ok());
        let _ = std::fs::remove_dir_all(&t);
    }
}
