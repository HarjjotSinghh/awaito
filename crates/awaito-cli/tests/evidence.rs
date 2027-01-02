//! Port of `cli/tests/test_evidence.py`: the evidence collector and the four evidence states.

mod common;

use std::process::Command;

use awaito_card::types::{CiCheck, DeployLink};
use awaito_cli::evidence::{
    ExpectedCheck, build_evidence, collect_git_info, command_check, detect_expected_checks, parse_workflow_jobs, tsv,
};
use common::*;
use serde_json::json;

fn kind(c: &str) -> Option<String> {
    command_check(c, &[]).map(|m| m.kind)
}

fn note(c: &str) -> Option<String> {
    command_check(c, &[]).and_then(|m| m.note)
}

fn pkg() -> serde_json::Value {
    json!({"scripts": {"test": "vitest run", "lint": "eslint .", "typecheck": "tsc --noEmit", "build": "next build",
                       "dev": "next dev"}})
}

fn names(checks: &[ExpectedCheck]) -> Vec<String> {
    checks.iter().map(|c| c.name.clone()).collect()
}

// ---------------------------------------------------------------- CommandShape

#[test]
fn read_only_commands_are_not_checks() {
    for c in [
        "ls -la",
        "cat package.json",
        "git status",
        "git log --oneline",
        "head -5 a.py",
        "tail -f log",
        "grep -r pytest .",
        "rg vitest",
        "find . -name '*.test.ts'",
        "echo npm test",
        "pwd",
        "sed -n 1,20p tests/test_a.py",
        "npm install vitest",
        "pip install pytest",
        "git diff",
    ] {
        assert_eq!(kind(c), None, "{c}");
    }
}

#[test]
fn check_commands_are_kept() {
    let cases = [
        ("npm test", "test"),
        ("pnpm run lint", "lint"),
        ("npx tsc --noEmit", "typecheck"),
        ("pytest -q", "test"),
        ("python3 -m unittest discover -s tests", "test"),
        ("cargo clippy -- -D warnings", "lint"),
        ("cargo test", "test"),
        ("go test ./...", "test"),
        ("npm run build", "build"),
        ("ruff check .", "lint"),
        ("mypy src", "typecheck"),
        ("npx playwright test", "e2e"),
        ("prettier --check .", "format"),
        ("cd app && npm test", "test"),
        ("make test", "test"),
        ("bash scripts/verify.sh", "verify"),
    ];
    for (c, k) in cases {
        assert_eq!(kind(c).as_deref(), Some(k), "{c}");
    }
}

#[test]
fn pipe_and_or_true_hide_exit_code() {
    assert!(note("npm test 2>&1 | tail -20").unwrap().contains("piped to `tail`"));
    assert!(note("npm run lint || true").unwrap().contains("|| true"));
    assert_eq!(note("set -o pipefail; npm test | tee out.log"), None);
    assert_eq!(note("npm test > out.log 2>&1"), None);
    assert_eq!(note("npm test && echo done | cat"), None);
}

#[test]
fn card_shows_only_the_check_segment() {
    let cmd = "cat <<'EOF' > notes.md\nlong body here\nEOF\ncd app && npm test 2>&1 | tail -5 && git status";
    assert_eq!(command_check(cmd, &[]).unwrap().shown, "npm test 2>&1 | tail -5");
    assert_eq!(command_check("pytest -q", &[]).unwrap().shown, "pytest -q");
}

#[test]
fn heredoc_and_inline_code_are_data() {
    assert_eq!(kind("python3 -c \"print('pytest')\""), None);
    assert_eq!(kind("cat <<'EOF' > notes.md\nrun npm test\nEOF"), None);
    assert_eq!(kind("cat <<'EOF' > x\nnpm test\nEOF\nnpm run lint").as_deref(), Some("lint"));
}

// ---------------------------------------------------------------- ExpectedChecks

#[test]
fn package_scripts() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "package.json", &pkg().to_string());
    write(tmp.path(), "pnpm-lock.yaml", "");
    let checks = detect_expected_checks(tmp.path(), None);
    let kinds: Vec<&str> = checks.iter().map(|c| c.kind.as_str()).collect();
    assert_eq!(kinds, ["test", "lint", "typecheck", "build"]);
    assert_eq!(checks[0].hint.as_deref(), Some("pnpm test"));
    let test = &checks[0];
    assert!(test.matches("pnpm test"));
    assert!(test.matches("npx vitest run src/a.test.ts"));
    assert!(!test.matches("pnpm run test:e2e"));
    assert!(checks[3].matches("npx next build"));
}

