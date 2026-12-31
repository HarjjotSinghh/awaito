//! Tests for the in-process API helpers the desktop app uses.
mod common;

use std::path::Path;
use std::process::Command;

use awaito_card::types::{HandoffCardData, PrInfo, RanCheck, UnverifiedCheck};
use awaito_cli::api::*;
use awaito_sessions::FileEdit;
use awaito_sessions::paths::AgentFolders;
use common::*;
use serde_json::json;

fn git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `main` with one file, then `feat/x` with two commits touching two files.
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    git(d, &["config", "commit.gpgsign", "false"]);
    std::fs::write(d.join("a.txt"), "one\ntwo\n").unwrap();
    git(d, &["add", "."]);
    git(d, &["commit", "-q", "-m", "init"]);
    git(d, &["checkout", "-q", "-b", "feat/x"]);
    std::fs::write(d.join("a.txt"), "one\n2\nthree\n").unwrap();
    git(d, &["commit", "-qam", "Change a"]);
    std::fs::write(d.join("b.txt"), "b\n").unwrap();
    git(d, &["add", "."]);
    git(d, &["commit", "-q", "-m", "Add b"]);
    tmp
}

// ---------------------------------------------------------------- repo name

#[test]
fn owner_repo_from_remote_forms() {
    let ok = "acme/app";
    for url in [
        "https://github.com/acme/app.git",
        "https://github.com/acme/app",
        "https://github.com/acme/app/",
        "ssh://git@github.com/acme/app.git",
        "git@github.com:acme/app.git",
        "git@github.com:acme/app",
    ] {
        assert_eq!(owner_repo_from_remote(url).as_deref(), Some(ok), "{url}");
    }
    for url in ["/home/me/app", "../app", "C:\\code\\app", "C:/code/app", "", "https://github.com/acme", "git@github.com:a b/c"] {
        assert_eq!(owner_repo_from_remote(url), None, "{url}");
    }
}

#[test]
fn remote_owner_repo_reads_origin() {
    let r = repo();
    assert_eq!(remote_owner_repo(&r.path().to_string_lossy()), None);
    git(r.path(), &["remote", "add", "origin", "git@github.com:acme/app.git"]);
    assert_eq!(remote_owner_repo(&r.path().to_string_lossy()).as_deref(), Some("acme/app"));
    let st = check_repo_status(&r.path().to_string_lossy());
    assert_eq!(st.owner_repo.as_deref(), Some("acme/app"));
}

#[test]
fn commit_subject_reads_git() {
    let r = repo();
    let head = git(r.path(), &["rev-parse", "HEAD"]);
    assert_eq!(commit_subject(&r.path().to_string_lossy(), &head).as_deref(), Some("Add b"));
    assert_eq!(commit_subject(&r.path().to_string_lossy(), "deadbeef"), None);
}

#[test]
fn option_shaped_values_never_reach_git() {
    let r = repo();
    let cwd = r.path().to_string_lossy().into_owned();
    let head = git(r.path(), &["rev-parse", "HEAD"]);
    let out = r.path().join("pwned.txt");
    let evil = format!("--output={}", out.display());
    assert_eq!(commit_subject(&cwd, &evil), None);
    assert_eq!(commit_subject(&cwd, "HEAD"), None, "only hex commit ids");
    assert_eq!(compare_local(&cwd, &evil, &head), None);
    assert_eq!(compare_local(&cwd, &head, &evil), None);
    assert!(!out.exists(), "git wrote a file from a webview value");
    assert!(is_commit_id(&head) && is_commit_id(&head[..7]));
    for bad in ["", "abc12", "-abcdef0", "abcdefg", "abcdef0 --", &"a".repeat(65)] {
        assert!(!is_commit_id(bad), "{bad}");
    }
}

// ---------------------------------------------------------------- session summaries

