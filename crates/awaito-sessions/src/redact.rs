//! Privacy guard (product Rule 9): secrets never reach a posted card.
//!
//! [`redact_text`] replaces API keys, tokens, URL credentials and secret-looking env assignments with
//! `[REDACTED]`. [`has_secret`] says whether [`redact_text`] would change anything. Port of
//! `cli/awaito_cli/redact.py`.

use regex::{Captures, Regex};
use std::sync::LazyLock;

/// The text every secret is replaced with.
pub const REDACTED: &str = "[REDACTED]";

/// Names of env vars whose value is a secret. Matched as the whole name or its last `_`-separated part(s).
const SECRET_NAME: &str = r"(?:[A-Za-z0-9_]*?_)?(?:API_?KEY|ACCESS_?KEY|SECRET(?:_?KEY)?|CLIENT_SECRET|TOKEN|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|DATABASE_URL|DB_URL|DSN|CONNECTION_STRING|WEBHOOK_URL|SIGNING_KEY|CREDENTIALS?)";

fn re(p: &str) -> Regex {
    Regex::new(p).expect("valid redaction pattern")
}

/// Order matters: specific token shapes first, then generic assignments.
static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // PEM private key blocks
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        // Anthropic / OpenAI style keys (sk-ant-..., sk-proj-..., sk-...)
        r"\bsk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_\-]{16,}",
        // Stripe style keys
        r"\b(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}",
        // GitHub tokens
        r"\bgh[pousr]_[A-Za-z0-9]{20,}",
        r"\bgithub_pat_[A-Za-z0-9_]{20,}",
        // AWS access key ids
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
        // Slack tokens
        r"\bxox[baprse]-[A-Za-z0-9\-]{10,}",
        // Google API keys
        r"\bAIza[0-9A-Za-z_\-]{35}",
        // JWTs
        r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{4,}",
        // GitLab personal access tokens
        r"\bglpat-[A-Za-z0-9_\-]{20,}",
        // Hugging Face tokens
        r"\bhf_[A-Za-z0-9]{20,}",
        // npm tokens
        r"\bnpm_[A-Za-z0-9]{20,}",
    ]
    .iter()
    .map(|p| re(p))
    .collect()
});

/// Bearer / Basic auth: keep the scheme word, hide the value (see `auth_sub` for which values count).
static AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(Bearer|Basic)(\s+)([A-Za-z0-9_\-\.=:/+~]{8,})"));
/// Words that make a Bearer value a placeholder, not a secret: `YOUR_TOKEN`, `xxxxxxxx`, `<token>`...
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Z_]+$|^(?i:x+|\*+|\.+)$|(?i:your|token|example|placeholder|redacted|changeme)"));
/// Hyphenated secret headers: `X-Api-Key: abc`, `"x-auth-token": "abc"`, `Api-Key: abc`.
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r#"(?i)(\b(?:X-)?(?:[A-Za-z0-9]+-)*(?:Api-?Key|Auth-?Token|Access-?Token|Secret(?:-?Key)?|Token|Password)"#,
        r#"["']?\s*:\s*)("[^"\n]*"|'[^'\n]*'|[^\s"',;}]+)"#
    ))
});
/// curl/wget style basic auth: `-u user:pass`, `--user=user:pass`. The Python pattern closes the quote
/// with a backreference (`\2`); the `regex` crate has none, so the replacer checks that the quotes match.
static USER_FLAG: LazyLock<Regex> =
    LazyLock::new(|| re(r#"((?:^|\s)(?:-u|--user)(?:=|\s+)(['"]?)[^\s:'"]+:)([^\s'"]+)(['"]?)"#));
/// URL credentials: https://user:pass@host -> https://[REDACTED]@host
static URL_CREDS: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)\b([a-z][a-z0-9+.\-]*://)([^\s/@:'"<>]+):([^\s/@'"<>]+)@"#));
/// Env style assignments: NAME=value, NAME: value, "NAME": "value", export NAME='value'
static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(r#"(?i)(\b{SECRET_NAME}\b["']?\s*[:=]\s*)("[^"\n]*"|'[^'\n]*'|[^\s"',;}}]+)"#))
});
/// CLI flags carrying secrets: --token abc, --password=abc, --api-key abc
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)(--(?:api-?key|token|password|passwd|secret|auth-token|access-token)(?:=|\s+))("[^"\n]*"|'[^'\n]*'|[^\s"']+)"#)
});

fn group<'a>(c: &'a Captures<'_>, i: usize) -> &'a str {
    c.get(i).map_or("", |m| m.as_str())
}

