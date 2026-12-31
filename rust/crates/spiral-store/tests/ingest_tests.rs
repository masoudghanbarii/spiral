//! Acceptance tests for the daemon ingest pass (issue #13, ADR-0001 F3):
//! report counts, idempotency, incremental tails, rotation, and the
//! missing-directory behaviour. All fixtures are inline strings written
//! into temporary directories; the real daemon directory is never read.

use serde_json::Value;
use spiral_core::span::{ItemRef, Stage};
use spiral_store::ingest::{ingest_daemon, ingest_daemon_capped, IngestReport, CURSOR_SCHEMA};
use spiral_store::run_logs::snapshot_for_run;
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction, removed on drop -
/// even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-ingest-test-{}-{label}-{id}",
            std::process::id() as u64 + id * 1_000_000,
        ));
        // The system uses process ids again: an old run may have left this one.
        let _ = std::fs::remove_dir_all(&path);
        TempHome { path }
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.path).expect("fresh store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// A fake daemon directory with inline fixture files, removed on drop.
struct TempDaemonDir {
    path: PathBuf,
}

impl TempDaemonDir {
    fn new(label: &str) -> TempDaemonDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-ingest-daemon-{}-{label}-{id}",
            std::process::id() as u64 + id * 1_000_000,
        ));
        // The system uses process ids again: an old run may have left this one.
        let _ = std::fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("logs")).expect("logs dir");
        fs::create_dir_all(path.join("state")).expect("state dir");
        TempDaemonDir { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.path.join(rel);
        fs::create_dir_all(path.parent().expect("has a parent")).expect("parent dir");
        fs::write(path, content).expect("fixture write");
    }
}

impl Drop for TempDaemonDir {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

const RUN_STARTED_OLD: &str = r#"{"ts":"2026-12-08T22:40:00+00:00","kind":"run_started","run_id":7,"repo":"masoudghanbarii/spiral","issue":13,"event":"issues","action":"labeled"}"#;
const SMEE_OPEN: &str = r#"{"ts":"2026-12-08T22:41:00+00:00","kind":"smee_stream_open","url":"https://smee.io/HZvkDPDg9cz1oxxs","pid":7671}"#;
const NOT_JSON: &str = "this line is not json";
const RUN_STARTED_NEW: &str = r#"{"ts":"2026-12-08T22:42:00+00:00","kind":"run_started","run_id":8,"repo":"masoudghanbarii/spiral","issue":13,"event":"issues","action":"opened"}"#;
const LEDGER_DOC: &str = r#"{"deliveries": {}, "runs": [
  {"run_id": 7, "repo": "masoudghanbarii/spiral", "issue": 13, "ts": "2026-12-08T22:40:05+00:00", "status": "success"},
  {"run_id": 9, "repo": "masoudghanbarii/spiral", "issue": 13}
]}"#;

fn setup(rotated: &str, live: &str, ledger: &str) -> (TempHome, TempDaemonDir) {
    let home = TempHome::new("ingest");
    let daemon = TempDaemonDir::new("ingest");
    if !rotated.is_empty() {
        daemon.write("logs/daemon.jsonl.1", rotated);
    }
    if !live.is_empty() {
        daemon.write("logs/daemon.jsonl", live);
    }
    if !ledger.is_empty() {
        daemon.write("state/ledger.json", ledger);
    }
    (home, daemon)
}

fn pass(store: &TraceStore, dir: &Path) -> IngestReport {
    ingest_daemon(store, dir, "unversioned", None).expect("ingest pass succeeds")
}

