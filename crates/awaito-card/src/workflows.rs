//! The free-tier stale mark: a GitHub Action in the user's own repo (product Rule 13).
//!
//! On `pull_request: synchronize` it finds the PR comment holding the Awaito card, compares the card's sha
//! with the new head, counts the new commits and edits the banner and evidence age in place. No third-party
//! actions and no Awaito server, so it works with the author's laptop closed. Fork PRs get a read-only token:
//! the workflow logs a notice and exits 0 instead of failing the PR.
//!
//! [`STALE_JS_CORE`] produces exactly the text [`crate::stale::mark_card_stale`] produces (a test runs both).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

/// Where the workflow lives inside the repo.
pub const WORKFLOW_REL_PATH: &str = ".github/workflows/awaito-stale.yml";

/// How many times a locked target is retried on Windows before the write gives up.
pub const REPLACE_RETRIES: u32 = 6;

/// The stale edit in JavaScript. Must stay in step with `stale.rs`.
pub const STALE_JS_CORE: &str = r##"function awaitoParseMarker(body) {
  const m = /<!--\s*awaito:handoff-card\s+v=(\d+)\s+sha=([0-9a-fA-F]{7,64})\s+posted_at=(\S+)\s*-->/.exec(body || '');
  return m ? { v: Number(m[1]), sha: m[2].toLowerCase(), postedAt: m[3] } : null;
}

function awaitoStaleText(oldSha, newSha, commitsSince) {
  const o = oldSha.slice(0, 7);
  const n = newSha.slice(0, 7);
  if (commitsSince === null || commitsSince === undefined || commitsSince < 1) {
    return 'Stale: HEAD moved from `' + o + '` to `' + n + '`';
  }
  const plural = commitsSince === 1 ? 'commit' : 'commits';
  return 'Stale: ' + commitsSince + ' new ' + plural + ' since posted (proof was for `' + o +
    '`, HEAD is now `' + n + '`)';
}

function awaitoMarkStale(body, newSha, commitsSince) {
  const marker = awaitoParseMarker(body);
  if (!marker || !newSha) return { body: body, changed: false, marker: marker };
  const nw = String(newSha).trim().toLowerCase();
  const old = marker.sha;
  if (nw === old || (nw.length < old.length && old.startsWith(nw)) || (old.length < nw.length && nw.startsWith(old))) {
    return { body: body, changed: false, marker: marker };
  }
  const text = awaitoStaleText(old, nw, commitsSince);
  const banner = '\n> [!CAUTION]\n> **' + text + '.** Run `awaito card` again to refresh the proof.\n';
  let out = body.replace(/(<!-- awaito:banner:start -->)([\s\S]*?)(<!-- awaito:banner:end -->)/,
    function (m0, a, b, c) { return a + banner + c; });
  out = out.replace(/(<!-- awaito:age:start -->)([\s\S]*?)(<!-- awaito:age:end -->)/,
    function (m0, a, b, c) { return a + text + c; });
  return { body: out, changed: out !== body, marker: marker };
}"##;

/// The github-script body that finds the card and edits it.
pub const STALE_JS_MAIN: &str = r##"const pr = context.payload.pull_request;
if (!pr) {
  core.notice('Awaito: not a pull_request event, nothing to do.');
  return;
}
const owner = context.repo.owner;
const repo = context.repo.repo;
const headSha = pr.head.sha;
const baseRepo = context.payload.repository ? context.payload.repository.full_name : owner + '/' + repo;
const fromFork = !!(pr.head.repo && pr.head.repo.full_name !== baseRepo);
const forkNote = 'This PR comes from a fork, so GitHub gives this workflow a read-only token and the ' +
  'Awaito card cannot be marked stale here. The author can run `awaito card` again instead.';

let comments;
try {
  comments = await github.paginate(github.rest.issues.listComments,
    { owner: owner, repo: repo, issue_number: pr.number, per_page: 100 });
} catch (err) {
  core.notice('Awaito: could not read PR comments (' + (err.status || err.message) + '). ' + (fromFork ? forkNote : 'Skipping.'));
  return;
}
const cards = comments.filter(function (c) { return c.body && c.body.indexOf('<!-- awaito:handoff-card ') !== -1; });
if (!cards.length) {
  core.info('Awaito: no handoff card on this PR yet.');
  return;
}
const mine = cards.filter(function (c) { return c.user && pr.user && c.user.login === pr.user.login; });
const pool = mine.length ? mine : cards;
const card = pool[pool.length - 1];
const marker = awaitoParseMarker(card.body);
if (!marker) {
  core.info('Awaito: card marker unreadable, leaving it alone.');
  return;
}
if (marker.sha === String(headSha).toLowerCase()) {
  core.info('Awaito: card proof matches the PR head, nothing to mark.');
  return;
}

