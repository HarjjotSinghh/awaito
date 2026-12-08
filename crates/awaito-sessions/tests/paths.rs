//! Port of cli/tests/test_paths.py plus the AtomicWrite checks from test_review_fixes.py. Env-var
//! tests use the explicit-input variants so no test mutates the process environment.

use awaito_sessions::paths::*;
use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[test]
fn normalize_macos_and_linux() {
    assert_eq!(normalize_cwd("/Users/dev/repo/"), "/Users/dev/repo");
    assert_eq!(normalize_cwd("/home/dev/repo/./src/.."), "/home/dev/repo");
    assert_eq!(normalize_cwd("/"), "/");
}

#[test]
fn normalize_file_url() {
    assert_eq!(normalize_cwd("file:///Users/dev/my%20repo"), "/Users/dev/my repo");
    assert_eq!(normalize_cwd("file:///C:/Users/dev/repo"), "C:/Users/dev/repo");
}

#[test]
fn normalize_windows() {
    assert_eq!(normalize_cwd("C:\\Users\\dev\\repo"), "C:/Users/dev/repo");
    assert_eq!(normalize_cwd("c:\\Users\\dev\\repo\\"), "C:/Users/dev/repo");
    assert_eq!(normalize_cwd("C:\\"), "C:/");
    assert_eq!(normalize_cwd("D:/work/../repo"), "D:/repo");
}

#[test]
fn wsl_mapping() {
    assert_eq!(wsl_to_windows("/mnt/c/Users/dev/repo").as_deref(), Some("C:/Users/dev/repo"));
    assert_eq!(windows_to_wsl("C:\\Users\\dev\\repo").as_deref(), Some("/mnt/c/Users/dev/repo"));
    assert_eq!(wsl_to_windows("/home/dev"), None);
    assert_eq!(windows_to_wsl("/home/dev"), None);
}

#[test]
fn same_path_across_forms() {
    assert!(same_path(Some("C:\\Users\\dev\\repo"), Some("c:/users/DEV/repo/")));
    assert!(same_path(Some("/mnt/c/Users/dev/repo"), Some("C:\\Users\\dev\\repo")));
    assert!(!same_path(Some("/Users/dev/repo"), Some("/Users/dev/repo2")));
    if !host_is_windows() {
        assert!(!same_path(Some("/Users/dev/Repo"), Some("/Users/dev/repo")));
    }
}

#[test]
fn is_within_cases() {
    assert!(is_within(Some("/Users/dev/repo/src"), Some("/Users/dev/repo")));
    assert!(!is_within(Some("/Users/dev/repo2"), Some("/Users/dev/repo")));
    assert!(is_within(Some("/mnt/c/Users/dev/repo/app"), Some("C:\\Users\\dev\\repo")));
    assert!(!is_within(None, Some("/x")));
}

#[cfg(unix)]
#[test]
fn symlink_resolved() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(normalize_cwd(&link.to_string_lossy()), normalize_cwd(&real.to_string_lossy()));
}

#[test]
fn slug_encoding() {
    assert_eq!(claude_project_slug("/Users/foo/bar"), "-Users-foo-bar");
    assert_eq!(claude_project_slug("C:\\Users\\foo"), "C--Users-foo");
    assert_eq!(claude_project_slug("/home/me/my.app_v2"), "-home-me-my-app-v2");
}

// ---------------------------------------------------------------- project dirs

struct Proj {
    _tmp: tempfile::TempDir,
    cfg: PathBuf,
}

impl Proj {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("claude");
        std::fs::create_dir_all(cfg.join("projects")).unwrap();
        Proj { _tmp: tmp, cfg }
    }

    fn add(&self, slug: &str, cwd: Option<&str>) -> PathBuf {
        let d = self.cfg.join("projects").join(slug);
        std::fs::create_dir(&d).unwrap();
        if let Some(c) = cwd {
            let line = serde_json::json!({"type": "user", "cwd": c}).to_string() + "\n";
            std::fs::write(d.join("s1.jsonl"), line).unwrap();
        }
        d
    }

    fn find(&self, cwd: &str, scan: bool) -> Vec<PathBuf> {
        claude_project_dir_candidates(cwd, Some(std::slice::from_ref(&self.cfg)), scan, 300)
    }
}

