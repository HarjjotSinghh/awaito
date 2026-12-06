//! Author approval (product Rule 6): nothing posts without the author's OK.
//!
//! [`review_and_approve`] shows the exact text that would post and returns it only on an explicit `a`. Empty
//! input, `c`, EOF and Ctrl+C all cancel. `e` opens the text in the author's editor, then shows the final
//! text again. Every input, output and editor call is injected, so the flow is fully unit-testable.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub const PROMPT: &str = "[a] Approve & post  [e] Edit in editor  [c] Cancel (default: c): ";
pub const SEPARATOR: &str = "------------------------------------------------------------------------";
pub const NON_TTY_ERROR: &str =
    "Author approval requires an interactive terminal; use --dry-run or --output to inspect the card";
pub const REDACT_PROMPT: &str = "Redact it before posting? [Y/n]: ";

const CANCELLED: &str = "Cancelled. Nothing was posted.";

// ---------------------------------------------------------------- shlex

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Space,
    Word,
    Quote(char),
    Escape(char), // char = state to return to ('a' for word, or the quote)
}

/// Python `shlex.split(s, posix=...)` (comments off). Err on an unclosed quote or a trailing escape.
fn shlex_split(s: &str, posix: bool) -> Result<Vec<String>, ()> {
    let mut out = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut st = St::Space;
    let push = |out: &mut Vec<String>, token: &mut String, quoted: &mut bool| {
        out.push(std::mem::take(token));
        *quoted = false;
    };
    for c in s.chars() {
        match st {
            St::Space => {
                if c.is_whitespace() {
                    continue;
                }
                if posix && c == '\\' {
                    st = St::Escape('a');
                } else if c == '"' || c == '\'' {
                    if !posix {
                        token.push(c);
                    }
                    st = St::Quote(c);
                } else {
                    token.push(c);
                    st = St::Word;
                }
            }
            St::Word => {
                if c.is_whitespace() {
                    st = St::Space;
                    if !token.is_empty() || (posix && quoted) {
                        push(&mut out, &mut token, &mut quoted);
                    }
                } else if posix && (c == '"' || c == '\'') {
                    st = St::Quote(c);
                } else if posix && c == '\\' {
                    st = St::Escape('a');
                } else {
                    token.push(c);
                }
            }
            St::Quote(q) => {
                quoted = true;
                if c == q {
                    if posix {
                        st = St::Word;
                    } else {
                        token.push(c);
                        push(&mut out, &mut token, &mut quoted);
                        st = St::Space;
                    }
                } else if posix && c == '\\' && q == '"' {
                    st = St::Escape(q);
                } else {
                    token.push(c);
                }
            }
            St::Escape(back) => {
                if back != 'a' && c != back && c != '\\' {
                    token.push('\\');
                }
                token.push(c);
                st = if back == 'a' { St::Word } else { St::Quote(back) };
            }
        }
    }
    match st {
        St::Quote(_) | St::Escape(_) => Err(()),
        _ => {
            if !token.is_empty() || (posix && quoted) {
                out.push(token);
            }
            Ok(out)
        }
    }
}

fn unquote(tok: &str) -> &str {
    let b = tok.as_bytes();
    if b.len() >= 2 && b[0] == b[b.len() - 1] && (b[0] == b'"' || b[0] == b'\'') {
        &tok[1..tok.len() - 1]
    } else {
        tok
    }
}

// ---------------------------------------------------------------- editor command

/// PATH lookup used to resolve the editor's argv[0] on Windows.
pub type Resolver<'a> = &'a dyn Fn(&str) -> Option<String>;

fn which_for(is_windows: bool) -> impl Fn(&str) -> Option<String> {
    move |name: &str| {
        crate::which::which_in(name, env::var_os("PATH"), is_windows, env::var("PATHEXT").ok().as_deref())
            .map(|p| p.to_string_lossy().into_owned())
    }
}

/// argv for an editor setting such as `code --wait` or `"C:\Program Files\Sublime\subl.exe" -w`.
///
/// POSIX: shell-style split. Windows: split that keeps backslashes, then strips the quotes around each token,
/// and argv[0] goes through a PATH lookup with PATHEXT, so `.cmd`/`.bat` shims such as `code.cmd` start
/// without a shell (CreateProcess does not try PATHEXT).
pub fn split_editor_command(editor: &str, is_windows: bool) -> Vec<String> {
    let which = which_for(is_windows);
    split_editor_command_with(editor, is_windows, Some(&which))
}

