//! `spiral migrate --forward | --reverse` end-to-end (issue #106): one
//! JSON report line per pass, the data-repair effect on a real store,
//! idempotent re-runs, and the argument contract (bad or double
//! direction flags exit 2).

use serde_json::Value;
use spiral_core::span::{parse_line, span_id, Span, Stage};
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; each test removes its own.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-migrate-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const ITEM: &str = "octo/sp#106";

/// One store span, optionally attributed at the given time.
fn span(ts: &str, identity: Option<&str>) -> Span {
    let mut span = Span::new(
        span_id("daemon", ts),
        ts.into(),
        Some(ITEM.parse().unwrap()),
        Some(1),
        Stage::Intake,
        "queued",
        "daemon",
        "factory0001",
        serde_json::Map::new(),
    );
    span.source_identity = identity.map(String::from);
    span
}

fn run_migrate(spiral_home: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(
            ["migrate"]
                .iter()
                .map(|arg| arg.to_string())
                .collect::<Vec<_>>()
                .into_iter()
                .chain(args.iter().map(|arg| arg.to_string()))
                .collect::<Vec<_>>(),
        )
        .env("SPIRAL_HOME", spiral_home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

fn report_of(output: &Output, label: &str) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{label}: one JSON line expected");
    let report: Value = serde_json::from_str(lines[0]).expect("{label}: a JSON object");
    (output.status.code().unwrap_or(-1), report)
}

/// A seeded store: one attributed span, one not, plus a line the
/// schema's parser rejects (the store's readers never delete data, and
/// neither may the migration).
fn seeded_home(label: &str) -> (PathBuf, Vec<String>) {
    let home = temp_dir(label);
    let store = TraceStore::open(&home).unwrap();
    store
        .append(&span("2026-12-10T09:00:00Z", Some("github-bot-42")))
        .unwrap();
    store.append(&span("2026-12-10T10:00:00Z", None)).unwrap();
    let path = home.join("traces").join("octo__sp").join("106.jsonl");
    let mut content = fs::read_to_string(&path).unwrap();
    content.push_str("not a span at all\n");
    fs::write(&path, &content).unwrap();
    let lines: Vec<String> = content.lines().map(str::to_string).collect();
    (home, lines)
}

fn item_lines(home: &Path) -> Vec<String> {
    fs::read_to_string(home.join("traces").join("octo__sp").join("106.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The forward pass backfills only the unattributed span, preserves the
/// garbage line, and a re-run is a no-op (`changed: 0`).
#[test]
fn forward_backfills_via_the_cli_and_is_idempotent() {
    let (home, lines) = seeded_home("forward");
    let (code, report) = report_of(&run_migrate(&home, &["--forward"]), "forward");
    assert_eq!(code, 0);
    assert_eq!(report["mode"], serde_json::json!("forward"));
    assert_eq!(report["files"], serde_json::json!(1));
    assert_eq!(report["spans"], serde_json::json!(2));
    assert_eq!(report["changed"], serde_json::json!(1));
    assert_eq!(report["parse_errors"], serde_json::json!(1));
    assert_eq!(report["errors"], serde_json::json!([]));
    let after = item_lines(&home);
    assert_eq!(after.len(), lines.len(), "the garbage line survives");
    assert_eq!(after[2], lines[2], "byte-for-byte preserved");
    let backfilled = after
        .iter()
        .find(|line| line.contains(r#""source_identity":"unknown""#))
        .expect("the bare span is backfilled");
    match parse_line(backfilled) {
        Ok(parsed) => assert_eq!(parsed.source_identity.as_deref(), Some("unknown")),
        Err(e) => panic!("backfilled line re-parses: {e}"),
    }
    // A second pass: nothing left to change.
    let (code, report) = report_of(&run_migrate(&home, &["--forward"]), "forward-again");
    assert_eq!(code, 0);
    assert_eq!(report["changed"], serde_json::json!(0));
    assert_eq!(report["spans"], serde_json::json!(2));
    let _ = fs::remove_dir_all(&home);
}

/// The reverse pass strips every #106 field from both spans (the
/// backfilled `unknown` included) and the garbage line survives too.
#[test]
fn reverse_strips_every_attribution_field_via_the_cli() {
    let (home, _) = seeded_home("reverse");
    // Forward first so both spans carry something; a pre-run that makes
    // the reverse the data-repair rollback of issue #106.
    let (code, _) = report_of(&run_migrate(&home, &["--forward"]), "forward");
    assert_eq!(code, 0);
    let (code, report) = report_of(&run_migrate(&home, &["--reverse"]), "reverse");
    assert_eq!(code, 0);
    assert_eq!(report["mode"], serde_json::json!("reverse"));
    assert_eq!(report["changed"], serde_json::json!(2));
    for line in item_lines(&home) {
        for key in [
            "source_identity",
            "source_label",
            "creator_identity",
            "origin_ticket",
            "cost_scope",
        ] {
            assert!(!line.contains(key), "`{key}` orphaned in: {line}");
        }
    }
    assert!(
        parse_line(&item_lines(&home)[0]).is_ok(),
        "spans still parse"
    );
    let _ = fs::remove_dir_all(&home);
}

/// The argument contract: no direction, an unknown flag or two
/// directions is a usage error (exit 2) and moves no file.
#[test]
fn migrate_rejects_bad_argument_sets() {
    let home = temp_dir("args");
    let store = TraceStore::open(&home).unwrap();
    store.append(&span("2026-12-10T09:00:00Z", None)).unwrap();
    let before = item_lines(&home);
    for args in [&[] as &[&str], &["--bogus"], &["--forward", "--reverse"]] {
        let out = run_migrate(&home, args);
        assert_eq!(out.status.code(), Some(2), "args {args:?} must exit 2");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage: spiral migrate"),
            "the usage line is in stderr"
        );
    }
    assert_eq!(item_lines(&home), before, "the store is untouched");
    let _ = fs::remove_dir_all(&home);
}

// ---------------------------------------- the schema initialization (#3913)

/// A hand-written v1 span line: no attribution fields - the pre-#106
/// shape, byte-true for a legacy store fixture.
fn legacy_line(ts: &str, kind: &str) -> String {
    let id = span_id("daemon", ts);
    format!(
        r#"{{"v":1,"id":"{id}","ts":"{ts}","item":"octo/sp#106","run":null,"stage":"intake","kind":"{kind}","source":"daemon","factory":"3fa9c1e2b7d0","attrs":{{}}}}"#
    )
}

/// (handoff 6 + 9, pitfalls one and four) A populated legacy store -
/// spans, no marker - upgrades on the first initialization without
/// losing a record, records the current version, and every repeated
/// initialization after the first is a byte-level no-op.
#[test]
fn initialization_upgrades_a_populated_legacy_store_and_is_idempotent() {
    let home = temp_dir("init-legacy");
    // The store's directories only: the legacy fixture writes its v1
    // lines by hand, from before the attribution fields existed.
    TraceStore::open(&home).unwrap();
    let item_dir = home.join("traces").join("octo__sp");
    fs::create_dir_all(&item_dir).unwrap();
    let first = legacy_line("2026-12-10T09:00:00Z", "queued");
    let second = legacy_line("2026-12-10T10:00:00Z", "run_started");
    fs::write(item_dir.join("106.jsonl"), format!("{first}\n{second}\n")).unwrap();

    let (code, report) = report_of(&run_migrate(&home, &["--init"]), "init");
    assert_eq!(code, 0, "initialization is zero on a legacy store");
    assert_eq!(
        report["recorded_before"],
        serde_json::Value::Null,
        "the marker did not exist before"
    );
    assert_eq!(report["recorded_after"], serde_json::json!(2));
    let applied = report["applied"]
        .as_array()
        .map(|applied| applied.to_vec())
        .unwrap_or_default();
    assert_eq!(applied.len(), 1, "the registry's one pending migration ran");
    assert_eq!(applied[0]["from"], serde_json::json!(1));
    assert_eq!(applied[0]["to"], serde_json::json!(2));
    assert_eq!(applied[0]["name"], serde_json::json!("attribution-fields"));
    assert_eq!(applied[0]["changed"], serde_json::json!(2));

    // The data is intact: two spans, the same ids, the new field present.
    let after = item_lines(&home);
    assert_eq!(after.len(), 2, "no record was dropped or added");
    for (before, after_line) in [&first, &second].iter().zip(&after) {
        let before_id = parse_line(before).unwrap().id;
        let after_span = parse_line(after_line).unwrap();
        assert_eq!(after_span.id, before_id, "span ids never change");
        assert_eq!(after_span.source_identity.as_deref(), Some("unknown"));
    }

    // Repeated initialization: identical result, byte-identical store.
    let store_bytes = fs::read_to_string(item_dir.join("106.jsonl")).unwrap();
    let (code, second_report) = report_of(&run_migrate(&home, &["--init"]), "init-again");
    assert_eq!(code, 0);
    assert_eq!(
        second_report["applied"]
            .as_array()
            .map(|applied| applied.len()),
        Some(0),
        "an initialized store applies nothing again"
    );
    assert_eq!(second_report["recorded_before"], serde_json::json!(2));
    assert_eq!(
        fs::read_to_string(item_dir.join("106.jsonl")).unwrap(),
        store_bytes,
        "the second run changed nothing on disk"
    );
    let _ = fs::remove_dir_all(&home);
}

/// (handoff 7, pitfall two) Init on a store that is already current
/// makes no changes and reports no errors - the recorded version, never
/// the store's emptiness, decides. A populated v2 store is proof: the
/// empty-store check would "skip" it just the same, while the version
/// check skips it because there is nothing left to move.
#[test]
fn initialization_on_an_already_current_store_makes_no_changes() {
    let home = temp_dir("init-current");
    {
        // One span through the current code: the line omits
        // `source_identity` (its `None` skips serialisation) - a
        // current-shape store whose marker says v2, so nothing may
        // rewrite it.
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&span("2026-12-10T09:00:00Z", None))
            .map_err(|error| format!("append: {error}"))
            .unwrap_or_else(|report| panic!("{report}"));
    }
    let item_dir = home.join("traces").join("octo__sp");
    let marker = home.join("traces/schema.json");
    fs::write(&marker, r#"{"schema":2}"#).unwrap();
    let before = fs::read_to_string(item_dir.join("106.jsonl")).unwrap();

    let (code, report) = report_of(&run_migrate(&home, &["--init"]), "init-current");
    assert_eq!(code, 0);
    assert_eq!(report["recorded_before"], serde_json::json!(2));
    assert_eq!(report["recorded_after"], serde_json::json!(2));
    assert_eq!(
        report["applied"].as_array().map(|applied| applied.len()),
        Some(0)
    );
    assert_eq!(
        fs::read_to_string(item_dir.join("106.jsonl")).unwrap(),
        before,
        "the populated store stayed byte-identical"
    );
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        r#"{"schema":2}"#,
        "the marker stayed byte-identical"
    );
    let _ = fs::remove_dir_all(&home);
}

/// (handoff 8, pitfall three) A legacy record read through the current
/// field set succeeds: the missing attribution fields ride their
/// documented defaults (the serde defaults), so a store mid-migration
/// never hard-fails a read.
#[test]
fn a_legacy_record_reads_through_the_current_field_set() {
    let line = legacy_line("2026-12-10T09:00:00Z", "queued");
    let parsed = parse_line(&line).map_err(|error| format!("legacy parse: {error}"));
    match parsed {
        Ok(span) => {
            assert_eq!(span.source_identity, None, "the pre-#106 default");
            assert_eq!(span.creator_identity, None);
            assert_eq!(span.kind, "queued");
            assert_eq!(
                span.item.as_ref().map(|item| item.to_string()),
                Some("octo/sp#106".to_string())
            );
        }
        Err(report) => panic!("{report}"),
    }
}

/// An empty store's initialization records the current version with
/// nothing applied - the create-if-absent step lays the marker and
/// touches no spans that do not exist.
#[test]
fn initialization_of_a_fresh_store_records_the_version_without_applying() {
    let home = temp_dir("init-fresh");
    let _store = TraceStore::open(&home).unwrap();
    let (code, report) = report_of(&run_migrate(&home, &["--init"]), "init-fresh");
    assert_eq!(code, 0);
    assert_eq!(report["fresh"], serde_json::json!(true));
    assert_eq!(report["recorded_after"], serde_json::json!(2));
    assert_eq!(
        report["applied"].as_array().map(|applied| applied.len()),
        Some(0)
    );
    assert_eq!(
        fs::read_to_string(home.join("traces/schema.json")).unwrap(),
        r#"{"schema":2}"#
    );
    let _ = fs::remove_dir_all(&home);
}

/// The ingest pass's startup runs the same initialization before its
/// first read or append: a legacy store is upgraded (one stderr line
/// names the from and to versions), and the report follows.
#[test]
fn the_ingest_startup_migrates_before_its_first_read() {
    let home = temp_dir("init-ingest");
    let item_dir = home.join("traces").join("octo__sp");
    fs::create_dir_all(&item_dir).unwrap();
    let first = legacy_line("2026-12-10T09:00:00Z", "queued");
    fs::write(item_dir.join("106.jsonl"), format!("{first}\n")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["ingest", "--daemon-dir", "no-such-daemon-dir"])
        .env("SPIRAL_HOME", &home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        stderr.contains("migrated 1 -> 2") && stderr.contains("attribution-fields"),
        "the startup logs the migration by version: {stderr}"
    );
    let marker = fs::read_to_string(home.join("traces/schema.json")).unwrap();
    assert_eq!(marker, r#"{"schema":2}"#);
    let after = item_lines(&home);
    match after.first() {
        Some(line) => match parse_line(line) {
            Ok(parsed) => assert_eq!(parsed.source_identity.as_deref(), Some("unknown")),
            Err(e) => panic!("the migrated line re-parses: {e}"),
        },
        None => panic!("the store kept its span"),
    }
    let _ = fs::remove_dir_all(&home);
}
