//! `awaito` command line: `init`, `inspect`, `card`, `stale-check` and `hook`. Output, exit codes and flags
//! match the Python CLI (`cli/awaito_cli`). The argument parser is hand-written to keep the binary small.

use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use awaito_card::{GhClient, NON_TTY_ERROR, mark_card_stale, parse_card_marker, review_and_approve_stdio, stdin_is_interactive};
use awaito_card::util::one_line;
use awaito_sessions::paths::{expand_user, find_repo_root, normalize_cwd};
use awaito_sessions::{CommandStatus, SessionRecord, hooks, read_latest_session};
use awaito_cli::api::{self, py_json_list};
use awaito_cli::evidence::{collect_git_info, tsv};
use awaito_cli::post::{PostIntent, PostRequest, post_card_as_login, terminal_review};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const MAIN_USAGE: &str = "usage: awaito [-h] [--version] {card,hook,init,inspect,stale-check} ...";

const MAIN_HELP: &str = "\
usage: awaito [-h] [--version] {card,hook,init,inspect,stale-check} ...

Proof for coding-agent handoffs.

positional arguments:
  {card,hook,init,inspect,stale-check}
    card                Draft the handoff card for the latest session, approve it, post it on the PR
    hook                Agent hooks (run by the agent, or install them)
    init                Set up Awaito for this repo: agent hook and the stale-mark GitHub Action
    inspect             Show what the latest local agent session ran and changed
    stale-check         Mark a posted card stale for a new head commit

options:
  -h, --help            show this help message and exit
  --version             show program's version number and exit
";

const HOOK_HELP: &str = "\
usage: awaito hook [-h] {claude,codex,install} ...

positional arguments:
  {claude,codex,install}
    claude              Claude Code hook entry point (reads hook JSON on stdin)
    codex               Codex notify entry point (JSON as argument or on stdin)
    install             Add the Claude Code hook to this project's settings

options:
  -h, --help            show this help message and exit
";

struct Spec {
    usage: &'static str,
    help: &'static str,
    flags: &'static [&'static str],
    options: &'static [&'static str],
    /// Extra positional arguments are kept (only `hook codex`).
    positionals: bool,
}

