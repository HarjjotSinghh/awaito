//! Codex's `exec` tool: the model writes a small JavaScript script that calls `tools.exec_command(...)`,
//! `tools.write_stdin(...)` and `tools.apply_patch(...)`. These helpers read the calls whose arguments are
//! plain literals, and the JSON result the script printed. Commands built at run time (string joins,
//! `${...}` templates, helper functions) are left out rather than guessed.

use std::collections::HashMap;

use serde_json::Value;

/// A literal argument value, or `Dynamic` for anything computed.
#[derive(Debug, Clone, PartialEq)]
pub enum JsVal {
    Str(String),
    Num(f64),
    Dynamic,
}

/// One `tools.<name>(...)` call: its object keys, or its first positional string.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsCall {
    pub keys: HashMap<String, JsVal>,
    pub positional: Option<JsVal>,
}

impl JsCall {
    pub fn str(&self, key: &str) -> Option<&str> {
        match self.keys.get(key) {
            Some(JsVal::Str(s)) => Some(s),
            _ => None,
        }
    }
    pub fn int(&self, key: &str) -> Option<i64> {
        match self.keys.get(key) {
            Some(JsVal::Num(n)) if n.fract() == 0.0 => Some(*n as i64),
            _ => None,
        }
    }
    /// True when the key is present but computed at run time.
    pub fn dynamic(&self, key: &str) -> bool {
        matches!(self.keys.get(key), Some(JsVal::Dynamic))
    }
}

/// Every `tools.<name>(` call in `src`, in order.
pub fn calls(src: &str, name: &str) -> Vec<JsCall> {
    let needle = format!("tools.{name}(");
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = src[from..].find(&needle) {
        let mut i = skip_ws(b, from + at + needle.len());
        from += at + needle.len();
        let mut call = JsCall::default();
        if i < b.len() && b[i] == b'{' {
            i += 1;
            loop {
                i = skip_ws_commas(b, i);
                if i >= b.len() || b[i] == b'}' {
                    break;
                }
                let Some((key, after)) = read_key(src, i) else { break };
                i = skip_ws(b, after);
                if i >= b.len() || b[i] != b':' {
                    // shorthand `{cmd}`: a variable
                    call.keys.insert(key, JsVal::Dynamic);
                    continue;
                }
                let (val, after) = read_value(src, i + 1);
                call.keys.insert(key, val);
                i = after;
            }
        } else if i < b.len() && b[i] != b')' {
            call.positional = Some(read_value(src, i).0);
        }
        out.push(call);
    }
    out
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_ws_commas(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b',') {
        i += 1;
    }
    i
}

fn read_key(src: &str, i: usize) -> Option<(String, usize)> {
    let b = src.as_bytes();
    if matches!(b[i], b'"' | b'\'') {
        let (s, end) = js_string(src, i)?;
        return Some((s, end));
    }
    let end = src[i..].find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).map_or(src.len(), |n| i + n);
    (end > i).then(|| (src[i..end].to_string(), end))
}

/// A literal at `i` (string or number) followed by `,` or the closing bracket, else `Dynamic` with the
/// position after the value.
fn read_value(src: &str, i: usize) -> (JsVal, usize) {
    let b = src.as_bytes();
    let i = skip_ws(b, i);
    if i < b.len() && matches!(b[i], b'"' | b'\'' | b'`')
        && let Some((s, end)) = js_string(src, i)
    {
        let next = skip_ws(b, end);
        if next >= b.len() || matches!(b[next], b',' | b'}' | b')') {
            return (JsVal::Str(s), next);
        }
    }
    let num_end = src[i..].find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')).map_or(src.len(), |n| i + n);
    if num_end > i
        && let Ok(n) = src[i..num_end].parse::<f64>()
    {
        let next = skip_ws(b, num_end);
        if next >= b.len() || matches!(b[next], b',' | b'}' | b')') {
            return (JsVal::Num(n), next);
        }
    }
    (JsVal::Dynamic, skip_expr(src, i))
}

/// The end of a computed expression: the next `,`, `}` or `)` outside brackets and strings.
fn skip_expr(src: &str, mut i: usize) -> usize {
    let b = src.as_bytes();
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' | b'`' => {
                i = js_string_end(src, i);
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => return i,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    i
}

/// The index after the string literal starting at `i` (templates included, `${...}` skipped over).
fn js_string_end(src: &str, i: usize) -> usize {
    let b = src.as_bytes();
    let q = b[i];
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            c if c == q => return j + 1,
            b'$' if q == b'`' && b.get(j + 1) == Some(&b'{') => {
                j = skip_expr(src, j + 2) + 1;
            }
            _ => j += 1,
        }
    }
    b.len()
}

