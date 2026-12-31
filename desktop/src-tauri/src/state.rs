//! What the app saves between launches: the repos it last found (so the first paint needs no scan), the
//! repo being shown, repos added by hand and the GitHub login chosen per owner. Never a token.
//!
//! Keys this version does not know are skipped, so files from versions that saved pins and mutes still load.

use std::collections::BTreeMap;
use std::path::Path;

use awaito_cli::api::{RepoSummary, is_valid_login};
use awaito_sessions::paths::{AgentFolders, folder_key};
use serde::{Deserialize, Serialize};

use crate::folders::{self, ExtraFolder, FolderRow, ShellFolders};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// Before multi-repo the app kept one repo. Read once and moved into `added`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_repo: Option<String>,
    /// all | repo:<root>
    pub view: String,
    /// Roots picked in the "Add repo" dialog.
    pub added: Vec<String>,
    /// Lowercase owner to the login its cards post as, where the user changed the default.
    pub owner_logins: BTreeMap<String, String>,
    /// The repos from the last scan, painted first on the next launch.
    pub repos: Vec<RepoSummary>,
    /// What the login shell set `CLAUDE_CONFIG_DIR` and `CODEX_HOME` to, used at once on the next launch.
    pub shell_folders: ShellFolders,
    /// Shell folders the user turned off in Settings.
    pub shell_off: Vec<String>,
    /// Agent folders added in Settings.
    pub extra_folders: Vec<ExtraFolder>,
}

impl Saved {
    /// Read the saved state; a missing or broken file gives the defaults. An old `last_repo` becomes an added
    /// repo and its view. A view this version does not have (older ones could show one owner) becomes `all`.
    pub fn load(path: &Path) -> Saved {
        let mut s: Saved = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if let Some(old) = s.last_repo.take().filter(|r| !r.is_empty()) {
            if !s.added.contains(&old) {
                s.added.push(old.clone());
            }
            if s.view.is_empty() {
                s.view = format!("repo:{old}");
            }
        }
        if !s.view.starts_with("repo:") {
            s.view = "all".into();
        }
        s.owner_logins.retain(|o, l| is_valid_login(o) && is_valid_login(l));
        s
    }

