//! Small helpers that give `serde_json::Value` the Python semantics the reference code relies on:
//! truthiness, `a or b`, `str(x)` and `isinstance` checks. Internal to the crate.

use serde_json::Value;
use std::borrow::Cow;

pub(crate) static NULL: Value = Value::Null;

/// `d.get(key)` on a JSON object; `Null` for a missing key or a non-object.
pub(crate) fn get<'a>(v: &'a Value, key: &str) -> &'a Value {
    match v {
        Value::Object(m) => m.get(key).unwrap_or(&NULL),
        _ => &NULL,
    }
}

/// Python truthiness of a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `a or b`.
pub(crate) fn or<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if truthy(a) { a } else { b }
}

/// Python `a or b or c ...`: the first truthy value, else the last one.
pub(crate) fn or_chain<'a>(vals: &[&'a Value]) -> &'a Value {
    for v in vals {
        if truthy(v) {
            return v;
        }
    }
    vals.last().copied().unwrap_or(&NULL)
}

/// `x if isinstance(x, str) else None`.
pub(crate) fn as_str(v: &Value) -> Option<&str> {
    v.as_str()
}

/// A non-empty string, else None (`isinstance(x, str) and x`).
pub(crate) fn non_empty_str(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// Python `str(x)` for JSON values (lists and dicts come out as compact JSON).
pub(crate) fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if n.is_f64() {
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 && f.abs() < 1e16 { format!("{f:.1}") } else { f.to_string() }
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Python `str(x or "")`.
pub(crate) fn py_str_or_empty(v: &Value) -> String {
    py_text(v).into_owned()
}

/// [`py_str_or_empty`] that borrows a value which is a string already.
pub(crate) fn py_text(v: &Value) -> Cow<'_, str> {
    match v {
        Value::String(s) => Cow::Borrowed(s),
        _ if truthy(v) => Cow::Owned(py_str(v)),
        _ => Cow::Borrowed(""),
    }
}

/// Python `_int_or_none`: an int (not bool, not float), or a string holding only an integer.
pub(crate) fn int_or_none(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        Value::String(s) => {
            let t = s.trim();
            let digits = t.strip_prefix('-').unwrap_or(t);
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                t.parse::<i64>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `v is True`.
pub(crate) fn is_true(v: &Value) -> bool {
    matches!(v, Value::Bool(true))
}

/// `v is False`.
pub(crate) fn is_false(v: &Value) -> bool {
    matches!(v, Value::Bool(false))
}

/// Characters of `s` up to `n` (Python `s[:n]`).
pub(crate) fn head_chars(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    if s.as_bytes()[..n].is_ascii() {
        return &s[..n];
    }
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// The last `n` characters of `s` (Python `s[-n:]`, but empty for `n == 0`).
pub(crate) fn tail_chars(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let Some(back) = n.checked_sub(1) else { return "" };
    match s.char_indices().rev().nth(back) {
        Some((i, _)) => &s[i..],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truthiness_and_or() {
        assert!(!truthy(&json!(0)));
        assert!(!truthy(&json!("")));
        assert!(truthy(&json!("x")));
        assert_eq!(or(&json!(""), &json!("b")), &json!("b"));
        assert_eq!(or_chain(&[&json!(null), &json!(""), &json!(null)]), &json!(null));
    }

    #[test]
    fn ints() {
        assert_eq!(int_or_none(&json!(3)), Some(3));
        assert_eq!(int_or_none(&json!(" -2 ")), Some(-2));
        assert_eq!(int_or_none(&json!(true)), None);
        assert_eq!(int_or_none(&json!(1.0)), None);
        assert_eq!(int_or_none(&json!("1.5")), None);
    }

    #[test]
    fn char_slices() {
        assert_eq!(head_chars("héllo", 2), "hé");
        assert_eq!(tail_chars("héllo", 4), "éllo");
        assert_eq!(tail_chars("ab", 5), "ab");
        assert_eq!(tail_chars("ab", 2), "ab");
        assert_eq!(tail_chars("ab", 0), "");
        assert_eq!(tail_chars("", 3), "");
    }
}
