//! Streaming JSONL reader for the session parsers. Transcripts are mostly text no parser looks at (thinking
//! blocks, file contents, patches, usage), so each parser names the fields it reads in a [`Keep`] shape and
//! only those are built in memory.
//!
//! Dropped values are still parsed in full. `serde::de::IgnoredAny` would be quicker, but it accepts what
//! `Value` rejects (lone surrogates, numbers out of range, nesting past the limit), and then a bad line
//! would count as an event instead of being skipped.

use serde::Deserializer;
use serde::de::{Deserialize, DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::fmt;
use std::io::BufRead;
use std::path::Path;

/// Which parts of a JSON value to keep. Text, numbers, booleans and null are kept by every shape except
/// `Nothing`; an array applies its shape to each item.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Keep {
    /// The whole value.
    All,
    /// Checked, then read as null.
    Nothing,
    /// Only these keys of an object; the others are left out.
    Fields(&'static [(&'static str, Keep)]),
    /// Every key of an object: the listed ones in their own shape, the others in the first shape.
    Every(&'static Keep, &'static [(&'static str, Keep)]),
}

/// Read a file line by line (lossy UTF-8) and yield each JSON object, cut down to `keep`; blank and bad
/// lines are skipped. `f` returns false to stop. Errors only when the file cannot be opened.
pub(crate) fn for_each_jsonl(
    path: &Path,
    keep: Keep,
    mut f: impl FnMut(Value) -> bool,
) -> std::io::Result<()> {
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // checking first is several times faster than from_utf8_lossy on valid text
        let line =
            std::str::from_utf8(&buf).map_or_else(|_| String::from_utf8_lossy(&buf), Cow::Borrowed);
        if let Ok(v @ Value::Object(_)) = parse(line.trim(), keep)
            && !f(v)
        {
            break;
        }
    }
    Ok(())
}

/// `serde_json::from_str::<Value>` that keeps only `keep`; it fails on exactly the same texts.
pub(crate) fn parse(text: &str, keep: Keep) -> serde_json::Result<Value> {
    let mut de = serde_json::Deserializer::from_str(text);
    let v = keep.deserialize(&mut de)?;
    de.end()?;
    Ok(v)
}

impl<'de> DeserializeSeed<'de> for Keep {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        match self {
            Keep::All => Value::deserialize(d),
            Keep::Nothing => d.deserialize_any(Check).map(|()| Value::Null),
            Keep::Fields(fields) => d.deserialize_any(Pick { fields, rest: None }),
            Keep::Every(rest, fields) => d.deserialize_any(Pick {
                fields,
                rest: Some(*rest),
            }),
        }
    }
}

/// Builds a value with only the wanted keys of its objects.
#[derive(Clone, Copy)]
struct Pick {
    fields: &'static [(&'static str, Keep)],
    /// The shape of a key not in `fields`; None drops it.
    rest: Option<Keep>,
}

impl<'de> DeserializeSeed<'de> for Pick {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Pick {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }
    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E: Error>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(self)? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key_seed(Key(self))? {
            match key {
                Some((name, keep)) => {
                    out.insert(name, map.next_value_seed(keep)?);
                }
                None => {
                    map.next_value_seed(Keep::Nothing)?;
                }
            }
        }
        Ok(Value::Object(out))
    }
}

/// An object key: its name and the shape of its value, or None for a dropped key.
struct Key(Pick);

impl<'de> DeserializeSeed<'de> for Key {
    type Value = Option<(String, Keep)>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Key {
    type Value = Option<(String, Keep)>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string key")
    }
    fn visit_str<E: Error>(self, key: &str) -> Result<Self::Value, E> {
        let Pick { fields, rest } = self.0;
        let keep = fields
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, keep)| *keep)
            .or(rest);
        Ok(keep.map(|keep| (key.to_string(), keep)))
    }
}

/// Reads a value for its errors only.
struct Check;

