//! Picker titles from what the person asked.
//!
//! A session file mixes typed prompts with text the agent's tools inject under the same `user` role. This
//! module finds the first typed prompt and cuts it to one short line. The title is only for the local session
//! list: nothing here feeds [`crate::evidence`] or the card.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::sync::LazyLock;

use awaito_card::redact::redact_text;
use regex::Regex;
use serde_json::Value;

/// Characters in a title, before the `…` of a cut one. Leaves room for wide letters in the picker at its smallest window.
const TITLE_CHARS: usize = 60;
/// Longer lines hold images or pasted files. They are skipped rather than loaded.
const MAX_LINE: usize = 4 << 20;
/// How much of a prompt is cleaned to make its title.
const MAX_PROMPT: usize = 4000;

/// Tags that wrap injected text wherever they appear in a message.
const INJECTED_TAGS: &[&str] = &[
    "system-reminder",
    "system_reminder",
    "command-name",
    "command-message",
    "command-args",
    "command-contents",
    "local-command-caveat",
    "local-command-stdout",
    "local-command-stderr",
    "bash-input",
    "bash-stdout",
    "bash-stderr",
    "user-prompt-submit-hook",
    "task-notification",
    "teammate-message",
    "ide_opened_file",
    "ide_selection",
    "pasted_content",
    "environment_context",
    "user_instructions",
    "user_shell_command",
    "turn_aborted",
    "subagent_notification",
];

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([A-Za-z][A-Za-z0-9]*(?:[-_][A-Za-z0-9]+)*)(?:\s[^<>]*)?>").unwrap());
static ARGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<command-args>(.*?)</command-args>").unwrap());
/// Lines that start injected text. Everything from such a line on is dropped.
static INJECTED_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^[ \t]*(?:\w+(?::\w+)? hook (?:additional context|success|feedback|blocking error|error|stopped)\b|Caveat: The messages below were generated|# AGENTS\.md instructions\b|This session is being continued from a previous conversation|\[Request interrupted by user|\[SYSTEM NOTIFICATION|Base directory for this skill:)",
    )
    .unwrap()
});
static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?ms)^[ \t]*```.*?(?:^[ \t]*```[ \t]*$|\z)").unwrap());
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(?:Image|Pasted text) #\d+[^\]\n]*\]").unwrap());
static BARE_COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/[\w:.-]+$").unwrap());
/// The Codex IDE extension puts the typed text under this heading, after the open files.
const CODEX_IDE_REQUEST: &str = "## My request for Codex:";

/// The first prompt a person typed in a Claude Code or Codex session file, as a one-line title with secrets
/// removed. `None` when there is none or the file cannot be read.
pub(crate) fn prompt_title(path: &Path) -> Option<String> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let mut line = Vec::new();
    // Used only when the file has no better source: slash command arguments, and Codex `response_item`
    // copies, which older rollouts have without a `user_message` event.
    let (mut args, mut copy) = (None, None);
    while next_line(&mut reader, &mut line).ok()? {
        let text = String::from_utf8_lossy(&line);
        if !text.contains("\"user\"") && !text.contains("\"user_message\"") && !text.contains("\"UserMessage\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(&text) else { continue };
        match row["type"].as_str() {
            Some("user") if claude_typed(&row) => {
                let blocks = texts(&row["message"]["content"]);
                if let Some(t) = title(&blocks) {
                    return Some(t);
                }
                if args.is_none() {
                    args = blocks.iter().find_map(|b| ARGS.captures(b).and_then(|c| title(&[&c[1]])));
                }
            }
            Some("event_msg") => {
                let p = &row["payload"];
                let found = match p["type"].as_str() {
                    Some("user_message") => title(&texts(&p["message"])),
                    Some("item_completed") if p["item"]["type"] == "UserMessage" => title(&texts(&p["item"]["content"])),
                    _ => None,
                };
                if found.is_some() {
                    return found;
                }
            }
            Some("response_item") if copy.is_none() => {
                let p = &row["payload"];
                if p["type"] == "message" && p["role"] == "user" {
                    copy = title(&texts(&p["content"]));
                }
            }
            _ => {}
        }
    }
    copy.or(args)
}

/// Read one line into `line`, without a line longer than [`MAX_LINE`] ever being held whole: it comes back
/// empty. False at the end of the file.
fn next_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    let mut too_long = false;
    loop {
        line.clear();
        let n = reader.by_ref().take(MAX_LINE as u64).read_until(b'\n', line)?;
        if n < MAX_LINE || line.ends_with(b"\n") {
            if too_long {
                line.clear();
            }
            return Ok(n > 0 || too_long);
        }
        too_long = true;
    }
}

