//! Session reader for Claude Code and Codex: which commands ran (with exit codes and times), which files
//! the agent changed, its todo list and its own claims. Port of `cli/awaito_cli/sessions.py`.
//!
//! Honesty rules (product Rules 10 and 11):
//! - An exit code is only ever copied from evidence: a structured field, an "Exit code N" line, Codex's
//!   "Process exited with code N", or (Claude Code only) a finished, non-error Bash result, which Claude
//!   Code reports as an error whenever the exit code is not 0.
//! - Anything else stays `exit_code = None`, status `Unknown`. A command still running, moved to the
//!   background, interrupted or denied is `Unknown`, never `Passed`.
//! - Agent claims are kept apart and are never counted as proof.
//!
//! Files are read line by line; nothing loads a whole transcript into memory.

use crate::jsonl::{Keep, for_each_jsonl};
use crate::models::{AgentClaim, CommandRun, CommandStatus, FileEdit, SessionRecord, TodoItem, status_for_exit};
use crate::paths::{
    AgentFolders, claude_project_dir_candidates, codex_sessions_dir, expand_user, find_repo_root, hook_sessions_dir, is_within,
    mtime, normalize_cwd, strip_file_url,
};
use crate::pyjson::{
    NULL, as_str, get, head_chars, int_or_none, is_false, is_true, non_empty_str, or, or_chain, py_str,
    py_str_or_empty, py_text, tail_chars, truthy,
};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

/// Longest output excerpt kept per command (characters).
pub const EXCERPT_MAX: usize = 400;
/// Newest agent claims kept per session.
pub const CLAIMS_MAX: usize = 25;

/// Claude Code tools whose `command` input is a shell command.
pub const CLAUDE_COMMAND_TOOLS: [&str; 2] = ["Bash", "PowerShell"];
/// Claude Code tools that change a file, with the edit kind each one records.
pub const CLAUDE_EDIT_TOOLS: [(&str, &str); 4] =
    [("Edit", "edit"), ("Write", "write"), ("MultiEdit", "multiedit"), ("NotebookEdit", "notebook")];
/// Codex function names that run a shell command.
pub const CODEX_SHELL_FUNCS: [&str; 6] =
    ["shell", "exec_command", "local_shell", "container.exec", "shell_command", "unified_exec"];

/// The edit kind for a Claude Code edit tool name, None for any other tool.
pub fn claude_edit_kind(tool: &str) -> Option<&'static str> {
    CLAUDE_EDIT_TOOLS.iter().find(|(n, _)| *n == tool).map(|(_, k)| *k)
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("valid session pattern")
}

static EXIT_LINE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^\s*(?:Error:\s*)?Exit code[:\s]+(-?[0-9]+)\b"));
static PROC_EXIT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:Process exited with code|exit(?:ed)? with (?:status|code)|Exit code:)\s*(-?[0-9]+)")
});
static SHA: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9a-fA-F]{40,64}$"));
static DENIED: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)doesn't want to proceed|user (?:rejected|denied|declined)|permission (?:denied|to use)|was blocked|hook.*block")
});
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?:sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abpr]-[A-Za-z0-9-]{10,}",
        r"|AKIA[0-9A-Z]{16}|eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{5,}",
        r#"|(?i:(?:api[_-]?key|token|secret|password|passwd)\s*[=:]\s*)[^\s'"]{6,})"#
    ))
});
static SESSION_UUID: LazyLock<Regex> =
    LazyLock::new(|| re(r"([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})"));
static PATCH_FILE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\*\*\* (Add|Update|Delete) File:\s*(.+?)\s*$"));
static PATCH_MOVE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\*\*\* Move to:\s*(.+?)\s*$"));
static PATCH_OK: LazyLock<Regex> = LazyLock::new(|| re(r"\bSuccess\b|Done!|Updated the following"));
static ABS_PATH: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:/|[A-Za-z]:[\\/]|\\\\)"));
static WIN_CWD: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z]:\\"));
static UNSAFE_ID: LazyLock<Regex> = LazyLock::new(|| re(r"[^A-Za-z0-9_.-]"));

// ---------------------------------------------------------------- small helpers

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for epoch milliseconds given as a JSON value (number, numeric string or
/// bool, as Python's `float()` takes them); None for anything else.
fn iso_from_ms_value(v: &Value) -> Option<String> {
    crate::time::iso_from_ms(value_f64(v)?)
}

/// Same for epoch seconds.
fn iso_from_s_value(v: &Value) -> Option<String> {
    crate::time::iso_from_ms(value_f64(v)? * 1000.0)
}

fn value_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// ISO timestamp to epoch seconds, for ordering; None when it does not parse. Naive times count as UTC.
pub fn ts_value(ts: &str) -> Option<f64> {
    let t = ts.trim();
    if t.is_empty() {
        return None;
    }
    crate::time::parse_iso(t)
}

/// Sort key: unknown or empty times sort first (Python's `float("-inf")`).
pub(crate) fn ts_key(ts: Option<&str>) -> f64 {
    ts.and_then(ts_value).unwrap_or(f64::NEG_INFINITY)
}

fn present(s: &Option<String>) -> bool {
    s.as_deref().is_some_and(|s| !s.is_empty())
}

/// The later of two timestamps; a missing or empty one loses.
pub fn later(a: Option<String>, b: Option<String>) -> Option<String> {
    if !present(&a) {
        return b;
    }
    if !present(&b) {
        return a;
    }
    if ts_key(b.as_deref()) > ts_key(a.as_deref()) { b } else { a }
}

/// The earlier of two timestamps; a missing or empty one loses.
pub fn earlier(a: Option<String>, b: Option<String>) -> Option<String> {
    if !present(&a) {
        return b;
    }
    if !present(&b) {
        return a;
    }
    if ts_key(b.as_deref()) < ts_key(a.as_deref()) { b } else { a }
}

/// A session's time range: [`earlier`] and [`later`] over every line, each time parsed once.
struct Span {
    start: Option<String>,
    start_key: f64,
    end: Option<String>,
    end_key: f64,
}

impl Span {
    fn new() -> Self {
        Span { start: None, start_key: f64::NEG_INFINITY, end: None, end_key: f64::NEG_INFINITY }
    }

    fn add(&mut self, ts: &Option<String>) {
        let key = ts_key(ts.as_deref());
        self.add_start(ts, key);
        if !present(&self.end) || (present(ts) && key > self.end_key) {
            self.end.clone_from(ts);
            self.end_key = key;
        }
    }

    fn add_start(&mut self, ts: &Option<String>, key: f64) {
        if !present(&self.start) || (present(ts) && key < self.start_key) {
            self.start.clone_from(ts);
            self.start_key = key;
        }
    }
}

/// Mask secrets in command output (`[redacted]`, lower case, as the Python reader writes it).
pub fn redact(text: &str) -> String {
    SECRET.replace_all(text, "[redacted]").into_owned()
}

/// Head and tail of an output, secrets masked; long outputs keep the end, where results usually are.
pub fn excerpt(text: &str) -> String {
    excerpt_n(text, EXCERPT_MAX)
}

/// [`excerpt`] with a custom length.
pub fn excerpt_n(text: &str, n: usize) -> String {
    let head = n / 3;
    let tail = n.saturating_sub(head + 5);
    let join = |a: &str, b: &str| format!("{}\n...\n{}", head_chars(a, head).trim_end(), tail_chars(b, tail).trim_start());
    // only the two ends of a long text are shown, so only they need masking
    if let Some((start, end)) = text_ends(text, n) {
        let (start, end) = (masked(start), masked(end));
        let (a, b) = (start.trim(), end.trim());
        let (na, nb) = (a.chars().count(), b.chars().count());
        // masking or trimming can leave an end too short to fill the excerpt: then read the whole text
        if na >= head && nb >= tail && na + nb > n {
            return join(a, b);
        }
    }
    let r = masked(text);
    let t = r.trim();
    if head_chars(t, n).len() < t.len() { join(t, t) } else { t.to_string() }
}

/// `text` with `\n` line ends and its secrets masked.
fn masked(text: &str) -> Cow<'_, str> {
    let text = if text.contains("\r\n") { Cow::Owned(text.replace("\r\n", "\n")) } else { Cow::Borrowed(text) };
    let hidden = match SECRET.replace_all(&text, "[redacted]") {
        Cow::Owned(s) => Some(s),
        Cow::Borrowed(_) => None,
    };
    hidden.map_or(text, Cow::Owned)
}

/// The start and the end of a long text, at least `min` bytes each and not overlapping, cut where they mask
/// the same alone as inside it. None when the text is short or has no such place.
fn text_ends(text: &str, min: usize) -> Option<(&str, &str)> {
    let b = text.as_bytes();
    // A `SECRET` match holds white space only beside its `=` or `:`, or beside more white space. So none
    // reaches across a lone space or newline between two other visible characters.
    let plain = |c: u8| c.is_ascii_graphic() && !matches!(c, b'=' | b':');
    let safe = |i: &usize| matches!(b[*i], b' ' | b'\n') && plain(b[*i - 1]) && plain(b[*i + 1]);
    let min = min.max(2);
    let last = b.len().checked_sub(min)?;
    let start = (min..last).find(safe)?;
    let end = (start..last).rev().find(safe)?;
    Some((&text[..start], &text[end..]))
}

/// Text of a tool_result / message `content`: a string, or a list of text blocks.
fn text_of(content: &Value) -> Cow<'_, str> {
    match content {
        Value::String(s) => Cow::Borrowed(s),
        Value::Array(items) => {
            let mut parts: Vec<&str> = Vec::new();
            for b in items {
                match b {
                    Value::Object(_) => {
                        if let Some(t) = get(b, "text").as_str() {
                            parts.push(t);
                        }
                    }
                    Value::String(s) => parts.push(s),
                    _ => {}
                }
            }
            if let [one] = parts[..] { Cow::Borrowed(one) } else { Cow::Owned(parts.join("\n")) }
        }
        _ => Cow::Borrowed(""),
    }
}

