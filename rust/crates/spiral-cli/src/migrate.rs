//! `spiral migrate` - the store migrations of issue #106 and the
//! trace store's schema initialization of issue #3913 (ADR-0001 D2:
//! the command is the only I/O-facing layer here, the passes live in
//! `spiral_core::migrate`, the walking in `spiral_store::migrate`).
//!
//!   spiral migrate --forward   backfill `source_identity: "unknown"`
//!   spiral migrate --reverse   strip the attribution + `cost_scope` fields
//!   spiral migrate --init      bring the store's schema to the current
//!                              version by the ordered, idempotent
//!                              registry (records the version marker)
//!
//! Either prints one JSON report line - `mode`, `files`, `spans`,
//! `changed`, `parse_errors`, `errors` - and exits 0; unknown or missing
//! direction flags exit 2. The passes are idempotent (a second run
//! reports `changed: 0`), rewrite each changed file atomically and
//! never touch span ids or lines they cannot parse, so an ingestion
//! running concurrently keeps deduping on the same identities.

use serde_json::json;
use spiral_store::migrate;
use spiral_store::trace::spiral_home;

/// Run one migration pass; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut mode: Option<&str> = None;
    for flag in flags {
        match flag.as_str() {
            "--forward" | "--reverse" | "--init" => {
                if mode.is_some() {
                    eprintln!("spiral migrate: one direction per pass (--forward | --reverse | --init)\n\nusage: spiral migrate --forward | --reverse | --init");
                    return 2;
                }
                mode = Some(&flag[2..]);
            }
            other => {
                eprintln!("spiral migrate: unrecognized flag: {other}\n\nusage: spiral migrate --forward | --reverse | --init");
                return 2;
            }
        }
    }
    let Some(mode) = mode else {
        eprintln!("spiral migrate: expected --forward, --reverse or --init\n\nusage: spiral migrate --forward | --reverse | --init");
        return 2;
    };
    let home = spiral_home();
    // The initialization verb (issue #3913): the ordered, idempotent
    // schema migration - one JSON verdict naming the versions it moved
    // and every applied step's own report.
    if mode == "init" {
        return match migrate::initialize(&home) {
            Ok(report) => {
                println!(
                    "{}",
                    json!({
                        "recorded_before": report.recorded_before,
                        "recorded_after": report.recorded_after,
                        "fresh": report.fresh,
                        "applied": report.applied,
                    })
                );
                0
            }
            // The store walk failed (the traces root cannot be read or
            // written): a store problem, exit 1, the same class a store
            // read failure is.
            Err(e) => {
                eprintln!("spiral migrate: {e}");
                1
            }
        };
    }
    let report = if mode == "forward" {
        migrate::forward(&home)
    } else {
        migrate::reverse(&home)
    };
    match report {
        Ok(report) => {
            println!(
                "{}",
                json!({
                    "mode": report.mode,
                    "files": report.files,
                    "spans": report.spans,
                    "changed": report.changed,
                    "parse_errors": report.parse_errors,
                    "errors": report.errors,
                })
            );
            0
        }
        // The walk itself failed (the traces root cannot be created or
        // read): a store problem, so 1 - the same class a store read
        // failure is for `spiral score`.
        Err(e) => {
            eprintln!("spiral migrate: {e}");
            1
        }
    }
}
