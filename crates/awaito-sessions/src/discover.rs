//! Find the repos this machine's agents worked in lately, with no setup.
//!
//! Claude Code keeps one folder per launch directory under `<config>/projects`; the newest transcript in a
//! folder names its `cwd` in its first lines. Codex writes one rollout per session under
//! `sessions/YYYY/MM/DD`, with the `cwd` in its first line. Only those heads are read, and each read is cached
//! by the file's modification time, so a second scan opens no transcript that has not changed.
//!
//! Each folder is then resolved to its repo through the repo's common git dir, so a linked worktree and a
//! subfolder fold into the same repo as the main checkout. Folders that no longer exist are skipped. No git
//! process runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hooks::common_git_dir;
use crate::paths::{
    AgentFolders, claude_config_dirs, codex_sessions_dir, find_repo_root, first_cwd, mtime, normalize_cwd,
    resolve_lenient, strip_file_url,
};
use crate::pyjson::get;
use crate::sessions::codex_meta;

/// How far back a session counts, in days.
pub const DEFAULT_DAYS: u64 = 30;

/// A transcript head already read: the file's mtime when it was read, and the `cwd` it named.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedCwd {
    pub mtime: f64,
    pub cwd: Option<String>,
}

/// What earlier scans read. Keyed by folder (Claude Code) or file (Codex). Entries not seen in the last scan
/// are dropped, so the cache never grows past the 30-day window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryCache {
    pub claude: HashMap<String, CachedCwd>,
    pub codex: HashMap<String, CachedCwd>,
}

/// Where and how far back [`discover_repos`] looks. `None` folders use this machine's defaults.
#[derive(Debug, Clone)]
pub struct DiscoverOptions {
    pub claude_config_dirs: Option<Vec<PathBuf>>,
    /// Codex `sessions` folders (one per Codex home).
    pub codex_roots: Option<Vec<PathBuf>>,
    pub days: u64,
    /// Epoch seconds to count back from; None is now.
    pub now: Option<f64>,
}

impl Default for DiscoverOptions {
    fn default() -> Self {
        DiscoverOptions { claude_config_dirs: None, codex_roots: None, days: DEFAULT_DAYS, now: None }
    }
}

impl DiscoverOptions {
    /// Look in exactly these agent folders.
    pub fn in_folders(folders: &AgentFolders) -> Self {
        DiscoverOptions {
            claude_config_dirs: Some(folders.claude.clone()),
            codex_roots: Some(folders.codex_sessions_dirs()),
            ..Default::default()
        }
    }
}

/// One repo found from session folders.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FoundRepo {
    /// The main checkout when it still exists, else the newest checkout a session ran in.
    pub root: String,
    /// The shared git dir: the key that merges worktrees and subfolders.
    pub common_dir: String,
    /// `remote.origin.url` from the repo's git config, when set.
    pub origin_url: Option<String>,
    /// Sessions in the window, across every checkout and subfolder.
    pub sessions: usize,
    /// Epoch seconds of the newest session file.
    pub last_activity: f64,
}

/// Session files per folder: (count, newest mtime).
type FolderHits = HashMap<String, (usize, f64)>;

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn jsonl_in(dir: &Path) -> Vec<(f64, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl") && p.is_file())
        .map(|p| (mtime(&p), p))
        .collect()
}

fn add_hit(hits: &mut FolderHits, cwd: &str, n: usize, newest: f64) {
    let e = hits.entry(normalize_cwd(cwd)).or_insert((0, 0.0));
    e.0 += n;
    e.1 = e.1.max(newest);
}

/// Claude Code: one hit per project folder, named by its newest transcript's `cwd`.
fn claude_hits(dirs: &[PathBuf], cutoff: f64, old: &HashMap<String, CachedCwd>, new: &mut HashMap<String, CachedCwd>, hits: &mut FolderHits) {
    for cfg in dirs {
        let Ok(rd) = std::fs::read_dir(cfg.join("projects")) else { continue };
        for dir in rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            let mut files: Vec<(f64, PathBuf)> = jsonl_in(&dir).into_iter().filter(|(m, _)| *m >= cutoff).collect();
            if files.is_empty() {
                continue;
            }
            files.sort_by(|a, b| b.0.total_cmp(&a.0));
            let newest = files[0].0;
            let key = dir.to_string_lossy().into_owned();
            let cwd = match old.get(&key) {
                Some(c) if c.mtime == newest => c.cwd.clone(),
                // A transcript can open with lines that carry no cwd (a summary, a snapshot); try a few.
                _ => files.iter().take(3).find_map(|(_, f)| first_cwd(f, 60)),
            };
            new.insert(key, CachedCwd { mtime: newest, cwd: cwd.clone() });
            if let Some(c) = cwd {
                add_hit(hits, &c, files.len(), newest);
            }
        }
    }
}

