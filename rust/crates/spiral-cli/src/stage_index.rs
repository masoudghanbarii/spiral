//! spiral_cli::stage_index — the trace store's stage-context migration
//! command (issue #103):
//!
//! ```text
//! spiral stage-index up [--home <dir>]
//! spiral stage-index down [--home <dir>]
//! ```
//!
//! `up` creates (or refreshes, in place) the `stage_index/` artifact of
//! the store home — the schema declaration and one index file per
//! pipeline stage. `down` removes the artifact whole: no orphaned schema
//! after a rollback (the migration contract, issue #103). Both print one
//! JSON line and exit 0; a bad invocation prints usage and exits 2, an
//! I/O failure exits 1.

use spiral_store::stage_index::{migrate_down, migrate_up};
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

pub fn run(argv: &[String]) -> i32 {
    let direction = match argv.first().map(String::as_str) {
        Some("up") | Some("down") => argv[0].clone(),
        _ => {
            eprint!("{}", USAGE_STAGE_INDEX);
            return 2;
        }
    };
    // `--home <dir>`: an explicit store home (tests and scripts); the
    // SPIRAL_HOME / app-support default otherwise.
    let mut home: Option<PathBuf> = None;
    let mut rest: &[String] = &argv[1..];
    while let Some(flag) = rest.first() {
        if flag == "--home" {
            let Some(value) = rest.get(1) else {
                eprint!("{}", USAGE_STAGE_INDEX);
                return 2;
            };
            home = Some(PathBuf::from(value));
            rest = &rest[2..];
        } else {
            eprint!("{}", USAGE_STAGE_INDEX);
            return 2;
        }
    }
    let home = home.unwrap_or_else(spiral_home);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral stage-index: trace store open failed: {e}");
            return 1;
        }
    };
    if direction == "up" {
        match migrate_up(&store) {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "stage_index": "up",
                        "schema": report.index_files,
                        "rows": report.rows,
                        "refreshed": report.refreshed,
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("spiral stage-index: up failed: {e}");
                1
            }
        }
    } else {
        match migrate_down(&home) {
            Ok(existed) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "stage_index": "down",
                        "existed": existed,
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("spiral stage-index: down failed: {e}");
                1
            }
        }
    }
}

const USAGE_STAGE_INDEX: &str = "usage: spiral stage-index up|down [--home <dir>]

the stage-context migration of the trace store (issue #103): up creates
or refreshes the stage_index artifact (schema + one index file per
pipeline stage), down removes it whole — no orphaned schema after a
rollback; both print one JSON line
";
