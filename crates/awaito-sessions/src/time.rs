//! ISO-8601 parsing and formatting in pure std (ported from `engine/src/time.rs`, same rules as Python
//! `datetime.fromisoformat` with naive times read as UTC).

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch.
pub fn now() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for epoch milliseconds (Python `iso_from_ms`); None out of range.
pub fn iso_from_ms(ms: f64) -> Option<String> {
    if !ms.is_finite() {
        return None;
    }
    // Python rounds the timestamp to whole microseconds, then prints milliseconds (truncated).
    let us = (ms * 1000.0).round();
    if us.abs() > 9.0e18 {
        return None;
    }
    let us = us as i64;
    let secs = us.div_euclid(1_000_000);
    let milli = us.rem_euclid(1_000_000) / 1000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    if !(1..=9999).contains(&y) {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        milli
    ))
}

/// Current time as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn now_iso() -> String {
    let t = now();
    iso_from_ms((t * 1000.0).floor()).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

/// Python `parse_iso`: `datetime.fromisoformat(s.replace("Z", "+00:00"))`, naive times read as UTC.
/// None for anything that does not parse.
pub fn parse_iso(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    // A last `Z` is read as the offset it stands for; one anywhere else (rare) takes the replacement as written.
    let s = match s.find('Z') {
        Some(i) if i + 1 < s.len() => Cow::Owned(s.replace('Z', "+00:00")),
        _ => Cow::Borrowed(s),
    };
    let b = s.as_bytes();
    let mut p = Parser { b, i: 0 };
    let year = p.digits(4)? as i64;
    let (month, day) = if p.peek() == Some(b'-') {
        p.i += 1;
        let m = p.digits(2)?;
        p.expect(b'-')?;
        (m, p.digits(2)?)
    } else {
        (p.digits(2)?, p.digits(2)?)
    };
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut secs = days_from_civil(year, month, day) * 86_400;
    let mut frac = 0.0;
    if p.i < b.len() {
        // the date and time are split by one character: T, t or a space
        match b[p.i] {
            b'T' | b't' | b' ' => p.i += 1,
            _ => return None,
        }
        let (h, mi, se, f) = p.time()?;
        if h > 23 || mi > 59 || se > 59 {
            return None;
        }
        secs += (h * 3600 + mi * 60 + se) as i64;
        frac = f;
        if p.i < b.len() {
            let off = p.offset()?;
            secs -= off.0;
            frac -= off.1;
        }
    }
    if p.i != b.len() {
        return None;
    }
    Some(secs as f64 + frac)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn expect(&mut self, c: u8) -> Option<()> {
        if self.peek() == Some(c) {
            self.i += 1;
            Some(())
        } else {
            None
        }
    }

    fn digits(&mut self, n: usize) -> Option<u32> {
        let end = self.i.checked_add(n)?;
        let part = self.b.get(self.i..end)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        self.i = end;
        Some(part.iter().fold(0u32, |a, d| a * 10 + u32::from(d - b'0')))
    }

    /// HH[:MM[:SS[.ffffff]]] (or the same without colons); returns (h, m, s, fraction).
    fn time(&mut self) -> Option<(u32, u32, u32, f64)> {
        let h = self.digits(2)?;
        let colon = self.peek() == Some(b':');
        let mut mi = 0;
        let mut se = 0;
        let mut frac = 0.0;
        if colon || self.peek().is_some_and(|c| c.is_ascii_digit()) {
            if colon {
                self.i += 1;
            }
            mi = self.digits(2)?;
            let more = if colon {
                self.peek() == Some(b':')
            } else {
                self.peek().is_some_and(|c| c.is_ascii_digit())
            };
            if more {
                if colon {
                    self.i += 1;
                }
                se = self.digits(2)?;
                if matches!(self.peek(), Some(b'.') | Some(b',')) {
                    self.i += 1;
                    let start = self.i;
                    while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                        self.i += 1;
                    }
                    let n = self.i - start;
                    if n == 0 {
                        return None;
                    }
                    // Python keeps microseconds: at most six digits count
                    let keep = &self.b[start..start + n.min(6)];
                    let mut us = keep.iter().fold(0u32, |a, d| a * 10 + u32::from(d - b'0'));
                    for _ in keep.len()..6 {
                        us *= 10;
                    }
                    frac = f64::from(us) / 1e6;
                }
            }
        }
        Some((h, mi, se, frac))
    }

    /// +HH[:MM[:SS[.ffffff]]] or -..., or Z; returns (whole seconds, fraction) east of UTC.
    fn offset(&mut self) -> Option<(i64, f64)> {
        let sign = match self.peek()? {
            b'+' => 1,
            b'-' => -1,
            b'Z' => {
                self.i += 1;
                return Some((0, 0.0));
            }
            _ => return None,
        };
        self.i += 1;
        let (h, m, s, f) = self.time()?;
        if h > 23 || m > 59 || s > 59 {
            return None;
        }
        let whole = i64::from(h * 3600 + m * 60 + s);
        Some((sign * whole, f64::from(sign as i32) * f))
    }
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iso_matches_fromisoformat() {
        assert_eq!(parse_iso("2026-11-15T00:00:00Z"), Some(1_794_700_800.0));
        assert_eq!(parse_iso("2026-11-15"), Some(1_794_700_800.0));
        assert_eq!(parse_iso("2026-11-15T01:00:00+01:00"), Some(1_794_700_800.0));
        assert_eq!(parse_iso("2026-11-15 00:00:00.5"), Some(1_794_700_800.5));
        assert_eq!(parse_iso("2026-11-15T00:00:00.123456789Z"), parse_iso("2026-11-15T00:00:00.123456Z"));
        for bad in ["", "soon", "2026-13-01", "2026-02-30", "2026-11-15T25:00", "2026-11-15T00:00:00Zjunk"] {
            assert_eq!(parse_iso(bad), None, "{bad}");
        }
    }

    /// `Z` anywhere reads as `+00:00` put in its place, as in the Python reader.
    #[test]
    fn parse_iso_reads_z_as_an_offset() {
        for s in ["2026-11-15T00:00:00Z", "2026-11-15T01Z", "2026-11-15T01:02Z", " 2026-11-15T00:00:00.25Z ", "2026-11-15Z", "Z", "2026-11-15TZ",
                  "2026-11-15Z00:00", "2026-11-15T00:00:00ZZ", "2026-11-15T00:00:00Z ", "2026-11-15T00:00:00+01:00Z", "2026-11-15T00:00:00z",
                  "2026-11-15T00:00:00Z:30", "2026-11-15T00:00:00+Z", "2026-11-15T00:00:00.Z", "20261115T000000Z", "2026-11-15T00:00:00 Z"] {
            assert_eq!(parse_iso(s), parse_iso(&s.replace('Z', "+00:00")), "{s}");
        }
        assert_eq!(parse_iso("2026-11-15T00:00:00Z"), parse_iso("2026-11-15"));
        assert_eq!(parse_iso("2026-11-15T00:00:00Z:30"), parse_iso("2026-11-15T00:00:00+00:00:30"));
    }

    #[test]
    fn iso_from_ms_formats() {
        assert_eq!(iso_from_ms(0.0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert_eq!(iso_from_ms(1_796_098_332_123.0).as_deref(), Some("2026-12-01T04:12:12.123Z"));
        assert_eq!(iso_from_ms(f64::NAN), None);
        assert_eq!(iso_from_ms(1e20), None);
        assert!(now_iso().ends_with('Z'));
    }
}
