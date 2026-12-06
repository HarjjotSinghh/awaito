//! Print the parsed SessionRecord of a transcript as JSON.
//!
//! `cargo run --example dump -- <path> [claude|codex|auto]`

use awaito_sessions::sessions::read_session_in;
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: dump <session.jsonl> [claude|codex|auto]");
        std::process::exit(2);
    };
    let agent = args.get(1).map_or("auto", String::as_str);
    match read_session_in(Path::new(path), agent, None) {
        Ok(rec) => println!("{}", serde_json::to_string_pretty(&rec.to_json()).expect("json")),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
