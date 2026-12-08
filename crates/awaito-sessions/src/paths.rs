//! Cross-platform path helpers: one comparable form for macOS, Linux, Windows and WSL paths, plus the
//! folders where Claude Code, Codex and Awaito keep their files. Port of `cli/awaito_cli/paths.py`.
//!
//! Windows paths are handled as strings on every host, so tests run the same on all OSes:
//! `C:\Users\dev\repo`, `c:/Users/dev/repo` and (from WSL) `/mnt/c/Users/dev/repo` compare equal.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

static WIN_DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z]):(?:[\\/]|$)").unwrap());
static WSL_MNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/mnt/([A-Za-z])(?:/|$)").unwrap());
static UNC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\\\\|//)[^\\/]+[\\/][^\\/]+").unwrap());
static FILE_URL_DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/[A-Za-z]:[\\/]").unwrap());
static DRIVE_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]:$").unwrap());
static DRIVE_ROOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]:/$").unwrap());

/// True on a Windows host (`os.name == "nt"`).
pub fn host_is_windows() -> bool {
    cfg!(windows)
}

fn is_windows_like(p: &str) -> bool {
    WIN_DRIVE.is_match(p) || UNC.is_match(p)
}

/// Percent-decode a URL path (Python `urllib.parse.unquote`, invalid UTF-8 replaced).
fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `file:///Users/x` -> `/Users/x`, `file:///C:/x` -> `C:/x` (Codex writes cwd as a file URL).
pub fn strip_file_url(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("file://") {
        let mut rest = unquote(rest);
        if rest.starts_with("localhost/") {
            rest = rest["localhost".len()..].to_string();
        }
        if FILE_URL_DRIVE.is_match(&rest) {
            rest = rest[1..].to_string();
        }
        return rest;
    }
    path.to_string()
}

/// `/mnt/c/Users/dev` -> `C:/Users/dev`; None when the path is not under `/mnt/<drive>`.
pub fn wsl_to_windows(path: &str) -> Option<String> {
    let m = WSL_MNT.captures(path)?;
    let drive = m[1].to_uppercase();
    let rest = &path[m.get(0)?.end()..];
    if rest.is_empty() {
        Some(format!("{drive}:/"))
    } else {
        Some(format!("{drive}:/{rest}").trim_end_matches('/').to_string())
    }
}

/// `C:\Users\dev` -> `/mnt/c/Users/dev`; None when the path has no drive letter.
pub fn windows_to_wsl(path: &str) -> Option<String> {
    let m = WIN_DRIVE.captures(path)?;
    let drive = m[1].to_lowercase();
    let rest = path[2..].replace('\\', "/");
    let rest = rest.trim_matches('/');
    if rest.is_empty() { Some(format!("/mnt/{drive}")) } else { Some(format!("/mnt/{drive}/{rest}")) }
}

/// Home folder (Python `Path.home()`): `%USERPROFILE%` on Windows, `$HOME` elsewhere.
pub fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    if let Some(h) = std::env::var_os(var).filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    #[allow(deprecated)]
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// `~` and `~/x` expanded to the home folder (Python `os.path.expanduser`, without `~user`).
pub fn expand_user(p: &str) -> String {
    if p == "~" {
        return home_dir().to_string_lossy().into_owned();
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return home_dir().join(rest).to_string_lossy().into_owned();
    }
    p.to_string()
}

/// `realpath` for a path that exists: symlinks resolved, Windows `\\?\` prefixes removed.
fn realpath(p: &str) -> Option<String> {
    let c = std::fs::canonicalize(p).ok()?;
    let s = c.to_string_lossy().into_owned();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return Some(rest.to_string());
    }
    Some(s)
}

/// Python's `Path(p).resolve()` (non-strict): absolute against the current directory, symlinks resolved
/// for the part that exists, `..` and `.` folded lexically for the rest.
pub(crate) fn resolve_lenient(p: &Path) -> PathBuf {
    use std::path::Component;
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    let mut real = true;
    for c in abs.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => {
                out.push(n);
                if real {
                    match realpath(&out.to_string_lossy()) {
                        Some(r) => out = PathBuf::from(r),
                        None => real = false,
                    }
                }
            }
        }
    }
    out
}