const INIT: Spec = Spec {
    usage: "usage: awaito init [-h] [--cwd CWD] [--global] [--no-hook] [--no-workflow] [--force]",
    help: "\
options:
  -h, --help     show this help message and exit
  --cwd CWD      Repo folder (default: current folder's repo root)
  --global       Install the Claude Code hook in your user settings instead of this repo
  --no-hook      Skip the Claude Code hook
  --no-workflow  Skip the GitHub Action that marks cards stale
  --force        Overwrite an existing awaito-stale.yml that differs
",
    flags: &["--global", "--no-hook", "--no-workflow", "--force"],
    options: &["--cwd"],
    positionals: false,
};

const INSPECT: Spec = Spec {
    usage: "usage: awaito inspect [-h] [--cwd CWD] [--agent {auto,claude,codex}] [--session SESSION] [--json]",
    help: "\
options:
  -h, --help            show this help message and exit
  --cwd CWD             Repo or folder (default: current folder)
  --agent {auto,claude,codex}
  --session SESSION     Read this session file instead of the latest one
  --json                Print JSON
",
    flags: &["--json"],
    options: &["--cwd", "--agent", "--session"],
    positionals: false,
};

const CARD: Spec = Spec {
    usage: "usage: awaito card [-h] [--cwd CWD] [--agent {auto,claude,codex}] [--session SESSION] [--pr PR] \
[--new-comment] [--dry-run] [--output OUTPUT] [--json]",
    help: "\
options:
  -h, --help            show this help message and exit
  --cwd CWD             Repo or folder (default: current folder)
  --agent {auto,claude,codex}
  --session SESSION     Read this session file instead of the latest one
  --pr PR               PR number or URL (default: the PR for the current branch)
  --new-comment         Post a new comment when the last card is gone or its post was not confirmed
  --dry-run             Print the card; do not post
  --output OUTPUT       Write the card to this file; do not post
  --json                Print the evidence and card as JSON; do not post
",
    flags: &["--new-comment", "--dry-run", "--json"],
    options: &["--cwd", "--agent", "--session", "--pr", "--output"],
    positionals: false,
};

const STALE: Spec = Spec {
    usage: "usage: awaito stale-check [-h] --body-file BODY_FILE --head-sha HEAD_SHA [--commits COMMITS] [--in-place]",
    help: "\
options:
  -h, --help            show this help message and exit
  --body-file BODY_FILE
                        Markdown of the posted card
  --head-sha HEAD_SHA   The PR's new head commit
  --commits COMMITS     New commits since the card's commit
  --in-place            Rewrite --body-file instead of printing
",
    flags: &["--in-place"],
    options: &["--body-file", "--head-sha", "--commits"],
    positionals: false,
};

const HOOK_CLAUDE: Spec = Spec {
    usage: "usage: awaito hook claude [-h]",
    help: "options:\n  -h, --help  show this help message and exit\n",
    flags: &[],
    options: &[],
    positionals: false,
};

const HOOK_CODEX: Spec = Spec {
    usage: "usage: awaito hook codex [-h] [payload ...]",
    help: "positional arguments:\n  payload\n\noptions:\n  -h, --help  show this help message and exit\n",
    flags: &[],
    options: &[],
    positionals: true,
};

const HOOK_INSTALL: Spec = Spec {
    usage: "usage: awaito hook install [-h] [--global] [--cwd CWD]",
    help: "\
options:
  -h, --help  show this help message and exit
  --global    Install in the user's Claude Code settings instead
  --cwd CWD   Project folder (default: current folder's repo root)
",
    flags: &["--global"],
    options: &["--cwd"],
    positionals: false,
};

/// Parsed arguments of one subcommand.
#[derive(Default)]
struct Args {
    flags: HashSet<String>,
    opts: HashMap<String, String>,
    positionals: Vec<String>,
}

impl Args {
    fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }
    fn opt(&self, name: &str) -> Option<&str> {
        self.opts.get(name).map(String::as_str).filter(|s| !s.is_empty())
    }
}

/// An argument error or a help/version request that ends the run early.
enum Early {
    Exit(u8),
}

fn usage_error(usage: &str, prog: &str, msg: &str) -> Early {
    eprintln!("{usage}");
    eprintln!("{prog}: error: {msg}");
    Early::Exit(2)
}

fn parse(spec: &Spec, prog: &str, argv: &[String]) -> Result<Args, Early> {
    let mut a = Args::default();
    let mut unknown: Vec<String> = Vec::new();
    let mut i = 0;
    let mut only_positionals = false;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;
        if only_positionals || !arg.starts_with('-') || arg == "-" {
            if spec.positionals {
                a.positionals.push(arg.clone());
            } else {
                unknown.push(arg.clone());
            }
            continue;
        }
        if arg == "--" {
            only_positionals = true;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            print!("{}\n\n{}", spec.usage, spec.help);
            return Err(Early::Exit(0));
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        if spec.flags.contains(&name.as_str()) {
            if inline.is_some() {
                return Err(usage_error(spec.usage, prog, &format!("argument {name}: ignored explicit argument")));
            }
            a.flags.insert(name);
        } else if spec.options.contains(&name.as_str()) {
            let value = match inline {
                Some(v) => v,
                None => match argv.get(i) {
                    Some(v) if !v.starts_with('-') || v == "-" => {
                        i += 1;
                        v.clone()
                    }
                    _ => {
                        return Err(usage_error(spec.usage, prog, &format!("argument {name}: expected one argument")));
                    }
                },
            };
            a.opts.insert(name, value);
        } else if spec.positionals {
            a.positionals.push(arg.clone());
        } else {
            unknown.push(arg.clone());
        }
    }
    if !unknown.is_empty() {
        eprintln!("{MAIN_USAGE}");
        eprintln!("awaito: error: unrecognized arguments: {}", unknown.join(" "));
        return Err(Early::Exit(2));
    }
    if let Some(agent) = a.opts.get("--agent")
        && !["auto", "claude", "codex"].contains(&agent.as_str())
    {
        return Err(usage_error(
            spec.usage,
            prog,
            &format!("argument --agent: invalid choice: '{agent}' (choose from 'auto', 'claude', 'codex')"),
        ));
    }
    Ok(a)
}

fn err(msg: &str) {
    eprintln!("awaito: {msg}");
}

fn cwd_or_current(cwd: Option<&str>) -> String {
    match cwd {
        Some(c) => c.to_string(),
        None => std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| ".".into()),
    }
}

