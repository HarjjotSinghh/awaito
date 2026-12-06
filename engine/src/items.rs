//! Questions from the awaito MCP server (`core/mcp_server.py`) for threads this engine started.
//!
//! An engine-started Claude thread gets the awaito MCP server with `AWAITO_THREAD_ID` set (see
//! `adapter_claude::AskTool`). Its `awaito_ask` writes `$AWAITO_HOME/items/itm-<12 hex>.json` with
//! `via: "engine"` and `threadRef` forced to that thread. The engine's tick turns each open item into a
//! `question` request with `response_capability: "message"`, so it shows in the Inbox like any other
//! engine ask. The answer goes to the agent as its next user message (rule 6: through the adapter that
//! started the thread), and the item file is marked answered in the same format `mcp_server.answer`
//! writes. Declined, cancelled and expired requests close the item, so it is never asked twice.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::store::Request;

/// `payload.source` on a request made from an item.
pub const SOURCE: &str = "awaito_ask";
/// `via` on an item written for an engine thread. The old T3 board skips these.
pub const VIA: &str = "engine";

/// `itm-` plus 12 lowercase hex characters (`mcp_server.ID_RE`).
pub fn is_item_id(s: &str) -> bool {
    s.len() == 16
        && s.starts_with("itm-")
        && s[4..]
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// `thr-` plus 12 lowercase hex characters (the store's thread ids).
pub fn is_thread_id(s: &str) -> bool {
    s.len() == 16
        && s.starts_with("thr-")
        && s[4..]
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The item id behind a request, when the request was made from an item.
pub fn item_of(req: &Request) -> Option<&str> {
    if req.payload.get("source").and_then(Value::as_str) != Some(SOURCE) {
        return None;
    }
    req.payload
        .get("itemId")
        .and_then(Value::as_str)
        .filter(|id| is_item_id(id))
}

/// An open item for an engine thread: (thread id, item).
pub fn engine_item(item: &Value) -> Option<(&str, &str)> {
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| is_item_id(i))?;
    if item.get("status").and_then(Value::as_str) != Some("open")
        || item.get("via").and_then(Value::as_str) != Some(VIA)
    {
        return None;
    }
    let tid = item
        .get("threadRef")
        .and_then(Value::as_str)
        .filter(|t| is_thread_id(t))?;
    Some((tid, id))
}

pub fn read(dir: &Path, id: &str) -> Option<Value> {
    if !is_item_id(id) {
        return None;
    }
    let raw = fs::read(dir.join(format!("{id}.json"))).ok()?;
    serde_json::from_slice::<Value>(&raw)
        .ok()
        .filter(Value::is_object)
}

/// Item files in `dir` (names only, validated).
pub fn list(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return vec![];
    };
    let mut out: Vec<(String, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?;
            is_item_id(id).then(|| (id.to_string(), e.path()))
        })
        .collect();
    out.sort();
    out
}

/// The `request` event for an open item. Options keep the item's order; each id is its label, as the
/// Claude adapter does for AskUserQuestion, so the answer text is the label itself.
pub fn request_event(item: &Value) -> Value {
    let s = |k: &str| {
        item.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let ask = s("ask");
    let options: Vec<Value> = item
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let label = o.get("text").and_then(Value::as_str)?;
            Some(json!({"id": label, "label": label}))
        })
        .collect();
    let mut payload = Map::new();
    payload.insert("source".into(), json!(SOURCE));
    payload.insert("itemId".into(), json!(s("id")));
    payload.insert("question".into(), json!(ask));
    for (from, to) in [
        ("title", "title"),
        ("agent", "agent"),
        ("contextUrl", "contextUrl"),
    ] {
        let v = s(from);
        if !v.is_empty() {
            payload.insert(to.into(), json!(v));
        }
    }
    // the "What you need" rows, already cleaned by mcp_server.py (core/kit.py)
    if let Some(kit) = item
        .get("kit")
        .and_then(Value::as_array)
        .filter(|k| !k.is_empty())
    {
        payload.insert("kit".into(), json!(kit));
        if item.get("each").and_then(Value::as_bool) == Some(true) {
            payload.insert("each".into(), json!(true));
        }
    }
    // the files to preview, already checked by mcp_server.py (absolute, media, existing)
    if let Some(files) = item
        .get("files")
        .and_then(Value::as_array)
        .filter(|f| !f.is_empty())
    {
        let files: Vec<&str> = files
            .iter()
            .filter_map(Value::as_str)
            .filter(|p| p.starts_with('/'))
            .take(8)
            .collect();
        if !files.is_empty() {
            payload.insert("files".into(), json!(files));
        }
    }
    json!({"kind": "request", "id": s("id"), "type": "question",
           "response_capability": "message", "summary": if ask.is_empty() { s("title") } else { ask },
           "payload": payload, "options": options})
}