/// One stable string for a working directory.
///
/// - strips a `file://` prefix, expands `~`
/// - resolves symlinks when the path exists on this machine (macOS `/tmp` -> `/private/tmp`)
/// - Windows paths: forward slashes, upper-case drive letter, no trailing slash (`C:/Users/dev/repo`)
/// - POSIX paths: no trailing slash, `.`/`..` collapsed
///
/// WSL `/mnt/c/...` paths stay as they are; use [`path_key`] to compare across WSL and Windows.
pub fn normalize_cwd(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let mut p = strip_file_url(path.trim());
    if p.starts_with('~') {
        p = expand_user(&p);
    }
    if is_windows_like(&p) {
        if host_is_windows() && Path::new(&p).exists()
            && let Some(r) = realpath(&p) {
                p = r;
            }
        p = p.replace('\\', "/");
        if WIN_DRIVE.is_match(&p) {
            let mut chars = p.chars();
            let d = chars.next().unwrap_or('C').to_ascii_uppercase();
            p = format!("{d}{}", chars.as_str());
        }
        p = collapse(&p);
        if DRIVE_ONLY.is_match(&p) {
            p.push('/');
        }
        return p;
    }
    if !host_is_windows() && Path::new(&p).exists()
        && let Some(r) = realpath(&p) {
            p = r;
        }
    let p = if host_is_windows() { collapse(&p.replace('\\', "/")) } else { collapse(&p) };
    if p.is_empty() { "/".to_string() } else { p }
}

/// Collapse `.`/`..`/double slashes without touching the drive or the root.
fn collapse(p: &str) -> String {
    let mut prefix = "";
    let mut rest = p;
    if WIN_DRIVE.is_match(p) {
        prefix = &p[..2];
        rest = &p[2..];
    } else if let Some(r) = p.strip_prefix("//") {
        prefix = "//";
        rest = r;
    }
    let absolute = rest.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if parts.last().is_some_and(|l| *l != "..") {
                parts.pop();
            } else if !absolute {
                parts.push(part);
            }
            continue;
        }
        parts.push(part);
    }
    let mut body = parts.join("/");
    if absolute || !prefix.is_empty() {
        body = format!("/{body}");
    }
    let mut out = format!("{prefix}{body}");
    if out.ends_with('/') && out.len() > 1 && !DRIVE_ROOT.is_match(&out) {
        out = out.trim_end_matches('/').to_string();
    }
    out
}

/// Comparison key: WSL `/mnt/c/x` and Windows `C:\x` give the same key; Windows keys are case-folded,
/// since Windows file names are case-insensitive. POSIX keys keep their case.
pub fn path_key(path: &str) -> String {
    let mut p = normalize_cwd(path);
    if let Some(win) = wsl_to_windows(&p) {
        p = win;
    }
    if is_windows_like(&p) || host_is_windows() {
        return p.to_lowercase();
    }
    p
}

/// True when both paths are given and name the same folder (cross-platform, WSL-aware).
pub fn same_path(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => path_key(a) == path_key(b),
        _ => false,
    }
}

/// True when `child` is `root` or inside it (cross-platform, WSL-aware).
pub fn is_within(child: Option<&str>, root: Option<&str>) -> bool {
    let (Some(child), Some(root)) = (child, root) else { return false };
    if child.is_empty() || root.is_empty() {
        return false;
    }
    let c = path_key(child);
    let r = path_key(root);
    if c == r {
        return true;
    }
    let r = r.trim_end_matches('/');
    c.starts_with(&format!("{r}/"))
}

/// The nearest folder at or above `cwd` with a `.git` entry (folder or worktree file); None if none.
pub fn find_repo_root(cwd: &str) -> Option<String> {
    let norm = normalize_cwd(cwd);
    let p = PathBuf::from(&norm);
    for d in p.ancestors() {
        let d = if d.as_os_str().is_empty() { Path::new(".") } else { d };
        if d.join(".git").exists() {
            return Some(normalize_cwd(&d.to_string_lossy()));
        }
    }
    None
}

// ---------------------------------------------------------------- agent folders

fn env_path(name: &str) -> Option<PathBuf> {
    let v = std::env::var(name).ok().filter(|v| !v.is_empty())?;
    Some(PathBuf::from(expand_user(&v)))
}

/// Claude Code's config folder: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_config_dir() -> PathBuf {
    env_path("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home_dir().join(".claude"))
}

