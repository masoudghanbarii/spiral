//! `spiral ingest` — one ingest pass of the daemon logs and ledger into
//! the trace store (ADR-0001 F3, issue #13). Prints the report as one
//! JSON line with the keys `read`, `appended`, `duplicates`,
//! `parse_errors`. The daemon directory is resolved the same way
//! `spiral serve` resolves it; a missing directory is a healthy, all-zero
//! pass (exit 0), not an error.
//!
//! Spans are stamped with the factory version of the checkout the command
//! runs in (ADR-0001 D9, issue #15): `factory/` under the current
//! directory. When those files cannot be loaded, spans are stamped
//! "unversioned" and a warning goes to stderr; the pass itself still runs.

use serde_json::json;
use spiral_store::factory_files::load_factory;
use spiral_store::ingest::ingest_daemon;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

use crate::serve;

/// The factory version stamped when `factory/` cannot be loaded
/// (issue #15, ADR-0001 D9: every span carries a factory version).
pub const UNVERSIONED: &str = "unversioned";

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

    // The factory version of the checkout the command runs in. A checkout
    // without a loadable factory still ingests — the spans are stamped
    // "unversioned" instead (issue #15, ADR-0001 D9).
    let factory_version = match load_factory(std::path::Path::new(".")) {
        Ok((_, _, version)) => version,
        Err(e) => {
            eprintln!(
                "spiral ingest: warning: factory files could not be loaded ({}); \
                 stamping spans as {UNVERSIONED:?}",
                e
            );
            UNVERSIONED.to_string()
        }
    };

    match ingest_daemon(&store, &dir, &factory_version) {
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
