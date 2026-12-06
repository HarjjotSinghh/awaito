//! `PATH` lookup like Python's `shutil.which`, with `PATHEXT` on Windows so `.cmd`/`.bat` shims resolve.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Full path of `program` on `PATH`, or None.
pub fn which(program: &str) -> Option<PathBuf> {
    which_in(program, env::var_os("PATH"), cfg!(windows), env::var("PATHEXT").ok().as_deref())
}

/// [`which`] with the search path, platform and `PATHEXT` given (for tests).
pub fn which_in(program: &str, path: Option<OsString>, is_windows: bool, pathext: Option<&str>) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let exts: Vec<String> = if is_windows {
        pathext
            .filter(|p| !p.trim().is_empty())
            .unwrap_or(DEFAULT_PATHEXT)
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| e.to_lowercase())
            .collect()
    } else {
        Vec::new()
    };
    let candidates = |base: &Path| -> Vec<PathBuf> {
        if !is_windows {
            return vec![base.to_path_buf()];
        }
        let lower = base.to_string_lossy().to_lowercase();
        if exts.iter().any(|e| lower.ends_with(e.as_str())) {
            return vec![base.to_path_buf()];
        }
        exts.iter().map(|e| PathBuf::from(format!("{}{}", base.to_string_lossy(), e))).collect()
    };
    let has_dir = program.contains('/') || (is_windows && program.contains('\\'));
    if has_dir {
        return candidates(Path::new(program)).into_iter().find(|p| is_executable(p, is_windows));
    }
    let path = path?;
    for dir in env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = candidates(&dir.join(program)).into_iter().find(|p| is_executable(p, is_windows)) {
            return Some(found);
        }
    }
    None
}

fn is_executable(p: &Path, is_windows: bool) -> bool {
    let Ok(meta) = p.metadata() else { return false };
    if !meta.is_file() {
        return false;
    }
    if is_windows {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs;

    fn touch(p: &Path) {
        fs::write(p, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn windows_pathext_resolves_cmd_shim() {
        let tmp = TempDir::new("which");
        touch(&tmp.path().join("code.cmd"));
        let path = Some(tmp.path().as_os_str().to_os_string());
        let found = which_in("code", path.clone(), true, Some(".EXE;.CMD")).unwrap();
        assert_eq!(found, tmp.path().join("code.cmd"));
        assert_eq!(which_in("code.cmd", path.clone(), true, None).unwrap(), tmp.path().join("code.cmd"));
        assert!(which_in("subl", path, true, None).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn posix_needs_exec_bit() {
        let tmp = TempDir::new("which2");
        touch(&tmp.path().join("ed1"));
        fs::write(tmp.path().join("plain"), "x").unwrap();
        let path = Some(tmp.path().as_os_str().to_os_string());
        assert_eq!(which_in("ed1", path.clone(), false, None).unwrap(), tmp.path().join("ed1"));
        assert!(which_in("plain", path, false, None).is_none());
        let abs = tmp.path().join("ed1");
        assert_eq!(which_in(abs.to_str().unwrap(), None, false, None).unwrap(), abs);
        assert!(which_in("", None, false, None).is_none());
    }
}