fn repo_root(cwd: Option<&str>) -> PathBuf {
    let base = normalize_cwd(&cwd_or_current(cwd));
    PathBuf::from(find_repo_root(&base).unwrap_or(base))
}

fn out(text: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(text.as_bytes());
    let _ = o.flush();
}

fn read_stdin_if_piped() -> String {
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

// ---------------------------------------------------------------- init

fn cmd_init(a: &Args) -> u8 {
    let global = a.flag("--global");
    let root = repo_root(a.opt("--cwd"));
    let mut ok = true;
    if !a.flag("--no-hook") {
        match hooks::install_claude_hook(if global { None } else { Some(&root) }, global) {
            Ok(path) => println!("Claude Code hook: installed in {}", path.display()),
            Err(e) => {
                err(&e.to_string());
                ok = false;
            }
        }
    }
    println!("Codex: add this line to ~/.codex/config.toml to capture turn ends:");
    println!("  notify = {}", py_json_list(&hooks::hook_argv("codex")));
    if !a.flag("--no-workflow") {
        match awaito_card::install_stale_workflow(&root, a.flag("--force")) {
            Ok((path, true)) => {
                println!("GitHub Action: wrote {}", path.display());
                println!("  Commit and push it so new commits mark the posted card stale, laptop closed.");
            }
            Ok((path, false)) => {
                let same = std::fs::read(&path)
                    .ok()
                    .is_some_and(|b| String::from_utf8_lossy(&b) == awaito_card::render_stale_workflow());
                if path.is_file() && same {
                    println!("GitHub Action: {} is already up to date", path.display());
                } else {
                    println!("GitHub Action: {} exists and differs; kept it. Use --force to replace it.", path.display());
                }
            }
            Err(e) => {
                err(&format!("could not write {}: {e}", root.join(awaito_card::WORKFLOW_REL_PATH).display()));
                ok = false;
            }
        }
    }
    println!("Next: run `awaito card --dry-run` after your agent finishes, then `awaito card` to approve and post.");
    if ok { 0 } else { 1 }
}

// ---------------------------------------------------------------- inspect

fn short(ts: Option<&str>) -> String {
    match ts.filter(|t| !t.is_empty()) {
        None => "?".into(),
        Some(t) => t.replace('T', " ").chars().take(19).collect(),
    }
}

/// The text `awaito inspect` prints for a session.
pub fn render_inspect(rec: &SessionRecord, max_commands: usize) -> String {
    let mut l: Vec<String> = Vec::new();
    let or_q = |o: &Option<String>| o.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into());
    l.push(format!("Agent:    {}", rec.agent));
    l.push(format!("Session:  {}", rec.session_id));
    l.push(format!("File:     {}", rec.path));
    l.push(format!("Cwd:      {}", or_q(&rec.cwd)));
    l.push(format!("Branch:   {}", or_q(&rec.branch)));
    l.push(format!(
        "Started:  {}   Updated: {}   Events: {}",
        short(rec.started_at.as_deref()),
        short(rec.updated_at.as_deref()),
        rec.raw_event_count
    ));
    let passed = rec.commands.iter().filter(|c| c.status == CommandStatus::Passed).count();
    let failed = rec.commands.iter().filter(|c| c.status == CommandStatus::Failed).count();
    let unknown = rec.commands.len() - passed - failed;
    l.push(String::new());
    l.push(format!(
        "Commands: {} ({passed} passed, {failed} failed, {unknown} unknown exit)",
        rec.commands.len()
    ));
    let last_edit = tsv(rec.last_edit_at.as_deref());
    let shown = &rec.commands[rec.commands.len().saturating_sub(max_commands)..];
    if rec.commands.len() > shown.len() {
        l.push(format!("  ... {} earlier not shown", rec.commands.len() - shown.len()));
    }
    for c in shown {
        let code = c.exit_code.map_or("?".to_string(), |e| e.to_string());
        let before = match (rec.last_edit_at.as_deref(), c.ended_at.as_deref()) {
            (Some(le), Some(end)) if !le.is_empty() && !end.is_empty() && tsv(Some(end)) < last_edit => {
                "  [before last edit]"
            }
            _ => "",
        };
        l.push(format!(
            "  {}  {:<7} exit {code:>3}  {}{before}",
            short(c.started_at.as_deref()),
            c.status.as_str(),
            one_line(&c.command, 100)
        ));
    }
    l.push(String::new());
    let distinct: HashSet<&str> = rec.edits.iter().map(|e| e.path.as_str()).collect();
    l.push(format!(
        "Files changed: {} ({} edits), last edit {}",
        distinct.len(),
        rec.edits.len(),
        short(rec.last_edit_at.as_deref())
    ));
    let mut seen: Vec<&str> = Vec::new();
    for e in rec.edits.iter().rev() {
        if !seen.contains(&e.path.as_str()) {
            seen.push(&e.path);
        }
    }
    for p in seen.iter().take(20) {
        l.push(format!("  {p}"));
    }
    if seen.len() > 20 {
        l.push(format!("  ... {} more", seen.len() - 20));
    }
    if !rec.todos.is_empty() {
        l.push(String::new());
        l.push("Todos:".into());
        for t in &rec.todos {
            let mark = match t.status.as_str() {
                "completed" => "x",
                "in_progress" => "~",
                _ => " ",
            };
            l.push(format!("  [{mark}] {}", one_line(&t.text, 100)));
        }
    }
    l.push(String::new());
    l.push("Agent says (not proof):".into());
    if rec.claims.is_empty() {
        l.push("  (nothing)".into());
    } else {
        for cl in &rec.claims[rec.claims.len().saturating_sub(10)..] {
            l.push(format!("  - {}", one_line(&cl.text, 160)));
        }
    }
    l.join("\n")
}

