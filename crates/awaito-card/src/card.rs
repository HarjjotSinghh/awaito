//! Markdown handoff card, fields in the posting order of the product doc (05-PRODUCT-NOW.md).
//!
//! Card v2 uses only what GitHub draws natively in a comment: an alert box for the status, tables for the
//! people fields and the checks, and a collapsed `<details>` for the agent's own claims. No images: the
//! card stays text that reviewers, search, screen readers and other agents can read.
//!
//! The whole card goes through the redactor last, so a secret can never reach the post, and mentions in
//! agent-written text are defused so a quoted claim never pings anyone. The card never carries command
//! output, diffs or transcripts: the input types have no field for them.

use crate::redact::redact_text;
use crate::types::{ExpectedCheck, HandoffCardData, RanCheck, UnverifiedCheck};
use crate::util::{fmt_time, now_iso, one_line};

/// Text cut for bullets and quoted claims.
const BULLET_WIDTH: usize = 160;
/// Text cut inside a table cell.
const CELL_WIDTH: usize = 120;

/// Footer line under every card.
pub const FOOTER: &str = "<sub>Drafted by Awaito from the local session, git and CI. Approved by the author \
before posting. Never includes transcripts, diffs or code.</sub>";

/// Display name for an agent id. Unknown ids show as given.
pub fn agent_display_name(agent: &str) -> &str {
    match agent {
        "claude" => "Claude Code",
        "codex" => "Codex",
        other => other,
    }
}

/// `@name` in agent text would ping a real person once posted; an empty HTML comment stops that.
/// Matches `@` not preceded by a word character or a backtick and followed by an ASCII letter or digit.
pub fn defuse_mentions(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        out.push(c);
        if c != '@' {
            continue;
        }
        let prev_ok = i == 0 || {
            let p = chars[i - 1];
            !(p.is_alphanumeric() || p == '_' || p == '`')
        };
        let next_ok = chars.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric());
        if prev_ok && next_ok {
            out.push_str("<!-- -->");
        }
    }
    out
}

/// Card copy never carries em or en dashes.
pub fn no_dashes(text: &str) -> String {
    text.replace(" \u{2014} ", ", ").replace('\u{2014}', ", ").replace('\u{2013}', "-")
}

fn code(text: &str) -> String {
    format!("`{}`", text.replace('`', "'"))
}

/// One table cell: a single line with `|` escaped, so a value never breaks the table.
fn cell(text: &str) -> String {
    one_line(text, CELL_WIDTH).replace('|', "\\|")
}

fn row(cells: &[String]) -> String {
    format!("| {} |", cells.join(" | "))
}

fn exit_text(status: &str, exit_code: Option<i64>) -> String {
    match status {
        "passed" => "passed, exit 0".to_string(),
        "failed" => match exit_code {
            Some(c) => format!("failed, exit {c}"),
            None => "failed".to_string(),
        },
        _ => "result unknown".to_string(),
    }
}

/// Status mark for a check row. Each mark also has the result in words next to it.
fn mark(status: &str) -> &'static str {
    match status {
        "passed" | "ci-pass" => "✅",
        "failed" | "ci-fail" => "❌",
        _ => "❔",
    }
}

fn ran_row(e: &RanCheck) -> String {
    if e.origin == "ci" {
        let cmd = if e.command.is_empty() { "CI check".to_string() } else { code(&e.command) };
        return row(&[mark(&e.status).into(), cell(&e.label), cell(&e.ci_status), cell(&cmd), "not run locally".into()]);
    }
    let mut when = fmt_time(&e.timestamp);
    if e.run_count > 1 {
        when.push_str(&format!(", {} runs", e.run_count));
    }
    if !e.ci_status.is_empty() {
        when.push_str(&format!(". {}", e.ci_status));
    }
    row(&[mark(&e.status).into(), cell(&e.label), exit_text(&e.status, e.exit_code), cell(&code(&e.command)), cell(&when)])
}

