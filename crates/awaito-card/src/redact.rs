//! Built-in privacy guard (product Rule 9), used when the caller passes no redactor.
//!
//! A self-contained port of the CLI's `redact.py`: API keys, tokens, URL credentials and secret-looking env
//! assignments become `[REDACTED]`. Wave 2 can pass the shared `awaito-sessions` redactor instead.

use regex::{Captures, Regex};
use std::sync::LazyLock;

pub const REDACTED: &str = "[REDACTED]";

const SECRET_NAME: &str = r"(?:[A-Za-z0-9_]*?_)?(?:API_?KEY|ACCESS_?KEY|SECRET(?:_?KEY)?|CLIENT_SECRET|TOKEN|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|DATABASE_URL|DB_URL|DSN|CONNECTION_STRING|WEBHOOK_URL|SIGNING_KEY|CREDENTIALS?)";

fn re(p: &str) -> Regex {
    Regex::new(p).expect("redaction regex")
}

/// Order matters: specific token shapes first, then generic assignments.
static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        r"\bsk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_\-]{16,}",
        r"\b(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}",
        r"\bgh[pousr]_[A-Za-z0-9]{20,}",
        r"\bgithub_pat_[A-Za-z0-9_]{20,}",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
        r"\bxox[baprse]-[A-Za-z0-9\-]{10,}",
        r"\bAIza[0-9A-Za-z_\-]{35}",
        r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{4,}",
        r"\bglpat-[A-Za-z0-9_\-]{20,}",
        r"\bhf_[A-Za-z0-9]{20,}",
        r"\bnpm_[A-Za-z0-9]{20,}",
    ]
    .iter()
    .map(|p| re(p))
    .collect()
});

static AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(Bearer|Basic)(\s+)([A-Za-z0-9_\-\.=:/+~]{8,})"));
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^[A-Z_]+$|^(?i:x+|\*+|\.+)$|(?i:your|token|example|placeholder|redacted|changeme)")
});
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)(\b(?:X-)?(?:[A-Za-z0-9]+-)*(?:Api-?Key|Auth-?Token|Access-?Token|Secret(?:-?Key)?|Token|Password)["']?\s*:\s*)("[^"\n]*"|'[^'\n]*'|[^\s"',;}]+)"#)
});
/// `-u user:pass`, `--user=user:pass`. The closing quote (a backreference in Python) is checked by hand.
static USER_FLAG: LazyLock<Regex> =
    LazyLock::new(|| re(r#"((?:^|\s)(?:-u|--user)(?:=|\s+)(['"]?)[^\s:'"]+:)([^\s'"]+)"#));
static URL_CREDS: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)\b([a-z][a-z0-9+.\-]*://)([^\s/@:'"<>]+):([^\s/@'"<>]+)@"#));
static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(r#"(?i)(\b{SECRET_NAME}\b["']?\s*[:=]\s*)("[^"\n]*"|'[^'\n]*'|[^\s"',;}}]+)"#))
});
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)(--(?:api-?key|token|password|passwd|secret|auth-token|access-token)(?:=|\s+))("[^"\n]*"|'[^'\n]*'|[^\s"']+)"#)
});

fn assign_sub(c: &Captures) -> String {
    let value = &c[2];
    if ["$", "${", "%", "<", "[REDACTED"].iter().any(|p| value.starts_with(p)) || value == "\"\"" || value == "''" {
        return c[0].to_string();
    }
    if value.starts_with('"') || value.starts_with('\'') {
        let q = &value[..1];
        let inner = &value[1..value.len() - 1];
        if inner.is_empty() || ["$", "${", "%"].iter().any(|p| inner.starts_with(p)) {
            return c[0].to_string();
        }
        return format!("{}{q}{REDACTED}{q}", &c[1]);
    }
    format!("{}{REDACTED}", &c[1])
}

fn auth_sub(c: &Captures) -> String {
    let value = &c[3];
    if value.starts_with(REDACTED) || value.starts_with('$') || value.starts_with('<') || value.starts_with('{') {
        return c[0].to_string();
    }
    let has_digit = value.chars().any(|ch| ch.is_ascii_digit());
    if has_digit || (value.chars().count() >= 16 && !PLACEHOLDER.is_match(value)) {
        return format!("{}{}{REDACTED}", &c[1], &c[2]);
    }
    c[0].to_string()
}