fn cmd_inspect(a: &Args) -> u8 {
    let cwd = cwd_or_current(a.opt("--cwd"));
    let rec = match read_latest_session(&cwd, a.opt("--agent").unwrap_or("auto"), a.opt("--session")) {
        Ok(r) => r,
        Err(e) => {
            err(&e.to_string());
            return 1;
        }
    };
    if a.flag("--json") {
        println!("{}", serde_json::to_string_pretty(&rec.to_json()).unwrap_or_default());
    } else {
        println!("{}", render_inspect(&rec, 40));
    }
    0
}

// ---------------------------------------------------------------- card

fn cmd_card(a: &Args) -> u8 {
    let cwd = normalize_cwd(&cwd_or_current(a.opt("--cwd")));
    let posting = !(a.flag("--dry-run") || a.opt("--output").is_some() || a.flag("--json"));
    if posting && !stdin_is_interactive() {
        err(NON_TTY_ERROR);
        return 2;
    }
    let mut warnings = Vec::new();
    let session = match api::load_session(&cwd, a.opt("--agent").unwrap_or("auto"), a.opt("--session"), &mut warnings)
    {
        Ok(s) => s,
        Err(e) => {
            err(&e.message);
            return 1;
        }
    };
    for w in &warnings {
        err(w);
    }
    let gh = GhClient::system();
    let gh_ok = gh.gh_available();
    let pr_info = if gh_ok { gh.fetch_pr_info(Path::new(&cwd), a.opt("--pr")) } else { None };
    if let Some(p) = a.opt("--pr")
        && pr_info.is_none()
    {
        err(&format!("could not read PR {p} with gh (is gh installed and logged in?)"));
        if posting {
            return 1;
        }
    }
    let git = collect_git_info(&cwd, pr_info.as_ref().and_then(|p| p.base_ref.as_deref()));
    if !git.is_repo {
        err(&format!("{cwd} is not a git repository"));
        return 1;
    }
    let branch = git.branch.clone();
    let draft = api::draft_from(&cwd, session.as_ref(), pr_info.as_ref(), git, Vec::new());
    let text = draft.markdown;

    if a.flag("--json") {
        let v = serde_json::json!({ "evidence": draft.evidence, "card": text });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return 0;
    }
    if let Some(o) = a.opt("--output") {
        let path = PathBuf::from(expand_user(o));
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            err(&format!("cannot write {}: {e}", path.display()));
            return 1;
        }
        if let Err(e) = std::fs::write(&path, text.as_bytes()) {
            err(&format!("cannot write {}: {e}", path.display()));
            return 1;
        }
        println!("Card written to {} (not posted).", path.display());
        return 0;
    }
    if a.flag("--dry-run") {
        out(&text);
        return 0;
    }

    let Some(pr) = pr_info else {
        if !gh_ok {
            err("posting needs the GitHub CLI (gh). Install it and run `gh auth login`, or use --dry-run.");
        } else {
            err(&format!(
                "no PR found for branch {}. Push and open a PR first, or use --dry-run.",
                branch.as_deref().unwrap_or("?")
            ));
        }
        return 1;
    };
    let Some(repo) = pr.owner_repo.clone().or_else(|| gh.repo_name_with_owner(Path::new(&cwd))) else {
        err("could not tell which GitHub repo this PR is in. Nothing was posted.");
        return 1;
    };
    let draft = PostRequest {
        repo: &repo,
        pr: pr.number,
        body: &text,
        login: None,
        seen: None,
        intent: if a.flag("--new-comment") { PostIntent::Repost } else { PostIntent::Approve },
        conflict: None,
    };
    let (login, seen) = match terminal_review(&draft) {
        Ok(revision) => revision,
        Err(e) => {
            err(&e.message);
            return 1;
        }
    };
    println!("Posting as @{login} on {repo} PR #{}.", pr.number);
    let Some(approved) = review_and_approve_stdio(&text) else { return 1 };
    let request = PostRequest { body: &approved, login: Some(&login), seen: Some(&seen), ..draft };
    let result = post_card_as_login(&request).or_else(|e| {
        let Some(conflict) = e.conflict.as_ref() else { return Err(e) };
        err(&e.message);
        if !conflict.url.is_empty() {
            err(&conflict.url);
        }
        eprint!("Replace comment #{} on {repo} PR #{}? Type replace to confirm: ", conflict.id, pr.number);
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() || line.trim() != "replace" {
            return Err(api::ApiError::new("cancelled", "Replacement cancelled. Check the comment on GitHub."));
        }
        post_card_as_login(&PostRequest { intent: PostIntent::Replace, conflict: Some(conflict), ..request })
    });
    match result {
        Ok(sent) => {
            let res = sent.result;
            let verb = if res.action == "updated" { "Updated the card in place" } else { "Posted the card" };
            let url = if res.url.is_empty() { &pr.url } else { &res.url };
            println!("{verb} on PR #{}: {url}", pr.number);
            0
        }
        Err(e) => {
            err(&e.message);
            if matches!(e.code.as_str(), "post_absent" | "card_deleted") {
                err("Check the PR. To post it as a new comment, run this again with --new-comment.");
            }
            1
        }
    }
}