/// The value of the string literal starting at `i` and the index after it, or None for a template with
/// `${...}` (its text is only known at run time) or an unclosed string.
pub fn js_string(src: &str, i: usize) -> Option<(String, usize)> {
    let mut chars = src[i..].char_indices();
    let (_, q) = chars.next()?;
    let mut out = String::new();
    while let Some((n, c)) = chars.next() {
        match c {
            '\\' => {
                let (_, e) = chars.next()?;
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'v' => out.push('\u{b}'),
                    '\n' => {}
                    'u' => {
                        let rest = &src[i + n + 2..];
                        let (hex, used) = if let Some(r) = rest.strip_prefix('{') {
                            let end = r.find('}')?;
                            (&r[..end], end + 2)
                        } else {
                            (rest.get(..4)?, 4)
                        };
                        out.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
                        for _ in 0..used {
                            chars.next();
                        }
                    }
                    'x' => {
                        let hex = src.get(i + n + 2..i + n + 4)?;
                        out.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
                        chars.next();
                        chars.next();
                    }
                    other => out.push(other),
                }
            }
            '$' if q == '`' && src[i + n..].starts_with("${") => return None,
            c if c == q => return Some((out, i + n + 1)),
            '\n' if q != '`' => return None,
            c => out.push(c),
        }
    }
    None
}

/// What a script printed: whether it completed, and the first JSON object it printed (a tool result such as
/// `{"exit_code":0,"output":"..."}` or `{"session_id":5,...}` while the command still runs).
pub fn script_result(output: &Value) -> (bool, Option<Value>) {
    let items: Vec<&str> = match output {
        Value::Array(a) => a.iter().filter_map(|it| it.get("text").and_then(Value::as_str)).collect(),
        Value::String(s) => vec![s.as_str()],
        _ => return (false, None),
    };
    let Some(head) = items.first() else { return (false, None) };
    let completed = head.starts_with("Script completed");
    let rest: Vec<&str> = if items.len() > 1 {
        items[1..].to_vec()
    } else {
        // one text: the header, then the printed output
        vec![head.split_once("Output:\n").map_or("", |(_, r)| r)]
    };
    let json = rest.iter().find_map(|t| {
        let t = t.trim();
        t.starts_with('{').then(|| serde_json::from_str::<Value>(t).ok()).flatten().filter(Value::is_object)
    });
    (completed, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_commands_are_read() {
        let c = calls(r#"text(await tools.exec_command({cmd:'cargo test',max_output_tokens:5500}))"#, "exec_command");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].str("cmd"), Some("cargo test"));
        assert_eq!(c[0].int("max_output_tokens"), Some(5500));
        let c = calls("tools.exec_command({\"cmd\": \"a \\\"b\\\"\\nc\", workdir: `/x y`})", "exec_command");
        assert_eq!(c[0].str("cmd"), Some("a \"b\"\nc"));
        assert_eq!(c[0].str("workdir"), Some("/x y"));
    }

    #[test]
    fn computed_commands_are_dynamic() {
        for src in [
            "tools.exec_command({cmd:'cd x; '+cmd})",
            "tools.exec_command({cmd:`cd ${base}; ls`})",
            "tools.exec_command({cmd})",
            "tools.exec_command({cmd:c, max_output_tokens:9})",
        ] {
            let c = calls(src, "exec_command");
            assert!(c[0].str("cmd").is_none() && c[0].keys.contains_key("cmd"), "{src}: {c:?}");
        }
        let c = calls("tools.exec_command({cmd:c, max_output_tokens:9})", "exec_command");
        assert_eq!(c[0].int("max_output_tokens"), Some(9));
    }

    #[test]
    fn several_calls_and_positional_patches() {
        let src = "await Promise.allSettled([tools.exec_command({cmd:'a'}), tools.exec_command({cmd:\"b\"})]);\
                   tools.apply_patch(`*** Begin Patch\n*** Update File: x.rs\n*** End Patch`)";
        let c = calls(src, "exec_command");
        assert_eq!(c.iter().map(|c| c.str("cmd").unwrap()).collect::<Vec<_>>(), ["a", "b"]);
        let p = calls(src, "apply_patch");
        assert!(matches!(&p[0].positional, Some(JsVal::Str(s)) if s.contains("Update File: x.rs")));
        assert_eq!(calls("tools.write_stdin({session_id:13173,chars:''})", "write_stdin")[0].int("session_id"), Some(13173));
    }

    #[test]
    fn script_results_are_read() {
        let out = serde_json::json!([
            {"type": "input_text", "text": "Script completed\nWall time 0.2 seconds\nOutput:\n"},
            {"type": "input_text", "text": "{\"chunk_id\":\"0c\",\"exit_code\":3,\"output\":\"boom\"}"}
        ]);
        let (ok, j) = script_result(&out);
        assert!(ok);
        assert_eq!(j.unwrap()["exit_code"], 3);
        let failed = serde_json::json!([{"type": "input_text", "text": "Script failed\nWall time 0.0 seconds\nOutput:\n"}]);
        assert_eq!(script_result(&failed), (false, None));
        let plain = serde_json::json!([{"text": "Script completed\nOutput:\n"}, {"text": "hello"}]);
        assert_eq!(script_result(&plain), (true, None));
    }
}
