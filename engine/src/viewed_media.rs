//! Local file references only. Never copy raw tool input, model output, or media bytes.
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

pub(crate) fn is_read(name: &str) -> bool {
    let tool = name.rsplit("__").next().unwrap_or(name);
    matches!(
        tool.to_ascii_lowercase().replace(['_', '-'], "").as_str(),
        "read"
            | "readfile"
            | "readmediafile"
            | "viewfile"
            | "viewimage"
            | "imageview"
            | "viewvideo"
            | "viewmedia"
            | "viewaudio"
            | "viewpdf"
            | "openimage"
            | "readimage"
            | "readvideo"
            | "readaudio"
            | "readpdf"
            | "lookat"
    )
}

fn media_path(path: &str) -> bool {
    if path.len() > 8192
        || path.chars().any(char::is_control)
        || path.starts_with("//")
        || (!path.starts_with("file:///")
            && path.split('/').next().is_some_and(|s| s.contains(':')))
    {
        return false;
    }
    matches!(
        path.rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "heic"
            | "heif"
            | "bmp"
            | "tif"
            | "tiff"
            | "svg"
            | "ico"
            | "avif"
            | "mov"
            | "mp4"
            | "m4v"
            | "webm"
            | "avi"
            | "mkv"
            | "qt"
            | "ogv"
            | "mpg"
            | "mpeg"
            | "3gp"
            | "mp3"
            | "mp2"
            | "wav"
            | "wave"
            | "m4a"
            | "m4b"
            | "aac"
            | "flac"
            | "ogg"
            | "oga"
            | "opus"
            | "aiff"
            | "aif"
            | "aifc"
            | "caf"
            | "weba"
            | "pdf"
    )
}

pub(crate) fn paths(event: &mut Value, input: &Value, locations: &Value) {
    let mut refs = Vec::new();
    let mut add = |v: &Value| {
        if let Some(p) = v.as_str().filter(|p| media_path(p))
            && refs.len() < 32
            && !refs.iter().any(|v| v == p)
        {
            refs.push(p.to_string());
        }
    };
    for key in [
        "path",
        "file_path",
        "filePath",
        "image_path",
        "imagePath",
        "AbsolutePath",
        "FilePath",
        "Path",
        "uri",
    ] {
        add(&input[key]);
    }
    if let Some(list) = input["paths"].as_array() {
        for p in list {
            add(p);
        }
    }
    if let Some(list) = locations.as_array() {
        for l in list {
            add(&l["path"]);
        }
    }
    if !refs.is_empty() {
        event["mediaPaths"] = json!(refs);
    }
}

// Releases before #040 dropped ImageView entirely. Derive display rows from
// completed items in the linked rollout, without renumbering the thread log.
pub(crate) fn history(events: &[Value]) -> Vec<Value> {
    let mut seen: HashSet<String> = events
        .iter()
        .filter(|e| e["kind"] == "tool")
        .filter_map(|e| e["id"].as_str().map(String::from))
        .collect();
    let mut files = HashSet::new();
    let mut views = Vec::new();
    for e in events
        .iter()
        .filter(|e| e["kind"] == "session" && e["provider"] == "codex")
    {
        let (Some(session), Some(path)) = (e["session"].as_str(), e["session_file"].as_str())
        else {
            continue;
        };
        let p = Path::new(path);
        if !files.insert(path)
            || !p.is_absolute()
            || uuid::Uuid::parse_str(session).is_err()
            || !p.file_name().and_then(|v| v.to_str()).is_some_and(|n| {
                n.starts_with("rollout-") && n.ends_with(&format!("-{session}.jsonl"))
            })
            || !p.symlink_metadata().is_ok_and(|md| md.is_file())
        {
            continue;
        }
        let Ok(file) = File::open(p) else {
            continue;
        };
        collect(BufReader::new(file), session, &mut seen, &mut views);
    }
    views.sort_by_key(|v| v["at"].as_i64());
    views
}

fn collect(
    mut reader: impl BufRead,
    session: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
) {
    let mut buf = Vec::new();
    while out.len() < 4096 {
        buf.clear();
        // Skip large lines (screenshots, command output) without allocating them.
        match reader.by_ref().take(65536).read_until(b'\n', &mut buf) {
            Err(_) | Ok(0) => break,
            Ok(65536) if !buf.ends_with(b"\n") => {
                if reader.skip_until(b'\n').is_err() {
                    break;
                }
                continue;
            }
            _ => {}
        }
        if !std::str::from_utf8(&buf).is_ok_and(|s| s.contains("\"ImageView\"")) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        let ev = &row["payload"];
        let item = &ev["item"];
        if row["type"] != "event_msg"
            || ev["thread_id"] != session
            || ev["type"] != "item_completed"
            || item["type"] != "ImageView"
        {
            continue;
        }
        let (Some(id), Some(path), Some(at)) = (
            item["id"].as_str(),
            item["path"].as_str(),
            ev["completed_at_ms"].as_i64(),
        ) else {
            continue;
        };
        if media_path(path) && seen.insert(id.into()) {
            out.push(json!({"id":id,"path":path,"at":at,"session":session}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_paths_are_local_deduplicated_and_not_clipped_to_the_label() {
        let path = format!("folder/{}.png", "a".repeat(180));
        let mut e = json!({});
        paths(
            &mut e,
            &json!({"file_path":path,"paths":["https://example.org/x.jpg","ignored.txt"]}),
            &json!([{"path":path},{"path":"/tmp/a.mov"}]),
        );
        assert_eq!(e["mediaPaths"], json!([path, "/tmp/a.mov"]));
        assert!(is_read("mcp__example__view_image"));
        assert!(!is_read("write_file"));
        assert!(!is_read("Bash"));
    }

    #[test]
    fn history_recovers_only_completed_missing_views_from_this_session() {
        let line = |id: &str, session: &str, kind: &str| {
            json!({"type":"event_msg","payload":{
                "type":kind,"thread_id":session,"completed_at_ms":42,
                "item":{"type":"ImageView","id":id,"path":"file:///tmp/a.png"}
            }})
            .to_string()
        };
        let found = line("new", "s", "item_completed");
        let data = [
            "x".repeat(90000),
            line("foreign", "other", "item_completed"),
            line("pending", "s", "item_started"),
            line("known", "s", "item_completed"),
            found.clone(),
            found,
        ]
        .join("\n");
        let mut out = vec![];
        collect(
            data.as_bytes(),
            "s",
            &mut HashSet::from(["known".into()]),
            &mut out,
        );
        assert_eq!(
            out,
            [json!({"id":"new","session":"s","at":42,"path":"file:///tmp/a.png"})]
        );
    }
}