let commits = null;
try {
  const cmp = await github.rest.repos.compareCommitsWithBasehead(
    { owner: owner, repo: repo, basehead: marker.sha + '...' + headSha, per_page: 1 });
  if (cmp.data && cmp.data.status === 'ahead') commits = cmp.data.ahead_by;
} catch (err) {
  core.info('Awaito: could not compare ' + marker.sha.slice(0, 7) + ' with the head (force push?).');
}

const result = awaitoMarkStale(card.body, headSha, commits);
if (!result.changed) {
  core.info('Awaito: card already marked for this head.');
  return;
}
try {
  await github.rest.issues.updateComment({ owner: owner, repo: repo, comment_id: card.id, body: result.body });
  core.info('Awaito: marked the handoff card stale (' + marker.sha.slice(0, 7) + ' -> ' + String(headSha).slice(0, 7) + ').');
} catch (err) {
  if (err.status === 403 || err.status === 404 || fromFork) {
    core.notice('Awaito: no permission to edit the card (' + (err.status || 'error') + '). ' + forkNote);
    return;
  }
  core.warning('Awaito: could not edit the card: ' + err.message + '. Not failing the PR.');
}"##;

fn indent(text: &str, n: usize) -> String {
    let pad = " ".repeat(n);
    text.lines()
        .map(|l| if l.trim().is_empty() { String::new() } else { format!("{pad}{l}") })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_workflow() -> String {
    let script = format!("{STALE_JS_CORE}\n\n{STALE_JS_MAIN}");
    let mut y = String::new();
    y.push_str("# Awaito: marks the handoff card on a PR stale when new commits land.\n");
    y.push_str("# Installed by `awaito init`. Uses only actions/github-script from GitHub; no Awaito server.\n");
    y.push_str("# Fork PRs get a read-only token, so there it logs a notice and exits 0.\n");
    y.push_str("name: Awaito stale check\n");
    y.push('\n');
    y.push_str("on:\n");
    y.push_str("  pull_request:\n");
    y.push_str("    types: [synchronize]\n");
    y.push('\n');
    y.push_str("permissions:\n");
    y.push_str("  pull-requests: write\n");
    y.push_str("  contents: read\n");
    y.push('\n');
    y.push_str("concurrency:\n");
    y.push_str("  group: awaito-stale-${{ github.event.pull_request.number }}\n");
    y.push_str("  cancel-in-progress: true\n");
    y.push('\n');
    y.push_str("jobs:\n");
    y.push_str("  mark-stale:\n");
    y.push_str("    runs-on: ubuntu-latest\n");
    y.push_str("    timeout-minutes: 5\n");
    y.push_str("    steps:\n");
    y.push_str("      - name: Mark the Awaito handoff card stale\n");
    y.push_str("        uses: actions/github-script@v7\n");
    y.push_str("        with:\n");
    y.push_str("          script: |\n");
    y.push_str(&indent(&script, 12));
    y.push('\n');
    y
}

/// The full `.github/workflows/awaito-stale.yml` text.
pub fn render_stale_workflow() -> &'static str {
    static WORKFLOW: OnceLock<String> = OnceLock::new();
    WORKFLOW.get_or_init(build_workflow).as_str()
}