#[test]
fn placeholder_npm_test_is_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let p = json!({"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}});
    write(tmp.path(), "package.json", &p.to_string());
    assert!(detect_expected_checks(tmp.path(), None).is_empty());
}

#[test]
fn workflow_jobs_without_yaml_library() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "package.json", &json!({"scripts": {"test": "jest"}}).to_string());
    let yml = "
name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: npm ci
      - run: npm test
  lint:
    name: Lint code
    runs-on: ubuntu-latest
    steps:
      - name: eslint
        run: |
          npm ci
          npx eslint . --max-warnings 0
  deploy:
    runs-on: ubuntu-latest
    steps:
      - run: ./deploy.sh
";
    write(tmp.path(), ".github/workflows/ci.yml", yml);
    let jobs = parse_workflow_jobs(yml);
    let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, ["test", "lint", "deploy"]);
    assert_eq!(jobs[1].name.as_deref(), Some("Lint code"));
    assert!(jobs[1].runs.contains(&"npx eslint . --max-warnings 0".to_string()));
    let checks = detect_expected_checks(tmp.path(), None);
    assert_eq!(names(&checks), ["Tests (npm test)", "Lint (CI job Lint code)"]);
    assert_eq!(checks[0].ci_names, ["test"]); // CI job folded into the package script
    assert!(checks[1].matches("npx eslint src"));
}

#[test]
fn awaito_workflow_is_not_a_check() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), ".github/workflows/awaito-stale.yml", "jobs:\n  mark-stale:\n    steps:\n      - run: npm test\n");
    assert!(detect_expected_checks(tmp.path(), None).is_empty());
}

#[test]
fn python_rust_go_make() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "pyproject.toml", "[tool.pytest.ini_options]\n[tool.ruff]\n[tool.mypy]\n");
    write(tmp.path(), "Cargo.toml", "[package]\nname='x'\n");
    write(tmp.path(), "go.mod", "module x\n");
    write(tmp.path(), "Makefile", "test:\n\tpytest\nlint:\n\truff check .\nrelease:\n\techo\n");
    assert_eq!(
        names(&detect_expected_checks(tmp.path(), None)),
        [
            "Python tests (pytest)",
            "Lint (ruff)",
            "Typecheck (mypy)",
            "Tests (cargo test)",
            "Lint (cargo clippy)",
            "Build (cargo check)",
            "Tests (go test)",
            "Tests (make test)",
            "Lint (make lint)"
        ]
    );
}

#[test]
fn tests_folder_means_unittest_or_pytest() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "tests/test_x.py", "");
    let checks = detect_expected_checks(tmp.path(), None);
    assert_eq!(names(&checks), ["Python tests (pytest or unittest)"]);
    assert!(checks[0].matches("python3 -I -m unittest discover -s tests -v"));
}

#[test]
fn preview_expected_from_config_or_pr() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(detect_expected_checks(tmp.path(), None).is_empty());
    let mut p = pr();
    p.deploys = vec![DeployLink {
        url: "https://x.vercel.app".into(),
        kind: "preview".into(),
        provider: "Vercel".into(),
        source: "c".into(),
    }];
    assert_eq!(names(&detect_expected_checks(tmp.path(), Some(&p))), ["Preview deploy"]);
    write(tmp.path(), "vercel.json", "{}");
    assert_eq!(names(&detect_expected_checks(tmp.path(), None)), ["Preview deploy"]);
}

// ---------------------------------------------------------------- FourStates

fn four(sess: &awaito_sessions::SessionRecord, git: awaito_cli::evidence::GitInfo) -> awaito_cli::evidence::HandoffEvidence {
    build(sess, None, git, expected_for(&pkg()))
}

#[test]
fn ran_after_last_edit() {
    let sess = session(vec![run("npm test", Some(0), "2026-12-04T14:20:00Z")], Some("2026-12-04T14:10:00Z"));
    let e = four(&sess, git_info());
    let got: Vec<(String, Option<String>, Option<String>)> =
        e.ran.iter().map(|r| (r.name.clone(), r.status.clone(), r.ci.clone())).collect();
    assert_eq!(got, [("Tests (npm test)".to_string(), s("passed"), s("local only"))]);
    assert_eq!(e.evidence_age, format!("Fresh (matches HEAD {})", &HEAD[..7]));
}

#[test]
fn ran_before_last_edit_is_unverified() {
    let s = session(vec![run("npm test", Some(0), "2026-12-04T14:02:00Z")], Some("2026-12-04T14:10:00Z"));
    let e = four(&s, git_info());
    assert!(e.ran.is_empty());
    assert_eq!(e.unverified.len(), 1);
    assert_eq!(e.unverified[0].reason.as_deref(), Some("ran 14:02, code changed 14:10"));
    assert_eq!(e.evidence_age, "Unverified: code changed after the last check run");
}