fn user_flag(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for c in USER_FLAG.captures_iter(text) {
        let m = c.get(0).unwrap();
        let quote = &c[2];
        let after = &text[m.end()..];
        if (!quote.is_empty() && !after.starts_with(quote)) || c[3].starts_with('$') || c[3].starts_with(REDACTED) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str(&c[1]);
        out.push_str(REDACTED);
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Replace every secret-looking value in `text` with `[REDACTED]`.
pub fn redact_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = URL_CREDS.replace_all(text, |c: &Captures| format!("{}{REDACTED}@", &c[1])).into_owned();
    for p in PATTERNS.iter() {
        out = p.replace_all(&out, REDACTED).into_owned();
    }
    out = AUTH_HEADER.replace_all(&out, auth_sub).into_owned();
    out = user_flag(&out);
    out = ASSIGN.replace_all(&out, assign_sub).into_owned();
    out = HEADER.replace_all(&out, assign_sub).into_owned();
    out = FLAG
        .replace_all(&out, |c: &Captures| {
            if c[2].starts_with('$') { c[0].to_string() } else { format!("{}{REDACTED}", &c[1]) }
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

    fn tokens() -> Vec<String> {
        vec![
            ["sk-", "ant-api03-", "A1b2C3d4E5f6G7h8I9j0KkLlMmNn"].concat(),
            ["sk-", "proj-", "Zz9Yy8Xx7Ww6Vv5Uu4Tt3Ss2"].concat(),
            format!("ghp_{}", "a".repeat(36)),
            format!("gho_{}", "B1".repeat(18)),
            format!("ghs_{}", "c2".repeat(18)),
            format!("github_pat_11ABCDEFG0{}", "x".repeat(40)),
            ["AKIA", "ABCDEFGHIJKLMNOP"].concat(),
            ["xoxb-", "1234567890-abcdefghij"].concat(),
            ["sk_", "live_", "4eC39HqLyjWDarjtT1zdp7dc"].concat(),
            ["pk_", "live_", "51H8abcdEFGHijkl"].concat(),
            ["rk_", "live_", "51H8abcdEFGHijkl"].concat(),
            ["eyJ", "hbGciOiJIUzI1NiJ9", ".", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", ".", "dozjgNryP4J3jVmNHl0w5N"].concat(),
            ["glpat-", "Ab3dEf6hIj9kLm2nOp5q"].concat(),
            ["hf_", "AbCdEfGhIjKlMnOpQrStUvWxYz012345"].concat(),
            ["npm_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"].concat(),
        ]
    }

    #[test]
    fn each_token_shape_is_redacted() {
        for tok in tokens() {
            let out = redact_text(&format!("value {tok} end"));
            assert!(!out.contains(&tok), "{out}");
            assert!(out.contains(REDACTED));
            assert!(has_secret(&format!("x {tok}")));
        }
    }

    #[test]
    fn bearer_url_and_headers() {
        let out = redact_text("curl -H 'Authorization: Bearer abc123def456ghi789' https://api.example.com");
        assert!(out.contains("Bearer [REDACTED]"));
        assert_eq!(
            redact_text("git clone https://dev:hunter2pass@github.com/acme/repo.git"),
            "git clone https://[REDACTED]@github.com/acme/repo.git"
        );
        assert!(!redact_text("curl -H \"X-Api-Key: sk9f8e7d6c5b4a3f2e1d\" https://api").contains("sk9f8e7d6c5b4a3f2e1d"));
        assert!(!redact_text("x-auth-token: Zq8Wx7Vc6Bn5Mm4Ll3Kk").contains("Zq8Wx7Vc6Bn5Mm4Ll3Kk"));
        assert!(!redact_text("Authorization: Bearer abcdefghijklmnopqrstuv").contains("abcdefghijklmnopqrstuv"));
    }

    #[test]
    fn curl_user_password() {
        for t in ["curl -u admin:hunter2pass https://x", "curl --user=admin:hunter2pass https://x",
                  "curl --user admin:hunter2pass https://x", "curl -u 'admin:hunter2pass' https://x"] {
            assert!(!redact_text(t).contains("hunter2pass"), "{t}");
        }
        assert_eq!(redact_text("curl -u 'admin:hunter2pass' x"), "curl -u 'admin:[REDACTED]' x");
        assert_eq!(redact_text("curl -u admin:$PASS x"), "curl -u admin:$PASS x");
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
    fn no_false_positives() {
        let marker = format!("<!-- awaito:handoff-card v=1 sha={} posted_at=2026-12-04T10:00:00Z -->", "a".repeat(40));
        for t in ["npm test", "Bearer authentication is configured", "the token budget is fine",
                  "API_KEY=$API_KEY npm test", "TOKEN=${TOKEN}", "PWD=/home/dev/app", "sk-short",
                  "Waiting on @reviewer since 4 Dec 14:02 UTC", "https://github.com/acme/repo/pull/12",
                  "Authorization: Bearer YOUR_TOKEN", "Authorization: Bearer <token>",
                  "Bearer xxxxxxxxxxxxxxxxxxxx", marker.as_str()] {
            assert_eq!(redact_text(t), t);
            assert!(!has_secret(t), "{t}");
        }
    }

    #[test]
    fn idempotent_and_empty() {
        let t = tokens();
        let once = redact_text(&format!("TOKEN={} and {}", t[2], t[11]));
        assert_eq!(redact_text(&once), once);
        assert!(!has_secret(&once));
        assert_eq!(redact_text(""), "");
        assert!(!has_secret(""));
    }
}