fn sorted_dirs(d: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(d) else { return Vec::new() };
    let mut out: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    out.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    out
}

/// Codex: one hit per rollout, named by its `session_meta` cwd. Every day folder is listed, old ones too: a
/// long session keeps writing to the folder of the day it started, so a rollout begun months ago can still be
/// active. Files are only stat'ed; a rollout is read only when its mtime is in the window and not cached.
fn codex_hits(root: &Path, cutoff: f64, old: &HashMap<String, CachedCwd>, new: &mut HashMap<String, CachedCwd>, hits: &mut FolderHits) {
    let mut files: Vec<(f64, PathBuf)> = jsonl_in(root);
    for y in sorted_dirs(root) {
        for m in sorted_dirs(&y) {
            for d in sorted_dirs(&m) {
                files.extend(jsonl_in(&d));
            }
        }
    }
    for (m, f) in files.into_iter().filter(|(m, _)| *m >= cutoff) {
        let key = f.to_string_lossy().into_owned();
        let cwd = match old.get(&key) {
            Some(c) if c.mtime == m => c.cwd.clone(),
            _ => get(&codex_meta(&f), "cwd").as_str().filter(|c| !c.is_empty()).map(strip_file_url),
        };
        new.insert(key, CachedCwd { mtime: m, cwd: cwd.clone() });
        if let Some(c) = cwd {
            add_hit(hits, &c, 1, m);
        }
    }
}

/// `url` of `[remote "origin"]` in a git config file.
pub fn origin_url(common_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(common_dir.join("config")).ok()?;
    let mut in_origin = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            let inner = t.trim_start_matches('[').trim_end_matches(']').trim();
            in_origin = inner == r#"remote "origin""#;
            continue;
        }
        if in_origin && let Some((k, v)) = t.split_once('=') && k.trim().eq_ignore_ascii_case("url") {
            let v = config_value(v);
            return (!v.is_empty()).then_some(v);
        }
    }
    None
}

/// A git-config value as git reads it: double-quoted parts keep their spaces and comment characters, an
/// unquoted `#` or `;` starts a comment, and `\"`, `\\`, `\t` and `\n` are escapes. Unquoted spaces at the
/// ends are dropped.
fn config_value(raw: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    // Length of `out` up to its last quoted or non-space character, so trailing unquoted spaces are cut.
    let mut keep = 0;
    let mut chars = raw.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            '\\' => {
                match chars.next() {
                    Some('t') => out.push('\t'),
                    Some('n') => out.push('\n'),
                    Some(e) => out.push(e),
                    None => break,
                }
                keep = out.len();
            }
            c => {
                out.push(c);
                if quoted || !c.is_whitespace() {
                    keep = out.len();
                }
            }
        }
    }
    out.truncate(keep);
    out
}

/// Fold session folders into repos. A folder that is gone or not in a git repo is skipped.
/// Where a folder's repo lives: the checkout holding it, the shared git dir that keys the repo, and the main
/// checkout when it still exists.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoKey {
    /// The checkout that holds the folder (a linked worktree or the main checkout).
    pub root: String,
    /// The shared git dir, resolved: one value for every checkout and subfolder of a repo.
    pub key: String,
    /// The main checkout, when the repo has one and it exists.
    pub main: Option<String>,
    pub common: PathBuf,
}

impl RepoKey {
    /// The root the inbox shows: the main checkout when it exists, else the folder's own checkout.
    pub fn inbox_root(&self) -> String {
        self.main.clone().unwrap_or_else(|| self.root.clone())
    }
}