/// Python `str.splitlines()[0]`: the text before the first line boundary.
fn first_line(s: &str) -> &str {
    let end = s
        .char_indices()
        .find(|(_, c)| matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'))
        .map_or(s.len(), |(i, _)| i);
    &s[..end]
}

/// The exit code `pattern` finds in the first `head` characters of `text`, else in its last `tail`.
fn exit_near_ends(pattern: &Regex, text: &str, head: usize, tail: usize) -> Option<i64> {
    let start = head_chars(text, head);
    let found = pattern.captures(start).or_else(|| {
        // the whole text was searched already
        if start.len() == text.len() { None } else { pattern.captures(tail_chars(text, tail)) }
    });
    found.and_then(|c| c[1].parse().ok())
}

fn exit_line(s: &str) -> Option<i64> {
    EXIT_LINE.captures(s).and_then(|c| c[1].parse().ok())
}

// ---------------------------------------------------------------- agent claims

static CLAIM_VERB: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)\b(?:tested|checked|verified|confirmed|validated|ran|re-?ran|fixed|built|compiled|reproduced",
        r"|all\s+\d+\s+(?:tests?|checks?)|no\s+errors)\b",
        r"|(?:\b(?:tests?|checks?|suites?|specs?|builds?|lint|typecheck|type\s+check|ci|it|everything)\b|`[^`]+`)",
        r"[^.;:]{0,60}?\b(?:pass(?:es|ed)?|passing|green|clean|ok|succeed(?:s|ed)?)\b"
    ))
});
static CLAIM_FUTURE: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)\b(?:I'll|I will|I'm going to|let me|let's|next,? I|going to|will (?:run|check|test|verify)|should|",
        r"could|would|need to|needs to|plan to|want to|try to|before I|once I|if (?:you|we|I))\b|\?\s*$",
        r"|^next\b"
    ))
});
static CLAIM_NEGATED: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:\b(?:not|never|unverified|untested|unable|without|cannot)\b|n't\b|\bof\s+\w+\s+passes\b)")
});
static CODE_FENCE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)```.*?```"));
static QUOTED: LazyLock<Regex> = LazyLock::new(|| re("\"[^\"\n]{1,240}\"|\u{201C}[^\u{201D}\n]{1,240}\u{201D}"));
static BACKTICKED: LazyLock<Regex> = LazyLock::new(|| re(r"`[^`\n]+`"));
static LIST_MARKER: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*(?:[-*+]|\d+[.)])\s+"));
static EMPHASIS: LazyLock<Regex> = LazyLock::new(|| re(r"[*_]{1,3}([^*_]+)[*_]{1,3}"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"^#+\s*"));

/// Python `re.split(r"(?<=[.!?])\s+(?=[A-Z0-9`*\"'(])|\n+", text)` without lookaround.
fn split_sentences(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    let mut start = 0usize; // byte offset of the current piece
    let mut i = 0usize; // index into `chars`
    while i < chars.len() {
        let (pos, c) = chars[i];
        // alternative 1: whitespace run after [.!?], followed by a sentence start
        if i > 0 && matches!(chars[i - 1].1, '.' | '!' | '?') && c.is_whitespace() {
            let mut j = i;
            while j < chars.len() && chars[j].1.is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j].1.is_ascii_uppercase() || chars[j].1.is_ascii_digit() || "`*\"'(".contains(chars[j].1)) {
                out.push(&text[start..pos]);
                start = chars[j].0;
                i = j;
                continue;
            }
        }
        // alternative 2: a run of newlines
        if c == '\n' {
            let mut j = i;
            while j < chars.len() && chars[j].1 == '\n' {
                j += 1;
            }
            out.push(&text[start..pos]);
            start = if j < chars.len() { chars[j].0 } else { text.len() };
            i = j;
            continue;
        }
        i += 1;
    }
    out.push(&text[start..]);
    out
}