#[test]
fn first_pass_counts_every_record_and_appends_the_good_ones() {
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("\n{SMEE_OPEN}\n{NOT_JSON}\n{RUN_STARTED_NEW}\n"),
        LEDGER_DOC,
    );
    let store = home.store();
    let report = pass(&store, &daemon.path);

    // Records: 1 rotated line (blank lines are padding) + live blank,
    // smee line and run_started (garbage is an error, still a record read)
    // + 2 ledger rows (one has no usable timestamp).
    assert_eq!(
        report,
        IngestReport {
            read: 1 + 3 + 2,
            appended: 4,
            duplicates: 0,
            parse_errors: 1,
            corrupted_items: 1,
        }
    );

    // The run_started lines landed on the item trace…
    let item = ItemRef::parse("masoudghanbarii/spiral#13").unwrap();
    let trace = store.read_item(&item);
    assert_eq!(trace.spans.len(), 3); // 2 log lines + 1 ledger row
    let started = trace
        .spans
        .iter()
        .find(|s| s.kind == "run_started")
        .expect("run_started spans stored");
    assert_eq!(started.stage, Stage::Build);
    // …the smee span went to the fleet day of its timestamp, without a url.
    assert!(trace.spans.iter().all(|s| !s.attrs.contains_key("url")));
    let fleet = store.read_fleet("2026-12-08");
    assert_eq!(fleet.spans.len(), 1);
    assert_eq!(fleet.spans[0].kind, "smee_stream_open");
    assert!(fleet.spans[0].item.is_none());
    assert!(fleet.spans[0].attrs.get("url").is_none());
}

#[test]
fn a_second_pass_over_the_same_files_appends_zero_spans() {
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n{RUN_STARTED_NEW}\n"),
        LEDGER_DOC,
    );
    let store = home.store();
    let first = pass(&store, &daemon.path);
    assert_eq!(first.appended, 1 + 2 + 1);

    let second = pass(&store, &daemon.path);
    assert_eq!(second.appended, 0, "nothing new to append");
    assert_eq!(second.read, 0, "no log grew and the ledger is unchanged");
    assert_eq!(second.duplicates, 0);
    assert_eq!(second.parse_errors, 0);
}

#[test]
fn newly_appended_lines_are_the_only_new_spans_of_the_next_pass() {
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n"),
        LEDGER_DOC,
    );
    let store = home.store();
    let first = pass(&store, &daemon.path);
    assert_eq!(first.appended, 1 + 1 + 1);

    daemon.write(
        "logs/daemon.jsonl",
        &format!("{SMEE_OPEN}\n{RUN_STARTED_NEW}\n"),
    );
    let second = pass(&store, &daemon.path);
    assert_eq!(second.read, 1, "one new log line; the ledger is unchanged");
    assert_eq!(second.appended, 1, "only the new line was appended");
    assert_eq!(second.duplicates, 0);
    assert_eq!(second.parse_errors, 0);
}

#[test]
fn a_replaced_shorter_log_is_read_from_the_start_without_duplicates() {
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n{NOT_JSON}\n{RUN_STARTED_NEW}\n"),
        LEDGER_DOC,
    );
    let store = home.store();
    assert_eq!(pass(&store, &daemon.path).appended, 4);

    // Rotation-in-place: the live log is replaced by a much shorter file
    // holding old, already-ingested content plus one brand-new line.
    const RUN_STARTED_NEWER: &str = r#"{"ts":"2026-12-08T22:43:00+00:00","kind":"run_finished","run_id":8,"repo":"masoudghanbarii/spiral","issue":13,"status":"success"}"#;
    daemon.write(
        "logs/daemon.jsonl",
        &format!("{RUN_STARTED_NEW}\n{RUN_STARTED_NEWER}\n"),
    );
    let report = pass(&store, &daemon.path);
    assert_eq!(report.read, 2, "the replaced log was read from 0");
    assert_eq!(report.appended, 1, "only the brand-new line was appended");
    assert_eq!(report.duplicates, 1, "the re-read old line is a duplicate");
    assert_eq!(report.parse_errors, 0, "the garbage line is gone");
}

#[test]
fn a_missing_daemon_directory_yields_an_all_zero_report() {
    let home = TempHome::new("missing");
    let store = home.store();
    let nowhere = home.path.join("does-not-exist");
    let report = ingest_daemon(&store, &nowhere, "unversioned", None)
        .expect("a missing dir is not an error");
    assert_eq!(
        report,
        IngestReport {
            read: 0,
            appended: 0,
            duplicates: 0,
            parse_errors: 0,
            corrupted_items: 0,
        }
    );
}

