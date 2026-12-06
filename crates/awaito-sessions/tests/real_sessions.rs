//! Smoke test against the newest real local Claude Code and Codex sessions on this machine.
//! Ignored by default: run with `cargo test --test real_sessions -- --ignored --nocapture`.
//! Finds files through the same discovery rules as the library; no personal paths are hard-coded.

use awaito_sessions::paths::{claude_config_dirs, codex_sessions_dir};
use awaito_sessions::sessions::{parse_claude_session, parse_codex_session};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn newest(root: &Path, accept: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if accept(&p) {
                let m = e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(bm, _)| m > *bm) {
                    best = Some((m, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn is_jsonl(p: &Path) -> bool {
    p.extension().is_some_and(|x| x == "jsonl")
}

#[test]
#[ignore = "reads real local sessions"]
fn newest_claude_session_parses() {
    let Some(p) = claude_config_dirs().iter().filter_map(|c| newest(&c.join("projects"), &is_jsonl)).max_by_key(|p| {
        std::fs::metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
    }) else {
        eprintln!("no Claude Code session on this machine; skipped");
        return;
    };
    let rec = parse_claude_session(&p).expect("parse");
    eprintln!("claude: events={} commands={} edits={} todos={} claims={} cwd={:?} branch={:?}",
              rec.raw_event_count, rec.commands.len(), rec.edits.len(), rec.todos.len(), rec.claims.len(),
              rec.cwd.is_some(), rec.branch.is_some());
    assert_eq!(rec.agent, "claude");
    assert!(rec.raw_event_count > 0);
}

#[test]
#[ignore = "reads real local sessions"]
fn newest_codex_session_parses() {
    let accept = |p: &Path| is_jsonl(p) && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("rollout-"));
    let Some(p) = newest(&codex_sessions_dir(), &accept) else {
        eprintln!("no Codex rollout on this machine; skipped");
        return;
    };
    let rec = parse_codex_session(&p).expect("parse");
    eprintln!("codex: events={} commands={} edits={} claims={} cwd={:?}",
              rec.raw_event_count, rec.commands.len(), rec.edits.len(), rec.claims.len(), rec.cwd.is_some());
    assert_eq!(rec.agent, "codex");
    assert!(rec.raw_event_count > 0);
}