/// [`split_editor_command`] with the Windows argv[0] resolver given (None: no lookup).
pub fn split_editor_command_with(
    editor: &str,
    is_windows: bool,
    resolver: Option<Resolver>,
) -> Vec<String> {
    let editor = editor.trim();
    if editor.is_empty() {
        return Vec::new();
    }
    let mut argv = shlex_split(editor, !is_windows)
        .unwrap_or_else(|_| editor.split_whitespace().map(str::to_string).collect());
    if is_windows {
        argv = argv.iter().map(|t| unquote(t).to_string()).collect();
    }
    argv.retain(|t| !t.is_empty());
    if argv.is_empty() {
        argv.push(editor.to_string());
    }
    if is_windows && let Some(found) = resolver.and_then(|r| r(&argv[0])) {
        argv[0] = found;
    }
    argv
}

/// The author's editor: $VISUAL, then $EDITOR, then notepad on Windows, nano, vi or vim elsewhere.
pub fn resolve_editor() -> Vec<String> {
    let is_windows = cfg!(windows);
    let visual = env::var("VISUAL").ok();
    let editor = env::var("EDITOR").ok();
    let which = which_for(is_windows);
    resolve_editor_from(visual.as_deref(), editor.as_deref(), is_windows, &which)
}

/// [`resolve_editor`] with the environment, platform and PATH lookup given.
pub fn resolve_editor_from(
    visual: Option<&str>,
    editor: Option<&str>,
    is_windows: bool,
    which: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    for val in [visual, editor].into_iter().flatten() {
        if !val.trim().is_empty() {
            return split_editor_command_with(val, is_windows, Some(which));
        }
    }
    if is_windows {
        return vec!["notepad".into()];
    }
    for name in ["nano", "vi", "vim"] {
        if which(name).is_some() {
            return vec![name.into()];
        }
    }
    vec!["vi".into()]
}