#[test]
fn summary_prefers_last_claim_then_todo_then_counts() {
    let cmds = vec![
        run("npm test", Some(0), "2026-12-04T14:00:00Z"),
        run("npm test", Some(1), "2026-12-04T14:10:00Z"),
        run("npx tsc --noEmit", Some(0), "2026-12-04T14:20:00Z"),
        run("ls -la", Some(0), "2026-12-04T14:30:00Z"),
    ];
    let mut rec = session_full(cmds.clone(), None, &["First claim", "**Fixed** the `rate limit` bug"], &[("Do x", "pending")]);
    rec.edits = vec![
        FileEdit { path: "src/a.ts".into(), kind: "edit".into(), timestamp: None, source: "t".into() },
        FileEdit { path: "src/a.ts".into(), kind: "edit".into(), timestamp: None, source: "t".into() },
        FileEdit { path: "src/b.ts".into(), kind: "write".into(), timestamp: None, source: "t".into() },
    ];
    let s = summarize_session(&rec);
    assert_eq!(s.summary, "Fixed the rate limit bug");
    assert_eq!(s.agent_name, "Claude Code");
    assert_eq!(s.minutes, Some(120));
    assert_eq!(s.checks_ran, 2, "npm test twice counts once; ls is not a check");
    assert_eq!(s.commands, 4);
    assert_eq!(s.files_edited, 2);
    assert_eq!(s.branch.as_deref(), Some("feat/x"));

    let rec = session_full(cmds.clone(), None, &[], &[("Add the limiter", "pending")]);
    assert_eq!(summarize_session(&rec).summary, "Add the limiter");

    let rec = session_full(cmds, None, &[], &[]);
    assert_eq!(summarize_session(&rec).summary, "4 commands and 0 files edited");

    let mut rec = session_full(vec![], None, &[], &[]);
    rec.started_at = None;
    rec.branch = Some("HEAD".into());
    let s = summarize_session(&rec);
    assert_eq!(s.summary, "No commands or edits recorded");
    assert_eq!(s.minutes, None);
    assert_eq!(s.branch, None);
}

#[test]
fn a_vague_claim_yields_to_anything_that_names_the_work() {
    let title = |claims: &[&str], todos: &[(&str, &str)]| {
        summarize_session(&session_full(vec![run("ls", Some(0), "2026-12-04T14:00:00Z")], None, claims, todos)).summary
    };
    assert_eq!(title(&["Fixed the cart total.", "All tests pass."], &[("Do x", "pending")]), "Fixed the cart total.");
    assert_eq!(title(&["Fixed it."], &[("Add the limiter", "pending")]), "Add the limiter");
    assert_eq!(title(&["Fixed it."], &[]), "Fixed it.", "a vague claim still beats a count");
}

#[test]
fn sessions_without_a_summary_are_titled_from_the_first_typed_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().canonicalize().unwrap().join("shop");
    let folders = AgentFolders { claude: vec![tmp.path().join("claude")], codex: vec![tmp.path().join("codex")] };
    std::fs::create_dir_all(&repo).unwrap();
    let cwd = repo.to_str().unwrap();
    let write = |file: std::path::PathBuf, rows: &[serde_json::Value]| {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    };
    let row = |kind: &str, content: serde_json::Value| {
        json!({"type": kind, "timestamp": "2026-12-04T14:00:00Z", "sessionId": "s", "cwd": cwd,
               "message": {"role": kind, "content": content}})
    };
    let bash = row("assistant", json!([{"type": "tool_use", "id": "t", "name": "Bash", "input": {"command": "ls"}}]));
    let injected = row("user", json!("<system-reminder>Injected rules</system-reminder>"));
    let project = folders.claude[0].join("projects").join(cwd.replace(['/', '.', '_'], "-"));

    write(project.join("typed.jsonl"), &[injected.clone(), row("user", json!("Sort the export by date")), bash.clone()]);
    write(project.join("injected.jsonl"), &[injected, bash.clone()]);
    let done = row("assistant", json!([{"type": "text", "text": "Fixed the login page."}]));
    write(project.join("claimed.jsonl"), &[row("user", json!("Look at the login page")), bash.clone(), done]);
    let vague = row("assistant", json!([{"type": "text", "text": "Fixed it. All tests pass."}]));
    write(project.join("vague.jsonl"), &[row("user", json!("Round the cart total once")), bash.clone(), vague.clone()]);
    write(project.join("vague-only.jsonl"), &[bash, vague]);
    write(
        folders.codex[0].join("sessions/2026/12/04/rollout-2026-12-04T14-00-00-c.jsonl"),
        &[
            json!({"timestamp": "2026-12-04T14:00:00Z", "type": "session_meta", "payload": {"id": "c", "cwd": cwd}}),
            json!({"timestamp": "2026-12-04T14:00:01Z", "type": "event_msg",
                   "payload": {"type": "user_message", "message": "Page the audit log"}}),
        ],
    );

    let mut titles: Vec<String> =
        list_session_summaries_in(cwd, "auto", 10, &folders).into_iter().map(|s| s.summary).collect();
    titles.sort();
    assert_eq!(
        titles,
        [
            "1 command and 0 files edited",
            "All tests pass.",
            "Fixed the login page.",
            "Page the audit log",
            "Round the cart total once",
            "Sort the export by date",
        ]
    );
}

