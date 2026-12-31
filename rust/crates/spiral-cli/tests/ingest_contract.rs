//! `spiral ingest` end-to-end: one JSON report line per pass, idempotent
//! re-runs, and the all-zero missing-directory behaviour (issue #13,
//! ADR-0001 F3). Runs the real binary with a temp daemon dir and a temp
//! store home; fixtures are inline strings.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions (no cross-test shared state; each test has its own).
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-ingest-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const RUN_STARTED: &str = r#"{"ts":"2026-12-08T22:42:00+00:00","kind":"run_started","run_id":8,"repo":"masoudghanbarii/spiral","issue":13,"event":"issues","action":"opened"}"#;
const SMEE_OPEN: &str = r#"{"ts":"2026-12-08T22:41:00+00:00","kind":"smee_stream_open","url":"https://smee.io/HZvkDPDg9cz1oxxs"}"#;
const LEDGER_DOC: &str = r#"{"deliveries": {}, "runs": [
  {"run_id": 7, "repo": "masoudghanbarii/spiral", "issue": 13, "ts": "2026-12-08T22:40:05+00:00", "status": "success"}
]}"#;

fn make_daemon_dir() -> PathBuf {
    let dir = temp_dir("daemon");
    fs::create_dir_all(dir.join("logs")).expect("logs dir");
    fs::create_dir_all(dir.join("state")).expect("state dir");
    fs::write(
        dir.join("logs/daemon.jsonl"),
        format!("{SMEE_OPEN}\n{RUN_STARTED}\n"),
    )
    .expect("log");
    fs::write(dir.join("state/ledger.json"), LEDGER_DOC).expect("ledger");
    dir
}

fn run_ingest(spiral_home: &PathBuf, daemon_dir: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["ingest", "--daemon-dir", daemon_dir])
        .env("SPIRAL_HOME", spiral_home)
        // Isolate from the developer's machine: no env-resolved daemon home,
        // only the explicit flag must win in these tests.
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

fn report_of(output: &Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line expected, got {stdout:?}");
    let report: Value = serde_json::from_str(lines[0]).expect("the line is a JSON object");
    (output.status.code().unwrap_or(-1), report)
}

#[test]
fn ingest_prints_one_json_report_line_and_is_idempotent() {
    let home = temp_dir("home");
    let daemon = make_daemon_dir();

    let (code, report) = report_of(&run_ingest(&home, daemon.to_str().unwrap()));
    assert_eq!(code, 0);
    // Exactly the four keys, nothing else.
    let keys: Vec<String> = report
        .as_object()
        .expect("a JSON object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, vec!["read", "appended", "duplicates", "parse_errors"]);
    assert_eq!(report.get("read").and_then(Value::as_i64), Some(3));
    assert_eq!(report.get("appended").and_then(Value::as_i64), Some(3));
    assert_eq!(report.get("duplicates").and_then(Value::as_i64), Some(0));
    assert_eq!(report.get("parse_errors").and_then(Value::as_i64), Some(0));

    // Second pass: nothing changed, so nothing is read again.
    let (code, report) = report_of(&run_ingest(&home, daemon.to_str().unwrap()));
    assert_eq!(code, 0);
    assert_eq!(report.get("appended").and_then(Value::as_i64), Some(0));
    assert_eq!(report.get("duplicates").and_then(Value::as_i64), Some(0));

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&daemon).ok();
}

#[test]
fn a_missing_daemon_directory_is_a_zero_report_with_exit_zero() {
    let home = temp_dir("home-missing");
    let nowhere = temp_dir("nowhere");

    let (code, report) = report_of(&run_ingest(&home, nowhere.to_str().unwrap()));
    assert_eq!(code, 0, "a missing daemon dir is not an error");
    for (key, want) in [
        ("read", 0),
        ("appended", 0),
        ("duplicates", 0),
        ("parse_errors", 0),
    ] {
        assert_eq!(report.get(key).and_then(Value::as_i64), Some(want), "{key}");
    }

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&nowhere).ok();
}

/// Issue #6057: a damaged ledger is named once, by path and reason only,
/// and gives no spans until it is mended.
#[test]
fn a_damaged_ledger_is_named_without_its_content() -> std::io::Result<()> {
    let home = temp_dir("home-damaged");
    let daemon = make_daemon_dir();
    let ledger = daemon.join("state/ledger.json");
    fs::write(&ledger, "{\"runs\": [SECRET-CONTENT")?;

    let output = run_ingest(&home, daemon.to_str().unwrap());
    let (code, report) = report_of(&output);
    assert_eq!(code, 0);
    assert_eq!(report.get("parse_errors").and_then(Value::as_i64), Some(1));
    assert_eq!(
        report.get("read").and_then(Value::as_i64),
        Some(2),
        "the log"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let named = format!("spiral: unreadable journal path={ledger:?} reason=invalid_json");
    let journal: Vec<&str> = stderr.lines().filter(|l| l.contains("journal")).collect();
    assert_eq!(journal, [named.as_str()]);
    assert!(!stderr.contains("SECRET-CONTENT"));

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&daemon).ok();
    Ok(())
}
