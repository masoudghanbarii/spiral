//! spiral maintain - one bounded maintenance pass of the trace store
//! (issue #4680). The reactor's loop runs the scheduler's tick on every
//! pass; this subcommand is the same pass on demand: manual compaction,
//! the operator's read on what the store has left, and the runtime
//! probe the pass's contract answers.

use spiral_store::trace::spiral_home;
use spiral_store::trace::TraceStore;
use spiral_store::trace_maintenance::{read_state, run_pass, MaintenanceConfig, PassOutcome};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const USAGE: &str = "usage: spiral maintain [--budget-secs <secs>] [--home <dir>]\n\none bounded maintenance pass of the trace store (issue #4680): compact the\ndelivered work items' span files, reclaim the redundant history, and record\nthe scheduler's next cadence (base cadence, or the capped pass's backoff) in\nmaintenance.json under the store home. The pass stops cleanly at its\nwall-clock budget and prints one JSON line - items examined, skipped by\nfingerprint, deferred, compacted, spans dropped, bytes reclaimed, commits,\ncap_hit, duration_ms\n\n  --budget-secs <secs>   the pass's wall-clock budget (default 5s)\n  --home <dir>           the store home (default $SPIRAL_HOME or ~/.spiral)\n";

/// The subcommand entry: parse the two flags, run one pass, print its
/// outcome as one JSON line. Exit 0 on a pass (capped or not - the cap
/// is a report, not a failure), 1 on a store failure, 2 on usage.
pub fn run(argv: &[String]) -> i32 {
    let mut config = MaintenanceConfig::default();
    let mut home: Option<String> = None;
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--budget-secs" => match argv.get(i + 1).and_then(|value| value.parse::<f64>().ok()) {
                Some(seconds) if seconds >= 0.0 => {
                    config.budget_ms = (seconds * 1000.0) as u64;
                    i += 2;
                }
                _ => {
                    eprint!("{}", USAGE);
                    return 2;
                }
            },
            "--home" => match argv.get(i + 1) {
                Some(value) => {
                    home = Some(value.clone());
                    i += 2;
                }
                None => {
                    eprint!("{}", USAGE);
                    return 2;
                }
            },
            "--help" | "-h" => {
                print!("{}", USAGE);
                return 0;
            }
            other => {
                eprintln!("spiral maintain: unrecognized flag: {other}");
                eprint!("{}", USAGE);
                return 2;
            }
        }
    }

    let home_dir: PathBuf = match home {
        Some(dir) => PathBuf::from(dir),
        None => spiral_home(),
    };
    let store = match TraceStore::open(&home_dir) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral maintain: could not open the trace store: {e}");
            return 1;
        }
    };
    // A manual pass is an explicit ask: the quiet window is the
    // automatic cadence's anti-thrash guard, not the manual pass's -
    // the shared append lock and the bytes re-verification under it
    // still guard every rewrite (issue #4680's concurrency contract).
    config.quiescence_ms = 0;
    let deadline = Instant::now() + Duration::from_millis(config.budget_ms);
    match run_pass(&store, &config, deadline) {
        Ok(outcome) => {
            let line = match serde_json::to_string(&outcome) {
                Ok(line) => line,
                Err(e) => {
                    eprintln!("spiral maintain: the outcome did not serialise: {e}");
                    return 1;
                }
            };
            let stdout = std::io::stdout();
            let _ = writeln!(&mut stdout.lock(), "{line}");
            0
        }
        Err(e) => {
            eprintln!("spiral maintain: the pass failed: {e}");
            1
        }
    }
}

/// The reactor's maintenance tick (issue #4680): due per the persisted
/// scheduler, one default-config pass runs and records its outcome plus
/// the next cadence in the state file. The store's own maintenance
/// module owns the pass; the tick only resolves the clock (the edge
/// layer's house rule) and the due gate.
pub fn tick(store: &TraceStore) -> std::io::Result<Option<PassOutcome>> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0);
    let state = read_state(store.home());
    if !state.scheduler.due(now_ms) {
        return Ok(None);
    }
    let config = MaintenanceConfig::default();
    let deadline = Instant::now() + Duration::from_millis(config.budget_ms);
    run_pass(store, &config, deadline).map(Some)
}