#[test]
fn summary_is_one_short_line() {
    let long = format!("Line one {}\nline two", "word ".repeat(60));
    let rec = session_full(vec![], None, &[&long], &[]);
    let s = summarize_session(&rec).summary;
    assert!(!s.contains('\n'));
    assert!(s.chars().count() <= 121, "{}", s.chars().count());
}

// ---------------------------------------------------------------- card counts

fn card_with(ran: usize, unverified: usize) -> String {
    let data = HandoffCardData {
        state: "In review".into(),
        commit_sha: HEAD.into(),
        short_sha: HEAD[..7].into(),
        branch: "feat/x".into(),
        drafted_at: NOW.into(),
        ran: (0..ran)
            .map(|i| RanCheck { label: format!("Check {i}"), command: "npm test".into(), status: "passed".into(), exit_code: Some(0), ..Default::default() })
            .collect(),
        unverified: (0..unverified)
            .map(|i| UnverifiedCheck { label: format!("U {i}"), reason: "ran before the last edit".into(), origin: "local".into(), ..Default::default() })
            .collect(),
        ..Default::default()
    };
    awaito_card::render_card(&data, None)
}

#[test]
fn card_counts_reads_sections() {
    assert_eq!(card_counts(&card_with(2, 1)), CardCounts { ran: 2, not_run: 0, unverified: 1 });
    assert_eq!(card_counts(&card_with(0, 0)), CardCounts::default(), "placeholder lines count as zero");
    assert_eq!(card_counts("no card here"), CardCounts::default());
}

#[test]
fn card_counts_reads_v1_cards() {
    let v1 = "<!-- awaito:handoff-card v=1 sha=abc posted_at=x -->\n**Ran**\n- Tests: passed (exit 0)\n- Lint: passed\n\n\
              **Not run**\n- Nothing expected is missing\n\n**Unverified**\n- E2E: masked\n\n**Still open**\n- x\n";
    assert_eq!(card_counts(v1), CardCounts { ran: 2, not_run: 0, unverified: 1 });
}

// ---------------------------------------------------------------- PRs