#[test]
fn disk_edit_after_test_is_caught() {
    // A file changed by a script or by hand after the run: the session has no edit, git mtime does.
    let s = session(vec![run("npm test", Some(0), "2026-12-04T14:02:00Z")], Some("2026-12-04T13:50:00Z"));
    let mut g = git_info();
    g.dirty_files = strings(&["src/a.ts"]);
    g.latest_dirty_mtime_iso = s_("2026-12-04T14:30:00.000Z");
    g.latest_dirty_file = s_("src/a.ts");
    let e = four(&s, g);
    assert!(e.ran.is_empty());
    assert!(e.unverified[0].reason.as_deref().unwrap().contains("code changed 14:30 (file on disk (src/a.ts))"));
    assert_eq!(e.effective_last_edit_at.as_deref(), Some("2026-12-04T14:30:00.000Z"));
}

fn s_(v: &str) -> Option<String> {
    Some(v.into())
}

#[test]
fn disk_mtime_before_session_start_is_ignored() {
    let s = session(vec![run("npm test", Some(0), "2026-12-04T14:02:00Z")], None);
    let mut g = git_info();
    g.dirty_files = strings(&["old.txt"]);
    g.latest_dirty_mtime_iso = s_("2026-11-01T10:00:00.000Z");
    assert_eq!(four(&s, g).ran.len(), 1);
}

#[test]
fn unknown_exit_is_unverified() {
    let s = session(vec![run("npm run lint", None, "2026-12-04T14:20:00Z")], None);
    let e = four(&s, git_info());
    assert_eq!(e.unverified[0].reason.as_deref(), Some("no exit code in the session log"));
    assert!(e.ran.is_empty());
}

#[test]
fn failed_run_is_ran_with_failure() {
    let s = session(vec![run("npm run lint", Some(1), "2026-12-04T14:20:00Z")], None);
    let e = four(&s, git_info());
    assert_eq!((e.ran[0].status.as_deref(), e.ran[0].exit_code), (Some("failed"), Some(1)));
}

#[test]
fn latest_run_decides_and_counts_runs() {
    let s = session(
        vec![
            run("npm test", Some(1), "2026-12-04T14:00:00Z"),
            run("npx vitest run", Some(0), "2026-12-04T14:30:00Z"),
        ],
        Some("2026-12-04T14:10:00Z"),
    );
    let e = four(&s, git_info());
    assert_eq!(
        (e.ran[0].status.as_deref(), e.ran[0].runs, e.ran[0].command.as_deref()),
        (Some("passed"), 2, Some("npx vitest run"))
    );
}

#[test]
fn not_run_lists_expected_checks_never_inferred() {
    let s = session(
        vec![run("npm test", Some(0), "2026-12-04T14:20:00Z"), run("ls", Some(0), "2026-12-04T14:21:00Z")],
        None,
    );
    let e = four(&s, git_info());
    let nr: Vec<&str> = e.not_run.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(nr, ["Lint (npm run lint)", "Typecheck (npm run typecheck)", "Build (npm run build)"]);
    assert_eq!(e.ran.len(), 1);
}

fn check(name: &str, status: &str, conclusion: Option<&str>) -> CiCheck {
    CiCheck { name: name.into(), status: status.into(), conclusion: conclusion.map(String::from), ..Default::default() }
}

#[test]
fn ci_cross_check_labels() {
    let mut exp = expected_for(&pkg());
    exp[0].ci_names = strings(&["test"]);
    exp[1].ci_names = strings(&["lint"]);
    let mut p = pr();
    p.checks = vec![
        check("test", "completed", Some("success")),
        check("lint", "completed", Some("failure")),
        check("build", "in_progress", None),
    ];
    let s = session(
        vec![run("npm test", Some(0), "2026-12-04T14:20:00Z"), run("npm run build", Some(0), "2026-12-04T14:21:00Z")],
        None,
    );
    let e = build(&s, Some(&p), git_info(), exp);
    let find = |n: &str| e.ran.iter().find(|r| r.name == n).unwrap().clone();
    assert_eq!(find("Tests (npm test)").ci.as_deref(), Some("CI: pass"));
    assert_eq!(find("Build (npm run build)").ci.as_deref(), Some("CI: pending"));
    assert_eq!(find("Lint (npm run lint)").origin, "ci"); // CI ran it, the session did not
    assert_eq!(find("Lint (npm run lint)").ci.as_deref(), Some("CI: fail"));
    let nr: Vec<&str> = e.not_run.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(nr, ["Typecheck (npm run typecheck)"]);
}