fn assign_sub(c: &Captures<'_>) -> String {
    let whole = group(c, 0);
    let value = group(c, 2);
    if ["$", "${", "%", "<", "[REDACTED"].iter().any(|p| value.starts_with(p)) || value == "\"\"" || value == "''" {
        return whole.to_string(); // a reference like $TOKEN or a placeholder, not a secret
    }
    if value.starts_with('"') || value.starts_with('\'') {
        let q = &value[..1];
        // The pattern only matches a quoted value with its closing quote, so the slice is safe.
        let inner = if value.len() >= 2 { &value[1..value.len() - 1] } else { "" };
        if inner.is_empty() || inner.starts_with('$') || inner.starts_with('%') {
            return whole.to_string();
        }
        return format!("{}{q}{REDACTED}{q}", group(c, 1));
    }
    format!("{}{REDACTED}", group(c, 1))
}

fn auth_sub(c: &Captures<'_>) -> String {
    let value = group(c, 3);
    if value.starts_with(REDACTED) || value.starts_with('$') || value.starts_with('<') || value.starts_with('{') {
        return group(c, 0).to_string();
    }
    let has_digit = value.chars().any(|ch| ch.is_ascii_digit());
    if has_digit || (value.chars().count() >= 16 && !PLACEHOLDER.is_match(value)) {
        return format!("{}{}{REDACTED}", group(c, 1), group(c, 2));
    }
    group(c, 0).to_string()
}

fn user_flag_sub(c: &Captures<'_>) -> String {
    let (open, close) = (group(c, 2), group(c, 4));
    let value = group(c, 3);
    // Python: `(['"]?)...(\2)`. An unquoted value that runs into a stray quote leaves the quote in
    // place, which is the same text as emitting it back here.
    let quotes_ok = open.is_empty() || open == close;
    if !quotes_ok || value.starts_with('$') || value.starts_with(REDACTED) {
        return group(c, 0).to_string();
    }
    format!("{}{REDACTED}{close}", group(c, 1))
}

/// Replace every secret-looking value in `text` with `[REDACTED]`.
pub fn redact_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = URL_CREDS.replace_all(text, |c: &Captures<'_>| format!("{}{REDACTED}@", group(c, 1))).into_owned();
    for pat in PATTERNS.iter() {
        out = pat.replace_all(&out, REDACTED).into_owned();
    }
    out = AUTH_HEADER.replace_all(&out, auth_sub).into_owned();
    out = USER_FLAG.replace_all(&out, user_flag_sub).into_owned();
    out = ASSIGN.replace_all(&out, assign_sub).into_owned();
    out = HEADER.replace_all(&out, assign_sub).into_owned();
    out = FLAG
        .replace_all(&out, |c: &Captures<'_>| {
            if group(c, 2).starts_with('$') {
                group(c, 0).to_string()
            } else {
                format!("{}{REDACTED}", group(c, 1))
            }
        })
        .into_owned();
    out
}

