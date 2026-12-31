//! The multi-repo inbox: repo names, owner groups, pins and mutes, setup plans and GitHub logins.

use std::fs;
use std::path::Path;

use awaito_cli::api::*;
use awaito_sessions::discover::{DiscoverOptions, DiscoveryCache};

fn repo(root: &str, owner: Option<&str>, name: &str, last: f64) -> RepoSummary {
    RepoSummary {
        root: root.into(),
        name: name.into(),
        owner: owner.map(String::from),
        owner_repo: owner.map(|o| format!("{o}/{name}")),
        sessions: 1,
        last_activity: last,
        ..Default::default()
    }
}

fn names(g: &OwnerGroup) -> Vec<&str> {
    g.repos.iter().map(|r| r.name.as_str()).collect()
}

#[test]
fn logins_and_repo_names_are_validated() {
    for ok in ["octocat", "a", "acme-bot", "A1-b2", "jdoe_acme", "a_b", &"x".repeat(39)] {
        assert!(is_valid_login(ok), "{ok}");
    }
    for bad in ["", "-", "--user", "-x", "a b", "a;rm", "évil", &"x".repeat(40), "a\n"] {
        assert!(!is_valid_login(bad), "{bad:?}");
    }
    assert!(is_owner_repo("acme/frontend"));
    assert!(is_owner_repo("acme/my.repo_2-x"));
    for bad in ["acme", "acme/", "/frontend", "acme/..", "acme/.", "acme/a/b", "ac me/x", "acme/x y", "acme/x;y"] {
        assert!(!is_owner_repo(bad), "{bad}");
    }
}

#[test]
fn only_github_remotes_name_an_owner() {
    assert_eq!(github_owner_repo("git@github.com:acme/frontend.git").as_deref(), Some("acme/frontend"));
    assert_eq!(github_owner_repo("https://github.com/acme/api").as_deref(), Some("acme/api"));
    assert_eq!(github_owner_repo("ssh://git@github.com/acme/api.git").as_deref(), Some("acme/api"));
    assert_eq!(github_owner_repo("https://token@github.com/acme/api.git").as_deref(), Some("acme/api"));
    assert_eq!(github_owner_repo("https://gitlab.com/acme/api.git"), None);
    assert_eq!(github_owner_repo("git@bitbucket.org:acme/api.git"), None);
    assert_eq!(github_owner_repo("/srv/git/api.git"), None);
    assert_eq!(github_owner_repo("https://github.com.evil.test/acme/api"), None);
}

#[test]
fn repo_roots_must_be_the_top_of_a_git_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("acme-frontend");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    let r = root.to_string_lossy().into_owned();
    let ok = validate_repo_root(&r).unwrap();
    assert!(Path::new(&ok).ends_with("acme-frontend"));
    assert!(validate_repo_root(&root.join("src").to_string_lossy()).is_err(), "a subfolder is not a root");
    assert!(validate_repo_root(&tmp.path().join("missing").to_string_lossy()).is_err());
    assert!(validate_repo_root(&tmp.path().to_string_lossy()).is_err(), "not a repo");
    assert!(validate_repo_root("").is_err());
    assert!(validate_repo_root("relative/path").is_err());
}