/// A Claude Code `user` row that is not a tool result, a subagent's row, a summary or marked as injected.
fn claude_typed(row: &Value) -> bool {
    let set = |k: &str| row[k].as_bool() == Some(true);
    let from_tool = row["message"]["content"]
        .as_array()
        .is_some_and(|b| b.iter().any(|b| b["type"] == "tool_result"));
    !(set("isMeta") || set("isSidechain") || set("isCompactSummary") || set("isVisibleInTranscriptOnly") || from_tool)
        && row["origin"]["kind"].as_str().is_none_or(|k| k == "human")
}

/// The text of a message: a plain string, or each text block of a list.
fn texts(content: &Value) -> Vec<&str> {
    match content {
        Value::String(s) => vec![s],
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
        _ => Vec::new(),
    }
}

/// One line from the typed part of a message, or `None` when nothing in it was typed.
fn title<S: AsRef<str>>(blocks: &[S]) -> Option<String> {
    let typed: Vec<String> = blocks.iter().map(|b| typed_text(b.as_ref())).collect();
    let text: String = typed.join("\n").chars().take(MAX_PROMPT).collect();
    // Redact before cutting, so a secret cut short is still recognised.
    let line = redact_text(&text).split_whitespace().collect::<Vec<_>>().join(" ");
    let line: String = redact_text(&line)
        .replace("**", "")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '`' | '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'))
        .collect();
    let line = line.trim_start_matches(['#', '-', '*', '>', ' ']).trim();
    if BARE_COMMAND.is_match(line) || !line.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(cut(line, TITLE_CHARS))
}

/// `text` without injected tags, hook output, code fences and attachment placeholders.
fn typed_text(text: &str) -> String {
    let text = text.rsplit_once(CODEX_IDE_REQUEST).map_or(text, |(_, typed)| typed);
    let mut out = String::new();
    let mut rest = text;
    let mut from = 0;
    while let Some(c) = TAG.captures_at(rest, from) {
        let (tag, name) = (c.get(0).unwrap(), &c[1]);
        let close = format!("</{name}");
        let end = rest[tag.end()..].find(&close).map(|i| {
            let i = tag.end() + i;
            rest[i..].find('>').map_or(rest.len(), |j| i + j + 1)
        });
        // Any other tag may be markup the person wrote about, so it goes only when it opens the message.
        let opens = out.trim().is_empty() && rest[..tag.start()].trim().is_empty();
        let wrapper = opens && end.is_some() && (name.contains(['-', '_']) || matches!(name, "INSTRUCTIONS" | "skill"));
        if INJECTED_TAGS.contains(&name) || wrapper {
            out.push_str(&rest[..tag.start()]);
            out.push(' ');
            rest = &rest[end.unwrap_or(rest.len())..];
            from = 0;
        } else {
            from = tag.end();
        }
    }
    out.push_str(rest);
    if let Some(m) = INJECTED_LINE.find(&out) {
        out.truncate(m.start());
    }
    let out = FENCE.replace_all(&out, " ");
    PLACEHOLDER.replace_all(&out, " ").into_owned()
}