#[test]
fn every_file_missing_counts_zero_but_the_pass_still_succeeds() {
    let (home, daemon) = (
        TempHome::new("empty-files"),
        TempDaemonDir::new("empty-files"),
    );
    // The logs/ and state/ dirs exist but hold no files. An empty ledger
    // document would parse to an object without `runs` - zero rows.
    let store = home.store();
    let report = pass(&store, &daemon.path);
    assert_eq!(
        report,
        IngestReport {
            read: 0,
            appended: 0,
            duplicates: 0,
            parse_errors: 0,
            corrupted_items: 0,
        }
    );
}

#[test]
fn a_partial_final_line_is_left_for_the_next_pass() {
    let (home, daemon) = setup("", "", LEDGER_DOC);
    let store = home.store();
    // Two complete lines and one without its newline, as if the daemon
    // were mid-write.
    daemon.write("logs/daemon.jsonl", &format!("{SMEE_OPEN}\n"));
    daemon.write("logs/daemon.jsonl", &format!("{SMEE_OPEN}\n{{\"ts\":"));
    assert_eq!(pass(&store, &daemon.path).appended, 1 + 1);

    // The line completes; the next pass reads exactly that line.
    daemon.write(
        "logs/daemon.jsonl",
        &format!("{SMEE_OPEN}\n{{\"ts\":\"2026-12-08T22:50:00+00:00\",\"kind\":\"smee_ready\"}}\n"),
    );
    let report = pass(&store, &daemon.path);
    assert_eq!(report.read, 1, "only the completed line was new");
    assert_eq!(report.appended, 1);
    assert_eq!(report.parse_errors, 0);
}

#[test]
fn the_cursor_file_records_one_offset_per_file() {
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n"),
        LEDGER_DOC,
    );
    let store = home.store();
    pass(&store, &daemon.path);
    let text =
        fs::read_to_string(home.path.join("cursors").join("daemon.json")).expect("cursor file");
    let cursors: Value = serde_json::from_str(&text).expect("cursor JSON");
    let cursors = cursors.as_object().expect("cursor object");
    assert_eq!(
        cursors.len(),
        7,
        "three offsets, two log inodes, the ledger fingerprint and the schema marker"
    );
    assert_eq!(
        cursors.get("logs/daemon.jsonl.1").and_then(Value::as_u64),
        Some((RUN_STARTED_OLD.len() + 1) as u64)
    );
    assert_eq!(
        cursors.get("logs/daemon.jsonl").and_then(Value::as_u64),
        Some((SMEE_OPEN.len() + 1) as u64)
    );
    // Issue #90: the cursor file carries its schema so a v1 file can be
    // detected and re-read once.
    assert_eq!(
        cursors.get("schema").and_then(Value::as_u64),
        Some(CURSOR_SCHEMA)
    );
    // Byte offsets cannot resume a rewritten document: it stays at 0.
    assert_eq!(
        cursors.get("state/ledger.json").and_then(Value::as_u64),
        Some(0)
    );
}

#[test]
fn the_ledger_is_read_only_when_it_changed() -> std::io::Result<()> {
    let (home, daemon) = setup("", "", LEDGER_DOC);
    let store = home.store();
    let first = pass(&store, &daemon.path);
    assert!(first.read > 0);
    assert_eq!(pass(&store, &daemon.path), IngestReport::default());

    // The daemon rewrites it by rename: same bytes and time, a new file.
    let path = daemon.path.join("state/ledger.json");
    let modified = fs::metadata(&path)?.modified()?;
    let next = daemon.path.join("state/ledger.tmp");
    fs::write(&next, LEDGER_DOC)?;
    fs::File::options()
        .write(true)
        .open(&next)?
        .set_modified(modified)?;
    fs::rename(&next, &path)?;
    let third = pass(&store, &daemon.path);
    assert_eq!(third.read, first.read, "a replaced ledger is read again");
    assert_eq!(third.appended, 0);
    Ok(())
}