#[test]
fn groups_by_owner_with_pins_first_and_no_github_last() {
    let repos = vec![
        repo("/w/frontend", Some("acme"), "frontend", 50.0),
        repo("/w/api", Some("Acme"), "api", 90.0),
        repo("/w/docs", Some("acme"), "docs", 10.0),
        repo("/w/site", Some("globex"), "site", 100.0),
        repo("/w/tool", Some("initech"), "tool", 20.0),
        repo("/w/notes", None, "notes", 200.0),
        repo("/w/old", Some("globex"), "old", 5.0),
    ];
    let prefs = RepoPrefs { pinned: vec!["/w/docs".into()], muted: vec!["/w/old".into()] };
    let inbox = group_repos(repos, &prefs);
    let labels: Vec<&str> = inbox.groups.iter().map(|g| g.label.as_str()).collect();
    // acme holds a pin, so it leads; then globex (newest), initech; repos with no GitHub remote last.
    assert_eq!(labels, ["acme · 3 repos", "globex · 1 repo", "initech · 1 repo", "Not on GitHub · 1 repo"]);
    assert_eq!(names(&inbox.groups[0]), ["docs", "api", "frontend"], "pinned first, then newest");
    assert!(inbox.groups[0].repos[0].pinned);
    assert_eq!(inbox.groups[3].owner, None);
    // Muted repos leave the groups and are listed apart.
    assert_eq!(inbox.muted.len(), 1);
    assert_eq!(inbox.muted[0].name, "old");
    assert!(inbox.muted[0].muted);
    assert!(inbox.groups.iter().all(|g| g.repos.iter().all(|r| !r.muted)));
}

#[test]
fn a_repo_found_and_added_is_listed_once() {
    let mut added = repo("/w/frontend", Some("acme"), "frontend", 0.0);
    added.added = true;
    added.sessions = 0;
    let inbox = group_repos(vec![repo("/w/frontend", Some("acme"), "frontend", 50.0), added], &RepoPrefs::default());
    assert_eq!(inbox.groups.len(), 1);
    let r = &inbox.groups[0].repos[0];
    assert_eq!(inbox.groups[0].repos.len(), 1);
    assert!(r.added);
    assert_eq!(r.sessions, 1);
    assert_eq!(r.last_activity, 50.0);
}

#[test]
fn a_repo_added_from_a_worktree_and_found_at_its_main_checkout_is_listed_once() {
    let found = RepoSummary { common_dir: "/w/frontend/.git".into(), ..repo("/w/frontend", Some("acme"), "frontend", 50.0) };
    let mut added = RepoSummary { common_dir: "/w/frontend/.git".into(), ..repo("/w/frontend-wt", Some("acme"), "frontend", 0.0) };
    added.added = true;
    let inbox = group_repos(vec![found, added], &RepoPrefs::default());
    assert_eq!(inbox.groups[0].repos.len(), 1);
    assert!(inbox.groups[0].repos[0].added);
    assert_eq!(inbox.groups[0].repos[0].root, "/w/frontend");
}

#[test]
fn pin_and_mute_round_trip_through_json() {
    let mut p = RepoPrefs::default();
    assert!(p.set("/w/a", "pin", true));
    assert!(p.set("/w/b", "mute", true));
    assert!(p.set("/w/a", "pin", true), "pinning twice keeps one entry");
    assert!(!p.set("/w/a", "star", true));
    assert_eq!(p.pinned, ["/w/a"]);
    let back: RepoPrefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(back, p);
    p.set("/w/b", "mute", false);
    assert!(p.muted.is_empty());
    // Older saved files without these keys still load.
    assert_eq!(serde_json::from_str::<RepoPrefs>("{}").unwrap(), RepoPrefs::default());
}

#[test]
fn discovered_repos_get_names_and_owners() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let mk = |dir: &str, url: Option<&str>| {
        let root = t.join(dir);
        fs::create_dir_all(root.join(".git")).unwrap();
        let cfg = url.map(|u| format!("[remote \"origin\"]\n\turl = {u}\n")).unwrap_or_default();
        fs::write(root.join(".git/config"), cfg).unwrap();
        root
    };
    let front = mk("acme-frontend", Some("git@github.com:acme/frontend.git"));
    let local = mk("scratch", None);
    let claude = t.join("claude/projects");
    for (i, root) in [&front, &local].iter().enumerate() {
        let d = claude.join(format!("p{i}"));
        fs::create_dir_all(&d).unwrap();
        let line = format!("{{\"cwd\":{}}}\n", serde_json::to_string(&root.to_string_lossy()).unwrap());
        fs::write(d.join("s.jsonl"), line).unwrap();
    }
    let opts = DiscoverOptions {
        claude_config_dirs: Some(vec![t.join("claude")]),
        codex_roots: Some(vec![t.join("no-codex")]),
        ..Default::default()
    };
    let mut rows = discover_repo_summaries(&opts, &mut DiscoveryCache::default());
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0].name.as_str(), rows[0].owner.as_deref()), ("frontend", Some("acme")));
    assert_eq!(rows[0].owner_repo.as_deref(), Some("acme/frontend"));
    assert_eq!((rows[1].name.as_str(), rows[1].owner.as_deref()), ("scratch", None));
    let added = summary_for_root(&front.join(".git").parent().unwrap().to_string_lossy()).unwrap();
    assert!(added.added);
    assert_eq!(added.owner_repo.as_deref(), Some("acme/frontend"));
    let found = rows.iter().find(|r| r.name == "frontend").unwrap();
    assert!(!added.common_dir.is_empty());
    assert_eq!(added.common_dir, found.common_dir, "one key for the found and the added row");
    assert_eq!(added.root, found.root);
    assert!(summary_for_root(&t.join("nowhere").to_string_lossy()).is_err());
}

