//! Acceptance tests for the daemon run logs (issue #30, ADR-0001 A4):
//! finding the newest log of one run of one work item under
//! `logs/runs/`, and tailing a log in bounded reads that never return
//! a partial line and resume exactly from the returned offset.
//! Every fixture is written to a fresh temporary daemon home; no real
//! run log is ever read.

use spiral_store::run_logs::{daemon_home, find_run_log, tail_lines};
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

#[test]
fn find_run_log_finds_the_acceptance_run_and_rejects_others() {
    let daemon = TempDaemon::open();
    let log = daemon.write(ACCEPTANCE, "{\"type\":\"run_started\"}\n");

    assert_eq!(find_run_log(daemon.home(), 11, 7), Some(log));
    // The acceptance case's second half: run 1 must not match run 11.
    assert_eq!(find_run_log(daemon.home(), 1, 7), None);
    // A different issue is not this run's transcript either.
    assert_eq!(find_run_log(daemon.home(), 11, 8), None);
    // … and a run that was never written is simply not there.
    assert_eq!(find_run_log(daemon.home(), 12, 7), None);
}

#[test]
fn find_run_log_picks_the_newest_matching_file() {
    let daemon = TempDaemon::open();
    // Two logs of the same run: the newer one wins — written later, so
    // its modification time is the newer (and its name, built on a
    // later day, breaks even an exact tie in its favour).
    let _older = daemon.write("20261210T000000Z-run3-widget-i4.log", "older\n");
    let newer = daemon.write("20261211T000000Z-run3-widget-i4.log", "newer\n");
    // Sibling runs and other issues only exist to be ignored.
    daemon.write("20261211T000000Z-run4-widget-i4.log", "next run\n");
    daemon.write("20261211T000000Z-run3-widget-i9.log", "other issue\n");

    assert_eq!(find_run_log(daemon.home(), 3, 4), Some(newer));
    // Sibling runs and other issues are found only under their own
    // (run, issue) keys — the name matcher decides, not a loose prefix.
    assert!(find_run_log(daemon.home(), 4, 4).is_some());
    assert!(find_run_log(daemon.home(), 3, 9).is_some());
}

#[test]
fn find_run_log_answers_none_without_a_runs_directory() {
    let daemon = TempDaemon::open();
    fs::remove_dir_all(daemon.runs()).expect("removed");
    assert_eq!(find_run_log(daemon.home(), 11, 7), None);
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
fn daemon_home_resolves_the_environment_override_first() {
    // The env override wins over the conventional homes.
    let daemon = TempDaemon::open();
    std::env::set_var("ISSUE_AGENT_DIR", daemon.home());
    assert_eq!(daemon_home(), Some(daemon.0.clone()));

    // A pointer to nowhere falls through: whatever comes back exists
    // as a directory (a conventional home on this machine) or nothing
    // does at all.
    std::env::set_var("ISSUE_AGENT_DIR", "/nonexistent-spiral-dir");
    if let Some(found) = daemon_home() {
        assert!(found.is_dir());
    }
    std::env::remove_var("ISSUE_AGENT_DIR");
}