#[test]
fn pr_head_differs_from_local_head() {
    let s = session(vec![run("npm test", Some(0), "2026-12-04T14:20:00Z")], None);
    let mut p = pr();
    p.head_sha = Some(pr_head());
    let e = build(&s, Some(&p), git_info(), expected_for(&pkg()));
    assert_eq!(e.unverified[0].origin, "git");
    assert!(e.unverified[0].reason.as_deref().unwrap().contains("PR head is `ffffeee`"));
    assert_eq!(e.evidence_age, "Unverified: local HEAD differs from PR HEAD");
}

#[test]
fn agent_says_kept_apart_and_redacted() {
    let tok = format!("ghp_{}", "z".repeat(36));
    let claim = format!("Set TOKEN={tok}");
    let s = session_full(
        vec![],
        None,
        &["All 42 tests pass", &claim],
        &[("Error copy for 429", "pending"), ("Done thing", "completed"), ("Wire UI", "in_progress")],
    );
    let e = four(&s, git_info());
    assert!(e.ran.is_empty());
    assert_eq!(e.agent_says, ["All 42 tests pass", "Set TOKEN=[REDACTED]"]);
    assert_eq!(e.still_open, ["Error copy for 429", "Wire UI"]);
    assert_eq!(e.evidence_age, "No checks ran in this session");
}

#[test]
fn state_from_work() {
    let s = session(vec![], None);
    let mut g = git_info();
    g.upstream = None;
    g.ahead_of_upstream = None;
    assert_eq!(four(&s, g).state, "Written");
    assert_eq!(four(&s, git_info()).state, "Pushed");
    let e = build(&s, Some(&pr()), git_info(), vec![]);
    assert_eq!(e.state, "In review");
    assert_eq!(e.waiting_on, "@reviewer for review, since 4 Dec 15:00 UTC");
    assert_eq!(e.next_person, "@reviewer");
    let mut p = pr();
    p.deploys = vec![DeployLink {
        url: "https://app-git-x.vercel.app".into(),
        kind: "preview".into(),
        provider: "Vercel".into(),
        source: "comment".into(),
    }];
    let st = |p: &awaito_card::types::PrInfo| {
        build_evidence("/repo", Some(&s), Some(p), Some(git_info()), Some(vec![]), None).state
    };
    assert_eq!(st(&p), "In review, on preview");
    let mut merged = pr();
    merged.state = "MERGED".into();
    assert_eq!(st(&merged), "Merged");
    let mut draft = pr();
    draft.is_draft = true;
    assert_eq!(st(&draft), "Pushed (draft PR)");
    let mut g = git_info();
    g.ahead_of_upstream = Some(2);
    g.dirty_files = strings(&["a"]);
    assert_eq!(four(&s, g).state_detail.as_deref(), Some("2 local commits not pushed, 1 uncommitted file"));
}

#[test]
fn no_reviewers_means_unassigned() {
    let mut p = pr();
    p.requested_reviewers = vec![];
    let e = build_evidence("/repo", Some(&session(vec![], None)), Some(&p), Some(git_info()), Some(vec![]), None);
    assert_eq!(
        (e.waiting_on.as_str(), e.next_person.as_str(), e.expected_result_date.as_str()),
        ("Unassigned", "Unassigned", "Not set")
    );
}

// ---------------------------------------------------------------- GitCollector

fn git_available() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn g(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A repo on `feat/x` with one commit past `main`.
fn git_repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    g(d, &["init", "-q", "-b", "main"]);
    g(d, &["config", "commit.gpgsign", "false"]);
    write(d, "a.txt", "a");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "init"]);
    g(d, &["checkout", "-q", "-b", "feat/x"]);
    write(d, "b.txt", "b");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "Add b"]);
    tmp
}

#[test]
fn collects_branch_base_commits_and_dirty_mtime() {
    if !git_available() {
        return;
    }
    let tmp = git_repo();
    let c = write(tmp.path(), "c.txt", "new");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::options().write(true).open(&c).unwrap().set_modified(later).unwrap();
    let info = collect_git_info(&tmp.path().to_string_lossy(), None);
    assert!(info.is_repo);
    assert_eq!(info.branch.as_deref(), Some("feat/x"));
    let head = info.head_sha.clone().unwrap();
    assert_eq!(head.len(), 40);
    assert_eq!(info.short_sha.as_deref(), Some(&head[..7]));
    assert_eq!(info.base_branch.as_deref(), Some("main"));
    assert_eq!(info.commit_subjects, ["Add b"]);
    assert_eq!(info.changed_files, ["b.txt", "c.txt"]);
    assert_eq!(info.dirty_files, ["c.txt"]);
    assert_eq!(info.latest_dirty_file.as_deref(), Some("c.txt"));
    let later_s = later.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    assert!((tsv(info.latest_dirty_mtime_iso.as_deref()) - later_s).abs() <= 1.0);
    assert_eq!(info.upstream, None);
}

