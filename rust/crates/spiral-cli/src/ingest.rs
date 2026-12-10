//! `spiral ingest` — one ingest pass of the daemon logs and ledger into
//! the trace store (ADR-0001 F3, issue #13). Prints the report as one
//! JSON line with the keys `read`, `appended`, `duplicates`,
//! `parse_errors`. The daemon directory is resolved the same way
//! `spiral serve` resolves it; a missing directory is a healthy, all-zero
//! pass (exit 0), not an error.

use serde_json::json;
use spiral_store::ingest::ingest_daemon;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

use crate::serve;

/// Factory version until [F5] lands (ADR-0001 F3).
pub const UNTIL_F5_FACTORY_VERSION: &str = "unversioned";

/// Run one ingest pass; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut daemon_dir = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--daemon-dir" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => daemon_dir = Some(value.clone()),
                    None => {
                        eprintln!("spiral: --daemon-dir requires a value");
                        return 2;
                    }
                }
            }
            other => match other.strip_prefix("--daemon-dir=") {
                Some(value) => daemon_dir = Some(value.to_string()),
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            },
        }
        i += 1;
    }

    // Flag wins; otherwise the same chain `spiral serve` walks. Nothing
    // found (or the flag pointing nowhere): ingest a directory that does
    // not exist — the pass sees zero files and prints an all-zero report.
    let dir = match daemon_dir {
        Some(dir) => PathBuf::from(dir),
        None => match serve::resolve_daemon_dir("") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from("no-daemon-directory-found"),
        },
    };

    let store = match TraceStore::open(spiral_home()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral ingest: could not open the trace store: {e}");
            return 1;
        }
    };

    match ingest_daemon(&store, &dir, UNTIL_F5_FACTORY_VERSION) {
        Ok(report) => {
            println!(
                "{}",
                json!({
                    "read": report.read,
                    "appended": report.appended,
                    "duplicates": report.duplicates,
                    "parse_errors": report.parse_errors,
                })
            );
            0
        }
        Err(e) => {
            eprintln!("spiral ingest: {e}");
            1
        }
    }
}