/// Cut to `n` characters at the end of a word. A single word longer than that is cut inside.
fn cut(line: &str, n: usize) -> String {
    if line.chars().count() <= n {
        return line.to_string();
    }
    let head: String = line.chars().take(n).collect();
    let whole_word = line[head.len()..].starts_with(' ');
    let end = if whole_word { head.len() } else { head.rfind(' ').filter(|&i| i > head.len() / 2).unwrap_or(head.len()) };
    format!("{}…", head[..end].trim_end_matches([' ', ',', '.', ':', ';']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(rows: &[Value]) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        std::fs::write(&p, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        prompt_title(&p)
    }
    fn user(text: &str) -> Value {
        json!({"type": "user", "message": {"role": "user", "content": text}})
    }

    #[test]
    fn injected_claude_rows_are_skipped() {
        let real = user("Fix the cart total");
        let injected = [
            user("<system-reminder>Read this first</system-reminder>"),
            user("<command-name>/clear</command-name><command-message>clear</command-message><command-args></command-args>"),
            user("<local-command-stdout>ok</local-command-stdout>"),
            user("UserPromptSubmit hook additional context: be brief"),
            user("<pasted_content id=\"a1\">a log line</pasted_content id=\"a1\">"),
            user("```\nstack trace\n```"),
            user("[Request interrupted by user for tool use]"),
            user("<some_new-wrapper a=\"b\">text</some_new-wrapper>"),
            user("[Image #1]"),
            user("/compact"),
            json!({"type": "user", "isMeta": true, "message": {"content": "Skill text"}}),
            json!({"type": "user", "isSidechain": true, "message": {"content": "Subagent task"}}),
            json!({"type": "user", "isCompactSummary": true, "message": {"content": "A summary"}}),
            json!({"type": "user", "origin": {"kind": "task-notification"}, "message": {"content": "Task done"}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "12 passing"}, {"type": "text", "text": "note"}]}}),
        ];
        for row in &injected {
            assert_eq!(of(std::slice::from_ref(row)), None, "{row}");
            assert_eq!(of(&[row.clone(), real.clone()]).as_deref(), Some("Fix the cart total"), "{row}");
        }
    }

    #[test]
    fn typed_text_survives_next_to_injected_text() {
        let t = |s: &str| of(&[user(s)]);
        assert_eq!(t("<system-reminder>x</system-reminder>\nFix it now").as_deref(), Some("Fix it now"));
        assert_eq!(t("Fix it now\nStop hook feedback:\n- run tests").as_deref(), Some("Fix it now"));
        assert_eq!(t("Explain this:\n```\ncode\n```\nthen fix it").as_deref(), Some("Explain this: then fix it"));
        assert_eq!(t("Fix <system-reminder>cut off").as_deref(), Some("Fix"));
        assert_eq!(t("Center the <my-button> in <b>bold</b>").as_deref(), Some("Center the <my-button> in <b>bold</b>"));
        assert_eq!(t("## Fix **issue** #42 in `cart.js`").as_deref(), Some("Fix issue #42 in cart.js"));
    }

    #[test]
    fn slash_command_arguments_are_used_when_nothing_else_was_typed() {
        let cmd = user("<command-name>/ship</command-name><command-args>the cart fix</command-args>");
        assert_eq!(of(std::slice::from_ref(&cmd)).as_deref(), Some("the cart fix"));
        assert_eq!(of(&[cmd, user("Now the docs")]).as_deref(), Some("Now the docs"));
    }

    #[test]
    fn codex_events_win_over_response_items() {
        let item = |t: &str| json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": t}]}});
        let event = |t: &str| json!({"type": "event_msg", "payload": {"type": "user_message", "message": t}});
        let setup = [item("# AGENTS.md instructions for /w\n<INSTRUCTIONS>x</INSTRUCTIONS>"), item("<environment_context>x</environment_context>")];
        assert_eq!(of(&setup), None);
        let with = |r: Value| of(&[setup[0].clone(), setup[1].clone(), r]);
        assert_eq!(with(item("Add a rate limit")).as_deref(), Some("Add a rate limit"));
        assert_eq!(of(&[item("Unknown setup text"), event("Add a rate limit")]).as_deref(), Some("Add a rate limit"));
        let ide = "# Context from my IDE setup:\n## Open tabs:\n- a.rs\n## My request for Codex:\nRename the crate";
        assert_eq!(with(event(ide)).as_deref(), Some("Rename the crate"));
        let done = json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "UserMessage", "content": [{"type": "text", "text": "Sort the notes"}]}}});
        assert_eq!(with(done).as_deref(), Some("Sort the notes"));
    }

    #[test]
    fn long_prompts_are_cut_between_words_and_secrets_removed_first() {
        let t = of(&[user(&"rounding ".repeat(5000))]).unwrap();
        assert!(t.chars().count() <= TITLE_CHARS + 1 && t.ends_with("rounding…"), "{t}");
        assert_eq!(of(&[user(&"é".repeat(500))]).unwrap().chars().count(), TITLE_CHARS + 1);
        let token = format!("ghp_{}", "a".repeat(36));
        let t = of(&[user(&format!("Rotate the deploy key that is in the settings file now, it is {token} today"))]).unwrap();
        assert!(!t.contains("ghp_"), "{t}");
    }

    #[test]
    fn odd_files_have_no_title() {
        assert_eq!(of(&[]), None);
        assert_eq!(prompt_title(Path::new("/no/such/file")), None);
        assert_eq!(of(&[json!([1]), json!({"type": "user"}), json!({"type": "user", "message": "x"})]), None);
        let huge = user(&"a ".repeat(MAX_LINE));
        assert_eq!(of(&[huge, user("Short one")]).as_deref(), Some("Short one"));
    }
}