#[test]
fn setup_plan_lists_files_and_never_overwrites_a_custom_workflow() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("claude-config");
    fs::create_dir_all(&cfg).unwrap();
    // This test binary owns its environment: no other test here reads CLAUDE_CONFIG_DIR.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &cfg) };
    let a = tmp.path().join("acme-frontend");
    let b = tmp.path().join("acme-api");
    for r in [&a, &b] {
        fs::create_dir_all(r.join(".git")).unwrap();
    }
    fs::create_dir_all(b.join(".github/workflows")).unwrap();
    fs::write(b.join(".github/workflows/awaito-stale.yml"), "name: custom\n").unwrap();
    let roots = vec![a.to_string_lossy().into_owned(), b.to_string_lossy().into_owned()];
    let st = repo_setup_state(&roots[0]);
    assert_eq!((st.hook.as_str(), st.workflow.as_str(), st.ready), ("missing", "missing", false));
    assert_eq!(repo_setup_state(&roots[1]).workflow, "differs");

    let plan = setup_plan(&roots);
    let kinds = |i: usize| plan[i].files.iter().map(|f| (f.kind.as_str(), f.action.as_str())).collect::<Vec<_>>();
    assert_eq!(kinds(0), [("hook", "create"), ("workflow", "create")]);
    assert_eq!(kinds(1), [("hook", "create")]);
    assert!(plan[1].workflow_kept);
    assert!(plan[0].files[0].path.ends_with("settings.local.json"));

    // A write the user did not approve stops the whole run: nothing is written.
    let approved: Vec<String> = plan.iter().flat_map(|p| p.files.iter().map(|f| f.path.clone())).collect();
    let err = setup_repos(&roots, &approved[1..]).unwrap_err();
    assert_eq!(err.code, "plan_changed");
    assert!(!repo_setup_state(&roots[0]).ready && !a.join(awaito_card::WORKFLOW_REL_PATH).exists());

    let done = setup_repos(&roots, &approved).unwrap();
    assert_eq!(done.len(), 2);
    assert!(done.iter().all(|r| r.ok), "{done:?}");
    assert!(repo_setup_state(&roots[0]).ready);
    assert_eq!(fs::read_to_string(b.join(".github/workflows/awaito-stale.yml")).unwrap(), "name: custom\n");
    assert!(setup_plan(&roots[..1])[0].files.is_empty(), "a ready repo plans nothing");
    // Setup writes files only: no commit appears (these repos have no objects at all).
    assert!(!a.join(".git/refs/heads").exists());
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
}

const STATUS_JSON: &str = r#"{"hosts":{"github.com":[
  {"state":"success","active":true,"host":"github.com","login":"acme-dev","tokenSource":"keyring","scopes":"repo","gitProtocol":"ssh"},
  {"state":"success","active":false,"host":"github.com","login":"globex-ci","tokenSource":"keyring","scopes":"repo","gitProtocol":"https"},
  {"state":"error","active":false,"host":"github.com","login":"expired-one","tokenSource":"keyring"}
],"ghe.example.test":[{"state":"success","active":true,"login":"enterprise-user"}]}}"#;