fn clean_sentence(s: &str) -> String {
    let s = LIST_MARKER.replacen(s, 1, "");
    let s = EMPHASIS.replace_all(&s, "${1}");
    let s = HEADING.replacen(&s, 1, "");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Short sentences where the agent says it tested, checked, verified, ran or fixed something.
///
/// Conservative: skips code blocks, questions, plans ("I'll run...") and anything over 240 characters.
/// The result feeds the separate "Agent says" block and is never counted as proof. Newest `limit` kept;
/// `limit == 0` keeps all.
pub fn extract_claims<'a, I>(texts: I, limit: usize) -> Vec<AgentClaim>
where
    I: IntoIterator<Item = (&'a str, Option<&'a str>)>,
{
    let mut out: Vec<AgentClaim> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (text, ts) in texts {
        if text.trim().is_empty() {
            continue;
        }
        let body = CODE_FENCE.replace_all(text, " ").replace(['\u{2019}', '\u{2018}'], "'");
        for raw in split_sentences(&body) {
            let s = clean_sentence(raw);
            let n = s.chars().count();
            if !(8..=240).contains(&n) || s.starts_with('|') || s.starts_with('>') {
                continue;
            }
            // a heading (`**What I ran**`, `## Checks`, `Tests run:`) labels a section; it claims nothing
            let r = raw.trim();
            let bold_line = r.len() > 4 && r.starts_with("**") && r.trim_end_matches(':').ends_with("**");
            if bold_line || r.starts_with('#') || s.ends_with(':') {
                continue;
            }
            // words inside quotes are someone else's text (a quoted reason, a heading, an example), not a claim:
            // `"ran 12:58, code changed 13:06": correct` claims nothing; a command in backticks keeps its place
            let probe = QUOTED.replace_all(&s, "\"\"");
            let probe = BACKTICKED.replace_all(&probe, "`x`");
            if !CLAIM_VERB.is_match(&probe) || CLAIM_FUTURE.is_match(&probe) || CLAIM_NEGATED.is_match(&probe) {
                continue;
            }
            if !seen.insert(s.to_lowercase()) {
                continue;
            }
            out.push(AgentClaim { text: redact(&s), timestamp: ts.map(String::from) });
        }
    }
    if limit > 0 && out.len() > limit {
        out.drain(..out.len() - limit);
    }
    out
}

/// Marks where a new user turn starts in the collected agent texts.
const TURN_MARK: &str = "\u{0}turn";

/// What the agent wrote, with its time, and a [`TURN_MARK`] at each user turn.
#[derive(Default)]
struct AgentTexts(Vec<(Rc<str>, Option<String>)>);

impl AgentTexts {
    /// Codex logs each message as two rows in a row, so a repeat shares the text before it.
    fn push(&mut self, text: &str, ts: Option<String>) {
        let text = match self.0.last() {
            Some((last, _)) if **last == *text => Rc::clone(last),
            _ => Rc::from(text),
        };
        self.0.push((text, ts));
    }
}

/// Claims from the latest user turn that made any, so the card does not mix what the agent said about
/// older work with the current turn.
fn claims_of(texts: &AgentTexts) -> Vec<AgentClaim> {
    for turn in texts.0.rsplit(|(t, _)| **t == *TURN_MARK) {
        // the turn's final message is the agent's summary; progress notes before it only count when it
        // claims nothing
        if let Some((t, ts)) = turn.iter().rev().find(|(t, _)| !t.trim().is_empty()) {
            let last = extract_claims([(&**t, ts.as_deref())], CLAIMS_MAX);
            if !last.is_empty() {
                return last;
            }
        }
        let claims = extract_claims(turn.iter().map(|(t, ts)| (&**t, ts.as_deref())), CLAIMS_MAX);
        if !claims.is_empty() {
            return claims;
        }
    }
    Vec::new()
}

/// A user message typed by a person (not a tool result, not injected meta text).
fn is_user_prompt(e: &Value, blocks: Option<&Vec<Value>>, content: &Value) -> bool {
    if is_true(get(e, "isMeta")) {
        return false;
    }
    if content.is_string() {
        return true;
    }
    let blocks = blocks.map(Vec::as_slice).unwrap_or(&[]);
    blocks.iter().any(|b| get(b, "type").as_str() == Some("text"))
        && !blocks.iter().any(|b| get(b, "type").as_str() == Some("tool_result"))
}

// ---------------------------------------------------------------- Claude Code

/// What [`parse_claude_session`] reads of a transcript line. A field it starts to use goes here too.
const CLAUDE_LINE: Keep = Keep::Fields(&[
    ("timestamp", Keep::All),
    ("type", Keep::All),
    ("sessionId", Keep::All),
    ("cwd", Keep::All),
    ("gitBranch", Keep::All),
    ("isMeta", Keep::All),
    ("isSidechain", Keep::All),
    ("message", Keep::Fields(&[("content", CLAUDE_BLOCK)])),
    (
        "toolUseResult",
        Keep::Fields(&[
            ("type", Keep::All),
            ("stdout", Keep::All),
            ("stderr", Keep::All),
            ("exitCode", Keep::All),
            ("exit_code", Keep::All),
            ("returnCode", Keep::All),
            ("return_code", Keep::All),
            ("backgroundTaskId", Keep::All),
            ("interrupted", Keep::All),
            ("returnCodeInterpretation", Keep::All),
        ]),
    ),
]);
const CLAUDE_BLOCK: Keep = Keep::Fields(&[
    ("type", Keep::All),
    ("id", Keep::All),
    ("name", Keep::All),
    ("text", Keep::All),
    ("tool_use_id", Keep::All),
    ("is_error", Keep::All),
    ("content", CONTENT_TEXT),
    (
        "input",
        Keep::Fields(&[
            ("command", Keep::All),
            ("file_path", Keep::All),
            ("notebook_path", Keep::All),
            ("path", Keep::All),
            ("todos", Keep::Fields(&[("content", Keep::All), ("text", Keep::All), ("status", Keep::All)])),
        ]),
    ),
]);
/// What [`text_of`] reads.
const CONTENT_TEXT: Keep = Keep::Fields(&[("text", Keep::All)]);

/// (exit_code, status, note) for one Claude Code Bash tool_result.
fn claude_exit(block: &Value, tur: &Value, text: &str) -> (Option<i64>, CommandStatus, String) {
    if tur.is_object() {
        for k in ["exitCode", "exit_code", "returnCode", "return_code"] {
            if let Some(code) = int_or_none(get(tur, k)) {
                return (Some(code), status_for_exit(Some(code)), String::new());
            }
        }
        if truthy(get(tur, "backgroundTaskId")) {
            return (None, CommandStatus::Unknown, "moved to background; result not in transcript".into());
        }
        if is_true(get(tur, "interrupted")) {
            return (None, CommandStatus::Unknown, "interrupted".into());
        }
        if let Some(interp) = non_empty_str(get(tur, "returnCodeInterpretation")) {
            // Claude Code saw a non-zero exit it does not treat as an error (e.g. grep with no match).
            return (None, CommandStatus::Unknown, interp.to_string());
        }
    }
    let first = if text.trim().is_empty() { "" } else { first_line(text.trim_start()) };
    if let Some(code) = exit_line(first) {
        return (Some(code), status_for_exit(Some(code)), String::new());
    }
    if let Some(s) = tur.as_str()
        && let Some(code) = exit_line(s) {
            return (Some(code), status_for_exit(Some(code)), String::new());
        }
    let is_error = get(block, "is_error");
    if is_true(is_error) {
        if DENIED.is_match(head_chars(text, 300)) {
            return (None, CommandStatus::Unknown, "not run (denied or blocked)".into());
        }
        return (None, CommandStatus::Failed, "tool error without exit code".into());
    }
    if is_false(is_error) || (is_error.is_null() && tur.is_object()) {
        if text.starts_with("Command running in background") || head_chars(text, 200).contains("<tool_use_error>") {
            return (None, CommandStatus::Unknown, "no result".into());
        }
        let finished = tur.is_object() && is_false(get(tur, "interrupted")) && tur.get("stdout").is_some();
        if is_false(is_error) && (!text.trim().is_empty() || finished) {
            // Claude Code marks a Bash result as an error whenever the exit code is not 0.
            return (Some(0), CommandStatus::Passed, String::new());
        }
    }
    (None, CommandStatus::Unknown, "no exit code in transcript".into())
}

fn claude_output<'a>(tur: &'a Value, text: &'a str) -> Cow<'a, str> {
    if tur.is_object() && (tur.get("stdout").is_some() || tur.get("stderr").is_some()) {
        let out = py_text(get(tur, "stdout"));
        let err = py_text(get(tur, "stderr"));
        let both = if err.is_empty() { out } else { Cow::Owned(format!("{out}\n{err}")) };
        if !both.trim().is_empty() {
            return both;
        }
    }
    Cow::Borrowed(text)
}

fn str_ts(e: &Value, key: &str) -> Option<String> {
    as_str(get(e, key)).map(String::from)
}

fn file_stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `file_path or notebook_path or path`, when that is a string.
fn edit_path(inp: &Value) -> Option<String> {
    as_str(or_chain(&[get(inp, "file_path"), get(inp, "notebook_path"), get(inp, "path")])).map(String::from)
}

struct ToolCall {
    name: Value,
    input: Value,
    ts: Option<String>,
    /// The shell's folder when the call ran (Claude Code keeps a `cd` across calls).
    cwd: Option<String>,
}

/// `cmd` as run from `at`: prefixed with `cd <at> &&` when that is not the session's own folder, so a check
/// run in a subfolder or another checkout is told apart from one run at the session's root.
fn in_dir(cmd: &str, at: Option<&str>, session: Option<&str>) -> String {
    match (at.map(strip_file_url), session) {
        (Some(a), Some(s)) if !a.is_empty() && a.trim_end_matches('/') != s.trim_end_matches('/') => {
            format!("cd {} && {cmd}", shell_quote(&a))
        }
        _ => cmd.to_string(),
    }
}

/// What the session needs of a tool result, so its output is not held until the end of the file.
struct ToolResult {
    exit_code: Option<i64>,
    status: CommandStatus,
    note: String,
    excerpt: String,
    is_error: bool,
    /// `create` or `update` for a file the tool wrote.
    kind: Option<&'static str>,
    ts: Option<String>,
}

impl ToolResult {
    fn read(block: &Value, tur: &Value, ts: Option<String>) -> Self {
        let text = text_of(get(block, "content"));
        let (exit_code, status, note) = claude_exit(block, tur, &text);
        ToolResult {
            exit_code,
            status,
            note,
            excerpt: excerpt(&claude_output(tur, &text)),
            is_error: is_true(get(block, "is_error")),
            kind: match get(tur, "type").as_str() {
                Some("create") => Some("create"),
                Some("update") => Some("update"),
                _ => None,
            },
            ts,
        }
    }
}

/// Parse a Claude Code transcript (`<config>/projects/<slug>/<session>.jsonl`). Errors only when the file
/// cannot be opened; bad lines are skipped.
pub fn parse_claude_session(path: impl AsRef<Path>) -> io::Result<SessionRecord> {
    let path = path.as_ref();
    let stem = file_stem(path);
    let mut rec = SessionRecord::new("claude", stem.clone(), path.to_string_lossy());
    let mut pending: HashMap<String, ToolCall> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut results: HashMap<String, ToolResult> = HashMap::new();
    let mut texts = AgentTexts::default();
    let mut todos: Option<Vec<TodoItem>> = None;
    let mut side_order: Vec<String> = Vec::new();
    let mut side_edits: HashMap<String, ToolCall> = HashMap::new();
    // whether each subagent tool failed, and when it ended
    let mut side_results: HashMap<String, (bool, Option<String>)> = HashMap::new();
    let mut span = Span::new();
    let mut count: u64 = 0;
    for_each_jsonl(path, CLAUDE_LINE, |e| {
        count += 1;
        let ts = str_ts(&e, "timestamp");
        let typ = get(&e, "type").as_str().unwrap_or("");
        if present(&ts) && matches!(typ, "user" | "assistant" | "system" | "attachment") {
            span.add(&ts);
        }
        if let Some(sid) = non_empty_str(get(&e, "sessionId"))
            && rec.session_id == stem {
                rec.session_id = sid.to_string();
            }
        if let Some(cwd) = non_empty_str(get(&e, "cwd"))
            && rec.cwd.is_none() {
                rec.cwd = Some(cwd.to_string());
            }
        if let Some(b) = non_empty_str(get(&e, "gitBranch")) {
            rec.branch = Some(b.to_string());
        }
        let msg = get(&e, "message");
        let content = if msg.is_object() { get(msg, "content") } else { &NULL };
        let blocks = content.as_array();
        if is_true(get(&e, "isSidechain")) {
            // Subagent turns: their commands and claims are not this session's evidence, but a file the
            // subagent edited still changes the code under any check that ran before it.
            if typ == "assistant" {
                for b in blocks.into_iter().flatten() {
                    let name = get(b, "name").as_str().unwrap_or("");
                    if get(b, "type").as_str() == Some("tool_use") && claude_edit_kind(name).is_some()
                        && let Some(id) = get(b, "id").as_str() {
                            if !side_edits.contains_key(id) {
                                side_order.push(id.to_string());
                            }
                            let input = or(get(b, "input"), &Value::Null).clone();
                            side_edits.insert(id.to_string(), ToolCall { name: get(b, "name").clone(), input, ts: ts.clone(), cwd: None });
                        }
                }
            } else if typ == "user" {
                for b in blocks.into_iter().flatten() {
                    if get(b, "type").as_str() == Some("tool_result")
                        && let Some(id) = get(b, "tool_use_id").as_str() {
                            side_results.insert(id.to_string(), (is_true(get(b, "is_error")), ts.clone()));
                        }
                }
            }
            return true;
        }
        if typ == "assistant" {
            for b in blocks.into_iter().flatten() {
                if !b.is_object() {
                    continue;
                }
                let btype = get(b, "type").as_str();
                if btype == Some("tool_use") {
                    if let Some(id) = get(b, "id").as_str() {
                        let input = or(get(b, "input"), &Value::Null).clone();
                        pending.insert(id.to_string(), ToolCall { name: get(b, "name").clone(), input, ts: ts.clone(), cwd: non_empty_str(get(&e, "cwd")).map(String::from) });
                        order.push(id.to_string());
                    }
                } else if btype == Some("text")
                    && let Some(t) = get(b, "text").as_str() {
                        texts.push(t, ts.clone());
                    }
            }
        } else if typ == "user" {
            if is_user_prompt(&e, blocks, content) {
                texts.push(TURN_MARK, ts.clone());
            }
            for b in blocks.into_iter().flatten() {
                if get(b, "type").as_str() == Some("tool_result")
                    && let Some(id) = get(b, "tool_use_id").as_str() {
                        results.insert(id.to_string(), ToolResult::read(b, get(&e, "toolUseResult"), ts.clone()));
                    }
            }
        }
        true
    })?;
    (rec.started_at, rec.updated_at) = (span.start, span.end);
    rec.raw_event_count = count;

    for tid in &order {
        let call = &pending[tid];
        let inp = if call.input.is_object() { &call.input } else { &NULL };
        let t0 = call.ts.clone();
        let res = results.get(tid);
        let name = call.name.as_str().unwrap_or("");
        if CLAUDE_COMMAND_TOOLS.contains(&name) {
            let Some(cmd) = get(inp, "command").as_str() else { continue };
            let cmd = in_dir(cmd, call.cwd.as_deref(), rec.cwd.as_deref());
            let cmd = cmd.as_str();
            let Some(res) = res else {
                rec.commands.push(CommandRun {
                    command: cmd.to_string(),
                    exit_code: None,
                    status: CommandStatus::Unknown,
                    started_at: t0,
                    ended_at: None,
                    output_excerpt: String::new(),
                    source: "claude:transcript".into(),
                    tool_id: Some(tid.clone()),
                    head: None,
                });
                continue;
            };
            let (note, mut out) = (&res.note, res.excerpt.clone());
            if !note.is_empty() && res.status != CommandStatus::Passed {
                out = if out.is_empty() { format!("[{note}]") } else { format!("[{note}] {out}") };
            }
            rec.commands.push(CommandRun {
                command: cmd.to_string(),
                exit_code: res.exit_code,
                status: res.status,
                started_at: t0,
                ended_at: res.ts.clone(),
                output_excerpt: out,
                source: "claude:transcript".into(),
                tool_id: Some(tid.clone()),
                head: None,
            });
        } else if let Some(kind) = claude_edit_kind(name) {
            let Some(p) = edit_path(inp) else { continue };
            if res.is_some_and(|r| r.is_error) {
                continue; // edit failed: file unchanged
            }
            let kind = res.and_then(|r| r.kind).unwrap_or(kind).to_string();
            let when = match res {
                Some(r) if present(&r.ts) => r.ts.clone(),
                _ => t0,
            };
            rec.edits.push(FileEdit { path: p, kind, timestamp: when, source: "claude:transcript".into() });
        } else if name == "TodoWrite"
            && let Some(items) = get(inp, "todos").as_array() {
                todos = Some(
                    items
                        .iter()
                        .filter(|t| t.is_object())
                        .map(|t| TodoItem {
                            text: py_str_or_empty(or(get(t, "content"), get(t, "text"))),
                            status: py_str_or_empty(get(t, "status")),
                        })
                        .collect(),
                );
            }
    }
    for tid in &side_order {
        let call = &side_edits[tid];
        let inp = if call.input.is_object() { &call.input } else { &NULL };
        let Some(p) = edit_path(inp) else { continue };
        let res = side_results.get(tid);
        if res.is_some_and(|(failed, _)| *failed) {
            continue; // edit failed: file unchanged
        }
        let when = match res {
            Some((_, ts)) if present(ts) => ts.clone(),
            _ => call.ts.clone(),
        };
        let kind = claude_edit_kind(call.name.as_str().unwrap_or("")).unwrap_or("edit");
        rec.edits.push(FileEdit { path: p, kind: kind.into(), timestamp: when, source: "claude:sidechain".into() });
    }
    rec.todos = todos.unwrap_or_default();
    rec.claims = claims_of(&texts);
    finish(&mut rec);
    Ok(rec)
}

/// Sort edits by time (stable; unknown times first) and set `last_edit_at`.
fn finish(rec: &mut SessionRecord) {
    rec.edits.sort_by(|a, b| ts_key(a.timestamp.as_deref()).total_cmp(&ts_key(b.timestamp.as_deref())));
    let mut last: Option<String> = None;
    for ed in &rec.edits {
        last = later(last, ed.timestamp.clone());
    }
    rec.last_edit_at = last;
}

// ---------------------------------------------------------------- Codex

/// What [`parse_codex_session`] reads of a rollout line. A field it starts to use goes here too. One list
/// serves the line and its `payload`, because very old rollouts put the payload's fields at the top level.
static CODEX_LINE: [(&str, Keep); 29] = [
    ("payload", Keep::Fields(&CODEX_LINE)),
    ("timestamp", Keep::All),
    ("type", Keep::All),
    ("id", Keep::All),
    // session_meta, turn_context
    ("session_id", Keep::All),
    ("cwd", Keep::All),
    ("git", Keep::Fields(&[("branch", Keep::All)])),
    // response_item
    ("role", Keep::All),
    ("content", CONTENT_TEXT),
    ("name", Keep::All),
    ("call_id", Keep::All),
    ("arguments", Keep::All),
    ("action", Keep::All),
    ("input", Keep::All),
    ("output", Keep::All),
    // event_msg
    ("item", CODEX_ITEM),
    ("started_at_ms", Keep::All),
    ("completed_at_ms", Keep::All),
    ("completed_at", Keep::All),
    ("command", Keep::All),
    ("exit_code", Keep::All),
    ("aggregated_output", Keep::All),
    ("formatted_output", Keep::All),
    ("stdout", Keep::All),
    ("stderr", Keep::All),
    ("changes", CODEX_CHANGES),
    ("success", Keep::All),
    ("message", Keep::All),
    ("last_agent_message", Keep::All),
];
const CODEX_ITEM: Keep = Keep::Fields(&[
    ("type", Keep::All),
    ("id", Keep::All),
    ("status", Keep::All),
    ("exit_code", Keep::All),
    ("cwd", Keep::All),
    ("command", Keep::All),
    ("aggregated_output", Keep::All),
    ("changes", CODEX_CHANGES),
    ("content", CONTENT_TEXT),
]);
/// Each changed path with its `type`, and the names of its other keys: [`change_kinds`] reads the first.
const CODEX_CHANGES: Keep = Keep::Every(&Keep::Every(&Keep::Nothing, &[("type", Keep::All)]), &[]);

/// (path, kind) for each file in an apply_patch body; kind is add, update, delete or move.
pub fn patch_files(patch: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if !patch.contains("*** ") {
        return out;
    }
    for c in PATCH_FILE.captures_iter(patch) {
        out.push((c[2].to_string(), c[1].to_lowercase()));
    }
    for c in PATCH_MOVE.captures_iter(patch) {
        out.push((c[1].to_string(), "move".to_string()));
    }
    out
}

fn patch_files_value(v: &Value) -> Vec<(String, String)> {
    v.as_str().map(patch_files).unwrap_or_default()
}

fn abs_in(p: &str, cwd: Option<&str>) -> String {
    let p = strip_file_url(p);
    let Some(cwd) = cwd.filter(|c| !c.is_empty()) else { return p };
    if ABS_PATH.is_match(&p) {
        return p;
    }
    let sep = if WIN_CWD.is_match(cwd) { "\\" } else { "/" };
    format!("{}{sep}{p}", cwd.trim_end_matches(['/', '\\']))
}

/// `["/bin/zsh", "-lc", "npm test"]` -> `npm test`; a string stays as it is.
fn codex_command_text(cmd: &Value) -> String {
    match cmd {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let strs: Option<Vec<&str>> = items.iter().map(|x| x.as_str()).collect();
            let Some(strs) = strs else { return String::new() };
            let n = strs.len();
            if n >= 3 && matches!(strs[n - 2], "-lc" | "-c" | "/c" | "-Command" | "-command") {
                return strs[n - 1].to_string();
            }
            strs.join(" ")
        }
        _ => String::new(),
    }
}

