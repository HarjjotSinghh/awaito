//! JSON helpers that write the same text the Python store writes.
//!
//! Records: `json.dump(rec, fh, indent=2)` (ASCII only, non-ASCII as `\uXXXX`).
//! Event lines: `json.dumps(ev, ensure_ascii=False)` (separators `", "` and `": "`, one line).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Owner-only permission bits where the OS has them (unix); a no-op elsewhere (Windows), so the crate
/// builds there too.
pub(crate) trait OwnerOnly {
    fn owner_only(&mut self, mode: u32) -> &mut Self;
}

impl OwnerOnly for OpenOptions {
    fn owner_only(&mut self, mode: u32) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(self, mode);
        #[cfg(not(unix))]
        let _ = mode;
        self
    }
}

impl OwnerOnly for fs::DirBuilder {
    fn owner_only(&mut self, mode: u32) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(self, mode);
        #[cfg(not(unix))]
        let _ = mode;
        self
    }
}

/// Read at an offset without moving a shared cursor (unix `read_at`, Windows `seek_read`).
pub(crate) fn read_at(fh: &fs::File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(fh, buf, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(fh, buf, offset);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (fh, buf, offset);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

use serde::Serialize;
use serde::ser::SerializeMap;
use serde_json::ser::{Formatter, PrettyFormatter};
use serde_json::{Map, Value};

/// `indent=2` with Python's default `ensure_ascii=True`.
struct AsciiPretty<'a>(PrettyFormatter<'a>);

impl Formatter for AsciiPretty<'_> {
    fn begin_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
    fn write_string_fragment<W: ?Sized + Write>(&mut self, w: &mut W, s: &str) -> io::Result<()> {
        let mut start = 0;
        for (i, c) in s.char_indices() {
            if (' '..='~').contains(&c) {
                continue;
            }
            w.write_all(&s.as_bytes()[start..i])?;
            let mut units = [0u16; 2];
            for u in c.encode_utf16(&mut units) {
                write!(w, "\\u{:04x}", u)?;
            }
            start = i + c.len_utf8();
        }
        w.write_all(&s.as_bytes()[start..])
    }
}

/// One line with Python's default separators.
struct PyLine;

impl Formatter for PyLine {
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

pub(crate) fn to_pretty_ascii<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ser =
        serde_json::Serializer::with_formatter(&mut out, AsciiPretty(PrettyFormatter::new()));
    v.serialize(&mut ser).expect("JSON values always serialize");
    out
}

pub(crate) fn to_py_line<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, PyLine);
    v.serialize(&mut ser).expect("JSON values always serialize");
    out
}

/// An event object written the way Python's dict order puts it: `kind` first, then the other fields,
/// then the `ts`, `seq` and `epoch` the store adds.
pub(crate) struct EventOut<'a>(pub &'a Map<String, Value>);

impl Serialize for EventOut<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        const TAIL: [&str; 3] = ["ts", "seq", "epoch"];
        let mut m = s.serialize_map(Some(self.0.len()))?;
        if let Some(v) = self.0.get("kind") {
            m.serialize_entry("kind", v)?;
        }
        for (k, v) in self.0 {
            if k != "kind" && !TAIL.contains(&k.as_str()) {
                m.serialize_entry(k, v)?;
            }
        }
        for k in TAIL {
            if let Some(v) = self.0.get(k) {
                m.serialize_entry(k, v)?;
            }
        }
        m.end()
    }
}

/// `watcher.write_json_atomic`: a 0600 temp file in the same folder, then a rename.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".tmp-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let res = (|| {
        let mut fh = OpenOptions::new()
            .write(true)
            .create_new(true)
            .owner_only(0o600)
            .open(&tmp)?;
        fh.write_all(data)?;
        drop(fh);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Python truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)` for the values an adapter sends (strings stay as they are).
pub fn pystr(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// `repr()` of a list of names, as Python prints it in error messages: `['a', 'b']`.
pub(crate) fn py_list<S: AsRef<str>>(items: &[S]) -> String {
    let parts: Vec<String> = items.iter().map(|s| format!("'{}'", s.as_ref())).collect();
    format!("[{}]", parts.join(", "))
}

/// `repr()` of a tuple of names: `('a', 'b')`.
pub(crate) fn py_tuple<S: AsRef<str>>(items: &[S]) -> String {
    let parts: Vec<String> = items.iter().map(|s| format!("'{}'", s.as_ref())).collect();
    if parts.len() == 1 {
        format!("({},)", parts[0])
    } else {
        format!("({})", parts.join(", "))
    }
}

/// `repr()` of one JSON value.
pub(crate) fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => format!("'{s}'"),
        other => pystr(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_like_python() {
        let v = json!({"a": "é😀\u{7f}", "b": [1, 2.5], "c": {}, "d": []});
        let text = String::from_utf8(to_pretty_ascii(&v)).unwrap();
        assert_eq!(
            text,
            "{\n  \"a\": \"\\u00e9\\ud83d\\ude00\\u007f\",\n  \"b\": [\n    1,\n    2.5\n  ],\n  \"c\": {},\n  \"d\": []\n}"
        );
        let ev = json!({"text": "é", "kind": "text", "seq": 1, "ts": "t", "epoch": "e"});
        let line = String::from_utf8(to_py_line(&EventOut(ev.as_object().unwrap()))).unwrap();
        assert_eq!(
            line,
            "{\"kind\": \"text\", \"text\": \"é\", \"ts\": \"t\", \"seq\": 1, \"epoch\": \"e\"}"
        );
    }
}