/// `$CLAUDE_CONFIG_DIR` first (when set), then `~/.claude`. A machine can have sessions in both.
pub fn claude_config_dirs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in [claude_config_dir(), home_dir().join(".claude")] {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Claude Code's project folder name: every character that is not an ASCII letter or digit becomes
/// `-`. `/Users/foo/bar` -> `-Users-foo-bar`, `C:\Users\foo` -> `C--Users-foo`.
pub fn claude_project_slug(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn slug_variants(cwd: &str) -> Vec<String> {
    let stripped = strip_file_url(cwd);
    let raw_trim = stripped.trim_end_matches(['/', '\\']);
    let raw = if raw_trim.is_empty() { cwd.to_string() } else { raw_trim.to_string() };
    let norm = normalize_cwd(cwd);
    let mut forms = vec![norm.clone(), raw];
    if let Some(win) = wsl_to_windows(&norm) {
        forms.push(win.clone());
        forms.push(win.replace('/', "\\"));
    }
    if let Some(wsl) = windows_to_wsl(&norm) {
        forms.push(wsl);
    }
    if is_windows_like(&norm) {
        forms.push(norm.replace('/', "\\"));
        let mut chars = norm.chars();
        if let Some(first) = chars.next() {
            forms.push(format!("{}{}", first.to_lowercase(), chars.as_str()));
        }
    }
    let mut out: Vec<String> = Vec::new();
    for f in forms {
        let s = claude_project_slug(&f);
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// The first `cwd` field in a Claude Code transcript, reading at most `max_lines` lines.
pub(crate) fn first_cwd(jsonl: &Path, max_lines: usize) -> Option<String> {
    use std::io::BufRead;
    let f = std::fs::File::open(jsonl).ok()?;
    let mut reader = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    for _ in 0..max_lines {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        if !line.contains("\"cwd\"") {
            continue;
        }
        if let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(line.trim())
            && let Some(c) = m.get("cwd").and_then(|v| v.as_str()).filter(|c| !c.is_empty()) {
                return Some(c.to_string());
            }
    }
    None
}

pub(crate) fn mtime(p: &Path) -> f64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn newest_jsonl(d: &Path) -> Option<PathBuf> {
    let mut best: Option<PathBuf> = None;
    let mut best_m = -1.0;
    for f in std::fs::read_dir(d).ok()?.flatten() {
        let p = f.path();
        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let Ok(md) = std::fs::metadata(&p) else { continue };
            let m = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if m > best_m {
                best = Some(p);
                best_m = m;
            }
        }
    }
    best
}

/// Same file or folder on disk, also on case-insensitive file systems (macOS, Windows).
pub fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase(),
            _ => false,
        }
    }
}

/// Claude Code project folders that may hold sessions for `cwd`.
///
/// First the folders named by Claude Code's encoding of the path (and its WSL/Windows twins). When
/// none exists and `scan` is on, the `scan_limit` most recently changed project folders are checked:
/// a folder counts when its newest transcript's `cwd` is `cwd` or inside it. That catches long paths
/// Claude Code shortens and paths that changed through symlinks. `config_dirs: None` uses
/// [`claude_config_dirs`].
pub fn claude_project_dir_candidates(
    cwd: &str,
    config_dirs: Option<&[PathBuf]>,
    scan: bool,
    scan_limit: usize,
) -> Vec<PathBuf> {
    let dirs: Vec<PathBuf> = match config_dirs {
        Some(d) => d.to_vec(),
        None => claude_config_dirs(),
    };
    let mut found: Vec<PathBuf> = Vec::new();
    for cfg in &dirs {
        let root = cfg.join("projects");
        for slug in slug_variants(cwd) {
            let p = root.join(slug);
            if p.is_dir() && !found.iter().any(|f| same_file(&p, f)) {
                found.push(p);
            }
        }
    }
    if !found.is_empty() || !scan {
        return found;
    }
    for cfg in &dirs {
        let root = cfg.join("projects");
        let Ok(rd) = std::fs::read_dir(&root) else { continue };
        let mut subdirs: Vec<(f64, PathBuf)> =
            rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).map(|p| (mtime(&p), p)).collect();
        subdirs.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, d) in subdirs.into_iter().take(scan_limit) {
            let Some(newest) = newest_jsonl(&d) else { continue };
            if let Some(c) = first_cwd(&newest, 60)
                && is_within(Some(&c), Some(cwd)) && !found.contains(&d) {
                    found.push(d);
                }
        }
    }
    found
}

/// Codex home: `$CODEX_HOME`, else `~/.codex`.
pub fn codex_home() -> PathBuf {
    env_path("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex"))
}

/// Codex rollout folder: `$CODEX_HOME/sessions`, else `~/.codex/sessions`.
pub fn codex_sessions_dir() -> PathBuf {
    codex_home().join("sessions")
}

/// The key two agent folders share when they are the same folder on disk: the real path when it exists
/// (links and `..` resolved), else the path as given. Lowercase on Windows, where names ignore case.
pub fn folder_key(p: &Path) -> String {
    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = real.to_string_lossy().into_owned();
    if host_is_windows() { s.to_lowercase() } else { s }
}

/// `dirs` in order with every folder after the first copy of it dropped (compared by [`folder_key`]).
pub fn dedupe_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut keys: Vec<String> = Vec::new();
    let mut out: Vec<PathBuf> = Vec::new();
    for d in dirs {
        let k = folder_key(&d);
        if !keys.contains(&k) {
            keys.push(k);
            out.push(d);
        }
    }
    out
}

