//! Small helpers: ISO time parsing and card time format, one-line text, Python-style `splitlines`.

use std::time::{SystemTime, UNIX_EPOCH};

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

fn num(s: &[u8]) -> Option<i64> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(s).ok()?.parse().ok()
}

/// ISO 8601 time to epoch seconds (UTC). Accepts `YYYY-MM-DD`, an optional `T` or space, `HH[:MM[:SS[.f]]]`
/// and `Z` or `+HH:MM` / `-HHMM`. No offset means UTC. None when unparseable.
pub fn parse_iso_utc(ts: &str) -> Option<i64> {
    let b = ts.trim().as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, mo, d) = (num(&b[0..4])?, num(&b[5..7])? as u32, num(&b[8..10])? as u32);
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) {
        return None;
    }
    let mut secs = days_from_civil(y, mo, d) * 86_400;
    let mut i = 10;
    if i == b.len() {
        return Some(secs);
    }
    if !matches!(b[i], b'T' | b't' | b' ') {
        return None;
    }
    i += 1;
    let take2 = |i: usize| -> Option<i64> { if i + 2 <= b.len() { num(&b[i..i + 2]) } else { None } };
    let h = take2(i)?;
    i += 2;
    let (mut mi, mut s) = (0, 0);
    if i < b.len() && b[i] == b':' {
        mi = take2(i + 1)?;
        i += 3;
        if i < b.len() && b[i] == b':' {
            s = take2(i + 1)?;
            i += 3;
            if i < b.len() && (b[i] == b'.' || b[i] == b',') {
                i += 1;
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i == start {
                    return None;
                }
            }
        }
    }
    if h > 23 || mi > 59 || s > 59 {
        return None;
    }
    secs += h * 3600 + mi * 60 + s;
    if i == b.len() {
        return Some(secs);
    }
    match b[i] {
        b'Z' | b'z' if i + 1 == b.len() => Some(secs),
        sign @ (b'+' | b'-') => {
            let rest = &b[i + 1..];
            let digits: Vec<u8> = rest.iter().copied().filter(|c| *c != b':').collect();
            if digits.len() != 2 && digits.len() != 4 && digits.len() != 6 {
                return None;
            }
            let oh = num(&digits[0..2])?;
            let om = if digits.len() >= 4 { num(&digits[2..4])? } else { 0 };
            if oh > 23 || om > 59 {
                return None;
            }
            let off = oh * 3600 + om * 60;
            Some(if sign == b'+' { secs - off } else { secs + off })
        }
        _ => None,
    }
}

/// `4 Dec 14:02 UTC` for a card, `?` when unknown.
pub fn fmt_time(ts: &str) -> String {
    match parse_iso_utc(ts) {
        None => "?".to_string(),
        Some(t) => {
            let days = t.div_euclid(86_400);
            let rem = t.rem_euclid(86_400);
            let (_, m, d) = civil_from_days(days);
            format!("{} {} {:02}:{:02} UTC", d, MONTHS[(m - 1) as usize], rem / 3600, (rem % 3600) / 60)
        }
    }
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn now_iso() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    iso_from_epoch(t)
}

/// Epoch seconds as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn iso_from_epoch(t: i64) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let rem = t.rem_euclid(86_400);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Collapse whitespace and cut to `n` characters with a trailing `...`.
pub fn one_line(text: &str, n: usize) -> String {
    let s = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        return s;
    }
    let mut out: String = s.chars().take(n.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// Python `str.splitlines()`: splits on `\n`, `\r\n`, `\r` and the other Unicode line boundaries.
pub fn py_splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = text.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let is_break = matches!(c, '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}'
            | '\u{2028}' | '\u{2029}');
        if !is_break {
            continue;
        }
        out.push(&text[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' && let Some(&(j, '\n')) = it.peek() {
            it.next();
            end = j + 1;
        }
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_times() {
        assert_eq!(fmt_time("2026-12-04T14:20:00Z"), "4 Dec 14:20 UTC");
        assert_eq!(fmt_time("2026-12-04T14:20:00.123456789Z"), "4 Dec 14:20 UTC");
        assert_eq!(fmt_time("2026-12-04T19:50:00+05:30"), "4 Dec 14:20 UTC");
        assert_eq!(fmt_time("2026-12-04 14:20"), "4 Dec 14:20 UTC");
        assert_eq!(fmt_time("2026-01-01T00:30:00-01:00"), "1 Jan 01:30 UTC");
        assert_eq!(fmt_time("2024-02-29"), "29 Feb 00:00 UTC");
        for bad in ["", "?", "not a time", "2026-13-01", "2026-02-30", "2026-12-04T25:00:00Z", "2026-12-04X"] {
            assert_eq!(fmt_time(bad), "?", "{bad}");
        }
    }

    #[test]
    fn iso_roundtrip() {
        let t = parse_iso_utc("2026-12-04T15:00:07Z").unwrap();
        assert_eq!(iso_from_epoch(t), "2026-12-04T15:00:07Z");
        assert_eq!(iso_from_epoch(0), "1970-01-01T00:00:00Z");
        assert!(now_iso().ends_with('Z'));
    }

    #[test]
    fn one_line_cuts() {
        assert_eq!(one_line("  a\n b\tc  ", 90), "a b c");
        assert_eq!(one_line("abcdefghij", 8), "abcde...");
        assert_eq!(one_line("abcdefgh", 8), "abcdefgh");
    }

    #[test]
    fn splitlines_like_python() {
        assert_eq!(py_splitlines("a\r\nb\rc\nd\n"), vec!["a", "b", "c", "d"]);
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("x\n\ny"), vec!["x", "", "y"]);
    }
}
