//! `spiral holds` - the runs paused on a usage limit and the child
//! results they hold (issue #4686).
//!
//! - `spiral holds list [--home <dir>]` - every open wait, one JSON line:
//!   its token, item, pause state, times and held results.
//! - `spiral holds confirm <token>` - deliver the held results at the
//!   next resume (`[holds] resume = "confirm"`).
//! - `spiral holds resume <token>` - confirm, and run now instead of at
//!   the reset: the way out of a limit with no known reset time.
//! - `spiral holds cancel <token>` - end the wait; its held results go to
//!   the item's owner.
//!
//! The verbs write the request on the wait's record and the runner acts
//! on it at its next idle pass, so the spans, the comments and the
//! release have one writer. Exits 0 on success, 1 when no open wait has
//! the token or the store fails, 2 on usage.

use spiral_core::lifecycle::iso;
use spiral_core::quota::{RetryCheckpoint, RetryStatus};
use spiral_core::quota_hold::CONFIRM_WINDOW_SECONDS;
use spiral_core::span::ItemRef;
use spiral_store::retry_store::RetryStore;
use spiral_store::trace::{spiral_home, TraceStoreReader};
use std::path::{Path, PathBuf};

const USAGE: &str = "\
usage: spiral holds list [--home <dir>]
       spiral holds confirm|resume|cancel <token> [--home <dir>]

the runs paused on a usage limit and the child results they hold
(issue #4686). `confirm` lets a wait deliver its held results, `resume`
also runs it now, `cancel` ends it and hands the results to the item's
owner. The runner acts on the request at its next idle pass.
";

/// Run one `spiral holds` invocation; `argv` are the words after the verb.
pub fn run(argv: &[String]) -> i32 {
    let mut words: Vec<&str> = Vec::new();
    let mut home: Option<PathBuf> = None;
    let mut rest = argv.iter();
    while let Some(word) = rest.next() {
        match word.as_str() {
            "--home" => match rest.next() {
                Some(dir) => home = Some(PathBuf::from(dir)),
                None => return usage(),
            },
            flag if flag.starts_with("--") => return usage(),
            word => words.push(word),
        }
    }
    let home = home.unwrap_or_else(spiral_home);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or_default();
    let answer = match words.as_slice() {
        ["list"] => list(&home),
        [verb @ ("confirm" | "resume" | "cancel"), token] => request(&home, verb, token, now),
        _ => return usage(),
    };
    match answer {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(message) => {
            eprintln!("spiral holds: {message}");
            1
        }
    }
}

fn usage() -> i32 {
    eprint!("{USAGE}");
    2
}

/// Every open wait, soonest first.
pub fn list(home: &Path) -> Result<serde_json::Value, String> {
    let retries = RetryStore::open(home).map_err(|e| e.to_string())?;
    let reader = TraceStoreReader::open(home);
    let mut waits: Vec<RetryCheckpoint> = retries
        .list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|record| record.status == RetryStatus::Open)
        .collect();
    waits.sort_by(|a, b| a.reset_at_epoch.total_cmp(&b.reset_at_epoch));
    let rows: Vec<serde_json::Value> = waits
        .iter()
        .map(|record| {
            let mut view = record
                .item
                .parse::<ItemRef>()
                .map(|item| spiral_core::state::fold(&reader.read_item(&item).spans))
                .unwrap_or_default();
            // The record has the times a request moved since the pause.
            if let Some(pause) = view.quota_pause.as_mut() {
                pause.next_attempt_at = record.reset_at.clone();
                pause.deadline = record.deadline.clone();
            }
            serde_json::json!({
                "token": record.token,
                "item": record.item,
                "run": record.run,
                "pause": view.quota_pause,
                "held": view
                    .held_children
                    .iter()
                    .filter(|hold| hold.token == record.token)
                    .collect::<Vec<_>>(),
                "confirmed_at": record.confirmed_at,
                "cancel_requested_at": record.cancel_requested_at,
            })
        })
        .collect();
    Ok(serde_json::json!({ "ok": true, "holds": rows }))
}

/// Record one operator request on an open wait.
pub fn request(
    home: &Path,
    verb: &str,
    token: &str,
    now: f64,
) -> Result<serde_json::Value, String> {
    // The token names a file: only the shape the runner mints is one.
    let minted = token
        .strip_prefix(spiral_core::quota::TOKEN_PREFIX)
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()));
    if !minted {
        return Err(format!("`{token}` is not a wait's token (qr-...)"));
    }
    let stamp = iso(Some(now)).unwrap_or_default();
    let retries = RetryStore::open(home).map_err(|e| e.to_string())?;
    let written = retries
        .update_open(token, |record| match verb {
            "cancel" => record.cancel_requested_at = Some(stamp.clone()),
            _ => {
                record.confirmed_at = Some(stamp.clone());
                // An answered wait must not expire while the runner is
                // busy: it gets a fresh window, bounded like the first.
                let until = now + CONFIRM_WINDOW_SECONDS as f64;
                if record.deadline_epoch < until {
                    record.deadline_epoch = until;
                    record.deadline = iso(Some(until)).unwrap_or_default();
                }
                if verb == "resume" && record.reset_at_epoch > now {
                    record.reset_at_epoch = now;
                    record.reset_at = stamp.clone();
                }
            }
        })
        .map_err(|e| e.to_string())?;
    match written {
        Some(record) => Ok(serde_json::json!({
            "ok": true,
            "requested": verb,
            "token": record.token,
            "item": record.item,
        })),
        None => Err(format!("no open wait has the token `{token}`")),
    }
}