impl<'de> DeserializeSeed<'de> for Check {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Check {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }
    fn visit_unit<E: Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(Check)?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map.next_key_seed(Check)?.is_some() {
            map.next_value_seed(Check)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHAPE: Keep = Keep::Fields(&[
        ("type", Keep::All),
        ("in", Keep::Fields(&[("text", Keep::All)])),
        ("each", Keep::Every(&Keep::Nothing, &[("kind", Keep::All)])),
    ]);

    #[test]
    fn keeps_only_the_shape() {
        let line = json!({"type": {"a": [1]}, "drop": {"text": "x"}, "in": [{"text": "a", "b": 1}, "s", 2, null, [{"c": 1}]],
                          "each": {"z": {"big": 1}, "kind": "k", "a": "text"}});
        let got = parse(&line.to_string(), SHAPE).unwrap();
        assert_eq!(
            got,
            json!({"type": {"a": [1]}, "in": [{"text": "a"}, "s", 2, null, [{}]],
                               "each": {"z": null, "kind": "k", "a": null}})
        );
        // the order of the keys stays
        assert_eq!(get_keys(&got["each"]), ["z", "kind", "a"]);
        assert_eq!(parse(&line.to_string(), Keep::All).unwrap(), line);
    }

    fn get_keys(v: &Value) -> Vec<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }

    #[test]
    fn a_repeated_key_reads_as_its_last_value() {
        let text = r#"{"type":"a","in":{"text":"x"},"\u0074ype":"b","in":7}"#;
        assert_eq!(parse(text, SHAPE).unwrap(), json!({"type": "b", "in": 7}));
    }

    /// A line is good or bad for the whole of its text, wherever the fault is.
    #[test]
    fn fails_on_the_same_text_as_a_full_parse() {
        let nest = |n: usize| "[".repeat(n) + &"]".repeat(n);
        let mut values: Vec<String> = [
            r#""\ud800""#,
            r#""\udc00x""#,
            r#""\ud83d\ude00""#,
            r#""\u12""#,
            r#""\x""#,
            "\"\u{1}\"",
            "1e999",
            "-1e400",
            "1e308",
            "1e-999",
            "-0",
            "123456789012345678901234567890",
            "01",
            "1.",
            "+1",
            "NaN",
            "nul",
            "null",
            r#"{"a":1,}"#,
            "[1,]",
            "{1:2}",
            r#"{"a" 1}"#,
            r#"{"\ud800":1}"#,
            r#"{"a":{"b":["\ud800"]}}"#,
            r#""open"#,
            "",
            "1 2",
            "}",
        ]
        .map(String::from)
        .to_vec();
        values.extend([100, 125, 126, 127, 128, 200].map(nest));
        let (mut good, mut bad) = (0, 0);
        for v in &values {
            for line in [
                format!(r#"{{"drop":{v},"type":1}}"#),
                format!(r#"{{"type":{v}}}"#),
                format!(r#"{{"in":{{"no":{v}}}}}"#),
                format!(r#"{{"each":{{"k":{v}}}}}"#),
                format!(r#"{{"type":1}}{v}"#),
                v.clone(),
            ] {
                let full = serde_json::from_str::<Value>(&line);
                for keep in [SHAPE, Keep::All, Keep::Nothing] {
                    assert_eq!(parse(&line, keep).is_ok(), full.is_ok(), "{line}");
                }
                if full.is_ok() { good += 1 } else { bad += 1 }
            }
        }
        assert!(good > 30 && bad > 90, "{good} good, {bad} bad");
    }

    #[test]
    fn reads_objects_line_by_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.jsonl");
        let mut raw = b"\n  \r\n{\"type\":1}\r\n[1]\n\"s\"\n{\"type\":\"\xff\"}\n\xc2\xa0{\"type\":3}\n{\"drop\":1e999,\"type\":4}\n".to_vec();
        raw.extend(format!("{{\"type\":5,\"drop\":\"{}\"}}\n", "x".repeat(200_000)).bytes());
        raw.extend(b"{\"type\":6}");
        std::fs::write(&path, raw).unwrap();
        let read = |stop: usize| {
            let mut out = Vec::new();
            for_each_jsonl(&path, SHAPE, |v| {
                out.push(v["type"].clone());
                out.len() < stop
            })
            .unwrap();
            json!(out)
        };
        assert_eq!(read(99), json!([1, "\u{fffd}", 3, 5, 6]));
        assert_eq!(read(2), json!([1, "\u{fffd}"]));
        assert!(for_each_jsonl(&tmp.path().join("none"), SHAPE, |_| true).is_err());
    }
}