#[test]
fn project_dir_mac_linux_direct() {
    let p = Proj::new();
    let d = p.add("-Users-dev-repo", None);
    assert_eq!(p.find("/Users/dev/repo", true), vec![d]);
    let d2 = p.add("-home-dev-repo", None);
    assert_eq!(p.find("/home/dev/repo/", true), vec![d2]);
}

#[test]
fn project_dir_windows_direct() {
    let p = Proj::new();
    let d = p.add("C--Users-dev-repo", None);
    assert_eq!(p.find("C:\\Users\\dev\\repo", true), vec![d.clone()]);
    assert_eq!(p.find("c:/Users/dev/repo", true), vec![d]);
}

#[test]
fn project_dir_wsl_finds_windows_project() {
    let p = Proj::new();
    let d = p.add("C--Users-dev-repo", None);
    assert!(p.find("/mnt/c/Users/dev/repo", true).contains(&d));
}

#[test]
fn project_dir_scan_fallback_by_cwd() {
    let p = Proj::new();
    let d = p.add("-some-shortened-name-abc123", Some("/Users/dev/very/long/repo"));
    p.add("-other", Some("/Users/dev/other"));
    assert_eq!(p.find("/Users/dev/very/long/repo", true), vec![d]);
    assert!(p.find("/Users/dev/very/long/repo", false).is_empty());
}

// ---------------------------------------------------------------- data dirs

#[test]
fn awaito_dir_override() {
    let home = Path::new("/h");
    assert_eq!(awaito_data_dir_from(Some("/x/awaito"), None, home, false), PathBuf::from("/x/awaito"));
    assert_eq!(awaito_data_dir_from(Some("/x/awaito"), Some("/fake/Local"), home, true), PathBuf::from("/x/awaito"));
}

#[test]
fn awaito_dir_defaults() {
    let home = Path::new("/h");
    assert_eq!(awaito_data_dir_from(None, None, home, false), home.join(".awaito"));
    assert_eq!(awaito_data_dir_from(Some(""), None, home, false), home.join(".awaito"));
    let win = awaito_data_dir_from(None, None, home, true);
    assert!(win.to_string_lossy().to_lowercase().ends_with("awaito"));
}

#[test]
fn awaito_dir_windows_localappdata() {
    assert_eq!(awaito_data_dir_from(None, Some("/fake/Local"), Path::new("/h"), true),
               Path::new("/fake/Local").join("awaito"));
}

#[test]
fn live_dirs_have_expected_tails() {
    // Reads the real environment without changing it.
    assert!(codex_sessions_dir().ends_with("sessions"));
    assert!(hook_sessions_dir().ends_with(Path::new("handoff").join("sessions")));
    assert!(!claude_config_dirs().is_empty());
}

#[test]
fn repo_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("r");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("a").join("b")).unwrap();
    assert_eq!(find_repo_root(&root.join("a").join("b").to_string_lossy()),
               Some(normalize_cwd(&root.to_string_lossy())));
}

// ---------------------------------------------------------------- atomic writes (review fixes)

struct Target {
    tmp: tempfile::TempDir,
    path: PathBuf,
}

fn target() -> Target {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    std::fs::write(&path, "old\n").unwrap();
    Target { tmp, path }
}

impl Target {
    fn leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.tmp.path()).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".awaito-tmp"))
            .collect()
    }
}

fn locked() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "locked")
}