/// True when [`redact_text`] would change `text`.
pub fn has_secret(text: &str) -> bool {
    !text.is_empty() && redact_text(text) != text
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built from parts so this file never holds a real-looking secret in one piece.
    fn tokens() -> Vec<String> {
        vec![
            format!("sk-{}{}", "ant-api03-", "A1b2C3d4E5f6G7h8I9j0KkLlMmNn"),
            format!("sk-{}{}", "proj-", "Zz9Yy8Xx7Ww6Vv5Uu4Tt3Ss2"),
            format!("ghp_{}", "a".repeat(36)),
            format!("gho_{}", "B1".repeat(18)),
            format!("ghs_{}", "c2".repeat(18)),
            format!("github_pat_{}{}", "11ABCDEFG0", "x".repeat(40)),
            format!("AKIA{}", "ABCDEFGHIJKLMNOP"),
            format!("xoxb-{}", "1234567890-abcdefghij"),
            format!("sk_{}{}", "live_", "4eC39HqLyjWDarjtT1zdp7dc"),
            format!("pk_{}{}", "live_", "51H8abcdEFGHijkl"),
            format!("rk_{}{}", "live_", "51H8abcdEFGHijkl"),
            jwt(),
        ]
    }

    fn jwt() -> String {
        format!("eyJ{}.{}.{}", "hbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", "dozjgNryP4J3jVmNHl0w5N")
    }

    #[test]
    fn each_token_shape_is_redacted() {
        for tok in tokens() {
            let out = redact_text(&format!("value {tok} end"));
            assert!(!out.contains(&tok), "{tok}: {out}");
            assert!(out.contains(REDACTED));
            assert!(has_secret(&format!("x {tok}")));
        }
    }

    #[test]
    fn bearer_keeps_scheme() {
        let out = redact_text("curl -H 'Authorization: Bearer abc123def456ghi789' https://api.example.com");
        assert!(out.contains("Bearer [REDACTED]"), "{out}");
        assert!(!out.contains("abc123def456ghi789"));
    }

    #[test]
    fn url_credentials() {
        assert_eq!(
            redact_text("git clone https://dev:hunter2pass@github.com/acme/repo.git"),
            "git clone https://[REDACTED]@github.com/acme/repo.git"
        );
    }

    #[test]
    fn env_assignments() {
        let cases = [
            ("API_KEY=abcd1234 npm test", "API_KEY=[REDACTED] npm test"),
            ("export GITHUB_TOKEN=xyz987", "export GITHUB_TOKEN=[REDACTED]"),
            ("SECRET='s3cr3t value'", "SECRET='[REDACTED]'"),
            ("PASSWORD=\"pw\" make", "PASSWORD=\"[REDACTED]\" make"),
            ("STRIPE_SECRET_KEY=abc", "STRIPE_SECRET_KEY=[REDACTED]"),
            ("DATABASE_URL=postgres://u:p@db:5432/app", "DATABASE_URL=[REDACTED]"),
            ("\"api_key\": \"abc123\"", "\"api_key\": \"[REDACTED]\""),
            ("mycli --token abc123 --verbose", "mycli --token [REDACTED] --verbose"),
            ("mycli --password=abc123", "mycli --password=[REDACTED]"),
        ];
        for (src, want) in cases {
            assert_eq!(redact_text(src), want, "{src}");
        }
    }

    #[test]
    fn pem_private_key() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----";
        assert_eq!(redact_text(&format!("key:\n{pem}\n")), format!("key:\n{REDACTED}\n"));
    }

    #[test]
    fn plain_text_untouched() {
        let card = format!("<!-- awaito:handoff-card v=1 sha={} posted_at=2026-12-04T10:00:00Z -->", "a".repeat(40));
        for text in [
            "npm test",
            "Bearer authentication is configured",
            "the token budget is fine",
            "API_KEY=$API_KEY npm test",
            "TOKEN=${TOKEN}",
            "PWD=/home/dev/app",
            "sk-short",
            "Waiting on @reviewer since 4 Dec 14:02 UTC",
            "https://github.com/acme/repo/pull/12",
            card.as_str(),
        ] {
            assert_eq!(redact_text(text), text);
            assert!(!has_secret(text), "{text}");
        }
    }

    #[test]
    fn idempotent() {
        let once = redact_text(&format!("TOKEN={} and {}", format_args!("ghp_{}", "a".repeat(36)), jwt()));
        assert_eq!(redact_text(&once), once);
        assert!(!has_secret(&once));
    }

    #[test]
    fn empty() {
        assert_eq!(redact_text(""), "");
        assert!(!has_secret(""));
    }

    fn assert_hidden(text: &str, secret: &str) {
        let out = redact_text(text);
        assert!(!out.contains(secret), "{out}");
    }

    #[test]
    fn new_token_prefixes() {
        for secret in [
            format!("glpat-{}", "Ab3dEf6hIj9kLm2nOp5q"),
            format!("hf_{}", "AbCdEfGhIjKlMnOpQrStUvWxYz012345"),
            format!("npm_{}", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"),
        ] {
            assert_hidden(&format!("token is {secret} ok"), &secret);
        }
    }

    #[test]
    fn hyphenated_headers() {
        assert_hidden("curl -H \"X-Api-Key: sk9f8e7d6c5b4a3f2e1d\" https://api", "sk9f8e7d6c5b4a3f2e1d");
        assert_hidden("x-auth-token: Zq8Wx7Vc6Bn5Mm4Ll3Kk", "Zq8Wx7Vc6Bn5Mm4Ll3Kk");
    }

    #[test]
    fn curl_user_password() {
        assert_hidden("curl -u admin:hunter2pass https://x", "hunter2pass");
        assert_hidden("curl --user=admin:hunter2pass https://x", "hunter2pass");
        assert_hidden("curl --user admin:hunter2pass https://x", "hunter2pass");
        assert_eq!(redact_text("curl -u 'admin:hunter2pass' x"), "curl -u 'admin:[REDACTED]' x");
        assert_eq!(redact_text("curl -u admin:$PASS x"), "curl -u admin:$PASS x");
        // Mismatched quotes: Python's backreference fails, so nothing changes.
        assert_eq!(redact_text("curl -u 'admin:pw\" x"), "curl -u 'admin:pw\" x");
    }

    #[test]
    fn bearer_without_digits() {
        assert_hidden("Authorization: Bearer abcdefghijklmnopqrstuv", "abcdefghijklmnopqrstuv");
    }

    #[test]
    fn placeholders_and_prose_kept() {
        for text in [
            "Authorization: Bearer YOUR_TOKEN",
            "Authorization: Bearer <token>",
            "Bearer authentication is configured",
            "Bearer xxxxxxxxxxxxxxxxxxxx",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }
}
