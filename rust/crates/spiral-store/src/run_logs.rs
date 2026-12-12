//! spiral_store::run_logs — the agent runs' per-run log files (ADR-0001
//! A4, issue #30). The issue-agent daemon writes each agent run's JSON
//! output to `<daemon_dir>/logs/runs/<timestamp>-run<run>-<slug>-i<issue>.log`;
//! `spiral ingest` mirrors those files into the trace store's own
//! `logs/runs/` (issue #82), and the app's Run tab tails the mirror
//! through this module: find the newest log for one run of one work
//! item ([`find_run_log`]), then read it in bounded reads that never
//! split a line ([`tail_lines`]). The app reads only the store home and
//! never the daemon directory (issue #82: reads outside it are what
//! trip macOS's privacy prompts).
//!
//! File I/O only (ADR-0001 D2): bytes and names in, bytes and names
//! out — the parsing into transcript blocks is `spiral-core`'s
//! `transcript` module.

use spiral_core::transcript::run_log_name_matches;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The directory (under a root) that holds the run logs: the daemon's
/// own and the store-side mirror [`crate::ingest::sync_run_logs`]
/// writes.
pub const RUNS: &str = "logs/runs";

/// The newest run-log file for one run of one work item (ADR-0001 A4):
/// the matching file under `<root>/logs/runs/` whose modification time
/// is the newest, ties cut by the greater name (the daemon's names start
/// with a timestamp, so an even tie still prefers the newer run log).
/// `None` — also when the runs directory does not exist, or when
/// nothing matches — reads as "no transcript for this run".
pub fn find_run_log(root: &Path, run: u64, issue: u64) -> Option<PathBuf> {
    let entries = fs::read_dir(root.join(RUNS)).ok()?;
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
