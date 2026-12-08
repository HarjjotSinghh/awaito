//! An app opened from Finder, the Dock or a desktop launcher gets a short `PATH` (on macOS, launchd's
//! `/usr/bin:/bin:/usr/sbin:/sbin`), so `gh` and `awaito` installed with Homebrew, MacPorts or cargo are not
//! found. At startup, before any other thread runs, the usual install folders that exist are added to the
//! end of `PATH`, so the user's own order still wins.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Install folders that a launcher's `PATH` usually lacks.
pub fn extra_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> =
        ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin", "/home/linuxbrew/.linuxbrew/bin"]
            .iter()
            .map(PathBuf::from)
            .collect();
    if let Some(h) = home {
        v.push(h.join(".cargo/bin"));
        v.push(h.join(".local/bin"));
    }
    v
}

/// `path` with each folder of `extra` that exists and is missing added at the end. None when nothing changes.
pub fn widened(path: Option<OsString>, extra: &[PathBuf], exists: impl Fn(&Path) -> bool) -> Option<OsString> {
    let mut parts: Vec<PathBuf> = path.as_deref().map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    let before = parts.len();
    for d in extra {
        if exists(d) && !parts.iter().any(|p| p == d) {
            parts.push(d.clone());
        }
    }
    if parts.len() == before {
        return None;
    }
    std::env::join_paths(parts).ok()
}

/// Widen this process's `PATH`. Call it first in `main`, before Tauri or any other thread starts.
pub fn widen_path() {
    if cfg!(windows) {
        return;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(p) = widened(std::env::var_os("PATH"), &extra_dirs(home.as_deref()), |d| d.is_dir()) {
        // SAFETY: runs at the top of main while the process has one thread, so nothing reads the environment
        // at the same time.
        unsafe { std::env::set_var("PATH", p) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn adds_missing_folders_that_exist_at_the_end() {
        let extra = [p("/opt/homebrew/bin"), p("/nowhere/bin"), p("/usr/local/bin")];
        let out = widened(Some("/usr/bin:/bin".into()), &extra, |d| d != Path::new("/nowhere/bin")).unwrap();
        assert_eq!(out, OsString::from("/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"));
    }

    #[test]
    fn keeps_order_and_skips_folders_already_there() {
        let extra = [p("/opt/homebrew/bin")];
        assert_eq!(widened(Some("/opt/homebrew/bin:/usr/bin".into()), &extra, |_| true), None);
    }

    #[test]
    fn no_path_at_all() {
        let out = widened(None, &[p("/usr/local/bin")], |_| true).unwrap();
        assert_eq!(out, OsString::from("/usr/local/bin"));
    }

    #[test]
    fn home_folders_are_listed() {
        let d = extra_dirs(Some(Path::new("/Users/x")));
        assert!(d.contains(&p("/Users/x/.cargo/bin")) && d.contains(&p("/opt/homebrew/bin")));
    }
}