/// (exit_code, text) from a Codex function_call_output / custom_tool_call_output payload.
pub fn codex_output_exit(output: &Value) -> (Option<i64>, String) {
    let (code, text) = output_exit(output);
    (code, text.into_owned())
}

/// [`codex_output_exit`] without a copy of the text where it can borrow it.
fn output_exit(output: &Value) -> (Option<i64>, Cow<'_, str>) {
    if output.is_object() {
        let text = py_text(or(get(output, "output"), get(output, "content")));
        let meta = get(output, "metadata");
        let mut code = if meta.is_object() { int_or_none(get(meta, "exit_code")) } else { None };
        if code.is_none() {
            code = int_or_none(get(output, "exit_code"));
        }
        return (code, text);
    }
    let text = match output {
        Value::Array(_) => text_of(output),
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{')
                && let Ok(obj @ Value::Object(_)) = serde_json::from_str::<Value>(t) {
                    let (code, text) = codex_output_exit(&obj);
                    return (code, Cow::Owned(text));
                }
            Cow::Borrowed(s.as_str())
        }
        _ => Cow::Borrowed(""),
    };
    (exit_near_ends(&PROC_EXIT, &text, 4000, 2000), text)
}

/// A Codex `exec` script: the commands it ran (run keys), the shell session it polled with `write_stdin`,
/// and the files its literal `apply_patch` calls change.
#[derive(Default)]
struct ExecScript {
    keys: Vec<String>,
    /// one `exec_command` and nothing else that prints a tool result, so the printed result is its own
    alone: bool,
    stdin: Option<i64>,
    patches: Vec<(String, String)>,
}

fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_alphanumeric() || "/._-~+@:,".contains(c)) { s.to_string() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

#[derive(Default)]
struct CodexCall {
    patch: bool,
    files: Vec<(String, String)>,
    has_cmd: bool,
}

#[allow(clippy::too_many_arguments)]
fn new_run(
    command: String,
    exit_code: Option<i64>,
    status: CommandStatus,
    started_at: Option<String>,
    ended_at: Option<String>,
    output_excerpt: String,
    source: &str,
    tool_id: Option<String>,
) -> CommandRun {
    CommandRun { command, exit_code, status, started_at, ended_at, output_excerpt, source: source.into(), tool_id, head: None }
}

/// Codex commands in first-seen order, and where each call id's command is.
#[derive(Default)]
struct CodexCmds {
    runs: Vec<CommandRun>,
    index: HashMap<String, usize>,
}

impl CodexCmds {
    fn get(&self, key: &str) -> Option<&CommandRun> {
        self.index.get(key).map(|&at| &self.runs[at])
    }

    fn put(&mut self, key: String, run: CommandRun, prefer: bool) {
        let Some(&at) = self.index.get(&key) else {
            self.index.insert(key, self.runs.len());
            self.runs.push(run);
            return;
        };
        let old = &mut self.runs[at];
        // merge: keep any seen exit code and the widest time range
        if run.exit_code.is_some() && (old.exit_code.is_none() || prefer) {
            old.exit_code = run.exit_code;
            old.status = run.status;
        } else if old.status == CommandStatus::Unknown && run.status != CommandStatus::Unknown {
            old.status = run.status;
        }
        old.started_at = earlier(old.started_at.take(), run.started_at);
        old.ended_at = later(old.ended_at.take(), run.ended_at);
        if !run.output_excerpt.is_empty() && (prefer || old.output_excerpt.is_empty()) {
            old.output_excerpt = run.output_excerpt;
        }
        if prefer {
            old.source = run.source;
        }
        if !run.command.is_empty() && (prefer || old.command.is_empty()) {
            old.command = run.command;
        }
    }
}

/// `{"path": {"add": ...}}` -> `[(path, "add")]`: the kind is a change's first key, else "update".
fn change_kinds(ch: &serde_json::Map<String, Value>) -> Vec<(String, String)> {
    ch.iter()
        .map(|(p, d)| {
            let kind = d.as_object().and_then(|m| m.keys().next().cloned()).unwrap_or_else(|| "update".into());
            (p.clone(), kind)
        })
        .collect()
}

/// Parse a Codex rollout (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`), modern and older shapes:
///
/// - modern: `event_msg` `item_completed` with CommandExecution / FileChange / AgentMessage items
/// - older: `event_msg` `exec_command_begin`/`exec_command_end`, `patch_apply_begin`/`patch_apply_end`,
///   `agent_message`; `response_item` `function_call` (shell, exec_command) with `function_call_output`;
///   `custom_tool_call` `apply_patch`
/// - both: `response_item` assistant `message`, `event_msg` `task_complete` `last_agent_message`
///
/// Errors only when the file cannot be opened; bad lines are skipped.
pub fn parse_codex_session(path: impl AsRef<Path>) -> io::Result<SessionRecord> {
    let path = path.as_ref();
    let name = file_name(path);
    let sid = SESSION_UUID.captures(&name).map(|c| c[1].to_string()).unwrap_or_else(|| file_stem(path));
    let mut rec = SessionRecord::new("codex", sid, path.to_string_lossy());
    let mut cmds = CodexCmds::default();
    let mut calls: HashMap<String, CodexCall> = HashMap::new();
    let mut patch_changes: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut edits: Vec<FileEdit> = Vec::new();
    let mut edit_keys: HashSet<(String, Option<String>)> = HashSet::new();
    let mut texts = AgentTexts::default();
    let mut span = Span::new();
    let mut count: u64 = 0;
    let mut anon: u64 = 0;
    let mut scripts: HashMap<String, ExecScript> = HashMap::new();
    // what `exec` scripts ran, used only when the rollout logs no CommandExecution / FileChange items
    let mut script_cmds = CodexCmds::default();
    let mut script_edits: Vec<(String, String, Option<String>)> = Vec::new();
    // shell sessions still running after their `exec_command` returned: session id -> run key
    let mut live: HashMap<i64, String> = HashMap::new();

    let mut add_edit = |cwd: Option<&str>, p: &str, kind: &str, ts: Option<String>, source: &str| {
        let full = abs_in(p, cwd);
        if !edit_keys.insert((full.clone(), ts.clone())) {
            return;
        }
        edits.push(FileEdit { path: full, kind: kind.into(), timestamp: ts, source: source.into() });
    };

    for_each_jsonl(path, Keep::Fields(&CODEX_LINE), |e| {
        count += 1;
        let ts = str_ts(&e, "timestamp");
        let typ_v = get(&e, "type");
        // Non-string types match nothing, like Python's `5 in ("message", ...)`.
        let mut typ: Option<&str> = match typ_v {
            Value::Null => None,
            Value::String(s) => Some(s.as_str()),
            _ => Some("\u{0}"),
        };
        let mut pl: Option<&Value> = Some(get(&e, "payload")).filter(|p| p.is_object());
        if pl.is_none() && matches!(typ, None | Some("message" | "function_call" | "function_call_output" | "reasoning"))
        {
            // very old rollouts: items at top level
            pl = Some(&e);
            typ = if truthy(typ_v) { Some("response_item") } else { None };
        }
        let Some(pl) = pl else { return true };
        let typ = typ.unwrap_or("");
        if present(&ts) && matches!(typ, "response_item" | "event_msg" | "turn_context" | "session_meta") {
            span.add(&ts);
        }
        let sub = get(pl, "type").as_str().unwrap_or("\u{0}");
        match typ {
            "session_meta" => {
                if let Some(sid) = non_empty_str(or(get(pl, "id"), get(pl, "session_id"))) {
                    rec.session_id = sid.to_string();
                }
                if let Some(cwd) = non_empty_str(get(pl, "cwd")) {
                    rec.cwd = Some(strip_file_url(cwd));
                }
                let git = get(pl, "git");
                if let Some(b) = get(git, "branch").as_str() {
                    rec.branch = Some(b.to_string());
                }
                if let Some(t) = get(pl, "timestamp").as_str() {
                    span.add_start(&Some(t.to_string()), ts_key(Some(t)));
                }
                return true;
            }
            "turn_context" => {
                if rec.cwd.is_none()
                    && let Some(cwd) = get(pl, "cwd").as_str() {
                        rec.cwd = Some(strip_file_url(cwd));
                    }
                return true;
            }
            "event_msg" => {
                codex_event(&mut rec, &mut cmds, &mut calls, &mut patch_changes, &mut texts, &mut add_edit, pl, sub, &ts, count);
                return true;
            }
            "response_item" => {}
            _ => return true,
        }
        if sub == "message" && get(pl, "role").as_str() == Some("user") {
            texts.push(TURN_MARK, ts.clone());
        } else if sub == "message" && get(pl, "role").as_str() == Some("assistant") {
            texts.push(&text_of(get(pl, "content")), ts.clone());
        } else if sub == "function_call" || sub == "local_shell_call" {
            let fallback = Value::String(if sub == "local_shell_call" { "local_shell".into() } else { String::new() });
            let name_v = or(get(pl, "name"), &fallback);
            let name = name_v.as_str().unwrap_or("\u{0}");
            let cid_v = or(get(pl, "call_id"), get(pl, "id"));
            let mut args: Value = get(pl, "arguments").clone();
            if let Value::String(s) = &args {
                args = serde_json::from_str::<Value>(s)
                    .unwrap_or_else(|_| serde_json::json!({ "cmd": s }));
            }
            if sub == "local_shell_call" && get(pl, "action").is_object() {
                args = get(pl, "action").clone();
            }
            if !args.is_object() {
                args = Value::Object(serde_json::Map::new());
            }
            if CODEX_SHELL_FUNCS.contains(&name) {
                let text = codex_command_text(or(get(&args, "command"), get(&args, "cmd")));
                if text.is_empty() {
                    return true;
                }
                let cid = match cid_v.as_str() {
                    Some(c) => c.to_string(),
                    None => {
                        anon += 1;
                        format!("anon-call-{anon}")
                    }
                };
                let call = if text.contains("*** Begin Patch") {
                    CodexCall { patch: true, files: patch_files(&text), has_cmd: true }
                } else {
                    CodexCall::default()
                };
                calls.insert(cid.clone(), call);
                let run = new_run(text, None, CommandStatus::Unknown, ts.clone(), None, String::new(), "codex:function_call", Some(cid.clone()));
                cmds.put(cid, run, false);
            } else if name == "apply_patch" {
                let body = or_chain(&[get(&args, "input"), get(&args, "patch")]);
                if let Some(cid) = cid_v.as_str() {
                    calls.insert(cid.to_string(), CodexCall { patch: true, files: patch_files_value(body), has_cmd: false });
                }
            }
        } else if sub == "custom_tool_call" && get(pl, "name").as_str() == Some("exec") {
            let Some(cid) = get(pl, "call_id").as_str() else { return true };
            let src = py_str_or_empty(get(pl, "input"));
            let execs = crate::codex_exec::calls(&src, "exec_command");
            let stdin = crate::codex_exec::calls(&src, "write_stdin");
            let mut sc = ExecScript { alone: execs.len() == 1 && stdin.is_empty(), ..Default::default() };
            for (n, c) in execs.iter().enumerate() {
                // a command or folder computed at run time is unknown: leave it out rather than guess
                let Some(cmd) = c.str("cmd").filter(|t| !t.trim().is_empty()) else { continue };
                if c.dynamic("workdir") {
                    continue;
                }
                let text = match c.str("workdir").filter(|w| !w.is_empty()) {
                    Some(w) => format!("cd {} && {cmd}", shell_quote(w)),
                    None => cmd.to_string(),
                };
                let key = if execs.len() == 1 { cid.to_string() } else { format!("{cid}#{n}") };
                script_cmds.put(key.clone(), new_run(text, None, CommandStatus::Unknown, ts.clone(), None, String::new(), "codex:exec", Some(key.clone())), false);
                sc.keys.push(key);
            }
            if execs.is_empty() && stdin.len() == 1 {
                sc.stdin = stdin[0].int("session_id");
            }
            for p in crate::codex_exec::calls(&src, "apply_patch") {
                let body = match (&p.positional, p.str("input"), p.str("patch")) {
                    (Some(crate::codex_exec::JsVal::Str(b)), _, _) => b.clone(),
                    (_, Some(b), _) | (_, _, Some(b)) => b.to_string(),
                    _ => continue,
                };
                sc.patches.extend(patch_files(&body));
            }
            scripts.insert(cid.to_string(), sc);
        } else if sub == "custom_tool_call_output" && get(pl, "call_id").as_str().is_some_and(|c| scripts.contains_key(c)) {
            let cid = get(pl, "call_id").as_str().unwrap_or_default();
            let sc = scripts.remove(cid).unwrap_or_default();
            let (completed, json) = crate::codex_exec::script_result(get(pl, "output"));
            let json = json.unwrap_or(Value::Null);
            let code = get(&json, "exit_code").as_i64();
            let session = get(&json, "session_id").as_i64();
            let text = py_str_or_empty(get(&json, "output"));
            let finish = |cmds: &mut CodexCmds, key: &str, code: i64| {
                let run = new_run(String::new(), Some(code), status_for_exit(Some(code)), None, ts.clone(), excerpt(&text), "codex:exec", Some(key.to_string()));
                cmds.put(key.to_string(), run, false);
            };
            if completed && sc.alone && let Some(key) = sc.keys.first() {
                match (code, session) {
                    (Some(c), _) => finish(&mut script_cmds, key, c),
                    (None, Some(s)) => {
                        live.insert(s, key.clone());
                    }
                    _ => {}
                }
            }
            if completed && let (Some(s), Some(c)) = (sc.stdin, code)
                && let Some(key) = live.remove(&s)
            {
                finish(&mut script_cmds, &key, c);
            }
            if completed {
                script_edits.extend(sc.patches.iter().map(|(p, k)| (p.clone(), k.clone(), ts.clone())));
            }
        } else if sub == "custom_tool_call" {
            if let Some(cid) = get(pl, "call_id").as_str()
                && get(pl, "name").as_str() == Some("apply_patch") {
                    let files = patch_files(&py_str_or_empty(get(pl, "input")));
                    calls.insert(cid.to_string(), CodexCall { patch: true, files, has_cmd: false });
                }
        } else if sub == "function_call_output" || sub == "custom_tool_call_output" {
            let Some(cid) = get(pl, "call_id").as_str() else { return true };
            let Some(call) = calls.remove(cid) else { return true };
            let (code, text) = output_exit(get(pl, "output"));
            if (!call.patch || call.has_cmd)
                && let Some(old) = cmds.get(cid) {
                    let mut st = status_for_exit(code);
                    if code.is_none() && old.exit_code.is_none() {
                        st = old.status;
                    }
                    // `put` keeps an excerpt it has, and the command and source of the first record
                    let out = if old.output_excerpt.is_empty() { excerpt(&text) } else { String::new() };
                    let run = new_run(String::new(), code, st, None, ts.clone(), out, "codex:function_call", Some(cid.to_string()));
                    cmds.put(cid.to_string(), run, false);
                }
            if call.patch {
                let ok = match code {
                    Some(c) => c == 0,
                    None => PATCH_OK.is_match(&text),
                };
                if ok {
                    for (p, kind) in &call.files {
                        add_edit(rec.cwd.as_deref(), p, kind, ts.clone(), "codex:apply_patch");
                    }
                }
            }
        }
        true
    })?;

    (rec.started_at, rec.updated_at) = (span.start, span.end);
    rec.raw_event_count = count;
    // Codex logs each command an `exec` script runs as its own item too; the script text is the fallback
    if cmds.runs.is_empty() {
        cmds = script_cmds;
    }
    if edits.is_empty() {
        for (p, kind, at) in script_edits {
            edits.push(FileEdit { path: abs_in(&p, rec.cwd.as_deref()), kind, timestamp: at, source: "codex:apply_patch".into() });
        }
    }
    // items are logged when they finish; list them in the order they started
    let mut commands = cmds.runs;
    commands.sort_by(|a, b| {
        let ka = ts_key(if present(&a.started_at) { a.started_at.as_deref() } else { a.ended_at.as_deref() });
        let kb = ts_key(if present(&b.started_at) { b.started_at.as_deref() } else { b.ended_at.as_deref() });
        ka.total_cmp(&kb)
    });
    rec.commands = commands;
    rec.edits = edits;
    rec.claims = claims_of(&texts);
    finish(&mut rec);
    Ok(rec)
}

/// One `event_msg` row of a Codex rollout.
#[allow(clippy::too_many_arguments)]
fn codex_event(
    rec: &mut SessionRecord,
    cmds: &mut CodexCmds,
    calls: &mut HashMap<String, CodexCall>,
    patch_changes: &mut HashMap<String, Vec<(String, String)>>,
    texts: &mut AgentTexts,
    add_edit: &mut impl FnMut(Option<&str>, &str, &str, Option<String>, &str),
    pl: &Value,
    sub: &str,
    ts: &Option<String>,
    count: u64,
) {
    match sub {
        "item_completed" => {
            let it = get(pl, "item");
            let it = if it.is_object() { it } else { &NULL };
            let itype = get(it, "type").as_str().unwrap_or("");
            let t0 = iso_from_ms_value(get(pl, "started_at_ms")).or_else(|| ts.clone());
            let mut t1 = iso_from_ms_value(get(pl, "completed_at_ms")).or_else(|| ts.clone());
            match itype {
                "CommandExecution" => {
                    let mut code = int_or_none(get(it, "exit_code"));
                    let st = get(it, "status").as_str();
                    if code == Some(-1) {
                        code = None; // Codex's "no exit code" (killed or lost)
                    }
                    let status = match (code, st) {
                        (Some(_), _) => status_for_exit(code),
                        (None, Some("failed")) => CommandStatus::Failed,
                        _ => CommandStatus::Unknown,
                    };
                    if matches!(st, Some("in_progress" | "running")) {
                        t1 = None;
                    }
                    let id = get(it, "id");
                    let text = codex_command_text(get(it, "command"));
                    let run = new_run(
                        if text.is_empty() { text } else { in_dir(&text, get(it, "cwd").as_str(), rec.cwd.as_deref()) },
                        code,
                        status,
                        t0,
                        t1,
                        excerpt(&py_text(get(it, "aggregated_output"))),
                        "codex:item_completed",
                        id.as_str().map(String::from),
                    );
                    let key = if truthy(id) { py_str(id) } else { format!("anon-{count}") };
                    cmds.put(key, run, true);
                }
                "FileChange" => {
                    let st = get(it, "status");
                    if !(st.is_null() || matches!(st.as_str(), Some("completed" | "applied" | "success"))) {
                        return;
                    }
                    if let Some(ch) = get(it, "changes").as_object() {
                        for (p, d) in ch {
                            let kind = get(d, "type");
                            let kind = if truthy(kind) { py_str(kind) } else { "update".to_string() };
                            add_edit(rec.cwd.as_deref(), p, &kind, t1.clone(), "codex:item_completed");
                        }
                    }
                }
                "AgentMessage" => texts.push(&text_of(get(it, "content")), t1),
                _ => {}
            }
        }
        "exec_command_begin" => {
            if let Some(cid) = get(pl, "call_id").as_str() {
                let run = new_run(
                    codex_command_text(get(pl, "command")),
                    None,
                    CommandStatus::Unknown,
                    ts.clone(),
                    None,
                    String::new(),
                    "codex:exec_command",
                    Some(cid.to_string()),
                );
                cmds.put(cid.to_string(), run, false);
            }
        }
        "exec_command_end" => {
            let cid = get(pl, "call_id").as_str().map(String::from).unwrap_or_else(|| format!("anon-{count}"));
            let code = int_or_none(get(pl, "exit_code"));
            let first = or(get(pl, "aggregated_output"), get(pl, "formatted_output"));
            let out = if truthy(first) {
                py_text(first)
            } else {
                let mut s = py_text(get(pl, "stdout"));
                let stderr = get(pl, "stderr");
                if truthy(stderr) {
                    s = Cow::Owned(format!("{s}\n{}", py_text(stderr)));
                }
                s
            };
            let run = new_run(
                codex_command_text(get(pl, "command")),
                code,
                status_for_exit(code),
                None,
                ts.clone(),
                excerpt(&out),
                "codex:exec_command",
                Some(cid.clone()),
            );
            cmds.put(cid, run, true);
        }
        "patch_apply_begin" => {
            if let (Some(cid), Some(ch)) = (get(pl, "call_id").as_str(), get(pl, "changes").as_object()) {
                patch_changes.insert(cid.to_string(), change_kinds(ch));
            }
        }
        "patch_apply_end" => {
            if is_false(get(pl, "success")) {
                return;
            }
            let cid = get(pl, "call_id").as_str();
            let mut lst: Vec<(String, String)> = cid.and_then(|c| patch_changes.get(c)).cloned().unwrap_or_default();
            if lst.is_empty()
                && let Some(ch) = get(pl, "changes").as_object() {
                    lst = change_kinds(ch);
                }
            for (p, kind) in &lst {
                add_edit(rec.cwd.as_deref(), p, kind, ts.clone(), "codex:patch_apply");
            }
            if let Some(c) = cid {
                calls.remove(c);
            }
        }
        "user_message" => texts.push(TURN_MARK, ts.clone()),
        "agent_message" => {
            if let Some(m) = get(pl, "message").as_str() {
                texts.push(m, ts.clone());
            }
        }
        "task_complete" => {
            if let Some(m) = get(pl, "last_agent_message").as_str() {
                let when = iso_from_s_value(get(pl, "completed_at")).or_else(|| ts.clone());
                texts.push(m, when);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- hook logs

/// Parse Awaito's own capture log (`<awaito data>/handoff/sessions/<agent>-<id>.jsonl`, written by hooks).
/// Errors only when the file cannot be opened.
pub fn parse_hook_log(path: impl AsRef<Path>) -> io::Result<SessionRecord> {
    let path = path.as_ref();
    let stem = file_stem(path);
    let (agent, sid) = match stem.split_once('-') {
        Some((a, s)) => (a.to_string(), s.to_string()),
        None => (stem.clone(), String::new()),
    };
    let agent = if agent.is_empty() { "unknown".to_string() } else { agent };
    let sid = if sid.is_empty() { stem.clone() } else { sid };
    let mut rec = SessionRecord::new(agent, sid, path.to_string_lossy());
    let mut span = Span::new();
    let mut count: u64 = 0;
    for_each_jsonl(path, Keep::All, |e| {
        count += 1;
        let ts = str_ts(&e, "ts");
        span.add(&ts);
        if let Some(cwd) = non_empty_str(get(&e, "cwd"))
            && !present(&rec.cwd) {
                rec.cwd = Some(cwd.to_string());
            }
        if let Some(b) = non_empty_str(get(&e, "branch")) {
            rec.branch = Some(b.to_string());
        }
        let event = get(&e, "event").as_str();
        let tool = get(&e, "tool").as_str();
        if let (Some(cmd), Some("PostToolUse" | "PostToolUseFailure")) = (get(&e, "command").as_str(), event) {
            let code = int_or_none(get(&e, "exit_code"));
            let mut status = status_for_exit(code);
            if code.is_none() && (event == Some("PostToolUseFailure") || is_true(get(&e, "failed"))) {
                status = CommandStatus::Failed;
            }
            let head = get(&e, "head").as_str().filter(|h| SHA.is_match(h)).map(String::from);
            let tid = non_empty_str(get(&e, "tool_use_id")).map(String::from);
            rec.commands.push(CommandRun {
                command: cmd.to_string(),
                exit_code: code,
                status,
                started_at: None,
                ended_at: ts,
                output_excerpt: py_str_or_empty(get(&e, "output_excerpt")),
                source: "hook".into(),
                tool_id: tid,
                head,
            });
        } else if let (Some(fp), Some(kind), Some("PostToolUse")) =
            (get(&e, "file_path").as_str(), tool.and_then(claude_edit_kind), event)
        {
            rec.edits.push(FileEdit { path: fp.to_string(), kind: kind.into(), timestamp: ts, source: "hook".into() });
        }
        true
    })?;
    (rec.started_at, rec.updated_at) = (span.start, span.end);
    rec.raw_event_count = count;
    finish(&mut rec);
    Ok(rec)
}

/// Fill gaps in `session` from the hook log: missing exit codes, end times and the HEAD sha, edits the
/// transcript lacks, and branch/cwd. A command with a tool id matches only the hook record with that id. A
/// command without one matches the same command text only when both ended, within 5 seconds of each
/// other. Each hook record is used once. The hook's evidence never overrides an exit code the transcript
/// shows.
pub fn merge_session_with_hooks(mut session: SessionRecord, hook: Option<&SessionRecord>) -> SessionRecord {
    let Some(hook) = hook else { return session };
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    for (i, hc) in hook.commands.iter().enumerate() {
        if let Some(t) = hc.tool_id.as_deref().filter(|t| !t.is_empty()) {
            by_id.entry(t).or_insert(i);
        }
    }
    let session_ids: HashSet<String> =
        session.commands.iter().filter_map(|c| c.tool_id.clone().filter(|t| !t.is_empty())).collect();
    let mut used: HashSet<usize> = HashSet::new();
    for c in session.commands.iter_mut() {
        let mut h: Option<&CommandRun> = None;
        if let Some(tid) = c.tool_id.as_deref().filter(|t| !t.is_empty()) {
            if let Some(&i) = by_id.get(tid)
                && used.insert(i) {
                    h = Some(&hook.commands[i]);
                }
        } else if present(&c.ended_at) {
            for (i, hc) in hook.commands.iter().enumerate() {
                let hook_id_taken = hc.tool_id.as_deref().is_some_and(|t| !t.is_empty() && session_ids.contains(t));
                if used.contains(&i) || hc.command != c.command || hook_id_taken {
                    continue;
                }
                if !present(&hc.ended_at)
                    || (ts_key(c.ended_at.as_deref()) - ts_key(hc.ended_at.as_deref())).abs() > 5.0
                {
                    continue;
                }
                h = Some(hc);
                used.insert(i);
                break;
            }
        }
        let Some(h) = h else { continue };
        if !present(&c.head) && present(&h.head) {
            c.head = h.head.clone();
        }
        if c.exit_code.is_none() && h.exit_code.is_some() {
            c.exit_code = h.exit_code;
            c.status = h.status;
            c.source.push_str("+hook");
        } else if c.status == CommandStatus::Unknown && h.status == CommandStatus::Failed {
            c.status = CommandStatus::Failed;
            c.source.push_str("+hook");
        }
        if !present(&c.ended_at) && present(&h.ended_at) {
            c.ended_at = h.ended_at.clone();
        }
    }
    let have: HashSet<(String, Option<String>)> =
        session.edits.iter().map(|e| (e.path.clone(), e.timestamp.clone())).collect();
    let have_paths: HashSet<String> = session.edits.iter().map(|e| e.path.clone()).collect();
    for ed in &hook.edits {
        if have.contains(&(ed.path.clone(), ed.timestamp.clone())) {
            continue;
        }
        // only add hook edits the transcript does not know about at all, or that are newer
        let newest = session
            .edits
            .iter()
            .filter(|e| e.path == ed.path)
            .map(|e| ts_key(e.timestamp.as_deref()))
            .fold(f64::NEG_INFINITY, f64::max);
        if !have_paths.contains(&ed.path) || ts_key(ed.timestamp.as_deref()) > newest + 5.0 {
            session.edits.push(ed.clone());
        }
    }
    if !present(&session.branch) {
        session.branch = hook.branch.clone();
    }
    if !present(&session.cwd) {
        session.cwd = hook.cwd.clone();
    }
    session.updated_at = later(session.updated_at.take(), hook.updated_at.clone());
    finish(&mut session);
    session
}

/// `<agent>-<safe id>.jsonl` inside `dir`: unsafe characters become `_`, the id is capped at 128.
pub fn hook_log_path_in(dir: &Path, agent: &str, session_id: &str) -> PathBuf {
    let safe = UNSAFE_ID.replace_all(session_id, "_");
    dir.join(format!("{agent}-{}.jsonl", head_chars(&safe, 128)))
}

/// The hook log for one session, in [`hook_sessions_dir`].
pub fn hook_log_path(agent: &str, session_id: &str) -> PathBuf {
    hook_log_path_in(&hook_sessions_dir(), agent, session_id)
}

// ---------------------------------------------------------------- discovery

/// One session file found by [`find_sessions`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionHit {
    /// `claude` | `codex`
    pub agent: String,
    pub path: PathBuf,
    pub session_id: String,
    /// Modification time, epoch seconds.
    pub mtime: f64,
    /// The session's cwd (Codex only; Claude Code hits leave it None).
    pub cwd: Option<String>,
}

/// Where [`find_sessions_with`] looks. `None` fields use the machine's default folders.
#[derive(Debug, Clone)]
pub struct FindOptions {
    /// Codex `sessions` folders (one per Codex home).
    pub codex_roots: Option<Vec<PathBuf>>,
    pub claude_config_dirs: Option<Vec<PathBuf>>,
    /// How many of the newest Codex rollouts to open and check.
    pub codex_scan: usize,
}

impl Default for FindOptions {
    fn default() -> Self {
        FindOptions { codex_roots: None, claude_config_dirs: None, codex_scan: 400 }
    }
}

impl FindOptions {
    /// Look in exactly these agent folders.
    pub fn in_folders(folders: &AgentFolders) -> Self {
        FindOptions {
            codex_roots: Some(folders.codex_sessions_dirs()),
            claude_config_dirs: Some(folders.claude.clone()),
            ..Default::default()
        }
    }
}

/// session_meta payload of a rollout (in its first 6 lines); Null when unreadable.
pub(crate) fn codex_meta(path: &Path) -> Value {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(path) else { return Value::Null };
    let mut reader = io::BufReader::new(f);
    let mut buf = Vec::new();
    for _ in 0..6 {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let Ok(obj @ Value::Object(_)) = serde_json::from_str::<Value>(line.trim()) else { continue };
        if get(&obj, "type").as_str() == Some("session_meta") && get(&obj, "payload").is_object() {
            return get(&obj, "payload").clone();
        }
        if obj.get("cwd").is_some() && obj.get("id").is_some() {
            return obj; // very old: meta at top level
        }
    }
    Value::Null
}

fn is_jsonl_file(p: &Path) -> bool {
    p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl")
}

fn sorted_subdirs(d: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(d) else { return Vec::new() };
    let mut out: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    out.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    out
}

fn jsonl_files(d: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(d) else { return Vec::new() };
    rd.flatten().map(|e| e.path()).filter(|p| is_jsonl_file(p)).collect()
}

fn newest_first(mut files: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut keyed: Vec<(f64, PathBuf)> = files.drain(..).map(|p| (mtime(&p), p)).collect();
    keyed.sort_by(|a, b| b.0.total_cmp(&a.0));
    keyed.into_iter().map(|(_, p)| p).collect()
}

/// Newest rollout files under `root` (YYYY/MM/DD folders walked newest first).
fn codex_rollouts(root: &Path, max_files: usize) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if !root.is_dir() {
        return out;
    }
    out.extend(jsonl_files(root));
    for y in sorted_subdirs(root) {
        for m in sorted_subdirs(&y) {
            for d in sorted_subdirs(&m) {
                out.extend(jsonl_files(&d));
                if out.len() >= max_files {
                    return newest_first(out);
                }
            }
        }
    }
    newest_first(out)
}

/// Recent Claude Code and Codex sessions for `cwd` (or its repo root), newest first. `agent` is `auto`,
/// `claude` or `codex`; `limit == 0` returns all. Only file names, mtimes and the first lines of Codex
/// rollouts are read.
pub fn find_sessions(cwd: &str, agent: &str, limit: usize) -> Vec<SessionHit> {
    find_sessions_with(cwd, agent, limit, &FindOptions::default())
}

/// [`find_sessions`] with explicit folders (for tests and callers that know them).
pub fn find_sessions_with(cwd: &str, agent: &str, limit: usize, opts: &FindOptions) -> Vec<SessionHit> {
    let target = normalize_cwd(cwd);
    let root = find_repo_root(&target).unwrap_or_else(|| target.clone());
    let cfg = opts.claude_config_dirs.as_deref();
    // The repo's other checkouts (main checkout or linked worktrees). Agents often run in a worktree outside
    // the repo folder, so their sessions are filed under that folder, not this one.
    let others: Vec<String> = crate::hooks::repo_checkouts(&root)
        .into_iter()
        .map(|p| normalize_cwd(&p.to_string_lossy()))
        .filter(|c| !is_within(Some(c), Some(&root)))
        .collect();
    let mut found: Vec<SessionHit> = Vec::new();
    if agent == "auto" || agent == "claude" {
        let mut dirs: Vec<(PathBuf, Option<String>)> = Vec::new();
        let push = |d: PathBuf, from: Option<String>, dirs: &mut Vec<(PathBuf, Option<String>)>| {
            if !dirs.iter().any(|(x, _)| x == &d) {
                dirs.push((d, from));
            }
        };
        for c in [&target, &root] {
            for d in claude_project_dir_candidates(c, cfg, false, 300) {
                push(d, None, &mut dirs);
            }
        }
        if dirs.is_empty() {
            for d in claude_project_dir_candidates(&root, cfg, true, 300) {
                push(d, None, &mut dirs);
            }
        }
        for o in &others {
            for d in claude_project_dir_candidates(o, cfg, false, 300) {
                push(d, Some(o.clone()), &mut dirs);
            }
        }
        for (d, from) in &dirs {
            for f in jsonl_files(d) {
                found.push(SessionHit {
                    agent: "claude".into(),
                    session_id: file_stem(&f),
                    mtime: mtime(&f),
                    path: f,
                    cwd: from.clone(),
                });
            }
        }
    }
    if agent == "auto" || agent == "codex" {
        let codex_roots = opts.codex_roots.clone().unwrap_or_else(|| vec![codex_sessions_dir()]);
        for f in codex_roots.iter().flat_map(|r| codex_rollouts(r, opts.codex_scan)) {
            let meta = codex_meta(&f);
            let Some(c) = get(&meta, "cwd").as_str() else { continue };
            let c = strip_file_url(c);
            if is_within(Some(&c), Some(&root))
                || is_within(Some(&c), Some(&target))
                || others.iter().any(|o| is_within(Some(&c), Some(o)))
            {
                let id = get(&meta, "id");
                let session_id = if truthy(id) { py_str(id) } else { file_stem(&f) };
                found.push(SessionHit { agent: "codex".into(), session_id, mtime: mtime(&f), path: f, cwd: Some(c) });
            }
        }
    }
    found.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
    if limit > 0 {
        found.truncate(limit);
    }
    found
}

/// `claude` or `codex`, from the first lines of a session file.
pub fn detect_agent(path: &Path) -> &'static str {
    let mut seen = 0usize;
    let mut found: Option<&'static str> = None;
    // the value of `sessionId` does not matter, only that it is there
    let shape = Keep::Fields(&[("type", Keep::All), ("sessionId", Keep::Nothing)]);
    let _ = for_each_jsonl(path, shape, |e| {
        if seen > 20 {
            return false;
        }
        seen += 1;
        let typ = get(&e, "type").as_str();
        if matches!(typ, Some("session_meta" | "response_item" | "event_msg" | "turn_context")) {
            found = Some("codex");
            return false;
        }
        if matches!(typ, Some("user" | "assistant")) || e.get("sessionId").is_some() {
            found = Some("claude");
            return false;
        }
        true
    });
    found.unwrap_or_else(|| if file_name(path).contains("rollout-") { "codex" } else { "claude" })
}

/// Parse one session file (`agent` is `auto`, `claude` or `codex`) and merge it with its hook log from
/// `hooks_dir` when that log exists. `hooks_dir: None` skips the hook log.
pub fn read_session_in(path: &Path, agent: &str, hooks_dir: Option<&Path>) -> io::Result<SessionRecord> {
    let a = if agent == "auto" { detect_agent(path) } else if agent == "codex" { "codex" } else { "claude" };
    let rec = if a == "codex" { parse_codex_session(path)? } else { parse_claude_session(path)? };
    if let Some(dir) = hooks_dir {
        let hp = hook_log_path_in(dir, a, &rec.session_id);
        if hp.is_file()
            && let Ok(hook) = parse_hook_log(&hp) {
                return Ok(merge_session_with_hooks(rec, Some(&hook)));
            }
    }
    Ok(rec)
}

/// Parse one session file, merged with its hook log from [`hook_sessions_dir`] when `with_hooks`.
pub fn read_session(path: &Path, agent: &str, with_hooks: bool) -> io::Result<SessionRecord> {
    if with_hooks {
        read_session_in(path, agent, Some(&hook_sessions_dir()))
    } else {
        read_session_in(path, agent, None)
    }
}

/// The newest session for `cwd` (or the file at `session_path`), merged with its hook log if present.
/// `NotFound` when there is none.
pub fn read_latest_session(cwd: &str, agent: &str, session_path: Option<&str>) -> io::Result<SessionRecord> {
    read_latest_session_with(cwd, agent, session_path, &FindOptions::default())
}

/// [`read_latest_session`] looking for the latest session in the folders of `opts`.
pub fn read_latest_session_with(
    cwd: &str,
    agent: &str,
    session_path: Option<&str>,
    opts: &FindOptions,
) -> io::Result<SessionRecord> {
    if let Some(sp) = session_path.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(expand_user(sp));
        if !p.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no session file at {}", p.display())));
        }
        return read_session(&p, agent, true);
    }
    let hits = find_sessions_with(cwd, agent, 1, opts);
    let Some(hit) = hits.first() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no Claude Code or Codex session found for {}", normalize_cwd(cwd)),
        ));
    };
    read_session(&hit.path, &hit.agent, true)
}

