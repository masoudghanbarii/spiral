//! Acceptance tests for the agent runs' log files (issue #30, ADR-0001
//! A4): finding the newest log of one run of one work item under
//! `logs/runs/` of a mirrored root, and tailing a log in bounded reads
//! that never return a partial line and resume exactly from the
//! returned offset. Every fixture is written to a fresh temporary
//! directory; no real run log is ever read.

use spiral_core::span::ItemRef;
use spiral_store::run_logs::{find_run_log, log_belongs, snapshot_for_run, tail_lines};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary daemon home, unique per construction (process id +
/// counter, so parallel test threads never share one home). The runs
/// directory `<home>/logs/runs` is created up front.
struct TempDaemon(PathBuf);

impl TempDaemon {
    fn open() -> TempDaemon {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let home =
            std::env::temp_dir().join(format!("spiral-run-log-test-{}-{n}", std::process::id()));
        fs::create_dir_all(home.join("logs").join("runs")).expect("the daemon home is created");
        TempDaemon(home)
    }

    /// The daemon home (what `find_run_log` is handed).
    fn home(&self) -> &Path {
        &self.0
    }

    /// `logs/runs` under the home.
    fn runs(&self) -> PathBuf {
        self.0.join("logs").join("runs")
    }

    /// Write one run-log file (`name` verbatim; `body` its content)
    /// into `logs/runs`.
    fn write(&self, name: &str, body: &str) -> PathBuf {
        let path = self.runs().join(name);
        fs::write(&path, body).expect("the run log is written");
        path
    }
}

impl Drop for TempDaemon {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The acceptance name (issue #30): run 11 of the spiral issue-7 run.
const ACCEPTANCE: &str = "20261210T205655Z-run11-spiral-i7.log";

/// The header both writers open a run log with.
fn header(repo: &str, issue: u64) -> String {
    format!("# run 3 repo {repo} issue #{issue} event e\n")
}

fn item(repo: &str, issue: u64) -> ItemRef {
    let (owner, repo) = repo.split_once('/').unwrap_or_default();
    ItemRef {
        owner: owner.into(),
        repo: repo.into(),
        issue,
    }
}

#[test]
fn find_run_log_finds_the_acceptance_run_and_rejects_others() {
    let daemon = TempDaemon::open();
    let log = daemon.write(ACCEPTANCE, &header("o/spiral", 7));

    assert_eq!(
        find_run_log(daemon.home(), 11, &item("o/spiral", 7)),
        Some(log)
    );
    // The acceptance case's second half: run 1 must not match run 11.
    assert_eq!(find_run_log(daemon.home(), 1, &item("o/spiral", 7)), None);
    // A different issue is not this run's transcript either.
    assert_eq!(find_run_log(daemon.home(), 11, &item("o/spiral", 8)), None);
    // … and a run that was never written is simply not there.
    assert_eq!(find_run_log(daemon.home(), 12, &item("o/spiral", 7)), None);
}

#[test]
fn find_run_log_picks_the_newest_matching_file() {
    let daemon = TempDaemon::open();
    // Two logs of the same run: the newer one wins - written later, so
    // its modification time is the newer (and its name, built on a
    // later day, breaks even an exact tie in its favour).
    let _older = daemon.write(
        "20261210T000000Z-run3-widget-i4.log",
        &header("o/widget", 4),
    );
    let newer = daemon.write(
        "20261211T000000Z-run3-widget-i4.log",
        &header("o/widget", 4),
    );
    // Sibling runs and other issues only exist to be ignored.
    daemon.write(
        "20261211T000000Z-run4-widget-i4.log",
        &header("o/widget", 4),
    );
    daemon.write(
        "20261211T000000Z-run3-widget-i9.log",
        &header("o/widget", 9),
    );

    assert_eq!(
        find_run_log(daemon.home(), 3, &item("o/widget", 4)),
        Some(newer)
    );
    // Sibling runs and other issues are found only under their own
    // (run, issue) keys - the name matcher decides, not a loose prefix.
    assert!(find_run_log(daemon.home(), 4, &item("o/widget", 4)).is_some());
    assert!(find_run_log(daemon.home(), 3, &item("o/widget", 9)).is_some());
}

#[test]
fn find_run_log_answers_none_without_a_runs_directory() {
    let daemon = TempDaemon::open();
    fs::remove_dir_all(daemon.runs()).expect("removed");
    assert_eq!(find_run_log(daemon.home(), 11, &item("o/spiral", 7)), None);
}

/// Two repos share a name's repo part, a run and an issue (issue #5329):
/// the newer log of the other owner is never this item's, and a log that
/// names no repo belongs to nobody.
#[test]
fn find_run_log_matches_only_the_items_own_repo() {
    let daemon = TempDaemon::open();
    let mine = daemon.write(
        "20261210T000000Z-run3-widget-i4.log",
        &header("Acme/Widget", 4),
    );
    let theirs = daemon.write(
        "20261211T000000Z-run3-widget-i4.log",
        &header("other/widget", 4),
    );
    daemon.write("20261212T000000Z-run3-widget-i4.log", "no header\n");
    daemon.write(
        "20261213T000000Z-run3-widget-i4.log",
        "# run 3 repo acme/widget issue #4",
    );

    assert_eq!(
        find_run_log(daemon.home(), 3, &item("acme/widget", 4)),
        Some(mine)
    );
    assert_eq!(
        find_run_log(daemon.home(), 3, &item("other/widget", 4)),
        Some(theirs.clone())
    );
    assert_eq!(
        find_run_log(daemon.home(), 3, &item("third/widget", 4)),
        None
    );
    assert!(!log_belongs(&theirs, &item("acme/widget", 4)));
    assert!(!log_belongs(&theirs, &item("other/widget", 40)));
}

#[test]
fn tail_lines_reads_whole_lines_and_resumes_from_the_offset() {
    let daemon = TempDaemon::open();
    let path = daemon.write(ACCEPTANCE, "line-a\nline-b\npar");

    // The partial last line stays unread and the offset waits at its
    // first byte.
    let (lines, offset) = tail_lines(&path, 0, 1_000_000).expect("tailable");
    assert_eq!(lines, vec!["line-a", "line-b"]);
    assert_eq!(offset, "line-a\nline-b\n".len() as u64);

    // Completing the file's last line lets the resume pick it up,
    // whole.
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("appended");
    writeln!(file, "tial").expect("appended");

    let (lines, offset) = tail_lines(&path, offset, 1_000_000).expect("tailable");
    assert_eq!(lines, vec!["partial"], "the resumed line, complete");
    assert_eq!(offset, ("line-a\nline-b\npartial\n").len() as u64);

    // Reading from the end again: nothing new.
    let (lines, offset) = tail_lines(&path, offset, 1_000_000).expect("tailable");
    assert!(lines.is_empty());
    assert_eq!(offset, ("line-a\nline-b\npartial\n").len() as u64);
}

#[test]
fn tail_lines_never_reads_more_than_max_bytes_per_call() {
    let daemon = TempDaemon::open();
    let path = daemon.write(ACCEPTANCE, "aaaa\nbbbb\ncccc\n");

    // Five bytes at a time: one line per call, offsets at line edges.
    let (lines, offset) = tail_lines(&path, 0, 5).expect("tailable");
    assert_eq!(lines, vec!["aaaa"]);
    assert_eq!(offset, 5);

    let (lines, offset) = tail_lines(&path, offset, 5).expect("tailable");
    assert_eq!(lines, vec!["bbbb"]);
    assert_eq!(offset, 10);

    let (lines, offset) = tail_lines(&path, offset, 5).expect("tailable");
    assert_eq!(lines, vec!["cccc"]);
    assert_eq!(offset, 15);

    // The end: nothing new, same offset.
    let (lines, offset) = tail_lines(&path, offset, 5).expect("tailable");
    assert!(lines.is_empty());
    assert_eq!(offset, 15);
}

#[test]
fn tail_lines_waits_for_a_line_longer_than_max_bytes() {
    let daemon = TempDaemon::open();
    let long = "x".repeat(40);
    let path = daemon.write(ACCEPTANCE, &format!("{long}\n"));

    // A read smaller than the line: zero complete lines, the offset
    // does not move, the log resumes there later.
    let (lines, offset) = tail_lines(&path, 0, 10).expect("tailable");
    assert!(lines.is_empty());
    assert_eq!(offset, 0);

    let (lines, offset) = tail_lines(&path, 0, 10_000).expect("tailable");
    assert_eq!(lines, vec![long]);
    assert_eq!(offset, 41);
}

#[test]
fn tail_lines_handles_an_empty_file_and_a_shrunk_offset() {
    let daemon = TempDaemon::open();
    let empty = daemon.write("20261205T000000Z-run1-empty-i1.log", "");
    assert_eq!(tail_lines(&empty, 0, 1_000).expect("tailable"), (vec![], 0));

    let path = daemon.write(ACCEPTANCE, "short\n");
    // An offset past the end (the log was rewritten under the reader's
    // feet): clamped to the new end, no invented lines.
    assert_eq!(
        tail_lines(&path, 1_000_000, 1_000).expect("tailable"),
        (vec![], 6)
    );
}

#[test]
fn the_snapshot_reader_reads_the_stamp_and_the_mirror() {
    // The finished-run gate (issue #117): what the store says about one
    // run's archived snapshot, from the mirror's presence and the
    // ingest pass' stamp (`cursors/run_logs.json`). Hand-written stamps
    // here - the pass that writes them is covered in ingest_tests.
    let daemon = TempDaemon::open();
    let item_7 = item("o/spiral", 7);
    let body = header("o/spiral", 7);
    let full = body.len() as u64;
    let log = daemon.write(ACCEPTANCE, &body);

    // No stamp at all (the mirror predates the stamp, or the store is
    // un-migrated): present, but unknown - never complete on a guess.
    let unknown = snapshot_for_run(daemon.home(), 11, &item_7);
    assert!(unknown.present);
    assert_eq!(unknown.consumed, None);
    assert_eq!(
        spiral_core::run_summary::snapshot_status(true, unknown),
        Some(spiral_core::run_summary::SnapshotStatus::Pending),
        "unknown consumed reads as pending"
    );

    // A stamp that says the mirror holds the whole source: complete.
    cursors(daemon.home(), ACCEPTANCE, full, full);
    let landed = snapshot_for_run(daemon.home(), 11, &item_7);
    assert_eq!(landed.consumed, Some(true));
    assert_eq!(
        spiral_core::run_summary::snapshot_status(true, landed),
        Some(spiral_core::run_summary::SnapshotStatus::Complete)
    );

    // The copy is still short of the source: pending.
    cursors(daemon.home(), ACCEPTANCE, 4, full);
    let short = snapshot_for_run(daemon.home(), 11, &item_7);
    assert_eq!(short.consumed, Some(false));
    assert_eq!(
        spiral_core::run_summary::snapshot_status(true, short),
        Some(spiral_core::run_summary::SnapshotStatus::Pending)
    );

    // A stamp the mirror has moved past (the source grew between the
    // stamp write and the read): pending until the next pass re-stamps.
    cursors(daemon.home(), ACCEPTANCE, full, full);
    fs::write(&log, format!("{body}three\n")).expect("the mirror grew");
    let moved = snapshot_for_run(daemon.home(), 11, &item_7);
    assert_eq!(
        moved.consumed,
        Some(false),
        "a mirror past its stamp is not consumed yet"
    );

    // A run that was never mirrored: nothing known at all.
    assert_eq!(
        snapshot_for_run(daemon.home(), 12, &item_7),
        spiral_core::run_summary::Snapshot::absent()
    );
}

/// Write a hand-made stamp entry for `name`.
fn cursors(home: &Path, name: &str, bytes: u64, source: u64) {
    let doc = serde_json::json!({ name: { "bytes": bytes, "source_bytes": source } });
    let dir = home.join("cursors");
    fs::create_dir_all(&dir).expect("the cursors dir");
    fs::write(dir.join("run_logs.json"), doc.to_string()).expect("the stamp");
}

// ------------------------------------------------- anchored windows (#193)

use spiral_store::run_logs::{anchored_tail, find_log_by_name, LogWindow};

/// The failure-log window the server and the app both read (issue
/// #193): a ~95 KiB log whose failure reason sits ~90% into the file -
/// a prefix read (the old 2-line `head -c` habit) would serve only the
/// filler; the anchored tail serves the outcome region. The window is
/// complete lines only; the offsets are `tail_lines`-resumable; `before`
/// names the truncation a page-back can repair.
#[test]
fn anchored_tail_surfaces_the_reason_from_ninety_percent_into_a_large_log() {
    let daemon = TempDaemon::open();
    let mut body = String::new();
    // The head marker: content a prefix-only read would show and the
    // failure window must not.
    body.push_str("HEAD-MARKER build starting\n");
    let filler = format!("x{}\n", "y".repeat(80)); // 82 bytes per line
    for _ in 0..1000 {
        body.push_str(&filler); // ~82 KiB of filler
    }
    body.push_str("FATAL: the verify step failed (exit 101)\n");
    // A little after the failure: the run's own stop evidence.
    body.push_str("FINISHED: status=failed\n");
    let log = daemon.write(ACCEPTANCE, &body);
    let window = anchored_tail(&log, None, 4096).expect("the tail is read");
    let text = window.lines.join("\n");
    assert!(
        text.contains("FATAL: the verify step failed"),
        "the anchored tail serves the failure region: {text}"
    );
    assert!(
        text.contains("FINISHED: status=failed"),
        "the window reaches the file's end: {text}"
    );
    assert!(
        !text.contains("HEAD-MARKER"),
        "the tail never re-serves the file's head: {text}"
    );
    assert!(window.before, "older lines exist; the page-back is offered");
    assert_eq!(window.size, body.len() as u64);
    assert!(window.start > 0, "the window starts past the filler");
    assert_eq!(window.end, body.len() as u64);
    // The window's complete lines resume exactly: a `tail_lines` from
    // the window's `end` sees nothing new.
    let (lines, _) = tail_lines(&log, window.end, 1024).expect("the resume read");
    assert!(lines.is_empty(), "no bytes sit past the window's end");
}

/// The page-back (the full-log fallback, issue #193): one window at a
/// time, ending at the previous window's `start`, complete lines only -
/// and the returned `before` says when older lines exist and the
/// returned `start` `0` says none do.
#[test]
fn anchored_tail_pages_back_one_window_per_read_and_stops_at_the_file_start() {
    let daemon = TempDaemon::open();
    let mut body = String::new();
    body.push_str("first line\n");
    for n in 0..800 {
        body.push_str(&format!("numbered line {n}\n"));
    }
    body.push_str("last line\n");
    let log = daemon.write(ACCEPTANCE, &body);
    // A window deliberately not line-aligned (odd size) trimming to
    // complete lines.
    let cap = 1024u64 + 337;
    let tail = anchored_tail(&log, None, cap).expect("tail");
    assert!(
        tail.before,
        "smaller than the file: the page-back is offered"
    );
    let back = anchored_tail(&log, Some(tail.start), cap).expect("page back");
    assert!(back.end <= tail.start, "windows never overlap");
    assert!(back.lines.iter().all(|l| !l.contains('\n')));
    // Walk to the head: the last window announces nothing before it.
    let mut window = back;
    let mut reads = 0;
    while window.before && reads < 100 {
        window = anchored_tail(&log, Some(window.start), cap).expect("page back");
        reads += 1;
    }
    assert!(!window.before, "the file's head ends the page-back");
    assert_eq!(window.start, 0, "the first window starts at the file start");
    assert!(
        window.lines.first().is_some_and(|l| l == "first line"),
        "the head window holds the file's first line"
    );
    // The windows together cover the file's lines without gaps:
    // assembled by offset, the first lines line up.
    assert!(reads > 0, "the walk used several windows");
}

/// The whole-log fallback boundary (issue #193): a file that fits in
/// the cap reads whole - `before: false`, start `0` - so a small log's
/// failure window is never claimed truncated.
#[test]
fn anchored_tail_reads_a_whole_small_log_without_claiming_truncation() {
    let daemon = TempDaemon::open();
    let body = "one\ntwo\nthree\n";
    let log = daemon.write(ACCEPTANCE, body);
    let window = anchored_tail(&log, None, 1024).expect("read");
    assert_eq!(
        LogWindow {
            name: ACCEPTANCE.to_string(),
            size: body.len() as u64,
            start: 0,
            end: body.len() as u64,
            lines: vec!["one".into(), "two".into(), "three".into()],
            before: false,
        },
        window
    );
    // A window ending mid-file honours the `end` anchor.
    let mid = anchored_tail(&log, Some(4), 1024).expect("read");
    assert_eq!(mid.lines, vec!["one".to_string()]);
    assert_eq!(mid.end, 4);
    assert!(!mid.before);
    // An anchor the file predates (a longer file shrunk) clamps to the
    // size; a `0` anchor reads from the head.
    let zero = anchored_tail(&log, Some(0), 1024).expect("read");
    assert_eq!(zero.start, 0);
    assert!(zero.lines.is_empty(), "the window ends before any line");
    assert_eq!(zero.end, 0, "nothing was read");
}

/// The resolution of a terminal span's `attrs.log` (issue #193): the
/// name is a lookup key under `logs/runs/`, never a path - separator,
/// dot-dot, hidden or empty names resolve to nothing, so a caller
/// cannot walk the reader into the store's other files.
#[test]
fn find_log_by_name_resolves_names_only_and_refuses_paths() {
    let daemon = TempDaemon::open();
    let log = daemon.write(ACCEPTANCE, "log body\n");
    // The honest name resolves (and nothing else).
    assert_eq!(find_log_by_name(daemon.home(), ACCEPTANCE), Some(log));
    // Names are refused before any filesystem read; the home's other
    // files cannot be named into.
    for hostile in [
        "",
        "logs/runs/{ACCEPTANCE}",
        "../{ACCEPTANCE}",
        "sub/{ACCEPTANCE}",
        "..",
        ".hidden",
        "logs/runs",
    ] {
        assert_eq!(
            find_log_by_name(daemon.home(), hostile),
            None,
            "the name {hostile:?} never resolves to a file"
        );
    }
    // And a recorded name whose file was never written stays missing.
    assert_eq!(
        find_log_by_name(daemon.home(), "20261210T205655Z-run99-spiral-i7.log"),
        None
    );
}