#[test]
fn lines_written_between_a_pass_and_a_rotation_are_not_lost() -> std::io::Result<()> {
    // The rotated file of the generation before is no longer than the one
    // that replaces it, so its position says nothing about the new one.
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n"),
        "",
    );
    let store = home.store();
    assert_eq!(pass(&store, &daemon.path).appended, 2);

    // One more line lands, then the daemon renames the live log over the
    // rotated one and starts a new, longer live log.
    let logs = daemon.path.join("logs");
    daemon.write(
        "logs/daemon.jsonl",
        &format!("{SMEE_OPEN}\n{RUN_STARTED_NEW}\n"),
    );
    fs::rename(logs.join("daemon.jsonl"), logs.join("daemon.jsonl.1"))?;
    let fresh: String = (10..14)
        .map(|s| format!("{{\"ts\":\"2026-12-08T23:00:{s}+00:00\",\"kind\":\"smee_ready\"}}\n"))
        .collect();
    daemon.write("logs/daemon.jsonl", &fresh);

    let report = pass(&store, &daemon.path);
    assert_eq!(report.appended, 1 + 4, "the tail and every new line");
    assert_eq!(report.duplicates, 0, "the consumed prefix is not re-read");
    assert_eq!(report.parse_errors, 0);
    Ok(())
}

#[test]
fn a_missing_live_log_with_only_a_rotated_one_still_ingests() {
    let (home, daemon) = setup(&format!("{RUN_STARTED_OLD}\n"), "", "");
    let store = home.store();
    let report = pass(&store, &daemon.path);
    assert_eq!(
        report,
        IngestReport {
            read: 1,
            appended: 1,
            duplicates: 0,
            parse_errors: 0,
            corrupted_items: 0,
        }
    );
}

#[test]
fn an_unparsable_ledger_counts_one_parse_error_and_never_stops_the_pass() {
    let (home, daemon) = setup("", &format!("{SMEE_OPEN}\n"), "{not json");
    let store = home.store();
    let report = pass(&store, &daemon.path);
    assert_eq!(report.parse_errors, 1);
    assert_eq!(report.read, 1);
    assert_eq!(report.appended, 1);
}

#[test]
fn an_ingest_pass_mirrors_the_daemon_run_logs_into_the_store() {
    // The daemon writes one run log; the pass copies it beside the
    // traces, so the app can tail the store's own copy and never the
    // daemon's directory (issue #82).
    let (home, daemon) = setup("", "", "");
    daemon.write(
        "logs/runs/2026-12-08-224000-run7-slug-i13.log",
        "{\"run\": 7, \"log\": true}\n",
    );
    let store = home.store();
    let report = pass(&store, &daemon.path);
    assert_eq!(report.read + report.appended, 0, "no files were ingested");

    let mirrored = home
        .path
        .join("logs/runs/2026-12-08-224000-run7-slug-i13.log");
    assert_eq!(
        fs::read_to_string(&mirrored).expect("the run log is mirrored"),
        "{\"run\": 7, \"log\": true}\n"
    );

    // The mirror keeps what it already holds: a second pass over an
    // unchanged daemon copies nothing again.
    let second = ingest_daemon(&store, &daemon.path, "unversioned", None).expect("second pass");
    assert_eq!(second.read + second.appended, 0);
}

#[test]
fn a_newer_run_log_is_re_mirrored_by_the_next_pass() {
    let (home, daemon) = setup("", "", "");
    let source = daemon
        .path
        .join("logs/runs/2026-12-08-224000-run7-slug-i13.log");
    daemon.write("logs/runs/2026-12-08-224000-run7-slug-i13.log", "first\n");

    let store = home.store();
    pass(&store, &daemon.path);
    let mirror = home
        .path
        .join("logs/runs/2026-12-08-224000-run7-slug-i13.log");
    assert_eq!(fs::read_to_string(&mirror).expect("mirrored"), "first\n");

    // The source grows; the mtime moves past the mirror's, so the next
    // pass re-copies the file whole.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&source, "first\nsecond\n").expect("the source grows");
    pass(&store, &daemon.path);
    assert_eq!(
        fs::read_to_string(&mirror).expect("re-mirrored"),
        "first\nsecond\n",
        "the mirror follows the grown source"
    );
}