/// The repo of `folder`, keyed by its common git dir. None outside a repo, and for a worktree whose repo was
/// deleted or archived (its `.git` file still points at the gone repo). No git process runs.
pub fn repo_key(folder: &str) -> Option<RepoKey> {
    let root = find_repo_root(folder)?;
    let common = common_git_dir(&root).filter(|c| c.is_dir())?;
    let key = resolve_lenient(&common).to_string_lossy().into_owned();
    let main = (common.file_name().is_some_and(|f| f == ".git"))
        .then(|| common.parent().map(Path::to_path_buf))
        .flatten()
        .filter(|p| p.is_dir())
        .map(|p| normalize_cwd(&p.to_string_lossy()));
    Some(RepoKey { root, key, main, common })
}

fn fold(hits: FolderHits) -> Vec<FoundRepo> {
    let mut repos: HashMap<String, (FoundRepo, f64)> = HashMap::new();
    for (folder, (n, newest)) in hits {
        if folder.is_empty() || !Path::new(&folder).is_dir() {
            continue;
        }
        let Some(RepoKey { root, key, main, common }) = repo_key(&folder) else { continue };
        let e = repos.entry(key.clone()).or_insert_with(|| {
            (
                FoundRepo {
                    root: main.clone().unwrap_or_else(|| root.clone()),
                    origin_url: origin_url(&common),
                    common_dir: key,
                    ..Default::default()
                },
                -1.0,
            )
        });
        e.0.sessions += n;
        e.0.last_activity = e.0.last_activity.max(newest);
        // No main checkout (a bare repo): name the repo by its most recently used checkout.
        if main.is_none() && newest > e.1 {
            e.0.root = root;
            e.1 = newest;
        }
    }
    let mut out: Vec<FoundRepo> = repos.into_values().map(|(r, _)| r).collect();
    out.sort_by(|a, b| b.last_activity.total_cmp(&a.last_activity).then_with(|| a.root.cmp(&b.root)));
    out
}