// ---------------------------------------------------------------- temp file editing

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deletes the temp file when dropped, whatever happened in between.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn create_temp(text: &str) -> io::Result<TempFile> {
    let dir = env::temp_dir();
    for _ in 0..100 {
        let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = dir.join(format!("awaito-card-{}-{nanos}-{n}.md", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut fh) => {
                let guard = TempFile(path);
                fh.write_all(text.as_bytes())?;
                fh.flush()?;
                drop(fh); // closed before the editor opens it (Windows editors cannot open a locked file)
                return Ok(guard);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not create a temp file"))
}

fn read_normalized(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    let s = String::from_utf8_lossy(&bytes);
    Ok(s.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Open `text` in the author's editor and return what was saved, or None if the editor failed to run.
pub fn edit_in_editor(text: &str) -> Option<String> {
    edit_in_editor_with(text, &resolve_editor())
}

/// [`edit_in_editor`] with the editor argv given. The temp file is closed before the editor runs and always
/// deleted afterwards.
pub fn edit_in_editor_with(text: &str, editor_argv: &[String]) -> Option<String> {
    let (prog, args) = editor_argv.split_first()?;
    let tmp = create_temp(text).ok()?;
    let status = Command::new(prog).args(args).arg(&tmp.0).status().ok()?;
    if !status.success() {
        return None;
    }
    read_normalized(&tmp.0).ok()
}

// ---------------------------------------------------------------- the review loop

/// Separator, the text without trailing newlines, separator.
pub fn show(text: &str, output: &mut dyn FnMut(&str)) {
    output(SEPARATOR);
    output(text.trim_end_matches('\n'));
    output(SEPARATOR);
}

/// Return the exact approved text, or None when the author cancels.
///
/// `input` gets the prompt and returns the typed line, or None for EOF / Ctrl+C. `edit` returns the saved
/// text, or None when the editor failed. When an edit adds something `has_secret_fn` flags, the author is
/// warned and asked whether to redact it with `redact_fn` (default yes).
pub fn review_and_approve(
    card_text: &str,
    input: &mut dyn FnMut(&str) -> Option<String>,
    output: &mut dyn FnMut(&str),
    edit: &mut dyn FnMut(&str) -> Option<String>,
    has_secret_fn: &dyn Fn(&str) -> bool,
    redact_fn: &dyn Fn(&str) -> String,
) -> Option<String> {
    let mut text = card_text.to_string();
    output("This is the exact text that will post:");
    show(&text, output);
    loop {
        let Some(choice) = input(PROMPT) else {
            output("");
            output(CANCELLED);
            return None;
        };
        let choice = choice.trim().to_lowercase();
        match choice.as_str() {
            "" | "c" | "cancel" | "n" | "no" | "q" => {
                output(CANCELLED);
                return None;
            }
            "a" | "approve" | "y" | "yes" => return Some(text),
            "e" | "edit" => {
                let Some(mut edited) = edit(&text) else {
                    output("The editor did not save (set $EDITOR or $VISUAL). The text is unchanged.");
                    continue;
                };
                if edited.trim().is_empty() {
                    output("The edited card is empty. Keeping the previous text.");
                    continue;
                }
                if has_secret_fn(&edited) {
                    output("Warning: the edited card looks like it contains a secret (token, key or password).");
                    let Some(ans) = input(REDACT_PROMPT) else {
                        output("");
                        output(CANCELLED);
                        return None;
                    };
                    if matches!(ans.trim().to_lowercase().as_str(), "" | "y" | "yes") {
                        edited = redact_fn(&edited);
                        output("Redacted.");
                    }
                }
                text = edited;
                output("Final text after your edit:");
                show(&text, output);
            }
            _ => output("Please type a, e or c."),
        }
    }
}

/// [`review_and_approve`] on the real terminal: stdin, stdout, the author's editor and the built-in redactor.
pub fn review_and_approve_stdio(card_text: &str) -> Option<String> {
    let stdin = io::stdin();
    let mut input = |prompt: &str| -> Option<String> {
        print!("{prompt}");
        let _ = io::stdout().flush();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        }
    };
    let mut output = |s: &str| println!("{s}");
    let mut edit = |t: &str| edit_in_editor(t);
    review_and_approve(card_text, &mut input, &mut output, &mut edit, &crate::redact::has_secret,
                       &crate::redact::redact_text)
}

/// True when stdin is a terminal (author approval needs one).
pub fn stdin_is_interactive() -> bool {
    io::stdin().is_terminal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::{has_secret, redact_text};

    fn card() -> String {
        format!("<!-- awaito:handoff-card v=1 sha={} posted_at=2026-12-04T15:00:00Z -->\n### Awaito handoff card\n", "a".repeat(40))
    }

    /// None in the answer list stands for EOF / Ctrl+C.
    type EditFn<'a> = &'a dyn Fn(&str) -> Option<String>;

    fn run(answers: &[Option<&str>], edited: Option<EditFn>, out: &mut Vec<String>) -> Option<String> {
        let mut it = answers.iter();
        let mut input = |_: &str| it.next().expect("ran out of answers").map(str::to_string);
        let mut output = |s: &str| out.push(s.to_string());
        let none = |_: &str| None;
        let ed: &dyn Fn(&str) -> Option<String> = edited.unwrap_or(&none);
        let mut edit = |t: &str| ed(t);
        review_and_approve(&card(), &mut input, &mut output, &mut edit, &has_secret, &redact_text)
    }

    #[test]
    fn prompt_text() {
        assert_eq!(PROMPT, "[a] Approve & post  [e] Edit in editor  [c] Cancel (default: c): ");
        assert_eq!(SEPARATOR, "-".repeat(72));
    }

    #[test]
    fn approve_returns_exact_text() {
        let mut out = Vec::new();
        assert_eq!(run(&[Some("a")], None, &mut out), Some(card()));
        assert!(out.contains(&card().trim_end_matches('\n').to_string()));
        assert_eq!(out[0], "This is the exact text that will post:");
        for yes in ["A", " approve ", "y", "YES"] {
            assert_eq!(run(&[Some(yes)], None, &mut Vec::new()), Some(card()));
        }
    }

    #[test]
    fn cancel_paths() {
        let cases: [&[Option<&str>]; 8] =
            [&[Some("")], &[Some("c")], &[Some("C")], &[None], &[Some("x"), Some("c")], &[Some("q")], &[Some("no")], &[Some("cancel")]];
        for answers in cases {
            let mut out = Vec::new();
            assert_eq!(run(answers, None, &mut out), None, "{answers:?}");
            assert!(out.contains(&CANCELLED.to_string()));
        }
    }

    #[test]
    fn unknown_reprompts() {
        let mut out = Vec::new();
        assert_eq!(run(&[Some("zz"), Some("a")], None, &mut out), Some(card()));
        assert!(out.contains(&"Please type a, e or c.".to_string()));
    }

    #[test]
    fn edit_then_approve() {
        let edited = card() + "Extra line from the author\n";
        let e2 = edited.clone();
        let f = move |_: &str| Some(e2.clone());
        let mut out = Vec::new();
        assert_eq!(run(&[Some("e"), Some("a")], Some(&f), &mut out), Some(edited));
        assert!(out.contains(&"Final text after your edit:".to_string()));
    }

    #[test]
    fn edit_failed_or_empty_keeps_text() {
        let mut out = Vec::new();
        assert_eq!(run(&[Some("e"), Some("a")], None, &mut out), Some(card()));
        assert!(out.iter().any(|o| o.starts_with("The editor did not save")));
        let blank = |_: &str| Some("   \n".to_string());
        let mut out = Vec::new();
        assert_eq!(run(&[Some("e"), Some("a")], Some(&blank), &mut out), Some(card()));
        assert!(out.contains(&"The edited card is empty. Keeping the previous text.".to_string()));
    }

    #[test]
    fn secret_added_in_edit_is_redacted() {
        let tok = format!("ghp_{}", "w".repeat(36));
        let t2 = tok.clone();
        let f = move |t: &str| Some(format!("{t}token {t2}\n"));
        let mut out = Vec::new();
        let res = run(&[Some("e"), Some(""), Some("a")], Some(&f), &mut out).unwrap();
        assert!(!res.contains(&tok));
        assert!(res.contains("[REDACTED]"));
        assert!(out.iter().any(|o| o.contains("looks like it contains a secret")));
        assert!(out.contains(&"Redacted.".to_string()));
    }

    #[test]
    fn secret_kept_when_author_says_no() {
        let tok = format!("ghp_{}", "w".repeat(36));
        let t2 = tok.clone();
        let f = move |t: &str| Some(format!("{t}token {t2}\n"));
        let res = run(&[Some("e"), Some("n"), Some("a")], Some(&f), &mut Vec::new()).unwrap();
        assert!(res.contains(&tok));
    }

    #[test]
    fn eof_at_redact_prompt_cancels() {
        let f = |t: &str| Some(format!("{t}token ghp_{}\n", "w".repeat(36)));
        let mut out = Vec::new();
        assert_eq!(run(&[Some("e"), None], Some(&f), &mut out), None);
        assert_eq!(out.last().unwrap(), CANCELLED);
    }

    #[test]
    fn custom_secret_and_redact_fns() {
        let mut it = [Some("e"), Some("y"), Some("a")].into_iter();
        let mut input = |_: &str| it.next().unwrap().map(str::to_string);
        let mut out = Vec::new();
        let mut output = |s: &str| out.push(s.to_string());
        let mut edit = |_: &str| Some("hello SECRET\n".to_string());
        let res = review_and_approve("x\n", &mut input, &mut output, &mut edit, &|t| t.contains("SECRET"),
                                     &|t| t.replace("SECRET", "***"));
        assert_eq!(res.as_deref(), Some("hello ***\n"));
    }

    #[test]
    fn editor_fallbacks() {
        let none = |_: &str| None;
        assert_eq!(resolve_editor_from(Some(""), Some("code --wait"), false, &none), ["code", "--wait"]);
        assert_eq!(resolve_editor_from(Some("  "), Some(""), true, &none), ["notepad"]);
        assert_eq!(resolve_editor_from(None, None, false, &none), ["vi"]);
        let only_vim = |n: &str| (n == "vim").then(|| "/usr/bin/vim".to_string());
        assert_eq!(resolve_editor_from(None, None, false, &only_vim), ["vim"]);
        let nano = |n: &str| (n == "nano" || n == "vi").then(|| n.to_string());
        assert_eq!(resolve_editor_from(None, None, false, &nano), ["nano"]);
        assert_eq!(resolve_editor_from(Some("subl -w"), Some("code"), false, &none), ["subl", "-w"]);
    }

    #[test]
    fn windows_quotes_stripped() {
        let argv = split_editor_command_with(r#""C:\Program Files\Sublime Text\subl.exe" -w"#, true, None);
        assert_eq!(argv, [r"C:\Program Files\Sublime Text\subl.exe", "-w"]);
        let argv = split_editor_command_with(r"C:\tools\ed.exe 'a b'", true, None);
        assert_eq!(argv, [r"C:\tools\ed.exe", "a b"]);
    }

    #[test]
    fn cmd_shim_resolved_on_windows() {
        let shim = r"C:\Users\dev\AppData\Roaming\npm\code.cmd";
        let which = |n: &str| (n == "code").then(|| shim.to_string());
        assert_eq!(split_editor_command_with("code --wait", true, Some(&which)), [shim, "--wait"]);
        assert_eq!(split_editor_command_with("subl -w", true, Some(&which)), ["subl", "-w"]);
        // POSIX never resolves and keeps shell quoting rules.
        assert_eq!(split_editor_command_with("code --wait", false, Some(&which)), ["code", "--wait"]);
        assert_eq!(split_editor_command_with("'/opt/my editor/ed' -w", false, None), ["/opt/my editor/ed", "-w"]);
        let via_env = resolve_editor_from(Some(""), Some("code --wait"), true, &|_| Some(r"C:\npm\code.cmd".into()));
        assert_eq!(via_env, [r"C:\npm\code.cmd", "--wait"]);
    }

    #[test]
    fn real_pathext_lookup_on_windows_mode() {
        let tmp = crate::testutil::TempDir::new("shim");
        fs::write(tmp.path().join("code.cmd"), "@echo off\n").unwrap();
        let path = Some(tmp.path().as_os_str().to_os_string());
        let found = crate::which::which_in("code", path, true, Some(".EXE;.CMD")).unwrap();
        let which = move |n: &str| (n == "code").then(|| found.to_string_lossy().into_owned());
        let argv = split_editor_command_with("code --wait", true, Some(&which));
        assert!(argv[0].ends_with("code.cmd"));
        assert_eq!(split_editor_command("", true), Vec::<String>::new());
    }

    #[test]
    fn shlex_matches_python_rules() {
        let p = |s: &str| shlex_split(s, true);
        assert_eq!(p(r#"a "b c" d\ e 'f\g'"#).unwrap(), ["a", "b c", "d e", r"f\g"]);
        assert_eq!(p(r#""x\"y" "\q" ''"#).unwrap(), [r#"x"y"#, r"\q", ""]);
        assert!(p("'open").is_err());
        assert!(p("trail\\").is_err());
        let w = |s: &str| shlex_split(s, false);
        assert_eq!(w(r#""C:\a b\x.exe" -w"#).unwrap(), [r#""C:\a b\x.exe""#, "-w"]);
        assert_eq!(w(r"C:\x\y.exe a").unwrap(), [r"C:\x\y.exe", "a"]);
        // Unbalanced quote falls back to a whitespace split.
        assert_eq!(split_editor_command_with("ed 'oops", false, None), ["ed", "'oops"]);
        // Only-empty tokens fall back to the raw string.
        assert_eq!(split_editor_command_with("''", false, None), ["''"]);
    }

    #[test]
    fn python_split_parity() {
        let Some(cli) = crate::testutil::python_cli_dir() else { return };
        let Some(py) = crate::testutil::find_program("python3") else { return };
        let cases = [
            "code --wait", r#""C:\Program Files\Sublime Text\subl.exe" -w"#, "'/opt/my editor/ed' -w",
            r#"a "b c" d\ e"#, "ed 'oops", r"C:\x\y.exe 'a b'", r#""x\"y" "\q""#,
        ];
        for win in [false, true] {
            for case in cases {
                let script = "import sys,json; sys.path.insert(0, sys.argv[1]); from awaito_cli import approve; \
                              print(json.dumps(approve.split_editor_command(sys.argv[2], sys.argv[3]=='1', resolve=False)))";
                let out = Command::new(&py)
                    .args(["-I", "-B", "-c", script])
                    .arg(&cli)
                    .arg(case)
                    .arg(if win { "1" } else { "0" })
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
                let want: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(split_editor_command_with(case, win, None), want, "case {case:?} win={win}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn edit_in_editor_closes_and_deletes_temp_file() {
        let tmp = crate::testutil::TempDir::new("editor");
        let log = tmp.path().join("path.txt");
        let script = tmp.path().join("ed.sh");
        fs::write(&script, format!(
            "#!/bin/sh\necho \"$1\" > '{}'\nprintf 'edited\\r\\nline' >> \"$1\"\n", log.display()
        )).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let argv = vec![script.to_string_lossy().into_owned()];
        let got = edit_in_editor_with("start\n", &argv).unwrap();
        assert_eq!(got, "start\nedited\nline");
        let used = fs::read_to_string(&log).unwrap();
        let used = Path::new(used.trim());
        assert!(used.file_name().unwrap().to_string_lossy().starts_with("awaito-card-"));
        assert!(used.extension().is_some_and(|e| e == "md"));
        assert!(!used.exists(), "temp file must be deleted");

        fs::write(&script, format!("#!/bin/sh\necho \"$1\" > '{}'\nexit 3\n", log.display())).unwrap();
        assert_eq!(edit_in_editor_with("x", &argv), None);
        assert!(!Path::new(fs::read_to_string(&log).unwrap().trim()).exists());
        assert_eq!(edit_in_editor_with("x", &["awaito-no-such-editor-xyz".to_string()]), None);
        assert_eq!(edit_in_editor_with("x", &[]), None);
    }
}