#[test]
fn prs_from_json_finds_viewer_card_and_staleness() {
    let fresh = card_with(1, 0);
    let (stale_banner, _) = awaito_card::mark_card_stale(&fresh, &pr_head(), Some(2), None);
    let data = json!([
        {
            "number": 7, "title": "Add rate limit", "url": "https://github.com/acme/app/pull/7",
            "headRefName": "feat/x", "headRefOid": HEAD, "baseRefName": "main", "isDraft": false,
            "comments": [
                {"author": {"login": "someone"}, "body": fresh, "url": "https://github.com/acme/app/pull/7#issuecomment-1"},
                {"author": {"login": "Me"}, "body": fresh, "url": "https://github.com/acme/app/pull/7#issuecomment-22"},
                {"author": {"login": "me"}, "body": "plain comment", "url": "x"}
            ]
        },
        {
            "number": 8, "title": "Moved", "url": "https://github.com/acme/app/pull/8",
            "headRefName": "feat/y", "headRefOid": pr_head(), "baseRefName": "main", "isDraft": true,
            "comments": [{"author": {"login": "me"}, "body": fresh, "url": "https://github.com/acme/app/pull/8#issuecomment-3"}]
        },
        {
            "number": 9, "title": "Banner", "url": "https://github.com/acme/app/pull/9",
            "headRefName": "feat/z", "headRefOid": HEAD, "baseRefName": "main", "isDraft": false,
            "comments": [{"author": {"login": "me"}, "body": stale_banner, "url": "https://github.com/acme/app/pull/9#issuecomment-4"}]
        },
        {"number": 10, "title": "No card", "url": "https://github.com/acme/app/pull/10", "headRefName": "f", "headRefOid": HEAD, "comments": []},
        {"title": "no number"}
    ]);
    let prs = prs_from_json(&data, Some("me"));
    assert_eq!(prs.len(), 4);
    let c = prs[0].card.as_ref().unwrap();
    assert_eq!(c.comment_id, Some(22), "viewer match ignores case; other authors skipped");
    assert!(!c.stale);
    assert_eq!(c.sha, HEAD);
    assert_eq!(c.counts.ran, 1);
    assert_eq!(prs[0].owner_repo.as_deref(), Some("acme/app"));
    assert!(prs[1].is_draft);
    assert!(prs[1].card.as_ref().unwrap().stale, "head moved past the card sha");
    assert!(prs[2].card.as_ref().unwrap().stale, "stale banner");
    assert!(prs[3].card.is_none());

    let any = prs_from_json(&data, None);
    assert_eq!(any[0].card.as_ref().unwrap().comment_id, Some(22), "newest card when viewer unknown");
    assert!(prs_from_json(&json!({}), None).is_empty());
}

#[test]
fn same_commit_prefixes() {
    assert!(same_commit(HEAD, &HEAD[..7]));
    assert!(same_commit(&HEAD[..7].to_uppercase(), HEAD));
    assert!(!same_commit(HEAD, OLD));
    assert!(!same_commit("", HEAD));
}

// ---------------------------------------------------------------- diffs

#[test]
fn parse_numstat_sums_and_counts_binary() {
    let d = parse_numstat("3\t1\tsrc/a.ts\n-\t-\timg.png\n10\t0\tsrc/b.ts\n\n");
    assert_eq!(d, DiffStat { added: 13, removed: 1, files: 3 });
    let f = parse_numstat_files("3\t1\tsrc/a.ts\n-\t-\timg.png\n");
    assert_eq!(f[0], FileChange { path: "src/a.ts".into(), added: 3, removed: 1 });
    assert_eq!(f[1].added, 0);
}

#[test]
fn branch_diff_stat_against_base() {
    let r = repo();
    let cwd = r.path().to_string_lossy().into_owned();
    // a.txt: "two" -> "2" and "three" added = 2 added, 1 removed; b.txt: 1 added.
    let want = DiffStat { added: 3, removed: 1, files: 2 };
    assert_eq!(branch_diff_stat(&cwd, Some("main"), &["feat/x"]), Some(want));
    assert_eq!(branch_diff_stat(&cwd, None, &["nope", "feat/x"]), Some(want), "default base; first head that resolves");
    assert_eq!(branch_diff_stat(&cwd, Some("main"), &["nope"]), None);
    assert_eq!(branch_diff_stat(&cwd, Some("missing"), &["feat/x"]), None);
    let many = diff_stats(&cwd, &[DiffRequest { base: Some("main".into()), heads: vec!["feat/x".into()] }, DiffRequest::default()]);
    assert_eq!(many, vec![Some(want), None]);
}

