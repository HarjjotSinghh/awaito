//! What the app saves between launches: the inbox it last showed (so the first paint needs no scan), the
//! current view, pins, mutes, repos added by hand and the GitHub login chosen per owner. Never a token.

use std::collections::BTreeMap;
use std::path::Path;

use awaito_cli::api::{RepoPrefs, RepoSummary, is_valid_login};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// Before multi-repo the app kept one repo. Read once and moved into `added`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_repo: Option<String>,
    /// all | owner:<owner> | repo:<root>
    pub view: String,
    #[serde(flatten)]
    pub prefs: RepoPrefs,
    /// Roots picked in the "Add repo" dialog.
    pub added: Vec<String>,
    /// Lowercase owner to the login its cards post as, where the user changed the default.
    pub owner_logins: BTreeMap<String, String>,
    /// The inbox from the last scan, painted first on the next launch.
    pub repos: Vec<RepoSummary>,
}

impl Saved {
    /// Read the saved state; a missing or broken file gives the defaults. An old `last_repo` becomes an added
    /// repo and its view.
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
        if s.view.is_empty() {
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

    /// Set the view. `all`, `owner:<login>` or `repo:<known root>`; anything else is refused.
    pub fn set_view(&mut self, view: &str) -> bool {
        let ok = view == "all"
            || view.strip_prefix("owner:").is_some_and(is_valid_login)
            || view.strip_prefix("repo:").is_some_and(|r| self.known_roots().iter().any(|k| k == r));
        if ok {
            self.view = view.to_string();
        }
        ok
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
    fn pins_mutes_and_logins_survive_a_restart() {
        let p = tmp_file("roundtrip");
        let mut s = Saved::load(&p);
        assert_eq!(s.view, "all");
        s.repos = vec![RepoSummary { root: "/w/frontend".into(), name: "frontend".into(), ..Default::default() }];
        assert!(s.prefs.set("/w/frontend", "pin", true));
        assert!(s.prefs.set("/w/api", "mute", true));
        assert!(s.set_owner_login("Acme", Some("acme-dev")));
        assert!(s.set_view("repo:/w/frontend"));
        s.save(&p).unwrap();
        let back = Saved::load(&p);
        assert_eq!(back, s);
        assert_eq!(back.prefs.pinned, ["/w/frontend"]);
        assert_eq!(back.prefs.muted, ["/w/api"]);
        assert_eq!(back.owner_logins.get("acme").map(String::as_str), Some("acme-dev"));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"pinned\"") && !text.contains("last_repo"), "{text}");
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
        assert!(s.set_view("owner:acme"));
        assert!(!s.set_view("owner:--evil"));
        assert!(!s.set_view("repo:/etc"), "only known repos");
        assert!(!s.set_view("everything"));
        assert_eq!(s.view, "owner:acme");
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
