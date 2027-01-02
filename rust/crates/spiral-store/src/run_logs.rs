//! spiral_store::run_logs - the agent runs' per-run log files (ADR-0001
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
//! out - the parsing into transcript blocks is `spiral-core`'s
//! `transcript` module.

use spiral_core::run_summary;
use spiral_core::span::ItemRef;
use spiral_core::transcript::{run_log_header_matches, run_log_name_matches};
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
/// `None` - also when the runs directory does not exist, or when
/// nothing matches - reads as "no transcript for this run". Only a log
/// of the item's own repo matches ([`log_belongs`]).
pub fn find_run_log(root: &Path, run: u64, item: &ItemRef) -> Option<PathBuf> {
    newest_run_log(&[root.join(RUNS)], run, item)
}

/// The most of a log's first line read to tell whose it is.
const HEADER_BYTES: u64 = 4096;

/// Whether a run log's header line names this item's repo and issue
/// (issue #5329). A log that cannot be read, or has no whole header
/// line, belongs to nobody.
pub fn log_belongs(path: &Path, item: &ItemRef) -> bool {
    let mut head = Vec::new();
    let read = fs::File::open(path).and_then(|f| f.take(HEADER_BYTES).read_to_end(&mut head));
    let end = head.iter().position(|&byte| byte == b'\n');
    read.is_ok()
        && end
            .is_some_and(|end| run_log_header_matches(&String::from_utf8_lossy(&head[..end]), item))
}