fn not_run_row(e: &ExpectedCheck) -> String {
    let cmd = if !e.command.is_empty() && e.kind != "preview" { code(&e.command) } else { String::new() };
    let mut why = Vec::new();
    if !e.reason.is_empty() {
        why.push(e.reason.clone());
    }
    if !e.source.is_empty() && e.kind != "preview" {
        why.push(format!("expected from {}", e.source));
    }
    row(&["⚪".into(), cell(&e.label), "not run".into(), cell(&cmd), cell(&why.join("; "))])
}

fn unverified_row(e: &UnverifiedCheck) -> String {
    let warn = "⚠️".to_string();
    if e.origin == "git" {
        return row(&[warn, "Working tree".into(), "unverified".into(), String::new(), cell(&e.reason)]);
    }
    if e.origin == "ci" {
        return row(&[warn, cell(&e.label), "unverified".into(), cell(&e.ci_status), cell(&e.reason)]);
    }
    let result = if e.status == "passed" || e.status == "failed" {
        format!("unverified, {}", exit_text(&e.status, e.exit_code))
    } else {
        "unverified".to_string()
    };
    row(&[warn, cell(&e.label), result, cell(&code(&e.command)), cell(&e.reason)])
}

fn bullets(items: &[String], empty: &str) -> Vec<String> {
    if items.is_empty() {
        return vec![format!("- {empty}")];
    }
    items.iter().map(|i| format!("- {}", one_line(&defuse_mentions(i), BULLET_WIDTH))).collect()
}

fn or_q(s: &str) -> &str {
    if s.is_empty() { "?" } else { s }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// GitHub alert type for the banner: CAUTION (red) when a check failed, WARNING (amber) when proof is
/// missing or out of date, TIP (green) when every expected check ran and passed.
pub fn alert_kind(data: &HandoffCardData) -> &'static str {
    if data.ran.iter().any(|e| e.status == "failed" || e.status == "ci-fail") {
        "CAUTION"
    } else if data.ran.is_empty() || !data.not_run.is_empty() || !data.unverified.is_empty() {
        "WARNING"
    } else {
        "TIP"
    }
}

/// `1 of 2 checks passed, 1 failed, 1 not run.` for the banner's second line.
pub fn check_summary(data: &HandoffCardData) -> String {
    let passed = data.ran.iter().filter(|e| e.status == "passed" || e.status == "ci-pass").count();
    let failed = data.ran.iter().filter(|e| e.status == "failed" || e.status == "ci-fail").count();
    let mut s = if data.ran.is_empty() {
        "No checks ran after the last code change".to_string()
    } else {
        format!("{passed} of {} passed", plural(data.ran.len(), "check", "checks"))
    };
    if failed > 0 {
        s.push_str(&format!(", {failed} failed"));
    }
    if !data.not_run.is_empty() {
        s.push_str(&format!(", {} not run", data.not_run.len()));
    }
    if !data.unverified.is_empty() {
        s.push_str(&format!(", {} unverified", data.unverified.len()));
    }
    s.push('.');
    s
}

/// The line between the banner markers on a fresh card (the alert's first line).
pub fn banner_text(data: &HandoffCardData) -> String {
    let src = if data.agent_name.is_empty() {
        "with no local agent session found".to_string()
    } else {
        format!("from a local {} session", agent_display_name(&data.agent_name))
    };
    format!(
        "> **Proof is for commit `{}`**, drafted {} {}.",
        or_q(&data.short_sha),
        fmt_time(&data.drafted_at),
        src
    )
}

/// Render the card. `posted_at` in the marker is `data.drafted_at` (or now when empty).
/// `redact_fn` runs over the final text; `None` uses the built-in [`redact_text`].
pub fn render_card(data: &HandoffCardData, redact_fn: Option<&dyn Fn(&str) -> String>) -> String {
    render_card_at(data, None, redact_fn)
}