const STATUS_TEXT: &str = "github.com
  ✓ Logged in to github.com account acme-dev (keyring)
  - Active account: true
  - Git operations protocol: ssh
  - Token: gho_abcdefghijklmnopqrstuvwxyz0123456789
  - Token scopes: 'gist', 'read:org', 'repo'

  ✓ Logged in to github.com account globex-ci (GH_CONFIG_DIR/hosts.yml)
  - Active account: false
  - Token: ghp_ZYXWVUTSRQPONMLKJIHGFEDCBA9876543210
ghe.example.test
  ✓ Logged in to ghe.example.test account enterprise-user (keyring)
  - Active account: true
";

#[test]
fn auth_status_gives_logins_and_never_tokens() {
    let j = parse_auth_status_json(STATUS_JSON);
    assert_eq!(
        j,
        [GhLogin { login: "acme-dev".into(), active: true }, GhLogin { login: "globex-ci".into(), active: false }]
    );
    let t = parse_auth_status_text(STATUS_TEXT);
    assert_eq!(t, j);
    let old = parse_auth_status_text("github.com\n  ✓ Logged in to github.com as octo-old (oauth_token)\n  ✓ Token: gho_x\n");
    assert_eq!(old, [GhLogin { login: "octo-old".into(), active: true }]);
    for out in [serde_json::to_string(&j).unwrap(), serde_json::to_string(&t).unwrap(), format!("{t:?}")] {
        assert!(!out.contains("gho_") && !out.contains("ghp_"), "{out}");
    }
    assert!(parse_auth_status_json("not json").is_empty());
    assert!(parse_auth_status_text("You are not logged into any GitHub hosts.").is_empty());
}

#[test]
fn bad_logins_never_reach_gh() {
    for bad in ["--hostname", "a b", "", "x;y"] {
        let e = login_token(bad).unwrap_err();
        assert_eq!(e.code, "bad_login");
    }
    // Invalid repos and logins are dropped before any gh call.
    let access = repo_access(&["acme/../x".into(), "nope".into()], &["--user".into()]);
    assert!(access.is_empty());
}

#[test]
fn default_login_is_the_one_that_sees_most_of_an_owner() {
    let access = vec![
        RepoAccess { owner_repo: "acme/frontend".into(), logins: vec!["acme-dev".into(), "globex-ci".into()], ..Default::default() },
        RepoAccess { owner_repo: "acme/api".into(), logins: vec!["acme-dev".into()], ..Default::default() },
        RepoAccess { owner_repo: "Globex/site".into(), logins: vec!["acme-dev".into(), "globex-ci".into()], ..Default::default() },
        RepoAccess { owner_repo: "initech/tool".into(), logins: vec![], ..Default::default() },
    ];
    let logins = [GhLogin { login: "acme-dev".into(), active: false }, GhLogin { login: "globex-ci".into(), active: true }];
    let d = default_owner_logins(&access, &logins);
    assert_eq!(d.get("acme").map(String::as_str), Some("acme-dev"));
    assert_eq!(d.get("globex").map(String::as_str), Some("globex-ci"), "a tie goes to the active account");
    assert!(!d.contains_key("initech"), "no login can see it");
    let json = serde_json::to_string(&access).unwrap();
    assert!(!json.contains("gho_") && !json.contains("token"), "access lists logins only: {json}");
}

#[test]
fn repos_are_one_flat_list_newest_first() {
    let list = recent_repos(vec![
        repo("/w/frontend", Some("acme"), "frontend", 50.0),
        repo("/w/site", Some("globex"), "site", 100.0),
        repo("/w/notes", None, "notes", 200.0),
        repo("/w/zed", Some("acme"), "zed", 0.0),
        repo("/w/api", Some("acme"), "Api", 0.0),
    ]);
    let names: Vec<&str> = list.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["notes", "site", "frontend", "Api", "zed"], "newest session first, then by name");
}