/// [`find_run_log`] across the directories that hold logs themselves: the
/// newest match of them all, whichever directory it is in.
pub fn newest_run_log(dirs: &[PathBuf], run: u64, item: &ItemRef) -> Option<PathBuf> {
    let entries = dirs.iter().filter_map(|dir| fs::read_dir(dir).ok());
    let mut best: Option<(fs::Metadata, PathBuf)> = None;
    for entry in entries.flat_map(|entries| entries.flatten()) {
        let name = entry.file_name().to_string_lossy().to_string();
        if !run_log_name_matches(&name, run, item.issue) {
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
        if newer && log_belongs(&path, item) {
            best = Some((metadata, path));
        }
    }
    best.map(|(_, path)| path)
}

/// Tail a run log (ADR-0001 A4, issue #30): complete lines only, at
/// most `max_bytes` bytes read per call, from the byte offset up. The
/// last line is partial - the writer is mid-line - until it is closed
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
    // is left over - at most `max_bytes` of a line, or the file's tail -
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

// -----------------------------------------------------------------------
// The finished-run snapshot gate (issue #117)
// -----------------------------------------------------------------------

/// The mirror of one run log is stamped under the store's cursors
/// (`spiral_store::ingest::sync_run_logs` writes it every pass, issue
/// #117): `{bytes, source_bytes}` per mirrored name - how far the
/// archived snapshot has landed. Absent from the map (an un-migrated
/// store, or the mirror predates the stamp): unknown, which reads as
/// *not yet consumed* - a finished run gates on a guess only if the
/// guess can show it a partial replay, and an unknown never does.
fn stamp_consumed(home: &Path, name: &str) -> Option<bool> {
    let text = fs::read_to_string(home.join("cursors").join("run_logs.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    let entry = doc.get(name)?;
    let landed = entry.get("bytes").and_then(|v| v.as_u64())?;
    let source = entry.get("source_bytes").and_then(|v| v.as_u64())?;
    if landed < source {
        return Some(false);
    }
    // The stamp must still describe the mirror on disk: a mirror that
    // moved past its stamp (a copy landed after a stamp write failed, or
    // the source grew) reads pending until the next pass re-stamps it.
    let held = fs::metadata(home.join(RUNS).join(name)).ok()?.len();
    Some(held == landed)
}

/// One run log's archived-snapshot observations (issue #117), by file
/// name under the store's `logs/runs/` mirror.
pub fn snapshot_for_log(home: &Path, name: &str) -> run_summary::Snapshot {
    if name.is_empty() {
        return run_summary::Snapshot::absent();
    }
    let mirror = home.join(RUNS).join(name);
    if !mirror.is_file() {
        return run_summary::Snapshot::absent();
    }
    run_summary::Snapshot {
        present: true,
        consumed: stamp_consumed(home, name),
    }
}

/// The newest archived snapshot of one run of one work item (issue
/// #117), as the Run tab's gate reads it: the log [`find_run_log`]
/// names, observed for stamp and presence.
pub fn snapshot_for_run(home: &Path, run: u64, item: &ItemRef) -> run_summary::Snapshot {
    let Some(log) = find_run_log(home, run, item) else {
        return run_summary::Snapshot::absent();
    };
    let name = log
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    snapshot_for_log(home, &name)
}

// -----------------------------------------------------------------------
// Anchored failure-log windows (issue #193)
// -----------------------------------------------------------------------

/// One anchored read window of a run log (issue #193): the complete
/// lines of the last `max_bytes` of the file (or of the window ending
/// at `end`), with the byte offsets the window sits between - the
/// server and the app share this read so both show the failure region
/// of a large log, never a prefix-only slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogWindow {
    /// The log's bare file name - the name the item's terminal spans
    /// record (`attrs.log` of the `run_started`), never a path.
    pub name: String,
    /// The whole file's byte size - the window's context, so a surface
    /// can say where the shown slice sits instead of hinting.
    pub size: u64,
    /// The byte offset of the window's first complete line. `0` when
    /// the window starts at the file's start.
    pub start: u64,
    /// The byte offset just past the window's last complete line -
    /// `tail_lines`' resume contract, the next forward read's offset.
    pub end: u64,
    /// The window's complete lines, oldest first. A window may be
    /// empty (an over-long single line) without being the file's end.
    pub lines: Vec<String>,
    /// Complete lines exist before [`LogWindow::start`] - the page-back
    /// button's evidence, and the truncation the caller can see.
    pub before: bool,
}

/// The anchored tail of a run log (issue #193): the complete lines of
/// the last `max_bytes` of the file, or - with an `end` offset - of
/// the window ending there (the page-back read: the panel's "older
/// lines", the full-log fallback one window at a time). A window never
/// splits a line: bytes before the first `\n` are dropped (the anchor
/// may land mid-line), the trailing partial line stays unread. The
/// whole file (`before == 0`) reads whole when it fits in `max_bytes`.
pub fn anchored_tail(path: &Path, end: Option<u64>, max_bytes: u64) -> io::Result<LogWindow> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let end = end.unwrap_or(size).min(size);
    let from = end.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(from))?;
    let window = end - from;
    let mut read = Vec::with_capacity(1024);
    let mut buffer = [0u8; 8192];
    while (read.len() as u64) < window {
        let want = (window - read.len() as u64).min(buffer.len() as u64) as usize;
        let bytes = file.read(&mut buffer[..want])?;
        if bytes == 0 {
            break;
        }
        read.extend_from_slice(&buffer[..bytes]);
    }
    // The first complete line's byte offset: past the mid-line open
    // (`from` is a line start only when it is 0 or the window's cut
    // happened to land on one), found from the window's own bytes.
    let mut first = from;
    if from > 0 {
        match read.iter().position(|&byte| byte == b'\n') {
            Some(index) => {
                first = from + index as u64 + 1;
                read.drain(..=index);
            }
            // A window of one over-long line: nothing complete to serve.
            None => read.clear(),
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut past = 0u64;
    for (index, &byte) in read.iter().enumerate() {
        if byte == b'\n' {
            lines.push(String::from_utf8_lossy(&read[past as usize..index]).into_owned());
            past = index as u64 + 1;
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(LogWindow {
        name,
        size,
        start: first,
        end: first + past,
        lines,
        before: first > 0,
    })
}

/// The run-log file whose bare name a terminal span's `attrs.log`
/// recorded (issue #193), under a root's [`RUNS`] area. A name is a
/// lookup key, never a path: one that carries a separator, a `..`
/// segment or a dot-prefix is not a run-log name and reads as no log
/// at all - a caller cannot be walked into the store's other files.
pub fn find_log_by_name(root: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty()
        || name.len() > 255
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.starts_with('.')
    {
        return None;
    }
    let path = root.join(RUNS).join(name);
    path.is_file().then_some(path)
}