/// Write `.github/workflows/awaito-stale.yml`. Returns `(path, written)`. An existing file that differs is
/// kept unless `force`; an identical one is left as is.
pub fn install_stale_workflow(repo_root: &Path, force: bool) -> io::Result<(PathBuf, bool)> {
    let path = repo_root.join(WORKFLOW_REL_PATH);
    let text = render_stale_workflow();
    if path.is_file() {
        let current = fs::read(&path).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
        if current.as_deref() == Some(text) || !force {
            return Ok((path, false));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write_text(&path, text)?;
    Ok((path, true))
}

/// Write `text` to `<path>.awaito-tmp`, then rename it over `path`. On Windows another process (an editor,
/// antivirus, the indexer) can hold the target open for a moment, so a PermissionDenied rename is retried
/// with a short backoff. The temp file never outlives the call.
pub fn atomic_write_text(path: &Path, text: &str) -> io::Result<()> {
    atomic_write_text_with(path, text, REPLACE_RETRIES, Duration::from_millis(50), &mut |a, b| fs::rename(a, b))
}

/// [`atomic_write_text`] with the retry count, base delay and rename step injectable (for tests).
pub fn atomic_write_text_with(
    path: &Path,
    text: &str,
    retries: u32,
    delay: Duration,
    replace: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".awaito-tmp");
    let tmp = path.with_file_name(name);
    let result = (|| -> io::Result<()> {
        fs::write(&tmp, text.as_bytes())?;
        let tries = retries.max(1);
        let mut attempt = 0;
        loop {
            match replace(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt + 1 < tries => {
                    thread::sleep(delay * 2u32.saturating_pow(attempt));
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    })();
    if tmp.exists() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stale::tests::{CARD, NEW, OLD};
    use crate::stale::{MARKER_PATTERN, mark_card_stale};
    use crate::testutil::{TempDir, find_program, python_cli_dir};
    use std::process::Command;

    fn script_lines() -> Vec<String> {
        let lines: Vec<&str> = render_stale_workflow().lines().collect();
        let i = lines.iter().position(|l| *l == "          script: |").expect("script block");
        lines[i + 1..].iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn trigger_and_permissions() {
        let y = render_stale_workflow();
        assert!(y.contains("on:\n  pull_request:\n    types: [synchronize]\n"));
        assert!(y.contains("permissions:\n  pull-requests: write\n  contents: read\n"));
        assert!(y.contains("uses: actions/github-script@v7"));
        assert!(y.contains("compareCommitsWithBasehead"));
        assert!(y.contains("core.notice"));
        assert!(y.contains("err.status === 403"));
        assert!(!y.contains("pull_request_target"));
        assert!(!y.contains('\t'));
        assert!(!y.contains('\u{2014}'));
        assert!(!y.contains('\u{2013}'));
        assert!(y.ends_with('\n'));
    }

    #[test]
    fn yaml_structure() {
        let y = render_stale_workflow();
        let lines: Vec<&str> = y.lines().collect();
        let i = lines.iter().position(|l| *l == "          script: |").unwrap();
        let body = &lines[i + 1..];
        assert!(!body.is_empty());
        for ln in body {
            assert!(ln.is_empty() || ln.starts_with(&" ".repeat(12)), "{ln:?}");
        }
        let top: Vec<&str> = lines[..i]
            .iter()
            .filter(|l| !l.is_empty() && !l.starts_with(' ') && !l.starts_with('#'))
            .map(|l| l.split(':').next().unwrap())
            .collect();
        assert_eq!(top, ["name", "on", "permissions", "concurrency", "jobs"]);
        // every mapping line above the script is `key:` or `key: value` with 2-space indents
        for ln in &lines[..i] {
            if ln.is_empty() || ln.starts_with('#') {
                continue;
            }
            let lead = ln.len() - ln.trim_start().len();
            assert_eq!(lead % 2, 0, "{ln:?}");
            assert!(ln.contains(':'), "{ln:?}");
        }
    }

    #[test]
    fn install_writes_once_and_respects_force() {
        let tmp = TempDir::new("wf");
        let root = tmp.path();
        let (path, written) = install_stale_workflow(root, false).unwrap();
        assert!(written);
        assert_eq!(path, root.join(".github").join("workflows").join("awaito-stale.yml"));
        assert_eq!(fs::read_to_string(&path).unwrap(), render_stale_workflow());
        assert_eq!(install_stale_workflow(root, false).unwrap(), (path.clone(), false));
        fs::write(&path, "custom\n").unwrap();
        assert_eq!(install_stale_workflow(root, false).unwrap(), (path.clone(), false));
        assert_eq!(fs::read_to_string(&path).unwrap(), "custom\n");
        assert_eq!(install_stale_workflow(root, true).unwrap(), (path.clone(), true));
        assert_eq!(fs::read_to_string(&path).unwrap(), render_stale_workflow());
        assert!(!path.with_file_name("awaito-stale.yml.awaito-tmp").exists());
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".awaito-tmp"))
            .collect()
    }

    #[test]
    fn atomic_write_retries_permission_error() {
        let tmp = TempDir::new("aw1");
        let target = tmp.path().join("settings.json");
        fs::write(&target, "old\n").unwrap();
        let mut calls = 0;
        atomic_write_text_with(&target, "new\n", 6, Duration::ZERO, &mut |a, b| {
            calls += 1;
            if calls <= 2 { Err(io::Error::from(io::ErrorKind::PermissionDenied)) } else { fs::rename(a, b) }
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(fs::read_to_string(&target).unwrap(), "new\n");
        assert!(leftovers(tmp.path()).is_empty());
    }

    #[test]
    fn atomic_write_gives_up_and_cleans_tmp() {
        let tmp = TempDir::new("aw2");
        let target = tmp.path().join("settings.json");
        fs::write(&target, "old\n").unwrap();
        let mut calls = 0;
        let err = atomic_write_text_with(&target, "new\n", 3, Duration::ZERO, &mut |_, _| {
            calls += 1;
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 3);
        assert_eq!(fs::read_to_string(&target).unwrap(), "old\n");
        assert!(leftovers(tmp.path()).is_empty());
    }

    #[test]
    fn atomic_write_other_error_not_retried() {
        let tmp = TempDir::new("aw3");
        let target = tmp.path().join("x.txt");
        let mut calls = 0;
        let err = atomic_write_text_with(&target, "a", 5, Duration::ZERO, &mut |_, _| {
            calls += 1;
            Err(io::Error::other("boom"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(calls, 1);
        assert!(leftovers(tmp.path()).is_empty());
    }

    #[test]
    fn js_regex_matches_rust_regex() {
        let start = STALE_JS_CORE.find("/<!--").unwrap() + 1;
        let end = STALE_JS_CORE[start..].find("-->/").unwrap() + start + 3;
        let js = &STALE_JS_CORE[start..end];
        let named = regex::Regex::new(r"\?P<\w+>").unwrap();
        assert_eq!(js, named.replace_all(MARKER_PATTERN, ""));
    }

    #[test]
    fn node_check_on_workflow_script() {
        let Some(node) = find_program("node") else {
            eprintln!("skipped: node not on PATH");
            return;
        };
        let script: Vec<String> =
            script_lines().iter().map(|l| l.get(12..).unwrap_or("").to_string()).collect();
        let tmp = TempDir::new("node");
        let f = tmp.path().join("script.js");
        fs::write(&f, format!("(async function (github, context, core) {{\n{}\n}});\n", script.join("\n"))).unwrap();
        let out = Command::new(node).arg("--check").arg(&f).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn js_matches_rust() {
        let Some(node) = find_program("node") else {
            eprintln!("skipped: node not on PATH");
            return;
        };
        let once = mark_card_stale(CARD, NEW, Some(2), None).0;
        let upper_new = NEW.to_uppercase();
        let padded = format!("  {NEW}  ");
        let cases: Vec<(String, String, Option<u64>)> = vec![
            (CARD.into(), NEW.into(), Some(3)),
            (CARD.into(), NEW.into(), Some(1)),
            (CARD.into(), NEW.into(), None),
            (CARD.into(), NEW.into(), Some(0)),
            (CARD.into(), OLD.into(), Some(2)),
            (CARD.into(), OLD[..7].into(), Some(2)),
            (CARD.into(), OLD[..12].into(), Some(2)),
            (CARD.into(), upper_new, Some(4)),
            (CARD.into(), padded, Some(4)),
            (CARD.into(), String::new(), Some(1)),
            (once, NEW.into(), Some(2)),
            ("no card".into(), NEW.into(), Some(1)),
        ];
        let tmp = TempDir::new("parity");
        let f = tmp.path().join("parity.js");
        let json = serde_json::to_string(&cases).unwrap();
        fs::write(
            &f,
            format!(
                "{STALE_JS_CORE}\nconst cases = {json};\nconsole.log(JSON.stringify(cases.map(c => \
                 awaitoMarkStale(c[0], c[1], c[2])).map(r => [r.body, r.changed])));\n"
            ),
        )
        .unwrap();
        let out = Command::new(node).arg(&f).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let js: Vec<(String, bool)> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(js.len(), cases.len());
        for ((body, sha, n), got) in cases.iter().zip(js) {
            assert_eq!(got, mark_card_stale(body, sha, *n, None), "sha={sha:?} n={n:?}");
        }
    }

    #[test]
    fn workflow_matches_python_cli_if_present() {
        let (Some(py), Some(cli)) = (find_program("python3"), python_cli_dir()) else {
            eprintln!("skipped: python3 or cli/ not found");
            return;
        };
        let code = "import sys\nsys.path.insert(0, sys.argv[1])\nfrom awaito_cli import workflows\n\
                    sys.stdout.buffer.write(workflows.stale_workflow_yaml().encode('utf-8'))\n";
        let out = Command::new(py).args(["-I", "-B", "-c", code]).arg(&cli).output().unwrap();
        if !out.status.success() {
            eprintln!("skipped: python cli import failed: {}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        assert_eq!(String::from_utf8(out.stdout).unwrap(), render_stale_workflow());
    }
}