#[test]
fn atomic_write_retries_permission_error() {
    let t = target();
    let calls = Cell::new(0);
    atomic_write_text_with(&t.path, "new\n", REPLACE_RETRIES, Duration::ZERO, |a, b| {
        calls.set(calls.get() + 1);
        if calls.get() <= 2 { Err(locked()) } else { std::fs::rename(a, b) }
    }).unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(std::fs::read_to_string(&t.path).unwrap(), "new\n");
    assert!(t.leftovers().is_empty());
}

#[test]
fn atomic_write_gives_up_and_cleans_tmp() {
    let t = target();
    let calls = Cell::new(0);
    let err = atomic_write_text_with(&t.path, "new\n", 3, Duration::ZERO, |_, _| {
        calls.set(calls.get() + 1);
        Err(locked())
    }).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(calls.get(), 3);
    assert_eq!(std::fs::read_to_string(&t.path).unwrap(), "old\n");
    assert!(t.leftovers().is_empty());
}

#[test]
fn atomic_write_plain() {
    let t = target();
    atomic_write_text(&t.path, "fresh\n").unwrap();
    assert_eq!(std::fs::read_to_string(&t.path).unwrap(), "fresh\n");
    assert!(t.leftovers().is_empty());
}

#[test]
fn agent_folders_dedupe_by_real_path() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let a = t.join("claude-a");
    let b = t.join("claude-b");
    std::fs::create_dir_all(a.join("projects")).unwrap();
    std::fs::create_dir_all(b.join("projects")).unwrap();
    // The same folder spelled with `..`, a missing folder twice, and a real repeat.
    let a_again = t.join("claude-b").join("..").join("claude-a");
    let missing = t.join("nowhere");
    let got = dedupe_dirs([a.clone(), b.clone(), a_again, missing.clone(), missing.clone(), a.clone()]);
    assert_eq!(got, vec![a.clone(), b.clone(), missing]);
    #[cfg(unix)]
    {
        let link = t.join("link-to-b");
        std::os::unix::fs::symlink(&b, &link).unwrap();
        assert_eq!(dedupe_dirs([b.clone(), link]), vec![b.clone()]);
    }
    let f = AgentFolders { claude: vec![a.clone(), b.clone(), a.clone()], codex: vec![t.join("codex"), t.join("codex")] }
        .deduped();
    assert_eq!(f.claude, vec![a.clone(), b.clone()]);
    assert_eq!(f.codex_sessions_dirs(), vec![t.join("codex").join("sessions")]);
    assert_eq!(
        f.session_roots(),
        vec![a.join("projects"), b.join("projects"), t.join("codex").join("sessions")]
    );
    // The defaults always come first, extras after them.
    let with = AgentFolders::with_extra(&AgentFolders { claude: vec![a.clone()], codex: vec![] });
    assert_eq!(with.claude.last(), Some(&a));
    assert_eq!(with.claude[..with.claude.len() - 1], AgentFolders::defaults().deduped().claude[..]);
}

#[test]
fn agent_folders_are_checked_by_their_marker_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let claude = t.join("cfg");
    let codex = t.join("home");
    std::fs::create_dir_all(claude.join("projects")).unwrap();
    std::fs::create_dir_all(codex.join("sessions")).unwrap();
    std::fs::write(t.join("file"), "x").unwrap();
    assert!(is_agent_folder("claude", &claude));
    assert!(!is_agent_folder("codex", &claude), "a Claude Code folder is not a Codex home");
    assert!(is_agent_folder("codex", &codex));
    assert!(!is_agent_folder("claude", &codex));
    assert!(!is_agent_folder("claude", &t.join("missing")));
    assert!(!is_agent_folder("gemini", &claude), "unknown agents have no folder");
    // A file named like the marker does not count.
    let fake = t.join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    std::fs::write(fake.join("projects"), "not a folder").unwrap();
    assert!(!is_agent_folder("claude", &fake));
    assert_eq!(agent_folder_marker("claude"), Some("projects"));
    assert_eq!(agent_folder_marker("codex"), Some("sessions"));
}
