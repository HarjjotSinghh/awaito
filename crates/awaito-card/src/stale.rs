//! Stale on commit (product Rules 5 and 13).
//!
//! A posted card names the commit its proof is for in its first line:
//!
//! ```text
//! <!-- awaito:handoff-card v=1 sha=<full sha> posted_at=<iso utc> -->
//! ```
//!
//! When the PR head moves, the banner and the evidence age are rewritten in place. The GitHub Action in
//! [`crate::workflows`] does the same edit in JavaScript; both produce identical text (a test checks it).

use regex::{Captures, Regex};
use std::sync::LazyLock;

/// Same pattern as the JS regex in the workflow, plus group names.
pub const MARKER_PATTERN: &str = r"<!--\s*awaito:handoff-card\s+v=(?P<v>\d+)\s+sha=(?P<sha>[0-9a-fA-F]{7,64})\s+posted_at=(?P<posted_at>\S+)\s*-->";

static MARKER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(MARKER_PATTERN).expect("marker regex"));
static BANNER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)(<!-- awaito:banner:start -->)(.*?)(<!-- awaito:banner:end -->)").expect("banner regex")
});
static AGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)(<!-- awaito:age:start -->)(.*?)(<!-- awaito:age:end -->)").expect("age regex")
});

/// The card's first marker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CardMarker {
    /// Marker format version, e.g. "1".
    pub version: String,
    /// The proof commit, lowercase.
    pub sha: String,
    pub posted_at: String,
}

