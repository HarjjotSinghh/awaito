//! Compare a completed check with a pull request snapshot without a checkout.
//! Read one JSON record from stdin. Only short, anonymous labels belong in reports.

use awaito_cli::api::{is_commit_id, same_commit};
use serde::Deserialize;
use std::io::{self, Read};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Snapshot {
    ticket: String,
    check: String,
    run: String,
    outcome: String,
    tested_head: Option<String>,
    current_head: Option<String>,
}

fn full_id(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|s| matches!(s.len(), 40 | 64) && is_commit_id(s) && !s.bytes().all(|b| b == b'0'))
}

fn label(value: &str) -> bool {
    (1..=48).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn report(s: &Snapshot) -> String {
    if ![&s.ticket, &s.check, &s.run].iter().all(|v| label(v))
        || !matches!(s.outcome.as_str(), "passed" | "failed")
    {
        return "Cannot tell. Supply a ticket, check, run ID and completed outcome (passed or failed).".into();
    }

    let tested = full_id(s.tested_head.as_deref());
    let current = full_id(s.current_head.as_deref());
    let verdict = match (tested, current) {
        (None, _) => "Cannot tell. Supply the full PR head commit tested by this run.",
        (_, None) => "Cannot tell. Supply the full current PR head commit.",
        (Some(a), Some(b)) if a.len() != b.len() => {
            "Cannot tell. Supply both commits in the same ID format."
        }
        (Some(a), Some(b)) if !same_commit(a, b) => {
            "Stale result. Rerun the check on the current PR head before relying on this result."
        }
        _ if s.outcome == "failed" => {
            "Current result. The commits match. The check failed and needs investigation."
        }
        _ => "Current result. The tested commit matches the supplied PR head.",
    };

    format!(
        "# {} / {}\n\n**{}**\n\nThe supplied record says run `{}` {}.\n\n- Tested commit  `{}`\n- PR head at capture  `{}`\n\nThis comparison covers only the supplied check and snapshot.",
        s.ticket,
        s.check,
        verdict,
        s.run,
        s.outcome,
        tested.unwrap_or("unavailable"),
        current.unwrap_or("unavailable"),
    )
}

fn parse_record(bytes: &[u8]) -> Option<Snapshot> {
    // Serde also accepts a positional array for a struct. Without field
    // names there is no way to tell which commit the sender meant.
    if bytes.len() > 8192 || !bytes.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

fn main() {
    let mut input = io::stdin().lock().take(8193);
    let mut bytes = Vec::new();
    let read = input.read_to_end(&mut bytes);
    if read.is_ok()
        && let Some(s) = parse_record(&bytes)
    {
        println!("{}", report(&s));
    } else {
        println!("Cannot tell. Provide one small JSON record with only the requested fields.");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_named_fields_and_reject_duplicates() {
        assert!(parse_record(br#"  {"ticket":"CART-42"}"#).is_some());
        assert!(parse_record(br#"{"ticket":"A","ticket":"B"}"#).is_none());
        for current in ["a", "b"] {
            let array = serde_json::json!([
                "CART-42",
                "discount",
                "381",
                "passed",
                "a".repeat(40),
                current.repeat(40)
            ]);
            assert!(parse_record(array.to_string().as_bytes()).is_none());
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            ticket: "CART-42".into(),
            check: "discount-total".into(),
            run: "381".into(),
            outcome: "passed".into(),
            tested_head: Some("a".repeat(40)),
            current_head: Some("A".repeat(40)),
        }
    }

    #[test]
    fn same_commit_is_current_even_when_the_result_is_a_failure() {
        let mut s = snapshot();
        assert!(report(&s).contains("Current result"));
        s.outcome = "failed".into();
        assert!(report(&s).contains("check failed"));
        s.current_head = Some("b".repeat(64));
        s.tested_head = s.current_head.clone();
        assert!(report(&s).contains("Current result"));
    }

    #[test]
    fn different_commits_even_with_the_same_short_id_are_stale() {
        let mut s = snapshot();
        s.current_head = Some(format!("{}b", "a".repeat(39)));
        assert!(report(&s).contains("Stale result"));
    }

    #[test]
    fn incomplete_or_incomparable_ids_cannot_prove_freshness() {
        for id in [
            None,
            Some(String::new()),
            Some("a".repeat(7)),
            Some("z".repeat(40)),
            Some("0".repeat(40)),
            Some("a".repeat(64)),
        ] {
            let mut s = snapshot();
            s.tested_head = id.clone();
            assert!(report(&s).contains("Cannot tell"));
            let mut s = snapshot();
            s.current_head = id;
            assert!(report(&s).contains("Cannot tell"));
        }
    }

    #[test]
    fn missing_evidence_or_untrusted_labels_are_not_echoed_as_results() {
        let mut s = snapshot();
        s.outcome = "running".into();
        assert!(report(&s).starts_with("Cannot tell"));
        s.outcome = "passed".into();
        s.run = "<script>".into();
        assert!(report(&s).starts_with("Cannot tell"));
        assert!(!report(&s).contains("<script>"));
        assert!(report(&Snapshot::default()).starts_with("Cannot tell"));
    }
}