/// The subfolder that marks an agent folder: `projects` in a Claude Code config folder, `sessions` in a
/// Codex home. None for an unknown agent.
pub fn agent_folder_marker(agent: &str) -> Option<&'static str> {
    match agent {
        "claude" => Some("projects"),
        "codex" => Some("sessions"),
        _ => None,
    }
}

/// True when `dir` is an agent folder of `agent`: it holds the agent's marker subfolder.
pub fn is_agent_folder(agent: &str, dir: &Path) -> bool {
    agent_folder_marker(agent).is_some_and(|m| dir.join(m).is_dir())
}

/// Every folder sessions are read from: Claude Code config folders (each holds `projects/`) and Codex homes
/// (each holds `sessions/`). Callers that know more folders than the environment shows (an app opened from
/// the Finder has no shell variables) pass this list instead of relying on `CLAUDE_CONFIG_DIR` and
/// `CODEX_HOME`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentFolders {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
}

impl AgentFolders {
    /// This process's folders: [`claude_config_dirs`] and [`codex_home`].
    pub fn defaults() -> Self {
        AgentFolders { claude: claude_config_dirs(), codex: vec![codex_home()] }
    }

    /// The defaults followed by `extra`, each list without repeats.
    pub fn with_extra(extra: &AgentFolders) -> Self {
        let mut f = Self::defaults();
        f.claude.extend(extra.claude.iter().cloned());
        f.codex.extend(extra.codex.iter().cloned());
        f.deduped()
    }

    /// The same folders with repeats dropped (same folder on disk, see [`folder_key`]).
    pub fn deduped(self) -> Self {
        AgentFolders { claude: dedupe_dirs(self.claude), codex: dedupe_dirs(self.codex) }
    }

    /// Each Codex home's `sessions` folder.
    pub fn codex_sessions_dirs(&self) -> Vec<PathBuf> {
        self.codex.iter().map(|h| h.join("sessions")).collect()
    }

    /// Where session files may live: each Claude Code `projects` folder, then each Codex `sessions` folder.
    pub fn session_roots(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self.claude.iter().map(|c| c.join("projects")).collect();
        out.extend(self.codex_sessions_dirs());
        out
    }
}

/// The data-folder rule with every input given: `awaito_home`, else `<local_app_data>\awaito` on
/// Windows, else `~/.awaito`.
pub fn awaito_data_dir_from(
    awaito_home: Option<&str>,
    local_app_data: Option<&str>,
    home: &Path,
    windows: bool,
) -> PathBuf {
    if let Some(h) = awaito_home.filter(|h| !h.is_empty()) {
        return PathBuf::from(expand_user(h));
    }
    if windows {
        if let Some(local) = local_app_data.filter(|l| !l.is_empty()) {
            return PathBuf::from(local).join("awaito");
        }
        return home.join("AppData").join("Local").join("awaito");
    }
    home.join(".awaito")
}

/// Awaito's own data: `$AWAITO_HOME`, else `%LOCALAPPDATA%\awaito` on Windows, else `~/.awaito`.
pub fn awaito_data_dir() -> PathBuf {
    let aw = std::env::var("AWAITO_HOME").ok();
    let local = std::env::var("LOCALAPPDATA").ok();
    awaito_data_dir_from(aw.as_deref(), local.as_deref(), &home_dir(), host_is_windows())
}

/// Where the capture hooks write: `<awaito data>/handoff/sessions`.
pub fn hook_sessions_dir() -> PathBuf {
    awaito_data_dir().join("handoff").join("sessions")
}

// ---------------------------------------------------------------- atomic writes

/// Default number of rename attempts in [`atomic_write_text`].
pub const REPLACE_RETRIES: u32 = 5;

/// Removes the temp file when dropped, whatever happened.
struct TempGuard(PathBuf);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Write `text` to `<path>.awaito-tmp`, then rename it over `path`. On Windows another process (an
/// editor, antivirus, the indexer) can hold the target open, so the rename fails with
/// `PermissionDenied` for a moment: retry a few times with a short backoff. The temp file never
/// outlives the call.
pub fn atomic_write_text(path: &Path, text: &str) -> std::io::Result<()> {
    atomic_write_text_with(path, text, REPLACE_RETRIES, Duration::from_millis(50), |a, b| std::fs::rename(a, b))
}

/// [`atomic_write_text`] with the retry count, base delay and rename function given (for tests).
pub fn atomic_write_text_with(
    path: &Path,
    text: &str,
    retries: u32,
    delay: Duration,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".awaito-tmp");
    let tmp = path.with_file_name(name);
    let guard = TempGuard(tmp.clone());
    std::fs::write(&tmp, text.as_bytes())?;
    let tries = retries.max(1);
    let mut attempt = 0;
    loop {
        match rename(&tmp, path) {
            Ok(()) => {
                drop(guard);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt + 1 < tries => {
                std::thread::sleep(delay * 2u32.saturating_pow(attempt));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}