#[test]
fn compare_local_lists_commits_and_files() {
    let r = repo();
    let cwd = r.path().to_string_lossy().into_owned();
    let base = git(r.path(), &["rev-parse", "main"]);
    let head = git(r.path(), &["rev-parse", "HEAD"]);
    let c = compare_local(&cwd, &base, &head).unwrap();
    assert_eq!(c.source, "git");
    let subjects: Vec<&str> = c.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["Change a", "Add b"], "oldest first");
    assert_eq!(c.commits[1].sha, head);
    assert_eq!(c.commits[1].short, head[..7]);
    assert!(c.commits[0].at.is_some());
    let paths: Vec<&str> = c.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["a.txt", "b.txt"]);
    assert_eq!(compare_local(&cwd, OLD, &head), None, "unknown commit is not here");
    // compare_commits uses local git first and never needs gh for it.
    assert_eq!(compare_commits(&cwd, None, &base, &head).unwrap(), c);
    assert_eq!(compare_commits(&cwd, None, OLD, &head).unwrap_err().code, "gh_failed");
}

#[test]
fn compare_from_github_parses_response() {
    let data = json!({
        "commits": [
            {"sha": HEAD, "commit": {"message": "Fix it\n\nbody", "committer": {"date": NOW}}},
            {"sha": OLD, "commit": {"message": "Second"}}
        ],
        "files": [{"filename": "src/a.ts", "additions": 4, "deletions": 2}]
    });
    let c = compare_from_github_json(&data);
    assert_eq!(c.source, "github");
    assert_eq!(c.commits[0].subject, "Fix it");
    assert_eq!(c.commits[0].short, &HEAD[..7]);
    assert_eq!(c.commits[0].at.as_deref(), Some(NOW));
    assert_eq!(c.commits[1].at, None);
    assert_eq!(c.files, vec![FileChange { path: "src/a.ts".into(), added: 4, removed: 2 }]);
    assert!(compare_from_github_json(&json!({})).commits.is_empty());
}

// ---------------------------------------------------------------- render and warnings

#[test]
fn render_for_review_flags_removed_secrets() {
    let mut data = HandoffCardData { commit_sha: HEAD.into(), what_changed: vec!["Add rate limit".into()], ..Default::default() };
    let clean = render_for_review(&data);
    assert!(!clean.secrets_removed);
    assert!(clean.markdown.contains("Add rate limit"));
    data.what_changed = vec!["Set key ghp_abcdefghijklmnopqrstuvwxyz0123456789 in env".into()];
    let dirty = render_for_review(&data);
    assert!(dirty.secrets_removed);
    assert!(!dirty.markdown.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
}

#[test]
fn checkout_warnings_cover_branch_and_pr_head() {
    let g = git_info();
    assert!(checkout_warnings(Some("feat/x"), &g, None).is_empty());
    let w = checkout_warnings(Some("feat/other"), &g, None);
    assert_eq!(w.len(), 1);
    assert!(w[0].contains("feat/other") && w[0].contains("feat/x"));
    assert!(checkout_warnings(Some("HEAD"), &g, None).is_empty());
    let pr = PrInfo { head_sha: Some(pr_head()), ..Default::default() };
    let w = checkout_warnings(None, &g, Some(&pr));
    assert_eq!(w.len(), 1);
    assert!(w[0].contains(&pr_head()[..7]) && w[0].contains(&HEAD[..7]));
    let pr = PrInfo { head_sha: Some(HEAD[..7].into()), ..Default::default() };
    assert!(checkout_warnings(None, &g, Some(&pr)).is_empty());
}

#[test]
fn sibling_checkout_finds_the_worktree_a_session_ran_in() {
    let r = repo();
    let root = r.path().to_string_lossy().into_owned();
    let wt_parent = tempfile::tempdir().unwrap();
    let wt = wt_parent.path().join("feat");
    git(r.path(), &["worktree", "add", "-q", "-b", "wt-feat", &wt.to_string_lossy()]);
    let wt_n = awaito_sessions::paths::normalize_cwd(&std::fs::canonicalize(&wt).unwrap().to_string_lossy());
    let root_n = awaito_sessions::paths::normalize_cwd(&std::fs::canonicalize(r.path()).unwrap().to_string_lossy());
    assert_eq!(sibling_checkout(&root_n, &format!("{wt_n}/src")).as_deref(), Some(wt_n.as_str()));
    assert_eq!(sibling_checkout(&root_n, &root), None, "same checkout is not a sibling");
    assert_eq!(sibling_checkout(&root_n, "/somewhere/else"), None);
}