#[test]
fn the_mirror_pass_stamps_how_far_each_run_log_landed() {
    // The snapshot stamp (issue #117): every pass writes, beside the
    // traces, how many bytes of each mirrored run log have landed
    // against the source's - the consumption truth the dashboard and
    // the app read for the finished-run gate.
    let (home, daemon) = setup("", "", "");
    let source = daemon
        .path
        .join("logs/runs/2026-12-08-224000-run7-slug-i13.log");
    daemon.write("logs/runs/2026-12-08-224000-run7-slug-i13.log", "whole\n");

    let store = home.store();
    pass(&store, &daemon.path);
    let stamp_path = home.path.join("cursors").join("run_logs.json");
    let stamp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&stamp_path).expect("the stamp is written"))
            .expect("the stamp parses");
    let entry = &stamp[source.file_name().unwrap().to_str().unwrap()];
    assert_eq!(entry["bytes"], serde_json::json!(6));
    assert_eq!(entry["source_bytes"], serde_json::json!(6));

    // A pass over a grown source re-mirrors it whole and the stamp
    // follows: landed bytes track the copy, never a stale number.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&source, "whole\nmore\n").expect("the source grows");
    pass(&store, &daemon.path);
    let stamp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&stamp_path).expect("the stamp is rewritten"))
            .expect("the stamp parses");
    let entry = &stamp[source.file_name().unwrap().to_str().unwrap()];
    assert_eq!(entry["bytes"], serde_json::json!(11));
    assert_eq!(entry["source_bytes"], serde_json::json!(11));
}

#[test]
fn the_passes_verdict_ask_the_stamp_for_the_run_log_gate() {
    // End to end (issue #117): after a pass that landed the whole log,
    // the run's archived snapshot reads complete; before any pass, the
    // same question reads unavailable - no mirror, nothing consumed.
    let (home, daemon) = setup("", "", "");
    daemon.write(
        "logs/runs/2026-12-08-224000-run7-slug-i13.log",
        "# run 7 repo o/slug issue #13\n",
    );
    let store = home.store();
    let item = ItemRef {
        owner: "o".into(),
        repo: "slug".into(),
        issue: 13,
    };

    let before = snapshot_for_run(&home.path, 7, &item);
    assert_eq!(before, spiral_core::run_summary::Snapshot::absent());
    assert_eq!(
        spiral_core::run_summary::snapshot_status(true, before),
        Some(spiral_core::run_summary::SnapshotStatus::Unavailable),
        "no mirror: the finished run's snapshot is unavailable"
    );

    pass(&store, &daemon.path);
    let after = snapshot_for_run(&home.path, 7, &item);
    assert_eq!(
        after,
        spiral_core::run_summary::Snapshot::observed(true, true),
        "the whole log landed whole: consumed"
    );
    assert_eq!(
        spiral_core::run_summary::snapshot_status(true, after),
        Some(spiral_core::run_summary::SnapshotStatus::Complete)
    );
}

#[test]
fn a_daemon_without_run_logs_mirrors_nothing() {
    let (home, daemon) = setup("", "", "");
    let store = home.store();
    pass(&store, &daemon.path);
    assert!(
        !home.path.join("logs").exists()
            || fs::read_dir(home.path.join("logs/runs"))
                .map(|entries| entries.count() == 0)
                .unwrap_or(true),
        "no run logs, no mirror rows"
    );
}

// -----------------------------------------------------------------------
// Issue #220: bounded log reads, atomic cursor writes and cursor-read
// error differentiation.
// -----------------------------------------------------------------------