// ---------------------------------------------------------------- stale-check

fn cmd_stale_check(a: &Args) -> u8 {
    let (Some(body_file), Some(head)) = (a.opts.get("--body-file"), a.opts.get("--head-sha")) else {
        let mut missing = Vec::new();
        if !a.opts.contains_key("--body-file") {
            missing.push("--body-file");
        }
        if !a.opts.contains_key("--head-sha") {
            missing.push("--head-sha");
        }
        eprintln!("{}", STALE.usage);
        eprintln!("awaito stale-check: error: the following arguments are required: {}", missing.join(", "));
        return 2;
    };
    let commits = match a.opts.get("--commits") {
        None => None,
        Some(n) => match n.trim().parse::<i64>() {
            Ok(v) => Some(v.max(0) as u64),
            Err(_) => {
                eprintln!("{}", STALE.usage);
                eprintln!("awaito stale-check: error: argument --commits: invalid int value: '{n}'");
                return 2;
            }
        },
    };
    let path = PathBuf::from(expand_user(body_file));
    let body = match std::fs::read(&path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            err(&format!("cannot read {}: {e}", path.display()));
            return 1;
        }
    };
    if parse_card_marker(&body).is_none() {
        err(&format!("{} has no Awaito card marker", path.display()));
        return 1;
    }
    let (new, changed) = mark_card_stale(&body, head, commits, None);
    if a.flag("--in-place") {
        if changed {
            if let Err(e) = std::fs::write(&path, new.as_bytes()) {
                err(&format!("cannot write {}: {e}", path.display()));
                return 1;
            }
            println!("Marked stale: {}", path.display());
        } else {
            println!("Unchanged: {}", path.display());
        }
        return 0;
    }
    out(&new);
    if !changed {
        eprintln!("awaito: card unchanged (proof already matches this commit or is already marked)");
    }
    0
}

