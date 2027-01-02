//! Filesystem side of issue #1641 (SPR-1407) secret redaction: refusal audit
//! lines appended to `<daemon_dir>/logs/daemon.jsonl` and on-disk self-checks
//! that confirm no filled value ever persisted to traces or daemon logs.
//!
//! The registry, scrubber and audit-line formatting themselves are pure and
//! live in `spiral_core::filled_values` (ADR-0001 D2); this module owns the
//! `std::fs` and wall-clock calls that core is forbidden from touching.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use spiral_core::filled_values::{
    refusal_audit_line, FilledValuesRegistry, SecretRefusal, SECRET_REFUSAL_KIND,
};

/// Append one value-free JSON line to `<daemon_dir>/logs/daemon.jsonl` — the
/// same append-only daemon log ingested by `ingest_daemon` and served by
/// `spiral serve` — recording a refused short-secret injection. Only lengths
/// and the run id are written, never the rejected secret or its prefix.
pub fn append_refusal_to_daemon_log(
    daemon_dir: &Path,
    ts: &str,
    run_id: u64,
    refusal: &SecretRefusal,
) -> io::Result<()> {
    let logs = daemon_dir.join("logs");
    fs::create_dir_all(&logs)?;
    let line = refusal_audit_line(ts, run_id, refusal);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("daemon.jsonl"))?;
    file.write_all(line.as_bytes())
}

/// Current wall-clock time as RFC 3339 UTC.
pub fn now_rfc3339() -> String {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    spiral_core::filled_values::format_rfc3339_utc(epoch)
}

/// [`FilledValuesRegistry::inject_env`] plus value-free daemon-log auditing
/// of refused short-secret injections (issue #1641, pitfall: short-secret
/// oracle guessing must leave an audit trail without the value).
pub fn inject_env_audited(
    registry: &mut FilledValuesRegistry,
    run_id: u64,
    env: &mut Vec<(String, String)>,
    key: &str,
    value: &str,
    daemon_dir: Option<&Path>,
    ts: &str,
) -> Result<(), SecretRefusal> {
    match registry.inject_env(run_id, env, key, value) {
        Ok(()) => Ok(()),
        Err(refusal) => {
            audit_refusal(daemon_dir, ts, run_id, &refusal);
            Err(refusal)
        }
    }
}

/// [`spiral_core::filled_values::inject_live_env`] plus value-free daemon-log
/// auditing of refused short-secret injections.
pub fn inject_live_env_audited(
    run_id: u64,
    env: &mut Vec<(String, String)>,
    key: &str,
    value: &str,
    daemon_dir: Option<&Path>,
    ts: &str,
) -> Result<(), SecretRefusal> {
    match spiral_core::filled_values::inject_live_env(run_id, env, key, value) {
        Ok(()) => Ok(()),
        Err(refusal) => {
            audit_refusal(daemon_dir, ts, run_id, &refusal);
            Err(refusal)
        }
    }
}

fn audit_refusal(daemon_dir: Option<&Path>, ts: &str, run_id: u64, refusal: &SecretRefusal) {
    if let Some(dir) = daemon_dir {
        let now;
        let ts_ref = if ts.is_empty() {
            now = now_rfc3339();
            now.as_str()
        } else {
            ts
        };
        let _ = append_refusal_to_daemon_log(dir, ts_ref, run_id, refusal);
    }
}

/// Walk every file under `root` and return the paths of files containing any
/// non-empty needle as plaintext. Used by tests and startup self-checks to
/// confirm zero plaintext secret hits across a whole trace directory.
pub fn plaintext_hits_in_tree(root: &Path, needles: &[&str]) -> Vec<PathBuf> {
    fn walk(dir: &Path, needles: &[&str], hits: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                walk(&path, needles, hits);
            } else if file_type.is_file() {
                if let Ok(bytes) = fs::read(&path) {
                    let text = String::from_utf8_lossy(&bytes);
                    if needles.iter().any(|n| !n.is_empty() && text.contains(n)) {
                        hits.push(path);
                    }
                }
            }
        }
    }
    let mut hits = Vec::new();
    walk(root, needles, &mut hits);
    hits.sort();
    hits
}

/// Startup self-check: scan the tail sample (last `tail_bytes` bytes) of every
/// JSONL trace file under `<store_home>/traces` (and logs under `daemon_dir`
/// when given) to confirm nothing from a previous run persisted a filled
/// value. Returns the paths of any offending files (empty = clean).
pub fn previous_trace_tail_leaks(
    store_home: &Path,
    daemon_dir: Option<&Path>,
    needles: &[&str],
    tail_bytes: u64,
) -> Vec<PathBuf> {
    fn check_file(path: &Path, needles: &[&str], tail_bytes: u64, leaks: &mut Vec<PathBuf>) {
        let Ok(mut file) = fs::File::open(path) else {
            return;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return;
        };
        let skip = len.saturating_sub(tail_bytes);
        if file.seek(SeekFrom::Start(skip)).is_err() {
            return;
        }
        let mut buf = Vec::with_capacity(len.min(tail_bytes) as usize);
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        let text = String::from_utf8_lossy(&buf);
        if needles.iter().any(|n| !n.is_empty() && text.contains(n)) {
            leaks.push(path.to_path_buf());
        }
    }
    fn scan_dir(dir: &Path, needles: &[&str], tail_bytes: u64, leaks: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_dir(&path, needles, tail_bytes, leaks);
            } else if path
                .extension()
                .is_some_and(|ext| ext == "jsonl" || ext == "log")
            {
                check_file(&path, needles, tail_bytes, leaks);
            }
        }
    }
    let mut leaks = Vec::new();
    scan_dir(&store_home.join("traces"), needles, tail_bytes, &mut leaks);
    if let Some(dir) = daemon_dir {
        scan_dir(&dir.join("logs"), needles, tail_bytes, &mut leaks);
    }
    leaks
}