/// One distinct, fixed-width record per `i`: equal-length lines make the
/// byte-cap arithmetic exact (the counter rides the URL string, never a
/// bare JSON number - `000051` is not a legal JSON integer).
fn bounded_record(i: usize) -> String {
    format!(
        r#"{{"ts":"2026-12-08T22:{:02}:{:02}+00:00","kind":"smee_stream_open","url":"https://smee.io/x{:03}","pid":7671}}"#,
        (i / 60) % 60,
        i % 60,
        i
    )
}

#[test]
fn a_log_bigger_than_the_pass_cap_reads_bounded_and_resumes() {
    let total = 51; // 3 caps of 17 lines each, with one remainder batch
    let one = bounded_record(0);
    let lines: Vec<String> = (0..total).map(bounded_record).collect();
    let line_len = one.len() + 1; // + the newline
    let cap = (line_len * 17) as u64;

    let (home, daemon) = setup("", "", "");
    let store = home.store();
    let mut whole = String::new();
    for line in &lines {
        whole.push_str(line);
        whole.push('\n');
    }
    daemon.write("logs/daemon.jsonl", &whole);

    // A cap of exactly 17 lines reads exactly 17 complete lines per pass;
    // the window never holds more than the cap.
    let first = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("a bounded pass succeeds");
    assert_eq!(first.read, 17, "the cap bound the pass");
    assert_eq!(first.appended, 17);
    assert_eq!(first.parse_errors, 0);

    let second = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("the resume pass succeeds");
    assert_eq!(second.read, 17, "the next window starts at the cursor");
    assert_eq!(second.appended, 17);

    // The rest of the log (17 more lines) plus a final empty pass: the
    // store ends up holding every record exactly once.
    let third = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("the tail pass succeeds");
    assert_eq!(third.read, total - 34);
    let final_pass = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("the settled pass succeeds");
    assert_eq!(final_pass.read, 0, "cursor consumed the whole log");
    assert_eq!(final_pass.appended, 0, "idempotent across the windows");

    // The kind carries no issue: every record lands in the fleet file.
    let trace = store.read_fleet("2026-12-08");
    assert_eq!(trace.spans.len(), total, "no record lost to the cap");
    assert_eq!(trace.parse_errors, 0);
}

#[test]
fn the_cap_cut_inside_one_line_skips_it_and_the_pass_recovers() {
    // A pathological log whose single line is far bigger than the cap:
    // two capped passes skip the oversized head (one counted error per
    // bounded window), then the remainder parses and the cursor lands at
    // the end of the file - progress never stalls, memory stays bounded.
    let (home, daemon) = setup("", "", "");
    let store = home.store();
    let giant = format!("{}x\n", "x".repeat(600));
    let record = format!("{}\n", SMEE_OPEN);
    daemon.write("logs/daemon.jsonl", &format!("{giant}{record}"));

    let cap = 500u64;
    let first = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("the skip pass succeeds");
    assert_eq!(
        first.parse_errors, 1,
        "the oversized window is one lost record"
    );
    assert_eq!(first.appended, 0);

    let second = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("the recovery pass succeeds");
    assert_eq!(
        second.parse_errors, 1,
        "the line's remainder is one further error, then the record"
    );
    assert_eq!(second.appended, 1, "the valid record still appends");

    let settled = ingest_daemon_capped(&store, &daemon.path, "unversioned", cap, None)
        .expect("the settled pass succeeds");
    assert_eq!(settled.read, 0, "the cursor reached the end of the file");

    let text =
        fs::read_to_string(home.path.join("cursors").join("daemon.json")).expect("cursor file");
    let cursor = (text.trim().parse::<serde_json::Value>()).expect("cursor JSON");
    assert_eq!(
        cursor.get("logs/daemon.jsonl").and_then(Value::as_u64),
        Some((giant.len() + record.len()) as u64),
        "the cursor sits exactly at the end of the file"
    );
}