/// Repos with Claude Code or Codex sessions in the last `opts.days` days, newest activity first. `cache` is
/// read and then replaced with what this scan saw.
pub fn discover_repos(opts: &DiscoverOptions, cache: &mut DiscoveryCache) -> Vec<FoundRepo> {
    let cutoff = opts.now.unwrap_or_else(now_secs) - opts.days as f64 * 86_400.0;
    let dirs = opts.claude_config_dirs.clone().unwrap_or_else(claude_config_dirs);
    let codex_roots = opts.codex_roots.clone().unwrap_or_else(|| vec![codex_sessions_dir()]);
    let mut hits = FolderHits::new();
    let mut next = DiscoveryCache::default();
    claude_hits(&dirs, cutoff, &cache.claude, &mut next.claude, &mut hits);
    for root in &codex_roots {
        codex_hits(root, cutoff, &cache.codex, &mut next.codex, &mut hits);
    }
    *cache = next;
    fold(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn write(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn age(p: &Path, days: u64) {
        let f = fs::File::options().write(true).open(p).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400)).unwrap();
    }

    /// A main checkout at `<tmp>/acme-frontend` with origin acme/frontend and one linked worktree.
    fn fixture(tmp: &Path) -> (PathBuf, PathBuf) {
        let main = tmp.join("acme-frontend");
        fs::create_dir_all(main.join("src/app")).unwrap();
        write(&main.join(".git/config"), "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:acme/frontend.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n");
        write(&main.join(".git/HEAD"), "ref: refs/heads/main\n");
        let wt = tmp.join("wt/feature");
        fs::create_dir_all(&wt).unwrap();
        let wt_git = main.join(".git/worktrees/feature");
        write(&wt_git.join("commondir"), "../..\n");
        write(&wt_git.join("gitdir"), &format!("{}\n", wt.join(".git").display()));
        write(&wt_git.join("HEAD"), "ref: refs/heads/feature\n");
        write(&wt.join(".git"), &format!("gitdir: {}\n", wt_git.display()));
        (main, wt)
    }

    fn claude_line(cwd: &Path) -> String {
        format!("{{\"type\":\"user\",\"cwd\":{}}}\n", serde_json::to_string(&cwd.to_string_lossy()).unwrap())
    }

    fn codex_line(cwd: &Path) -> String {
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"r1\",\"cwd\":{}}}}}\n",
            serde_json::to_string(&cwd.to_string_lossy()).unwrap()
        )
    }

    #[test]
    fn skips_worktrees_whose_repo_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let orphan = t.join("wt/orphan");
        fs::create_dir_all(&orphan).unwrap();
        write(&orphan.join(".git"), &format!("gitdir: {}\n", t.join("deleted-repo/.git/worktrees/orphan").display()));
        let cfg = t.join("claude");
        write(&cfg.join("projects/o/s1.jsonl"), &claude_line(&orphan));
        let opts = DiscoverOptions {
            claude_config_dirs: Some(vec![cfg]),
            codex_roots: Some(vec![t.join("codex")]),
            ..Default::default()
        };
        assert!(discover_repos(&opts, &mut DiscoveryCache::default()).is_empty());
    }

    #[test]
    fn finds_repos_merges_worktrees_and_skips_missing_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let (main, wt) = fixture(t);
        let other = t.join("beta-api");
        write(&other.join(".git/config"), "[remote \"upstream\"]\n\turl = https://github.com/beta/api\n");
        let cfg = t.join("claude");
        // main checkout subfolder: 2 sessions; the worktree: 1 session; a deleted folder; a non-repo folder
        write(&cfg.join("projects/a/s1.jsonl"), &claude_line(&main.join("src/app")));
        write(&cfg.join("projects/a/s2.jsonl"), &claude_line(&main.join("src/app")));
        write(&cfg.join("projects/b/s3.jsonl"), &claude_line(&wt));
        write(&cfg.join("projects/c/s4.jsonl"), &claude_line(&t.join("gone/repo")));
        fs::create_dir_all(t.join("plain")).unwrap();
        write(&cfg.join("projects/d/s5.jsonl"), &claude_line(&t.join("plain")));
        // an old session is outside the window
        write(&cfg.join("projects/e/s6.jsonl"), &claude_line(&other));
        age(&cfg.join("projects/e/s6.jsonl"), 45);
        // Codex: one rollout in the worktree, one in the other repo (a future day folder, so the test never ages out)
        let codex = t.join("codex");
        write(&codex.join("2999/01/01/rollout-1.jsonl"), &codex_line(&wt));
        write(&codex.join("2999/01/02/rollout-2.jsonl"), &codex_line(&other));
        let opts = DiscoverOptions {
            claude_config_dirs: Some(vec![cfg.clone()]),
            codex_roots: Some(vec![codex.clone()]),
            ..Default::default()
        };
        let mut cache = DiscoveryCache::default();
        let repos = discover_repos(&opts, &mut cache);
        assert_eq!(repos.len(), 2, "{repos:?}");
        let front = repos.iter().find(|r| r.root == normalize_cwd(&main.to_string_lossy())).expect("main repo");
        assert_eq!(front.sessions, 4); // 2 in a subfolder + 1 worktree (Claude) + 1 worktree (Codex)
        assert_eq!(front.origin_url.as_deref(), Some("git@github.com:acme/frontend.git"));
        let beta = repos.iter().find(|r| r.root == normalize_cwd(&other.to_string_lossy())).expect("beta");
        assert_eq!(beta.sessions, 1);
        assert_eq!(beta.origin_url, None); // only an upstream remote
        assert!(!repos.iter().any(|r| r.root.contains("gone") || r.root.contains("plain")));
        // the old Claude folder is not cached; the others are
        assert_eq!(cache.claude.len(), 4);
        assert_eq!(cache.codex.len(), 2);
    }

    #[test]
    fn finds_repos_in_extra_agent_folders() {
        // Sessions only in a Claude Code folder and a Codex home outside the defaults.
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let (main, wt) = fixture(t);
        let custom_claude = t.join("custom-claude");
        write(&custom_claude.join("projects/a/s1.jsonl"), &claude_line(&main));
        let custom_codex = t.join("custom-codex");
        write(&custom_codex.join("sessions/2999/01/01/rollout-1.jsonl"), &codex_line(&wt));
        let base = AgentFolders { claude: vec![t.join("claude")], codex: vec![t.join("codex")] };
        assert!(discover_repos(&DiscoverOptions::in_folders(&base), &mut DiscoveryCache::default()).is_empty());
        let all = AgentFolders {
            claude: vec![t.join("claude"), custom_claude],
            codex: vec![t.join("codex"), custom_codex],
        };
        let repos = discover_repos(&DiscoverOptions::in_folders(&all), &mut DiscoveryCache::default());
        assert_eq!(repos.len(), 1, "{repos:?}");
        assert_eq!(repos[0].root, normalize_cwd(&main.to_string_lossy()));
        assert_eq!(repos[0].sessions, 2);
    }

    #[test]
    fn a_second_scan_reuses_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let (main, _) = fixture(t);
        let cfg = t.join("claude");
        let f = cfg.join("projects/a/s1.jsonl");
        write(&f, &claude_line(&main));
        let opts = DiscoverOptions { claude_config_dirs: Some(vec![cfg]), codex_roots: Some(vec![t.join("none")]), ..Default::default() };
        let mut cache = DiscoveryCache::default();
        assert_eq!(discover_repos(&opts, &mut cache).len(), 1);
        // Same mtime: the cached cwd wins over the file, so the file is not read again.
        // One project folder, one cache entry. Read its key back rather than rebuilding it: on Windows the
        // test's "projects/a" join mixes separators, so a rebuilt string would not match.
        assert_eq!(cache.claude.len(), 1);
        let key = cache.claude.keys().next().unwrap().clone();
        let other = t.join("elsewhere");
        fs::create_dir_all(other.join(".git")).unwrap();
        cache.claude.get_mut(&key).unwrap().cwd = Some(other.to_string_lossy().into_owned());
        let again = discover_repos(&opts, &mut cache);
        assert_eq!(again[0].root, normalize_cwd(&other.to_string_lossy()));
        // A newer mtime reads the file again.
        cache.claude.get_mut(&key).unwrap().mtime -= 10.0;
        let fresh = discover_repos(&opts, &mut cache);
        assert_eq!(fresh[0].root, normalize_cwd(&main.to_string_lossy()));
    }

    #[test]
    fn origin_url_reads_only_the_origin_section() {
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path().join(".git");
        write(&g.join("config"), "[remote \"fork\"]\n url = https://github.com/me/x\n[remote \"origin\"]\n url = \"https://github.com/acme/x.git\"\n");
        assert_eq!(origin_url(&g).as_deref(), Some("https://github.com/acme/x.git"));
        write(&g.join("config"), "[core]\n");
        assert_eq!(origin_url(&g), None);
    }

    #[test]
    fn origin_url_drops_comments_and_reads_quoted_values() {
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path().join(".git");
        let url = |cfg: &str| {
            write(&g.join("config"), cfg);
            origin_url(&g)
        };
        let want = Some("https://github.com/acme/api.git".to_string());
        assert_eq!(url("[remote \"origin\"]\n\turl = https://github.com/acme/api.git # primary\n"), want);
        assert_eq!(url("[remote \"origin\"]\n\turl = https://github.com/acme/api.git ; primary\n"), want);
        assert_eq!(url("[remote \"origin\"]\n\turl = \"https://github.com/acme/api.git\" # primary\n"), want);
        assert_eq!(url("[remote \"origin\"]\n\turl = \"/srv/my repos/a#b.git\"\n").as_deref(), Some("/srv/my repos/a#b.git"));
        assert_eq!(url("[remote \"origin\"]\n\turl = # nothing\n"), None);
    }

    #[test]
    fn an_old_codex_day_folder_with_a_fresh_rollout_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let (main, _) = fixture(t);
        let codex = t.join("codex");
        // Started long ago, still written to today.
        write(&codex.join("2001/01/01/rollout-live.jsonl"), &codex_line(&main));
        // Started long ago and untouched since: outside the window, never read.
        let stale = codex.join("2001/01/02/rollout-old.jsonl");
        write(&stale, &codex_line(&main));
        age(&stale, 45);
        let opts = DiscoverOptions { claude_config_dirs: Some(vec![]), codex_roots: Some(vec![codex]), ..Default::default() };
        let mut cache = DiscoveryCache::default();
        let repos = discover_repos(&opts, &mut cache);
        assert_eq!(repos.len(), 1, "{repos:?}");
        assert_eq!(repos[0].sessions, 1);
        assert_eq!(cache.codex.len(), 1, "only the fresh rollout is read and cached");
    }
}