    /// Write the state (through a temp file, so a crash never leaves half a file).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)
    }

    /// Every repo root the app knows: scanned or added.
    pub fn known_roots(&self) -> Vec<String> {
        let mut out: Vec<String> = self.repos.iter().map(|r| r.root.clone()).collect();
        for a in &self.added {
            if !out.contains(a) {
                out.push(a.clone());
            }
        }
        out
    }

    /// Set the view. `all` or `repo:<known root>`; anything else is refused.
    pub fn set_view(&mut self, view: &str) -> bool {
        let ok = view == "all"
            || view.strip_prefix("repo:").is_some_and(|r| self.known_roots().iter().any(|k| k == r));
        if ok {
            self.view = view.to_string();
        }
        ok
    }

    /// Every agent folder for Settings, with its source.
    pub fn folder_rows(&self, defaults: &AgentFolders) -> Vec<FolderRow> {
        folders::folder_rows(defaults, &self.shell_folders, &self.shell_off, &self.extra_folders)
    }

    /// The folders to search for sessions.
    pub fn agent_folders(&self, defaults: &AgentFolders) -> AgentFolders {
        folders::effective(&self.folder_rows(defaults))
    }

    /// Forget an added folder. False when it was not added.
    pub fn remove_extra_folder(&mut self, path: &str) -> bool {
        let key = folder_key(Path::new(path));
        let before = self.extra_folders.len();
        self.extra_folders.retain(|e| e.path != path && folder_key(Path::new(&e.path)) != key);
        self.extra_folders.len() != before
    }

    /// Turn a shell folder on or off. False when the shell gave no such folder.
    pub fn set_shell_folder(&mut self, path: &str, on: bool) -> bool {
        let known = [&self.shell_folders.claude, &self.shell_folders.codex].iter().any(|v| v.as_deref() == Some(path));
        if !known {
            return false;
        }
        self.shell_off.retain(|o| o != path);
        if !on {
            self.shell_off.push(path.to_string());
        }
        true
    }

    /// Choose the login for `owner`, or go back to the default with None. False for an invalid value.
    pub fn set_owner_login(&mut self, owner: &str, login: Option<&str>) -> bool {
        if !is_valid_login(owner) || login.is_some_and(|l| !is_valid_login(l)) {
            return false;
        }
        match login {
            Some(l) => self.owner_logins.insert(owner.to_lowercase(), l.to_string()),
            None => self.owner_logins.remove(&owner.to_lowercase()),
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("awaito-desktop-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.json")
    }

    #[test]
    fn repos_view_and_logins_survive_a_restart() {
        let p = tmp_file("roundtrip");
        let mut s = Saved::load(&p);
        assert_eq!(s.view, "all");
        s.repos = vec![RepoSummary { root: "/w/frontend".into(), name: "frontend".into(), ..Default::default() }];
        assert!(s.set_owner_login("Acme", Some("acme-dev")));
        assert!(s.set_view("repo:/w/frontend"));
        s.save(&p).unwrap();
        let back = Saved::load(&p);
        assert_eq!(back, s);
        assert_eq!(back.owner_logins.get("acme").map(String::as_str), Some("acme-dev"));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("last_repo"), "{text}");
    }

    #[test]
    fn a_file_with_pins_mutes_and_an_owner_view_still_loads() {
        let p = tmp_file("pins");
        std::fs::write(
            &p,
            r#"{"view":"owner:acme","pinned":["/w/docs"],"muted":["/w/old"],"added":["/w/docs"],
                "owner_logins":{"acme":"acme-dev"},
                "repos":[{"root":"/w/docs","name":"docs","owner":"acme","pinned":true,"muted":false,"sessions":2},
                         {"root":"/w/old","name":"old","owner":"acme","pinned":false,"muted":true,"last_activity":9.0}]}"#,
        )
        .unwrap();
        let s = Saved::load(&p);
        assert_eq!(s.view, "all");
        assert_eq!(s.added, ["/w/docs"]);
        assert_eq!(s.owner_logins.get("acme").map(String::as_str), Some("acme-dev"));
        assert_eq!(s.known_roots(), ["/w/docs", "/w/old"], "a repo muted in an older version is listed again");
        s.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("pinned") && !text.contains("muted"), "{text}");
        assert_eq!(Saved::load(&p), s);
    }

    #[test]
    fn agent_folders_survive_a_restart() {
        let p = tmp_file("folders");
        let dir = p.parent().unwrap();
        let work = dir.join("claude-work");
        let ci = dir.join("codex-ci");
        std::fs::create_dir_all(work.join("projects")).unwrap();
        std::fs::create_dir_all(ci.join("sessions")).unwrap();
        let work_s = work.to_string_lossy().into_owned();
        let mut s = Saved::load(&p);
        s.shell_folders = ShellFolders { claude: Some(work_s.clone()), codex: None };
        s.extra_folders.push(ExtraFolder { agent: "codex".into(), path: ci.to_string_lossy().into_owned() });
        assert!(s.set_shell_folder(&work_s, false));
        assert!(!s.set_shell_folder("/not/from/the/shell", false));
        s.save(&p).unwrap();
        let mut back = Saved::load(&p);
        assert_eq!(back, s);
        let none = AgentFolders::default();
        let rows = back.folder_rows(&none);
        assert_eq!(rows.iter().map(|r| (r.source, r.on)).collect::<Vec<_>>(), [("shell", false), ("added", true)]);
        assert!(back.agent_folders(&none).claude.is_empty());
        assert_eq!(back.agent_folders(&none).codex, std::slice::from_ref(&ci));
        assert!(back.set_shell_folder(&work_s, true));
        assert_eq!(back.agent_folders(&none).claude, std::slice::from_ref(&work));
        assert!(back.remove_extra_folder(&ci.join("sessions").join("..").to_string_lossy()), "removed by real path");
        assert!(!back.remove_extra_folder(&ci.to_string_lossy()));
        assert!(back.agent_folders(&none).codex.is_empty());
    }

    #[test]
    fn the_old_single_repo_moves_into_added() {
        let p = tmp_file("legacy");
        std::fs::write(&p, r#"{"last_repo":"/w/frontend"}"#).unwrap();
        let s = Saved::load(&p);
        assert_eq!(s.added, ["/w/frontend"]);
        assert_eq!(s.view, "repo:/w/frontend");
        assert_eq!(s.last_repo, None);
        std::fs::write(&p, "not json").unwrap();
        assert_eq!(Saved::load(&p).view, "all");
    }

    #[test]
    fn views_and_logins_are_validated() {
        let mut s = Saved { added: vec!["/w/frontend".into()], view: "all".into(), ..Default::default() };
        assert!(s.set_view("repo:/w/frontend"));
        assert!(!s.set_view("owner:acme"), "one owner is no longer a view");
        assert!(!s.set_view("repo:/etc"), "only known repos");
        assert!(!s.set_view("everything"));
        assert_eq!(s.view, "repo:/w/frontend");
        assert!(!s.set_owner_login("acme", Some("a b")));
        assert!(!s.set_owner_login("--x", Some("acme-dev")));
        assert!(s.set_owner_login("acme", Some("acme-dev")));
        assert!(s.set_owner_login("ACME", None));
        assert!(s.owner_logins.is_empty());
        // A hand-edited file with a bad login drops it on load.
        let p = tmp_file("badlogin");
        std::fs::write(&p, r#"{"owner_logins":{"acme":"x;y","globex":"globex-ci"}}"#).unwrap();
        let l = Saved::load(&p);
        assert_eq!(l.owner_logins.len(), 1);
        assert_eq!(l.owner_logins.get("globex").map(String::as_str), Some("globex-ci"));
    }
}