/// Issue #220's crash-during-write regression: a pass that cannot write
/// its cursors (a read-only cursors directory stands in for the crash)
/// must surface the error and leave the previous cursors whole - no
/// truncated document, no stray temporary file.
#[test]
fn a_failed_cursor_write_leaves_the_previous_cursors_whole() {
    use std::os::unix::fs::PermissionsExt;

    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n"),
        "",
    );
    let store = home.store();
    pass(&store, &daemon.path);
    let cursor_path = home.path.join("cursors").join("daemon.json");
    let before = fs::read_to_string(&cursor_path).expect("cursor written by the first pass");

    // The crash stand-in: the directory refuses every new file, so the
    // atomic write cannot land its temporary file.
    let dir = home.path.join("cursors");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("chmod the cursors dir");
    let err = ingest_daemon(&store, &daemon.path, "unversioned", None)
        .expect_err("the pass must surface the write error, not swallow it");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");

    // Original file intact, no partial file at the target path, no
    // temporary residue.
    let after = fs::read_to_string(&cursor_path).expect("the old cursor survives");
    assert_eq!(after, before, "the previous cursors are untouched");
    let residue: Vec<String> = fs::read_dir(&dir)
        .expect("the dir is readable")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        residue.iter().all(|name| !name.contains(".tmp")),
        "no temporary file remains: {residue:?}"
    );

    // Recovered: the directory writable again, the next pass writes a
    // fresh cursor and stays atomic (mode 0600, whole JSON).
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod back");
    pass(&store, &daemon.path);
    let recovered: Value =
        serde_json::from_str(&fs::read_to_string(&cursor_path).expect("recovered cursor"))
            .expect("the recovered cursor is whole JSON");
    assert!(recovered.get("schema").is_some());
    let mode = fs::metadata(&cursor_path)
        .expect("cursor metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "the cursor file stays owner-only");
}

/// Issue #220's error-differentiation regression: an unreadable cursor
/// file is surfaced (permission denied) and never resets the positions.
#[test]
fn an_unreadable_cursor_file_is_surfaced_not_reset() {
    use std::os::unix::fs::PermissionsExt;

    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n"),
        "",
    );
    let store = home.store();
    pass(&store, &daemon.path);
    let cursor_path = home.path.join("cursors").join("daemon.json");
    let before = fs::read_to_string(&cursor_path).expect("cursor written by the first pass");

    fs::set_permissions(&cursor_path, fs::Permissions::from_mode(0o000))
        .expect("unwrite the cursor for the test");
    let err = ingest_daemon(&store, &daemon.path, "unversioned", None)
        .expect_err("a permission-denied cursor read must surface, not reset");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
    fs::set_permissions(&cursor_path, fs::Permissions::from_mode(0o600))
        .expect("restore the cursor for cleanup");

    let after = fs::read_to_string(&cursor_path).expect("the cursor survives the failed pass");
    assert_eq!(after, before, "the failed pass did not reset the cursor");

    // The stored spans survived unchanged: nothing was re-ingested from
    // a blank cursor, the pass only refused to guess.
    let trace = store.read_item(&"masoudghanbarii/spiral#13".parse().unwrap());
    assert_eq!(trace.spans.len(), 1, "no duplicate re-ingest happened");
}

/// A malformed cursor document is an `InvalidData` error, never a silent
/// blanking (issue #220): only a *missing* cursor file is the reset
/// condition.
#[test]
fn a_corrupt_cursor_file_is_an_error_that_does_not_reset() {
    let (home, daemon) = setup(
        &format!("{RUN_STARTED_OLD}\n"),
        &format!("{SMEE_OPEN}\n"),
        "",
    );
    fs::create_dir_all(home.path.join("cursors")).expect("cursors dir");
    fs::write(home.path.join("cursors").join("daemon.json"), "{not json").expect("corrupt write");
    let store = home.store();

    let err = ingest_daemon(&store, &daemon.path, "unversioned", None)
        .expect_err("a corrupt cursor must surface");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
    assert_eq!(
        fs::read_to_string(home.path.join("cursors").join("daemon.json"))
            .expect("the file survives"),
        "{not json",
        "the corrupt cursor was not silently blanked or rewritten"
    );
}
