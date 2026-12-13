//! spiral_cli::triggers — the trigger engine's command (issue #131):
//!
//! ```text
//! spiral triggers up [--home <dir>]
//! spiral triggers down [--home <dir>]
//! spiral triggers list [--home <dir>]
//! ```
//!
//! `up` creates (or refreshes, in place) the `triggers/` artifact of the
//! store home — the schema declaration, the rules table, the handoff
//! pointers, the stage and dispatch tables with their per-stage-key
//! indexes, and the non-retroactivity bootstrap of the event pass.
//! `down` removes the artifact whole: no orphaned table after a
//! rollback (the migration contract, issue #131). `list` prints the
//! rules table and the artifact's counts, one JSON line. All print one
//! JSON line and exit 0; a bad invocation prints usage and exits 2, an
//! I/O failure exits 1.

use spiral_store::trace::{spiral_home, TraceStore};
use spiral_store::trigger_state;
use std::path::PathBuf;

pub fn run(argv: &[String]) -> i32 {
    let command = match argv.first().map(String::as_str) {
        Some("up") | Some("down") | Some("list") => argv[0].clone(),
        _ => {
            eprint!("{}", USAGE_TRIGGERS);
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
                eprint!("{}", USAGE_TRIGGERS);
                return 2;
            };
            home = Some(PathBuf::from(value));
            rest = &rest[2..];
        } else {
            eprint!("{}", USAGE_TRIGGERS);
            return 2;
        }
    }
    let home = home.unwrap_or_else(spiral_home);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral triggers: trace store open failed: {e}");
            return 1;
        }
    };
    match command.as_str() {
        "up" => match trigger_state::migrate_up(&store) {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "triggers": "up",
                        "refreshed": report.refreshed,
                        "bootstrapped": report.bootstrapped,
                        "counts": serde_json::to_value(report.counts)
                            .unwrap_or_default(),
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("spiral triggers: up failed: {e}");
                1
            }
        },
        "down" => match trigger_state::migrate_down(&home) {
            Ok(existed) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "triggers": "down",
                        "existed": existed,
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("spiral triggers: down failed: {e}");
                1
            }
        },
        _ => match trigger_state::list_rules(&home) {
            Ok(rules) => {
                let counts = trigger_state::counts(&home).unwrap_or_default();
                let handoffs = trigger_state::all_handoffs(&home).unwrap_or_default();
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "triggers": "list",
                        "present": trigger_state::present(&home),
                        "rules": &rules.rules,
                        "parse_errors": rules.parse_errors,
                        "counts": serde_json::to_value(counts).unwrap_or_default(),
                        "handoffs": &handoffs,
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("spiral triggers: list failed: {e}");
                1
            }
        },
    }
}

const USAGE_TRIGGERS: &str = "usage: spiral triggers up|down|list [--home <dir>]

the trigger engine's command (issue #131): up creates or refreshes the
triggers artifact (schema, rules, handoff pointers, stage and dispatch
tables with their stage-key indexes), down removes it whole — no orphans
after a rollback; list prints the rules table and the counts
";
