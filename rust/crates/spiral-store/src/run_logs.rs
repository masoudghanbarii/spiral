//! spiral_store::run_logs — the daemon's per-run log files (ADR-0001
//! A4, issue #30). The issue-agent daemon writes each agent run's JSON
//! output to `<daemon_dir>/logs/runs/<timestamp>-run<run>-<slug>-i<issue>.log`.
//! The app's Run tab reads that log through this module: find the
//! newest log for one run of one work item ([`find_run_log`]), then
//! tail it in bounded reads that never split a line
//! ([`tail_lines`]). Which daemon home the app looks under it resolves
//! itself ([`daemon_home`]), the same way `spiral serve` and
//! `spiral ingest` resolve theirs (ADR-0001 F3).
//!
//! File I/O only (ADR-0001 D2): bytes and names in, bytes and names
//! out — the parsing into transcript blocks is `spiral-core`'s
//! `transcript` module.

use spiral_core::transcript::run_log_name_matches;
use std::env;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The directory under the daemon home that holds the run logs.
const RUNS: &str = "logs/runs";

/// The newest run-log file for one run of one work item (ADR-0001 A4):
/// the matching file under `logs/runs/` whose modification time is the
/// newest, ties cut by the greater name (the daemon's names start with
/// a timestamp, so an even tie still prefers the newer run log).
/// `None` — also when the daemon directory or the runs directory does
/// not exist, or when nothing matches — reads as "no transcript for
/// this run".
pub fn find_run_log(daemon_dir: &Path, run: u64, issue: u64) -> Option<PathBuf> {
    let entries = fs::read_dir(daemon_dir.join(RUNS)).ok()?;
    let mut best: Option<(fs::Metadata, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !run_log_name_matches(&name, run, issue) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let path = entry.path();
        let newer = match &best {
            None => true,
            Some((incumbent, incumbent_path)) => {
                match (metadata.modified().ok(), incumbent.modified().ok()) {
                    (Some(mtime), Some(incumbent_mtime)) => match mtime.cmp(&incumbent_mtime) {
                        std::cmp::Ordering::Equal => path.file_name() > incumbent_path.file_name(),
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Less => false,
                    },
                    // One side has no time: the name cuts the tie.
                    _ => path.file_name() > incumbent_path.file_name(),
                }
            }
        };
        if newer {
            best = Some((metadata, path));
        }
    }
    best.map(|(_, path)| path)
}

/// Tail a run log (ADR-0001 A4, issue #30): complete lines only, at
/// most `max_bytes` bytes read per call, from the byte offset up. The
/// last line is partial — the writer is mid-line — until it is closed
/// by a `\n`, so it is *not* returned and the returned offset is the
/// start of that partial line: the next call with the returned offset
/// resumes exactly there and returns the line once it is complete. The
/// first read starts at offset 0 (the file's start).
pub fn tail_lines(path: &Path, from_offset: u64, max_bytes: u64) -> io::Result<(Vec<String>, u64)> {
    let mut file = fs::File::open(path)?;
    // A file that shrank past the offset (a rewritten log): resume at
    // its end rather than inventing a negative span.
    let len = file.metadata()?.len();
    let from_offset = from_offset.min(len);
    file.seek(SeekFrom::Start(from_offset))?;

    let mut read: Vec<u8> = Vec::with_capacity(1024);
    let mut buffer = [0u8; 8192];
    while (read.len() as u64) < max_bytes {
        let want = (max_bytes - read.len() as u64).min(buffer.len() as u64) as usize;
        let bytes = file.read(&mut buffer[..want])?;
        if bytes == 0 {
            break;
        }
        read.extend_from_slice(&buffer[..bytes]);
    }

    // Whole lines only: everything up to (and past) the last `\n`. What
    // is left over — at most `max_bytes` of a line, or the file's tail —
    // stays unread, and the offset says where it waits.
    let mut lines: Vec<String> = Vec::new();
    let mut complete = 0u64;
    let mut start = 0usize;
    for (index, &byte) in read.iter().enumerate() {
        if byte == b'\n' {
            lines.push(String::from_utf8_lossy(&read[start..index]).into_owned());
            complete += (index + 1 - start) as u64;
            start = index + 1;
        }
    }
    Ok((lines, from_offset + complete))
}

/// The daemon home (ADR-0001 F3): the `ISSUE_AGENT_DIR` environment
/// override, then the conventional homes — the first candidate that
/// exists as a directory wins. `None` when no candidate exists: the
/// app's Run tab then reads every run as "no transcript".
pub fn daemon_home() -> Option<PathBuf> {
    let env = |key: &str| env::var(key).ok().filter(|value| !value.is_empty());
    [
        env("ISSUE_AGENT_DIR"),
        Some(home_expand("~/repositories/issue-agent")),
        Some(home_expand("~/issue-agent")),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .find(|candidate| candidate.is_dir())
}

/// `~/…` to `$HOME/…` (`ADR-0001 F3`'s home expansion, as `spiral
/// serve` spells it). An unknown home keeps the tilde.
fn home_expand(path: &str) -> String {
    match (path.strip_prefix("~/"), env::var("HOME")) {
        (Some(rest), Ok(home)) if !home.is_empty() => format!("{home}/{rest}"),
        _ => path.to_string(),
    }
}