/// [`render_card`] with an explicit `posted_at` for the marker.
pub fn render_card_at(
    data: &HandoffCardData,
    posted_at: Option<&str>,
    redact_fn: Option<&dyn Fn(&str) -> String>,
) -> String {
    let sha = if data.commit_sha.is_empty() { "0".repeat(40) } else { data.commit_sha.clone() };
    let posted = match posted_at {
        Some(p) if !p.is_empty() => p.to_string(),
        _ if !data.drafted_at.is_empty() => data.drafted_at.clone(),
        _ => now_iso(),
    };
    let mut l: Vec<String> = Vec::new();
    l.push(format!("<!-- awaito:handoff-card v=1 sha={sha} posted_at={posted} -->"));
    l.push("<!-- awaito:banner:start -->".into());
    l.push(format!("> [!{}]", alert_kind(data)));
    l.push(banner_text(data));
    l.push(format!("> {}", check_summary(data)));
    l.push("<!-- awaito:banner:end -->".into());
    l.push(String::new());

    let state = if data.state_detail.is_empty() {
        data.state.clone()
    } else {
        format!("{} ({})", data.state, data.state_detail)
    };
    l.push("| State | Waiting on | Expected result date | Next |".into());
    l.push("| --- | --- | --- | --- |".into());
    l.push(row(&[cell(&state), cell(&data.waiting_on), cell(&data.expected_result_date), cell(&data.next_person)]));
    l.push(String::new());

    let short = or_q(&data.short_sha);
    let mut pr_line = match &data.pr {
        Some(pr) => format!("PR [#{}]({}) at `{short}`", pr.number, pr.url),
        None => format!("No PR yet. Commit `{short}`"),
    };
    if !data.branch.is_empty() {
        pr_line.push_str(&format!(" on `{}`", data.branch));
    }
    let links = |kind: &str| {
        let v: Vec<String> = data
            .deploys
            .iter()
            .filter(|d| d.kind == kind)
            .take(3)
            .map(|d| format!("[{}]({})", if d.provider.is_empty() { "Deploy" } else { &d.provider }, d.url))
            .collect();
        if v.is_empty() { "none found".to_string() } else { v.join(", ") }
    };
    l.push(format!("**PR and commit:** {pr_line}"));
    l.push(format!("**Where to look:** Preview: {}. Live: {}.", links("preview"), links("live")));
    l.push(format!("**Evidence age:** <!-- awaito:age:start -->{}<!-- awaito:age:end -->", data.evidence_age));
    l.push(String::new());

    l.push("#### What changed".into());
    l.extend(bullets(&data.what_changed, "No changes found in git"));
    l.push(String::new());

    l.push("#### Checks".into());
    if data.ran.is_empty() && data.not_run.is_empty() && data.unverified.is_empty() {
        l.push("No checks with a known result after the last code change, and none expected.".into());
    } else {
        l.push("| | Check | Result | Command | When or why |".into());
        l.push("| --- | --- | --- | --- | --- |".into());
        l.extend(data.ran.iter().map(ran_row));
        l.extend(data.not_run.iter().map(not_run_row));
        l.extend(data.unverified.iter().map(unverified_row));
    }
    l.push(String::new());

    l.push("#### Still open".into());
    l.extend(bullets(&data.still_open, "Nothing open in the agent's todo list"));
    l.push(String::new());

    l.push("<details>".into());
    l.push(format!("<summary><b>Agent says (not proof)</b>: {}</summary>", plural(data.agent_says.len(), "claim", "claims")));
    l.push(String::new());
    if data.agent_says.is_empty() {
        l.push("- Nothing".into());
    } else {
        l.extend(
            data.agent_says
                .iter()
                .map(|c| format!("- \"{}\"", one_line(&defuse_mentions(c), BULLET_WIDTH))),
        );
    }
    l.push(String::new());
    l.push("</details>".into());
    l.push(String::new());
    l.push(format!(
        "<!-- awaito:counts ran={} not_run={} unverified={} -->",
        data.ran.len(),
        data.not_run.len(),
        data.unverified.len()
    ));
    l.push(FOOTER.into());

    let text = no_dashes(&l.join("\n"));
    let mut out = match redact_fn {
        Some(f) => f(&text),
        None => redact_text(&text),
    };
    out.push('\n');
    out
}