/// Close an open item: `answered` with the answer text, or `cancelled` / `expired` with none. An item
/// that is no longer open is left as it is. Written atomically, mode 0600, like `mcp_server.py`.
/// True when the item file reads and is still open.
pub fn is_open(dir: &Path, id: &str) -> bool {
    read(dir, id).is_some_and(|i| i.get("status").and_then(Value::as_str) == Some("open"))
}

pub fn settle(dir: &Path, id: &str, status: &str, answer: Option<&str>, at: &str) -> bool {
    let Some(mut item) = read(dir, id) else {
        return false;
    };
    if item.get("status").and_then(Value::as_str) != Some("open") {
        return false;
    }
    item["status"] = json!(status);
    item["answer"] = answer.map_or(Value::Null, |a| json!(a));
    item["answeredAt"] = json!(at);
    let Ok(text) = serde_json::to_string_pretty(&item) else {
        return false;
    };
    write_atomic(&dir.join(format!("{id}.json")), text.as_bytes()).is_ok()
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        uuid::Uuid::new_v4().simple()
    ));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_checked() {
        assert!(is_item_id("itm-0123456789ab"));
        assert!(!is_item_id("itm-0123456789AB"));
        assert!(!is_item_id("itm-../../etc/pa"));
        assert!(is_thread_id("thr-0123456789ab"));
        assert!(!is_thread_id("T3-thread"));
    }

    #[test]
    fn only_open_engine_items_count() {
        let base = json!({"id": "itm-0123456789ab", "status": "open", "via": "engine",
                          "threadRef": "thr-aaaaaaaaaaaa"});
        assert_eq!(
            engine_item(&base),
            Some(("thr-aaaaaaaaaaaa", "itm-0123456789ab"))
        );
        let mut t3 = base.clone();
        t3["via"] = json!(null);
        assert_eq!(engine_item(&t3), None);
        let mut done = base.clone();
        done["status"] = json!("answered");
        assert_eq!(engine_item(&done), None);
    }

    #[test]
    fn an_item_carries_its_kit() {
        let item = json!({"id": "itm-0123456789ab", "ask": "Paste each email", "each": true,
                          "kit": [{"label": "FromTora", "value": "https://youtube.com/@FromTora/about", "kind": "link"},
                                  {"label": "Tails", "value": "https://youtube.com/@NewYorkTails/about", "kind": "link"}]});
        let ev = request_event(&item);
        assert_eq!(ev["payload"]["kit"][1]["label"], "Tails");
        assert_eq!(ev["payload"]["each"], true);
        let bare = request_event(&json!({"id": "itm-0123456789ab", "ask": "x", "kit": []}));
        assert!(bare["payload"].get("kit").is_none() && bare["payload"].get("each").is_none());
    }

    #[test]
    fn an_item_carries_its_files() {
        let item = json!({"id": "itm-0123456789ab", "ask": "Approve the cover?",
                          "files": ["/tmp/cover.png", "relative.png", 7, "/tmp/clip.mp4"]});
        let ev = request_event(&item);
        assert_eq!(
            ev["payload"]["files"],
            json!(["/tmp/cover.png", "/tmp/clip.mp4"])
        );
        let bare = request_event(&json!({"id": "itm-0123456789ab", "ask": "x", "files": []}));
        assert!(bare["payload"].get("files").is_none());
    }

    #[test]
    fn an_item_becomes_a_message_question() {
        let item = json!({"id": "itm-0123456789ab", "ask": "Pick a colour", "title": "Paint",
                          "agent": "Claude Code", "options": [{"n": 1, "text": "red"}, {"n": 2, "text": "blue"}]});
        let ev = request_event(&item);
        assert_eq!(ev["type"], "question");
        assert_eq!(ev["response_capability"], "message");
        assert_eq!(ev["summary"], "Pick a colour");
        assert_eq!(
            ev["options"],
            json!([{"id": "red", "label": "red"}, {"id": "blue", "label": "blue"}])
        );
        assert_eq!(ev["payload"]["source"], SOURCE);
        assert_eq!(ev["payload"]["itemId"], "itm-0123456789ab");
    }
}