/// The marker from the card's first `awaito:handoff-card` comment, or None.
pub fn parse_card_marker(body: &str) -> Option<CardMarker> {
    let c = MARKER_RE.captures(body)?;
    Some(CardMarker {
        version: c["v"].to_string(),
        sha: c["sha"].to_lowercase(),
        posted_at: c["posted_at"].to_string(),
    })
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// `Stale: 2 new commits since posted (...)` or `Stale: HEAD moved from ... to ...`.
pub fn stale_text(old_sha: &str, new_sha: &str, commits_since: Option<u64>) -> String {
    let (o, n) = (short(old_sha), short(new_sha));
    match commits_since {
        None | Some(0) => format!("Stale: HEAD moved from `{o}` to `{n}`"),
        Some(k) => {
            let plural = if k == 1 { "commit" } else { "commits" };
            format!("Stale: {k} new {plural} since posted (proof was for `{o}`, HEAD is now `{n}`)")
        }
    }
}

/// The text placed between the banner markers.
pub fn stale_banner(text: &str, checked_at: Option<&str>) -> String {
    let when = match checked_at {
        Some(c) if !c.is_empty() => format!(" Checked {c}."),
        _ => String::new(),
    };
    format!("\n> [!CAUTION]\n> **{text}.** Run `awaito card` again to refresh the proof.{when}\n")
}

/// Rewrite the banner and evidence age for a new head commit. Returns `(body, changed)`.
///
/// Unchanged when the body has no card marker, `new_sha` is empty, or `new_sha` is the proof commit (full
/// sha or a prefix either way). Repeated runs for the same head give the same text.
pub fn mark_card_stale(
    body: &str,
    new_sha: &str,
    commits_since: Option<u64>,
    checked_at: Option<&str>,
) -> (String, bool) {
    let Some(marker) = parse_card_marker(body) else {
        return (body.to_string(), false);
    };
    if new_sha.is_empty() {
        return (body.to_string(), false);
    }
    let new = new_sha.trim().to_lowercase();
    let old = marker.sha.as_str();
    let (nl, ol) = (new.chars().count(), old.chars().count());
    if new == old || (nl < ol && old.starts_with(new.as_str())) || (ol < nl && new.starts_with(old)) {
        return (body.to_string(), false);
    }
    let text = stale_text(old, &new, commits_since);
    let banner = stale_banner(&text, checked_at);
    let out = BANNER_RE
        .replacen(body, 1, |c: &Captures| format!("{}{}{}", &c[1], banner, &c[3]))
        .into_owned();
    let out = AGE_RE
        .replacen(&out, 1, |c: &Captures| format!("{}{}{}", &c[1], text, &c[3]))
        .into_owned();
    let changed = out != body;
    (out, changed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const OLD: &str = "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0";
    pub const NEW: &str = "f0e1d2c3b4a5968778695a4b3c2d1e0f9e8d7c6b";
    pub const CARD: &str = concat!(
        "<!-- awaito:handoff-card v=1 sha=a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0 posted_at=2026-12-04T15:00:00Z -->\n",
        "### Awaito handoff card\n\n",
        "<!-- awaito:banner:start -->\n> **Proof is for commit `a1b2c3d`**, drafted 4 Dec 15:00 UTC.\n",
        "<!-- awaito:banner:end -->\n\n**State:** In review\n\n",
        "**Evidence age:** <!-- awaito:age:start -->Fresh (matches HEAD a1b2c3d)<!-- awaito:age:end -->\n"
    );

    #[test]
    fn parse() {
        assert_eq!(
            parse_card_marker(CARD),
            Some(CardMarker { version: "1".into(), sha: OLD.into(), posted_at: "2026-12-04T15:00:00Z".into() })
        );
        assert_eq!(parse_card_marker("plain comment"), None);
        assert_eq!(parse_card_marker(""), None);
        let upper = CARD.replacen(OLD, &OLD.to_uppercase(), 1);
        assert_eq!(parse_card_marker(&upper).unwrap().sha, OLD);
    }

    #[test]
    fn text_with_and_without_count() {
        assert_eq!(
            stale_text(OLD, NEW, Some(3)),
            "Stale: 3 new commits since posted (proof was for `a1b2c3d`, HEAD is now `f0e1d2c`)"
        );
        assert_eq!(
            stale_text(OLD, NEW, Some(1)),
            "Stale: 1 new commit since posted (proof was for `a1b2c3d`, HEAD is now `f0e1d2c`)"
        );
        assert_eq!(stale_text(OLD, NEW, None), "Stale: HEAD moved from `a1b2c3d` to `f0e1d2c`");
        assert_eq!(stale_text(OLD, NEW, Some(0)), "Stale: HEAD moved from `a1b2c3d` to `f0e1d2c`");
    }

    #[test]
    fn rewrites_banner_and_age() {
        let (out, changed) = mark_card_stale(CARD, NEW, Some(2), None);
        assert!(changed);
        assert!(out.contains(
            "<!-- awaito:banner:start -->\n> [!CAUTION]\n> **Stale: 2 new commits since posted (proof was for `a1b2c3d`, \
             HEAD is now `f0e1d2c`).** Run `awaito card` again to refresh the proof.\n<!-- awaito:banner:end -->"
        ));
        assert!(out.contains("<!-- awaito:age:start -->Stale: 2 new commits"));
        assert!(!out.contains("Fresh (matches"));
        assert!(out.starts_with(&format!("<!-- awaito:handoff-card v=1 sha={OLD} ")));
        assert!(out.contains("**State:** In review"));
    }

    #[test]
    fn idempotent() {
        let (once, _) = mark_card_stale(CARD, NEW, Some(2), None);
        let (twice, changed) = mark_card_stale(&once, NEW, Some(2), None);
        assert_eq!(twice, once);
        assert!(!changed);
    }

    #[test]
    fn same_sha_and_prefix_unchanged() {
        let upper = OLD.to_uppercase();
        for sha in [OLD, upper.as_str(), &OLD[..7], &OLD[..12]] {
            assert_eq!(mark_card_stale(CARD, sha, Some(5), None), (CARD.to_string(), false), "{sha}");
        }
    }

    #[test]
    fn no_marker_unchanged() {
        assert_eq!(mark_card_stale("hello", NEW, Some(1), None), ("hello".to_string(), false));
        assert_eq!(mark_card_stale(CARD, "", Some(1), None), (CARD.to_string(), false));
    }

    #[test]
    fn checked_at() {
        let (out, _) = mark_card_stale(CARD, NEW, None, Some("4 Dec 16:00 UTC"));
        assert!(out.contains("refresh the proof. Checked 4 Dec 16:00 UTC.\n"));
        let (plain, _) = mark_card_stale(CARD, NEW, None, Some(""));
        assert!(plain.contains("refresh the proof.\n"));
    }

    #[test]
    fn only_first_banner_is_rewritten() {
        let body = format!("{CARD}\n<!-- awaito:banner:start -->keep<!-- awaito:banner:end -->\n");
        let (out, _) = mark_card_stale(&body, NEW, Some(1), None);
        assert!(out.ends_with("<!-- awaito:banner:start -->keep<!-- awaito:banner:end -->\n"));
    }
}