#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::stale::{CardMarker, parse_card_marker};
    use crate::testutil::{find_program, python_cli_dir};
    use crate::types::{DeployLink, PrInfo};
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub const HEAD: &str = "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0";
    const POSTED: &str = "2026-12-04T15:00:00Z";
    const FIELDS: [&str; 10] = [
        "> [!WARNING]",
        "| State | Waiting on | Expected result date | Next |",
        "**PR and commit:**",
        "**Where to look:**",
        "**Evidence age:**",
        "#### What changed",
        "#### Checks",
        "#### Still open",
        "<summary><b>Agent says (not proof)</b>",
        "<!-- awaito:counts ",
    ];

    fn s(v: &str) -> String {
        v.to_string()
    }

    pub fn sample(claims: &[&str], todos: &[&str], with_pr: bool) -> HandoffCardData {
        HandoffCardData {
            state: s("In review, on preview"),
            state_detail: String::new(),
            what_changed: vec![s("Add rate limit to orders")],
            files_changed: vec![s("src/a.ts")],
            commit_sha: s(HEAD),
            short_sha: s(&HEAD[..7]),
            branch: s("feat/x"),
            pr: with_pr.then(|| PrInfo {
                number: 142,
                url: s("https://github.com/acme/app/pull/142"),
                title: s("Rate limiting"),
                state: s("OPEN"),
                ..Default::default()
            }),
            deploys: vec![DeployLink {
                kind: s("preview"),
                url: s("https://app-git-x.vercel.app"),
                source: s("comment"),
                provider: s("Vercel"),
            }],
            ran: vec![RanCheck {
                label: s("Tests (npm test)"),
                command: s("npm test"),
                exit_code: Some(0),
                status: s("passed"),
                timestamp: s("2026-12-04T14:20:00Z"),
                origin: s("local"),
                run_count: 1,
                ..Default::default()
            }],
            unverified: vec![UnverifiedCheck {
                label: s("Lint (npm run lint)"),
                command: s("npm run lint"),
                exit_code: Some(0),
                status: s("passed"),
                reason: s("ran 14:02, code changed 14:10"),
                timestamp: s("2026-12-04T14:02:00Z"),
                origin: s("local"),
                ..Default::default()
            }],
            not_run: vec![ExpectedCheck {
                label: s("Build (npm run build)"),
                source: s("package.json"),
                kind: s("build"),
                command: s("npm run build"),
                reason: String::new(),
            }],
            agent_says: claims.iter().map(|c| s(c)).collect(),
            still_open: todos.iter().map(|t| s(t)).collect(),
            waiting_on: s("@reviewer for review"),
            expected_result_date: s("Not set"),
            next_person: s("@reviewer reviews the PR"),
            evidence_age: s("Unverified: code changed after the last check run"),
            agent_name: s("claude"),
            drafted_at: s(POSTED),
        }
    }

    fn card() -> String {
        render_card(&sample(&["All tests pass"], &["Error copy for 429"], true), None)
    }

    #[test]
    fn marker_is_first_line() {
        let c = card();
        let lines: Vec<&str> = c.lines().collect();
        assert_eq!(lines[0], format!("<!-- awaito:handoff-card v=1 sha={HEAD} posted_at={POSTED} -->"));
        assert_eq!(
            parse_card_marker(&c),
            Some(CardMarker { version: s("1"), sha: s(HEAD), posted_at: s(POSTED) })
        );
        assert_eq!(lines[1], "<!-- awaito:banner:start -->", "no heading: the footer names Awaito");
        assert!(!c.contains("### Awaito handoff card"));
        assert!(c.ends_with("</sub>\n"));
    }

    #[test]
    fn fields_in_product_order() {
        let c = card();
        let idx: Vec<usize> = FIELDS.iter().map(|f| c.find(f).unwrap_or_else(|| panic!("{f}"))).collect();
        let mut sorted = idx.clone();
        sorted.sort();
        assert_eq!(idx, sorted);
        assert!(c.find("<!-- awaito:banner:end -->").unwrap() < c.find("| State |").unwrap());
    }

    #[test]
    fn banner_and_age_markers() {
        let c = card();
        assert!(c.contains(
            "<!-- awaito:banner:start -->\n> [!WARNING]\n> **Proof is for commit `a1b2c3d`**, drafted 4 Dec 15:00 UTC"
        ));
        assert!(c.contains(
            "from a local Claude Code session.\n> 1 of 1 check passed, 1 not run, 1 unverified.\n<!-- awaito:banner:end -->"
        ));
        assert!(c.contains(
            "<!-- awaito:age:start -->Unverified: code changed after the last check run<!-- awaito:age:end -->"
        ));
    }

    #[test]
    fn buckets_render() {
        let c = card();
        assert!(c.contains("| ✅ | Tests (npm test) | passed, exit 0 | `npm test` | 4 Dec 14:20 UTC |"));
        assert!(c.contains(
            "| ⚠️ | Lint (npm run lint) | unverified, passed, exit 0 | `npm run lint` | ran 14:02, code changed 14:10 |"
        ));
        assert!(c.contains("| ⚪ | Build (npm run build) | not run | `npm run build` | expected from package.json |"));
        assert!(c.contains("<summary><b>Agent says (not proof)</b>: 1 claim</summary>\n\n- \"All tests pass\"\n\n</details>"));
        assert!(c.contains("#### Still open\n- Error copy for 429"));
        assert!(c.contains("| In review, on preview | @reviewer for review | Not set | @reviewer reviews the PR |"));
        assert!(c.contains("<!-- awaito:counts ran=1 not_run=1 unverified=1 -->"));
        assert!(c.contains("**Where to look:** Preview: [Vercel](https://app-git-x.vercel.app). Live: none found."));
        assert!(c.contains("**PR and commit:** PR [#142](https://github.com/acme/app/pull/142) at `a1b2c3d` on `feat/x`"));
        assert!(!c.contains("src/a.ts"), "file list is never posted");
    }

    #[test]
    fn ci_runs_and_unverified_variants() {
        let mut d = sample(&[], &[], true);
        d.ran.push(RanCheck {
            label: s("Typecheck"),
            command: String::new(),
            status: s("ci-pass"),
            ci_status: s("CI: pass"),
            origin: s("ci"),
            ..Default::default()
        });
        d.ran.push(RanCheck {
            label: s("Tests"),
            command: s("npm test"),
            exit_code: Some(2),
            status: s("failed"),
            timestamp: s("2026-12-04T14:30:00Z"),
            ci_status: s("CI: fail"),
            run_count: 3,
            ..Default::default()
        });
        d.unverified = vec![
            UnverifiedCheck { origin: s("git"), reason: s("2 files changed after the last run"), ..Default::default() },
            UnverifiedCheck {
                origin: s("ci"),
                label: s("Build"),
                ci_status: s("CI: pass"),
                reason: s("the tree has uncommitted changes"),
                ..Default::default()
            },
            UnverifiedCheck {
                label: s("E2E"),
                command: s("npx playwright test | tee log"),
                status: s("unknown"),
                reason: s("exit code masked by a pipe"),
                ..Default::default()
            },
        ];
        d.not_run.push(ExpectedCheck {
            label: s("Preview deploy"),
            kind: s("preview"),
            command: s("vercel"),
            source: s("vercel.json"),
            reason: s("no preview URL found"),
        });
        let c = render_card(&d, None);
        assert!(c.contains("> [!CAUTION]\n"));
        assert!(c.contains("> 2 of 3 checks passed, 1 failed, 2 not run, 3 unverified.\n"));
        assert!(c.contains("| ✅ | Typecheck | CI: pass | CI check | not run locally |"));
        assert!(c.contains("| ❌ | Tests | failed, exit 2 | `npm test` | 4 Dec 14:30 UTC, 3 runs. CI: fail |"));
        assert!(c.contains("| ⚠️ | Working tree | unverified |  | 2 files changed after the last run |"));
        assert!(c.contains("| ⚠️ | Build | unverified | CI: pass | the tree has uncommitted changes |"));
        assert!(c.contains("| ⚠️ | E2E | unverified | `npx playwright test \\| tee log` | exit code masked by a pipe |"));
        assert!(c.contains("| ⚪ | Preview deploy | not run |  | no preview URL found |"));
    }

    #[test]
    fn no_pr_and_no_session() {
        let mut d = sample(&[], &[], false);
        d.agent_name = String::new();
        d.ran.clear();
        d.unverified.clear();
        d.not_run.clear();
        d.deploys.clear();
        d.what_changed.clear();
        let c = render_card(&d, None);
        assert!(c.contains("**PR and commit:** No PR yet. Commit `a1b2c3d` on `feat/x`"));
        assert!(c.contains("with no local agent session found"));
        assert!(c.contains("> [!WARNING]\n"));
        assert!(c.contains("> No checks ran after the last code change.\n"));
        assert!(c.contains("#### Checks\nNo checks with a known result after the last code change, and none expected."));
        assert!(c.contains("<summary><b>Agent says (not proof)</b>: 0 claims</summary>\n\n- Nothing"));
        assert!(c.contains("<!-- awaito:counts ran=0 not_run=0 unverified=0 -->"));
        assert!(c.contains("- Nothing open in the agent's todo list"));
        assert!(c.contains("- No changes found in git"));
        assert!(c.contains("Preview: none found. Live: none found."));
    }

    #[test]
    fn empty_sha_and_explicit_posted_at() {
        let mut d = sample(&[], &[], false);
        d.commit_sha.clear();
        d.short_sha.clear();
        let c = render_card_at(&d, Some("2026-12-05T01:02:03Z"), None);
        assert!(c.starts_with(&format!("<!-- awaito:handoff-card v=1 sha={} posted_at=2026-12-05T01:02:03Z -->", "0".repeat(40))));
        assert!(c.contains("Commit `?`"));
        d.drafted_at.clear();
        let c = render_card(&d, None);
        let m = parse_card_marker(&c).unwrap();
        assert!(m.posted_at.ends_with('Z'));
    }

    #[test]
    fn secrets_redacted() {
        let tok = format!("ghp_{}", "q".repeat(36));
        let c = render_card(&sample(&[&format!("Used {tok} to push")], &["rotate API_KEY=abcd1234"], true), None);
        assert!(!c.contains(&tok));
        assert!(!c.contains("abcd1234"));
        assert!(c.contains("[REDACTED]"));
    }

    #[test]
    fn custom_redactor_runs_on_final_output() {
        let red = |t: &str| t.replace("rate", "XX").replace("429", "[HIDDEN]");
        let c = render_card(&sample(&[], &["Error copy for 429"], true), Some(&red));
        assert!(c.contains("[HIDDEN]"));
        assert!(c.contains("XX limit"), "{c}");
        assert!(c.ends_with('\n'));
    }

    #[test]
    fn mentions_defused_in_agent_text_only() {
        let c = render_card(&sample(&["Pinged @alice about it"], &["Ask @bob for review"], true), None);
        assert!(c.contains("@<!-- -->alice"));
        assert!(c.contains("@<!-- -->bob"));
        assert!(c.contains("| @reviewer for review |"), "a waiting-on mention is meant to ping");
    }

    #[test]
    fn defuse_rules() {
        assert_eq!(defuse_mentions("@a x@b `@c` (@d) @_e @"), "@<!-- -->a x@b `@c` (@<!-- -->d) @_e @");
        assert_eq!(defuse_mentions("mail me at dev@example.com"), "mail me at dev@example.com");
    }

    #[test]
    fn no_em_or_en_dashes() {
        let c = render_card(&sample(&["Done \u{2014} all green", "pages 1\u{2013}3"], &["a\u{2014}b"], true), None);
        assert!(!c.contains('\u{2014}'));
        assert!(!c.contains('\u{2013}'));
        assert!(c.contains("Done, all green"));
        assert!(c.contains("pages 1-3"));
        assert!(c.contains("a, b"));
    }

    #[test]
    fn long_claims_are_one_line() {
        let long = "word ".repeat(100);
        let c = render_card(&sample(&[&long], &["multi\nline\ttodo"], true), None);
        assert!(c.contains("- multi line todo"));
        let line = c.lines().find(|l| l.starts_with("- \"word")).unwrap();
        assert!(line.ends_with("...\""));
        assert_eq!(line.chars().count(), 160 + 4);
    }

    #[test]
    fn json_roundtrip_for_tauri() {
        let d = sample(&["x"], &["y"], true);
        let j = serde_json::to_string(&d).unwrap();
        let back: HandoffCardData = serde_json::from_str(&j).unwrap();
        assert_eq!(back, d);
        let partial: HandoffCardData = serde_json::from_str(r#"{"state":"Draft"}"#).unwrap();
        assert_eq!(partial.state, "Draft");
        assert!(partial.pr.is_none());
    }

    /// Feeds the same data to the Python CLI's `render_card` and compares byte for byte.
    #[test]
    fn matches_python_cli_if_present() {
        let (Some(py), Some(cli)) = (find_program("python3"), python_cli_dir()) else {
            eprintln!("skipped: python3 or cli/ not found");
            return;
        };
        let mut d = sample(
            &["Pinged @alice \u{2014} done", "Used API_KEY=abcd1234", "pages 1\u{2013}3"],
            &["Ask @bob", "line one\nline two"],
            true,
        );
        d.state_detail = s("2 approvals");
        d.deploys.push(DeployLink { kind: s("live"), url: s("https://app.vercel.app"), source: s("x"), provider: s("Vercel") });
        d.ran.push(RanCheck { label: s("Typecheck"), status: s("ci-pass"), ci_status: s("CI: pass"), origin: s("ci"), ..Default::default() });
        d.ran.push(RanCheck {
            label: s("Tests"), command: s("npm `test`"), exit_code: Some(1), status: s("failed"),
            timestamp: s("2026-12-04T19:50:00+05:30"), ci_status: s("CI: fail"), run_count: 2, origin: s("local"), ..Default::default()
        });
        d.unverified.push(UnverifiedCheck { origin: s("git"), reason: s("dirty tree"), ..Default::default() });
        d.unverified.push(UnverifiedCheck { origin: s("ci"), label: s("Build"), ci_status: s("CI: pass"), reason: s("dirty"), ..Default::default() });
        d.not_run.push(ExpectedCheck { label: s("Preview"), kind: s("preview"), command: s("vercel"), source: s("vercel.json"), reason: s("none") });
        let rust = render_card(&d, None);

        let code = r#"
import json, sys
sys.path.insert(0, sys.argv[1])
from awaito_cli import evidence as ev
from awaito_cli.card import render_card
from awaito_cli.github import DeployUrl, PrInfo
d = json.loads(sys.stdin.read())
n = lambda v: v if v else None
def entry(e):
    return ev.CheckEntry(name=e.get("label", ""), kind=n(e.get("kind")), command=n(e.get("command")),
                         exit_code=e.get("exit_code"), status=n(e.get("status")), at=n(e.get("timestamp")),
                         ci=n(e.get("ci_status")), reason=n(e.get("reason")), origin=e.get("origin") or "local",
                         runs=max(1, e.get("run_count") or 1), source=n(e.get("source")))
p = d["pr"]
pr = PrInfo(number=p["number"], url=p["url"], title=p["title"], state=p["state"], draft=False, head_sha=None,
            head_branch=None, base_branch=None, owner_repo=None) if p else None
git = ev.GitInfo(is_repo=True, branch=n(d["branch"]), head_sha=n(d["commit_sha"]), short_sha=n(d["short_sha"]))
e = ev.HandoffEvidence(generated_at=d["drafted_at"], state=d["state"], state_detail=n(d["state_detail"]),
    what_changed=d["what_changed"], git=git, pr=pr,
    deploys=[DeployUrl(x["url"], x["kind"], x["provider"], x["source"]) for x in d["deploys"]],
    ran=[entry(x) for x in d["ran"]], unverified=[entry(x) for x in d["unverified"]],
    not_run=[entry(x) for x in d["not_run"]], agent_says=d["agent_says"], still_open=d["still_open"],
    waiting_on=d["waiting_on"], expected_result_date=d["expected_result_date"], next_person=d["next_person"],
    evidence_age=d["evidence_age"], effective_last_edit_at=None, last_edit_source=None,
    session_agent=n(d["agent_name"]))
sys.stdout.buffer.write(render_card(e).encode("utf-8"))
"#;
        let mut child = Command::new(py)
            .args(["-I", "-B", "-c", code])
            .arg(&cli)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(serde_json::to_string(&d).unwrap().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        if !out.status.success() {
            eprintln!("skipped: python cli failed: {}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        assert_eq!(rust, String::from_utf8(out.stdout).unwrap());
    }
}
