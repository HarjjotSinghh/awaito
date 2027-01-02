//! Run this ignored release test on both revisions with the same inputs.
use awaito_sessions::parse_claude_session;
use std::io::Write;
use std::time::{Duration, Instant, SystemTime};

fn report(label: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let n = samples.len();
    eprintln!(
        "{label} n={n} median={:?} p95={:?}",
        samples[n / 2],
        samples[(95 * n).div_ceil(100) - 1]
    );
}

#[test]
#[ignore = "release timing"]
fn transcript_refresh() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let blob = "aHVnZSBSZWFkIG91dHB1dA==".repeat(4096);
    for i in 0..128 {
        writeln!(file, r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Read","id":"r{i}","input":{{"file_path":"src/a"}}}}]}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"user","timestamp":"2026-12-01T00:00:00Z","message":{{"content":[{{"type":"tool_result","tool_use_id":"r{i}","content":[{{"type":"image","source":{{"data":"{blob}"}}}}]}}]}},"toolUseResult":{{"file":{{"base64":"{blob}"}}}}}}"#).unwrap();
        writeln!(
            file,
            r#"{{"type":"progress","data":{{"output":"{blob}"}}}}"#
        )
        .unwrap();
        if i % 8 == 0 {
            writeln!(file, r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","id":"b{i}","input":{{"command":"cargo test"}}}}]}}}}"#).unwrap();
            writeln!(file, r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"b{i}","content":"ok","is_error":false}}]}}}}"#).unwrap();
        }
    }
    let mut expected = parse_claude_session(file.path()).unwrap();
    assert_eq!(expected.commands.len(), 16);
    assert_eq!(expected.raw_event_count, 416);
    eprintln!("fixture bytes={}", file.as_file().metadata().unwrap().len());
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    let mut append = Vec::new();
    for i in 0..31 {
        // Same length, different mtime forces a cold parse without dropping the OS page cache.
        file.as_file()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100 + i))
            .unwrap();
        let start = Instant::now();
        let actual = parse_claude_session(file.path()).unwrap();
        cold.push(start.elapsed());
        assert_eq!(actual, expected);
        let start = Instant::now();
        let actual = parse_claude_session(file.path()).unwrap();
        warm.push(start.elapsed());
        assert_eq!(actual, expected);
        writeln!(file, r#"{{"type":"system"}}"#).unwrap();
        expected.raw_event_count += 1;
        let start = Instant::now();
        let actual = parse_claude_session(file.path()).unwrap();
        append.push(start.elapsed());
        assert_eq!(actual, expected);
    }
    report("cold", cold);
    report("warm", warm);
    report("append", append);
}

#[test]
#[ignore = "optional local transcript parity, outputs no contents"]
fn local_records() {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let Some(paths) = std::env::var_os("AW_ORIGINAL") else {
        return;
    };
    for path in std::env::split_paths(&paths) {
        let start = Instant::now();
        let record = parse_claude_session(&path).unwrap();
        let elapsed = start.elapsed();
        let mut digest = DefaultHasher::new();
        serde_json::to_vec(&record).unwrap().hash(&mut digest);
        eprintln!(
            "events={} record={:016x} cold={elapsed:?}",
            record.raw_event_count,
            digest.finish()
        );
        assert!(parse_claude_session(&path).unwrap() == record);
    }
}