#[test]
fn not_a_repo_is_graceful() {
    let d = tempfile::tempdir().unwrap();
    let info = collect_git_info(&d.path().to_string_lossy(), None);
    assert!(!info.is_repo);
    assert_eq!(info.head_sha, None);
}

// Reference the original individual Git queries, including their failure behavior.
fn reference_git_info(dir: &std::path::Path, base: Option<(&str, &str)>) -> awaito_cli::evidence::GitInfo {
    use awaito_cli::evidence::{GitInfo, iso_from_epoch, parse_porcelain_z};
    let run = |args: &[&str]| {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let query = |args: &[&str]| run(args).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let head_sha = query(&["rev-parse", "HEAD"]);
    let mut info = GitInfo {
        is_repo: true,
        repo_root: query(&["rev-parse", "--show-toplevel"]),
        branch: query(&["rev-parse", "--abbrev-ref", "HEAD"]).filter(|v| v != "HEAD"),
        short_sha: head_sha.as_ref().map(|v| v[..7].into()),
        head_sha,
        upstream: query(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]),
        ahead_of_upstream: query(&["rev-list", "--count", "@{u}..HEAD"]).and_then(|n| n.parse().ok()),
        base_branch: base.map(|b| b.0.into()),
        base_ref: base.map(|b| b.1.into()),
        dirty_files: parse_porcelain_z(&run(&["status", "--porcelain=v1", "-z", "--untracked-files=all"]).unwrap()),
        ..Default::default()
    };
    let since = if info.branch == info.base_branch { &info.upstream } else { &info.base_ref };
    if let Some(r) = since
        && let Some(mb) = query(&["merge-base", r, "HEAD"])
    {
        let range = format!("{mb}..HEAD");
        info.changed_files =
            query(&["diff", "--name-only", &range]).unwrap_or_default().lines().map(String::from).collect();
        info.commit_subjects =
            query(&["log", "--format=%s", "-n", "10", &range]).unwrap_or_default().lines().map(String::from).collect();
        info.commits_since_base = query(&["rev-list", "--count", &range]).unwrap().parse().unwrap();
    }
    let mut latest = None;
    for f in &info.dirty_files {
        if !info.changed_files.contains(f) {
            info.changed_files.push(f.clone());
        }
        if let Ok(m) = dir.join(f).metadata() {
            let t = m.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            if latest.is_none_or(|l| t > l) {
                latest = Some(t);
                info.latest_dirty_mtime_iso = Some(iso_from_epoch(t));
                info.latest_dirty_file = Some(f.clone());
            }
        }
    }
    info
}

#[test]
fn git_info_matches_individual_queries_across_branch_states() {
    if !git_available() {
        return;
    }
    let tmp = git_repo();
    let d = tmp.path();
    let subdir = d.join("sub");
    std::fs::create_dir(&subdir).unwrap();
    let check =
        |pr, base| assert_eq!(collect_git_info(subdir.to_str().unwrap(), pr), reference_git_info(d, Some(base)));
    check(None, ("main", "main"));
    g(d, &["branch", "--set-upstream-to=main"]);
    check(None, ("main", "main"));
    check(Some("feat/x"), ("feat/x", "feat/x"));
    g(d, &["branch", "release/x", "HEAD"]);
    check(Some("release/x"), ("release/x", "release/x"));
    g(d, &["update-ref", "refs/remotes/origin/release/x", "main"]);
    g(d, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/release/x"]);
    check(None, ("release/x", "origin/release/x"));
    check(Some("main"), ("main", "main"));
    g(d, &["checkout", "--detach", "-q"]);
    check(None, ("release/x", "origin/release/x"));
    g(d, &["mv", "a.txt", "renamed file.rs"]);
    write(d, "b.txt", "modified");
    write(d, "sub/ untracked\nfile.rs", "new");
    write(d, ".git/info/exclude", "ignored.rs\n");
    write(d, "ignored.rs", "ignored");
    check(None, ("release/x", "origin/release/x"));
}

#[test]
fn git_info_matches_unborn_repository() {
    if !git_available() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    g(d, &["init", "-q", "-b", "main"]);
    write(d, "new.rs", "new");
    assert_eq!(collect_git_info(d.to_str().unwrap(), None), reference_git_info(d, None));
}