// ---------------------------------------------------------------- hook

fn cmd_hook(rest: &[String]) -> u8 {
    let Some(sub) = rest.first() else {
        print!("{HOOK_HELP}");
        return 0;
    };
    let argv = &rest[1..];
    match sub.as_str() {
        "-h" | "--help" => {
            print!("{HOOK_HELP}");
            0
        }
        "claude" => match parse(&HOOK_CLAUDE, "awaito hook claude", argv) {
            Err(Early::Exit(c)) => c,
            Ok(_) => clamp(hooks::handle_claude_hook(&read_stdin_if_piped())),
        },
        "codex" => match parse(&HOOK_CODEX, "awaito hook codex", argv) {
            Err(Early::Exit(c)) => c,
            Ok(a) => {
                let text = if a.positionals.is_empty() { read_stdin_if_piped() } else { String::new() };
                clamp(hooks::handle_codex_hook(&a.positionals, &text))
            }
        },
        "install" => match parse(&HOOK_INSTALL, "awaito hook install", argv) {
            Err(Early::Exit(c)) => c,
            Ok(a) => {
                let global = a.flag("--global");
                let root = if global { None } else { Some(repo_root(a.opt("--cwd"))) };
                match hooks::install_claude_hook(root.as_deref(), global) {
                    Ok(path) => {
                        println!("Claude Code hook installed in {}", path.display());
                        println!("Command: {}", hooks::hook_command("claude"));
                        println!("Codex: add this line to ~/.codex/config.toml to capture turn ends:");
                        println!("  notify = {}", py_json_list(&hooks::hook_argv("codex")));
                        0
                    }
                    Err(e) => {
                        err(&e.to_string());
                        1
                    }
                }
            }
        },
        other => {
            eprintln!("usage: awaito hook [-h] {{claude,codex,install}} ...");
            eprintln!(
                "awaito hook: error: argument hook_cmd: invalid choice: '{other}' (choose from 'claude', 'codex', 'install')"
            );
            2
        }
    }
}

fn clamp(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}

// ---------------------------------------------------------------- main

fn run(argv: &[String]) -> u8 {
    // Global options come before the subcommand, as in argparse.
    let i = 0;
    if let Some(first) = argv.first().filter(|a| a.starts_with('-')) {
        match first.as_str() {
            "--version" => {
                println!("awaito {VERSION}");
                return 0;
            }
            "-h" | "--help" => {
                print!("{MAIN_HELP}");
                return 0;
            }
            other => {
                eprintln!("{MAIN_USAGE}");
                eprintln!("awaito: error: unrecognized arguments: {other}");
                return 2;
            }
        }
    }
    let Some(cmd) = argv.get(i) else {
        print!("{MAIN_HELP}");
        return 2;
    };
    let rest = &argv[i + 1..];
    let (spec, prog, f): (&Spec, &str, fn(&Args) -> u8) = match cmd.as_str() {
        "init" => (&INIT, "awaito init", cmd_init),
        "inspect" => (&INSPECT, "awaito inspect", cmd_inspect),
        "card" => (&CARD, "awaito card", cmd_card),
        "stale-check" => (&STALE, "awaito stale-check", cmd_stale_check),
        "hook" => return cmd_hook(rest),
        other => {
            eprintln!("{MAIN_USAGE}");
            eprintln!(
                "awaito: error: argument command: invalid choice: '{other}' \
(choose from 'card', 'hook', 'init', 'inspect', 'stale-check')"
            );
            return 2;
        }
    };
    match parse(spec, prog, rest) {
        Ok(a) => f(&a),
        Err(Early::Exit(c)) => c,
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    ExitCode::from(run(&argv))
}