// ---------------------------------------------------------------- provider-neutral tool events

static EVENT_EXIT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:process exited with code|exit(?:ed)? with (?:status|code)|exit code:?)\s*(-?[0-9]+)"));
/// Tools that change a file; their event `summary` is `<Tool> <path>`.
const EVENT_EDIT_TOOLS: [&str; 9] = ["Edit", "Write", "MultiEdit", "NotebookEdit", "edit", "write", "replace", "str_replace", "apply_patch"];

/// Parse a provider-neutral tool event log, for agents whose own session files cannot be read (ACP agents,
/// Antigravity, OpenCode...). One JSON object per line, files in order (a rotated `.jsonl.1` first):
///
/// - `{"kind":"user","ts":..}` starts a turn; `{"kind":"text","text":..}` is the agent's prose
/// - `{"kind":"tool","id":..,"name":..,"command":..,"summary":..,"ts":..}` a tool call; one with a
///   `command` is a shell command, an edit tool's `summary` is `Edit <path>`
/// - `{"kind":"tool_result","id":..,"error":bool,"text":..,"ts":..}` its result; the exit code is read from
///   `exited with code N` / `Exit code N` in the text, else `error: true` means it failed and anything
///   else leaves the exit code unknown
/// - `{"kind":"session","session":..}` the agent's own session id
///
/// Lines that do not parse are skipped. Errors only when no file can be opened.
pub fn parse_tool_events<P: AsRef<Path>>(paths: &[P], agent: &str) -> io::Result<SessionRecord> {
    let first = paths.first().map(|p| p.as_ref().to_path_buf()).unwrap_or_default();
    let mut rec = SessionRecord::new(agent, file_stem(&first), first.to_string_lossy());
    let mut runs: Vec<CommandRun> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut texts = AgentTexts::default();
    let mut span = Span::new();
    let mut opened = false;
    for p in paths {
        let res = for_each_jsonl(p.as_ref(), Keep::All, |e| {
            let ts = str_ts(&e, "ts").or_else(|| str_ts(&e, "timestamp"));
            if present(&ts) {
                span.add(&ts);
            }
            match get(&e, "kind").as_str().unwrap_or("") {
                "session" => {
                    if let Some(s) = non_empty_str(get(&e, "session")) {
                        rec.session_id = s.to_string();
                    }
                }
                "user" => texts.push(TURN_MARK, ts),
                "text" => texts.push(&py_text(get(&e, "text")), ts),
                "tool" => {
                    let id = py_str_or_empty(get(&e, "id"));
                    let name = get(&e, "name").as_str().unwrap_or("");
                    if let Some(cmd) = non_empty_str(get(&e, "command")) {
                        by_id.insert(id.clone(), runs.len());
                        runs.push(new_run(cmd.to_string(), None, CommandStatus::Unknown, ts, None, String::new(), "events:tool", Some(id)));
                    } else if EVENT_EDIT_TOOLS.contains(&name)
                        && let Some(path) = py_str_or_empty(get(&e, "summary")).split_once(' ').map(|(_, p)| p.trim().to_string())
                        && !path.is_empty()
                    {
                        rec.edits.push(FileEdit { path, kind: "update".into(), timestamp: ts, source: "events:tool".into() });
                    }
                }
                "tool_result" => {
                    let Some(&i) = by_id.get(&py_str_or_empty(get(&e, "id"))) else { return true };
                    let text = py_text(get(&e, "text"));
                    let code = exit_near_ends(&EVENT_EXIT, &text, 3000, 1500);
                    let run = &mut runs[i];
                    run.exit_code = code;
                    run.status = match code {
                        Some(_) => status_for_exit(code),
                        None if is_true(get(&e, "error")) => CommandStatus::Failed,
                        None => CommandStatus::Unknown,
                    };
                    run.ended_at = ts;
                    run.output_excerpt = excerpt(&text);
                }
                _ => {}
            }
            true
        });
        opened |= res.is_ok();
    }
    if !opened {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no event log could be opened"));
    }
    (rec.started_at, rec.updated_at) = (span.start, span.end);
    rec.commands = runs;
    rec.claims = claims_of(&texts);
    finish(&mut rec);
    Ok(rec)
}
