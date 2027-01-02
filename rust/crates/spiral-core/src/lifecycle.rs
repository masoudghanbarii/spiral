//! spiral_core::lifecycle - PURE lifecycle builders for the dashboard.
//!
//! Written for issue #7 as the port of the original Python dashboard core
//! (issue #11: moved into the pure core of the spiral workspace; the
//! Python reference was removed in issue #56). Derives a
//! lifecycle snapshot from data that the edge layer (`spiral-cli::serve`)
//! already read - every function here takes data and never touches the
//! filesystem:
//!
//!   - run pairing by run_id (run_started / model_retry / agent_exit /
//!     run_finished), in-flight detection, `exited_not_recorded` /
//!     `runner_crashed` / `finished_without_started` flags, and a ledger
//!     merge for finish truth
//!   - queue snapshot from `queued` lines (FIFO, position = queue_size,
//!     dedupe by delivery id, dispatched items drop out)
//!   - smee stream health derived ONLY from open/error timestamps
//!     (`smee_recovered` is tolerated if the daemon ever emits it)
//!   - daemon info (pid, version, model_chain, uptime) from the `started` line
//!   - assignment map `repo#issue` -> in-flight run
//!
//! All dynamic values are `serde_json::Value` - the closest analogue of the
//! Python dicts this logic was written against, so missing-key vs null-key
//! semantics survive the port verbatim (`dict.get` maps to `Value::get`,
//! which is `None` for both absent keys and JSON null).
//!
//! Documented deviations (both strictly safer, both unobservable with real
//! daemon logs):
//!   1. `to_epoch` accepts ISO-8601 fractional seconds of any length (Python
//!      3.9's `fromisoformat` only accepts 3 or 6 digits) and treats naive
//!      (timezone-less) timestamps as UTC (Python would guess local time).
//!   2. Non-finite epochs (`inf`/`nan` strings) resolve to `None` instead of
//!      poisoning sorts and JSON output.

use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

pub const RECENT_RUNS: usize = 25;
pub const QUEUE_LIMIT: usize = 12;
pub const QUEUE_DROPS_LIMIT: usize = 25;
pub const DEFAULT_TAIL: usize = 5000;
pub const SEEN_MATCH_WINDOW_S: f64 = 10.0; // kept for parity (vestigial upstream too)

/// Owner grouping (issue #360): the shared bucket for entries with no
/// owner identity at all, and the suffix the current user's own entries
/// carry so their rows are distinguishable at a glance.
pub const UNNAMED_OWNER: &str = "unnamed";
pub const SELF_SUFFIX: &str = " (you)";

const STREAM_ERROR_KINDS: [&str; 3] = ["smee_stream_error", "smee_stream_closed", "smee_reconnect"];
const SMEE_READY_KIND: &str = "smee_ready";
const SMEE_OPEN_KIND: &str = "smee_stream_open";
const SMEE_RECOVERED_KIND: &str = "smee_recovered"; // tolerated if ever emitted

// --------------------------------------------------------------------------
// JSON helpers (Python dict.get / truthiness / str() parity)
// --------------------------------------------------------------------------

/// Python truthiness for a JSON value (None/0/""/empty containers are falsy).
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `x.get("k") or falsy_replacement` - returns the value only when truthy.
fn truthy_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    let val = v.get(key)?;
    if truthy(val) {
        Some(val)
    } else {
        None
    }
}

/// Python `or`-fallback on a fetched key: falsy value -> fallback.
fn or_falsy(cur: Option<&Value>, fallback: Value) -> Value {
    match cur {
        Some(v) if truthy(v) => v.clone(),
        _ => fallback,
    }
}

/// Python `str()` for JSON scalars, used to build `repo#issue` map keys.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Null => "None".into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(u)) => u.to_string(),
            _ => n.as_f64().map(|f| format!("{:?}", f)).unwrap_or_default(),
        },
        _ => v.to_string(),
    }
}

fn num_or_null(f: Option<f64>) -> Value {
    f.map(|x| serde_json::json!(x)).unwrap_or(Value::Null)
}

// --------------------------------------------------------------------------
// Time helpers
// --------------------------------------------------------------------------

/// Coerce a timestamp (epoch number, ISO-8601 string) to seconds, else `None`.
/// Python parity: bools and containers are rejected; strings are trimmed and
/// tried as bare floats first, then as ISO-8601 (`Z` -> `+00:00` supported).
pub fn to_epoch_scalar(v: Option<&Value>) -> Option<f64> {
    match v?.clone() {
        Value::Null | Value::Bool(_) => None,
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.is_finite() {
                Some(f)
            } else {
                None
            }
        }
        Value::String(s) => to_epoch_str(&s),
        _ => None,
    }
}

pub fn to_epoch(v: &Value) -> Option<f64> {
    to_epoch_scalar(Some(v))
}

fn to_epoch_str(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(f) = s.parse::<f64>() {
        // Python float(...) path; non-finite guarded out (module docs)
        return if f.is_finite() { Some(f) } else { None };
    }
    parse_iso8601(s)
}

/// Parse `YYYY-MM-DD[ T]HH:MM[:SS[.frac]][Z|±HH[:MM][:SS]|±HHMM|±HH]`.
fn parse_iso8601(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    if b.len() < 10 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    if b[4] != b'-' {
        return None;
    }
    let mo: i64 = s.get(5..7)?.parse().ok()?;
    if b[7] != b'-' {
        return None;
    }
    let d: i64 = s.get(8..10)?.parse().ok()?;
    let mut h = 0i64;
    let mut mi = 0i64;
    let mut sec = 0i64;
    let mut frac = 0f64;
    let mut offset_s = 0i64;

    if b.len() > 10 {
        let sep = b[10];
        if sep != b'T' && sep != b't' && sep != b' ' {
            return None;
        }
        let rest = &s[11..];
        // first tz opener at/after the minimum "HH:MM" span
        let tz_idx = rest
            .char_indices()
            .skip(5)
            .find(|(_, c)| matches!(c, '+' | '-' | 'Z' | 'z'))
            .map(|(i, _)| i);
        let (time_part, tz_part) = match tz_idx {
            Some(i) => (&rest[..i], Some(&rest[i..])),
            None => (rest, None),
        };
        let tparts: Vec<&str> = time_part.split(':').collect();
        match tparts.len() {
            2 => {
                h = tparts[0].parse().ok()?;
                mi = tparts[1].parse().ok()?;
            }
            3 => {
                h = tparts[0].parse().ok()?;
                mi = tparts[1].parse().ok()?;
                let sfield = tparts[2];
                if let Some(dot) = sfield.find('.') {
                    sec = sfield[..dot].parse().ok()?;
                    let digits: String = sfield[dot + 1..]
                        .chars()
                        .filter(|c| c.is_ascii_digit())
                        .take(15)
                        .collect();
                    if !digits.is_empty() {
                        frac = digits.parse::<f64>().ok()? / 10f64.powi(digits.len() as i32);
                    }
                } else {
                    sec = sfield.parse().ok()?;
                }
            }
            _ => return None,
        }
        if let Some(tz) = tz_part {
            if tz == "Z" || tz == "z" {
                offset_s = 0;
            } else {
                let sign = if tz.starts_with('-') { -1i64 } else { 1i64 };
                let body = &tz[1..];
                let nums: Vec<&str> = if body.contains(':') {
                    body.split(':').collect()
                } else if body.len() == 4 {
                    vec![&body[..2], &body[2..]]
                } else if body.len() == 2 {
                    vec![body]
                } else {
                    return None;
                };
                let mut o = nums[0].parse::<i64>().ok()? * 3600;
                if nums.len() >= 2 {
                    o += nums[1].parse::<i64>().ok()? * 60;
                }
                if nums.len() == 3 {
                    o += nums[2].parse::<i64>().ok()?;
                }
                if nums.len() > 3 {
                    return None;
                }
                offset_s = sign * o;
            }
        }
    }
    let days = days_from_civil(y, mo, d)?;
    let epoch = days * 86400 + h * 3600 + mi * 60 + sec;
    let val = epoch as f64 - offset_s as f64 + frac;
    if val.is_finite() {
        Some(val)
    } else {
        None
    }
}

/// Days since 1970-01-01 from a civil date; `None` for impossible dates.
fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    const MDAYS: [i64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = if m == 2 && leap {
        29
    } else {
        MDAYS[(m - 1) as usize]
    };
    if d > dim {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

/// Inverse of `days_from_civil`: civil date from days since epoch.
pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Epoch -> ISO-8601 UTC string (whole seconds, `+00:00`); None-safe.
/// Python parity: `datetime(*time.gmtime(ts)[:6]).isoformat()` - sub-second
/// precision is dropped and negative epochs floor toward -inf.
pub fn iso(ts: Option<f64>) -> Option<String> {
    let t = ts?;
    if !t.is_finite() {
        return None;
    }
    let secs = t.floor() as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        y, mo, d, h, mi, s
    ))
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// float seconds -> human 'window' string like '2m 3s'; None-safe.
/// Python parity: `%d` truncates, so the rounded value is floored.
pub fn fmt_duration(secs: Option<f64>) -> Option<String> {
    let raw = secs?;
    if !raw.is_finite() {
        return None;
    }
    let s = if raw < 0.0 { 0.0 } else { raw };
    if s < 90.0 {
        return Some(format!("{}s", round1(s).trunc() as i64));
    }
    if s < 5400.0 {
        return Some(format!(
            "{}m {}s",
            (s / 60.0).trunc() as i64,
            (s % 60.0).trunc() as i64
        ));
    }
    Some(format!(
        "{}h {}m",
        (s / 3600.0).trunc() as i64,
        ((s % 3600.0) / 60.0).trunc() as i64
    ))
}

// --------------------------------------------------------------------------
// Log parsing (pure: takes file TEXTS)
// --------------------------------------------------------------------------

/// One daemon JSON log line -> Value, or None (malformed). Sets `ts_epoch`.
pub fn parse_log_line(line: &str) -> Option<Value> {
    let mut entry: Value = serde_json::from_str(line).ok()?;
    if !entry.is_object() {
        return None;
    }
    let obj = entry.as_object_mut().unwrap();
    if !truthy(obj.get("kind")?) {
        return None;
    }
    let ts_epoch = to_epoch_scalar(obj.get("ts"));
    obj.insert("ts_epoch".into(), num_or_null(ts_epoch));
    Some(entry)
}

/// File text -> the LAST `tail` meaningful lines (`tail == 0` = all).
fn split_tail(text: &str, tail: usize) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    if tail > 0 && lines.len() > tail {
        lines[lines.len() - tail..].to_vec()
    } else {
        lines
    }
}

/// Parse daemon-log file texts into chronological entries.
///
/// The LAST `tail` lines of each text are considered; byte-identical
/// duplicate lines are dropped *within each source* - Python keeps a
/// per-source `seen` set inside the same loop, so the port mirrors that
/// exactly (this is what makes the byte-identical stdout mirror dedupable
/// against its sibling file... per-file duplicates). Entries are returned
/// sorted chronologically; returns (entries, parse_errors, per_source_stats).
pub fn parse_logs(texts: &[String], tail: usize) -> (Vec<Value>, i64, Vec<Value>) {
    let mut raw: Vec<(usize, f64, usize, Value)> = Vec::new();
    let mut stats: Vec<Value> = Vec::new();
    for (idx, text) in texts.iter().enumerate() {
        let mut seen: HashSet<String> = HashSet::new();
        let (mut considered, mut parsed, mut errors) = (0i64, 0i64, 0i64);
        for line in split_tail(text, tail) {
            let stripped = line.trim();
            if stripped.is_empty() {
                continue; // blank: not a parse error
            }
            considered += 1;
            if seen.contains(stripped) {
                parsed += 1;
                continue; // byte-identical duplicate
            }
            seen.insert(stripped.to_string());
            match parse_log_line(stripped) {
                Some(entry) => {
                    let ts = to_epoch_scalar(entry.get("ts_epoch")).unwrap_or(0.0);
                    raw.push((idx, ts, raw.len(), entry));
                    parsed += 1;
                }
                None => errors += 1,
            }
        }
        stats.push(serde_json::json!({
            "index": idx,
            "lines_considered": considered,
            "lines_parsed": parsed,
            "parse_errors": errors,
        }));
    }
    raw.sort_by(|a, b| {
        (a.1, a.0, a.2)
            .partial_cmp(&(b.1, b.0, b.2))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let entries = raw.into_iter().map(|t| t.3).collect();
    let total: i64 = stats
        .iter()
        .filter_map(|s| s.get("parse_errors").and_then(|v| v.as_i64()))
        .sum();
    (entries, total, stats)
}

/// Timestamp of a parsed log entry, float epoch or None.
fn entry_ts(entry: &Value) -> Option<f64> {
    // Python: entry.get("ts_epoch") if ... is not None else entry.get("ts")
    let te = entry.get("ts_epoch");
    if te.map(|v| !v.is_null()).unwrap_or(false) {
        to_epoch_scalar(te)
    } else {
        to_epoch_scalar(entry.get("ts"))
    }
}

/// The `automation` display label one record carries (issue #117), as
/// plain text: the name is what an operator reads, so any markdown
/// link syntax it carries is stripped down to its text
/// ([`crate::run_summary::plain_label`]) and never leaks into the
/// dashboard's badges, tooltips or rows. A record that carries no
/// readable string name contributes the value unchanged - only a real
/// name's content is made plain.
fn automation_display(entry: &Value) -> Value {
    match entry.get("automation").and_then(Value::as_str) {
        Some(name) if !name.trim().is_empty() => {
            Value::String(crate::run_summary::plain_label(name))
        }
        _ => entry.get("automation").cloned().unwrap_or(Value::Null),
    }
}

/// Backfill a run row's own metadata from a paired record (issue #117):
/// `automation` (the display label a custom automation names the run by)
/// and `stage` (the board column key, separate from the label). A value
/// already set wins - the run's own metadata is the authority; a record
/// adds only a null. Empty strings are no value.
fn backfill_run_metadata(o: &mut Map<String, Value>, src: &Value) {
    // `agent`/`turn` backfill a run whose start line carried no pin
    // (issue #210): the ledger row (or a later entry) that knows the
    // member and the turn fills them - the same rule the metadata keys
    // follow, the sources the fold can trust, never a guess.
    // `run_type` rides the same rule (issue #289): a queued record or a
    // ledger row that knows the run's origin types the run whose start
    // line pre-dates the discriminator - verbatim, never guessed from a
    // shared field.
    for key in [
        "run_type",
        "automation",
        "stage",
        "agent",
        "turn",
        "credential_source",
    ] {
        let set = o
            .get(key)
            .map(|v| {
                !v.is_null()
                    && v.as_str()
                        .map(|s| !s.trim().is_empty())
                        // The pin's turn is a number, not a string: a
                        // present turn (whatever its value) is set, and
                        // a source turn never demotes an existing one.
                        .unwrap_or_else(|| v.as_u64().is_some())
            })
            .unwrap_or(false);
        if set {
            continue;
        }
        if truthy(src.get(key).unwrap_or(&Value::Null)) {
            // The display label speaks its text, never its markup
            // (issue #117); the stage key passes through verbatim -
            // machine data, never painted.
            let value = if key == "automation" {
                automation_display(src)
            } else {
                src.get(key).cloned().unwrap_or(Value::Null)
            };
            o.insert(key.into(), value);
        }
    }
}

// --------------------------------------------------------------------------
// Run pairing
// --------------------------------------------------------------------------

/// Issue #140 - the canonical run duration, computed ONCE per fold pass in
/// the single shared location (the trace-store fold) so the live view and
/// the historical view display the same value for the same run:
///
///   total_run_s = (exit|finished|now) − (queued|started)
///     queue_s     = started − queued                    (gaps = 0 documented)
///     execution_s = (exit|finished|now) − started       (else 0)
///     wait_s      = the remainder of the total
///
/// Inverted/equal timestamps clamp to 0 (`max(0.0)`): duplicate or
/// out-of-order stamps yield deterministic, never-negative output. `now`
/// is Some only on the live fold tick; a finished run's total is
/// stamp-derived and identical in both views. Nulls on every field when
/// no stamps exist at all.
fn set_run_duration_fields(o: &mut serde_json::Map<String, Value>, now: Option<f64>) {
    let queued = to_epoch_scalar(o.get("queued_ts"));
    let started = to_epoch_scalar(o.get("started_ts"));
    // The exit stamp: for the execution phase (agent work ends at exit; the
    // exit→finished gap is the run's wait phase).
    let exit = to_epoch_scalar(o.get("exit_ts"));
    let start = queued.or(started);
    // The terminal truth is the FINISH stamp (the exit→finished gap is the
    // run's wait phase and part of its total); the exit alone ends the run
    // only when no finish stamp ever arrived (exited_not_recorded).
    let end = to_epoch_scalar(o.get("finished_ts")).or(exit).or(now);
    let insert = |o: &mut serde_json::Map<String, Value>, k: &str, v: Option<f64>| {
        o.insert(
            k.into(),
            v.map(|x| serde_json::json!(round1(x)))
                .unwrap_or(Value::Null),
        );
    };
    if let (Some(s), Some(e)) = (start, end) {
        let total = (e - s).max(0.0);
        let queue = match (queued, started) {
            (Some(q), Some(x)) if x > q => x - q,
            _ => 0.0,
        };
        let execution = match (started, exit, e) {
            (Some(x), Some(ex), _) if ex > x => ex - x,
            // No exit stamp: the execution window runs to the record's end
            // (an in-flight run, or a finish without a captured exit).
            (Some(x), None, _) if e > x => e - x,
            _ => 0.0,
        };
        insert(o, "total_run_s", Some(total));
        insert(o, "queue_s", Some(queue));
        insert(o, "execution_s", Some(execution));
        insert(o, "wait_s", Some((total - queue - execution).max(0.0)));
    } else {
        insert(o, "total_run_s", None);
        insert(o, "queue_s", None);
        insert(o, "execution_s", None);
        insert(o, "wait_s", None);
    }
}

fn new_run(entry: &Value) -> Value {
    let nul = Value::Null;
    let mut r = Map::new();
    r.insert(
        "run_id".into(),
        entry.get("run_id").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "repo".into(),
        entry.get("repo").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "issue".into(),
        entry.get("issue").cloned().unwrap_or(nul.clone()),
    );
    // The owner identity the run was queued/dispatched under (issue
    // #126/#360): rides the log entry top-level `owner` key; null when
    // the run was queued owner-less (pre-#126 history).
    r.insert(
        "owner".into(),
        entry.get("owner").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "event".into(),
        entry.get("event").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "action".into(),
        entry.get("action").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "models".into(),
        or_falsy(entry.get("models"), Value::Array(vec![])),
    );
    r.insert(
        "log".into(),
        entry.get("log").cloned().unwrap_or(nul.clone()),
    );
    // The run's own metadata (issue #117): a custom automation's name
    // is the display label - spoken as plain text, never markup - and
    // the stage key is separate, for board placement and filtering.
    // Both pass through only when the run's metadata carries them -
    // the pure layer never guesses.
    r.insert("automation".into(), automation_display(entry));
    r.insert(
        "stage".into(),
        entry.get("stage").cloned().unwrap_or(nul.clone()),
    );
    // The run's origin (issue #289): a dedicated `run_type` field -
    // scheduled | manual | retry | fallback - is the ONLY discriminator
    // for the type badge. Two runs sharing a command id must render
    // distinct labels, so no shared field (automation, event, action)
    // may serve as the discriminator. Passes through only when the
    // run's own record carries it; null when it does not - the pure
    // layer never guesses, and an unrecognised origin never renders.
    r.insert(
        "run_type".into(),
        entry.get("run_type").cloned().unwrap_or(nul.clone()),
    );
    // The run's credential source (issue #357): which source kind
    // funded the run - run_override | saved_secret |
    // connected_account | environment_default, per the resolution
    // contract. Passes through only when the run's own record carries
    // it; null when it does not - the pure layer never guesses.
    r.insert(
        "credential_source".into(),
        entry
            .get("credential_source")
            .cloned()
            .unwrap_or(nul.clone()),
    );
    // The pinned rotation member and its turn (issue #210): the
    // dispatch's own fields, surfaced verbatim - `agent` names the
    // member whose credentials funded the run, `turn` its rotation
    // sequence position. Both null on an unpinned run - the pre-#210
    // logs carry neither, and those runs serialise exactly as before.
    r.insert("agent".into(), or_falsy(entry.get("agent"), nul.clone()));
    r.insert(
        "turn".into(),
        entry.get("turn").cloned().unwrap_or(nul.clone()),
    );
    // The runner fleet (issue #184): the run's own dispatch-side
    // record of the fleet it resolved onto - the start record's
    // top-level `runner`, else `attrs.runner` (the trace span's routed
    // spelling). Null when the record named neither: the pre-#208
    // logs serialise exactly as before.
    r.insert("runner".into(), entry_runner(entry));
    r.insert("queued_ts".into(), nul.clone());
    r.insert("queued_iso".into(), nul.clone());
    r.insert("queue_position".into(), nul.clone());
    r.insert("delivery".into(), nul.clone());
    r.insert("seen_ts".into(), nul.clone());
    r.insert("seen_iso".into(), nul.clone());
    r.insert("started_ts".into(), num_or_null(entry_ts(entry)));
    r.insert(
        "started_iso".into(),
        entry.get("ts").cloned().unwrap_or(nul.clone()),
    );
    r.insert("exits".into(), Value::Array(vec![]));
    r.insert("model_retries".into(), Value::Array(vec![]));
    r.insert("quota_retries".into(), Value::Array(vec![]));
    r.insert("session".into(), nul.clone());
    r.insert("exit_code".into(), nul.clone());
    r.insert("exit_ts".into(), nul.clone());
    r.insert("exit_iso".into(), nul.clone());
    r.insert("exit_duration_s".into(), nul.clone());
    r.insert("status".into(), nul.clone()); // from run_finished (or ledger merge)
    r.insert("finished_ts".into(), nul.clone());
    r.insert("finished_iso".into(), nul.clone());
    r.insert("duration_s".into(), nul.clone());
    r.insert("models_tried".into(), Value::Array(vec![])); // from ledger row
    r.insert("in_flight".into(), Value::Bool(false));
    r.insert("flagged".into(), nul.clone());
    r.insert("elapsed_s".into(), nul);
    // The fetch tool's requested URLs (issue #1965): the sanitised URLs
    // extracted from the run's fetch tool calls. Empty array when no
    // fetch calls occurred or the run predates the enrichment.
    r.insert(
        "requested_urls".into(),
        entry
            .get("requested_urls")
            .cloned()
            .unwrap_or(Value::Array(vec![])),
    );
    // The environment identifier (issue #1816): the daemon endpoint
    // this run was ingested from. Null for runs predating the field
    // or single-environment deployments.
    r.insert(
        "environment".into(),
        entry.get("environment").cloned().unwrap_or(Value::Null),
    );
    Value::Object(r)
}

/// The record's runner-fleet stamp (issue #184): the fleet name as the
/// start record carries it - a top-level `runner` (the daemon line's
/// spelling) first, else `attrs.runner` (the trace span's routed
/// spelling). A falsy top-level stamp falls through to the routed one,
/// so a blank name is no fleet and the pre-#208 record is exactly null.
fn entry_runner(entry: &Value) -> Value {
    let routed = entry
        .get("attrs")
        .and_then(|attrs| attrs.get("runner"))
        .cloned()
        .unwrap_or(Value::Null);
    or_falsy(entry.get("runner"), routed)
}

fn run_sort_ts(run: &Value) -> f64 {
    to_epoch_scalar(run.get("started_ts"))
        .or_else(|| to_epoch_scalar(run.get("finished_ts")))
        .or_else(|| to_epoch_scalar(run.get("exit_ts")))
        .or_else(|| to_epoch_scalar(run.get("queued_ts")))
        .unwrap_or(0.0)
}

/// Value-equality of two `.get()` results (Python `==` on JSON values).
fn veq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Ledger row is authoritative finish truth; never demote a status.
fn merge_ledger_row(run: &mut Value, row: &Value) {
    let row_status = row.get("status").cloned().unwrap_or(Value::Null);
    let run_status = run.get("status");
    if run_status.map(|v| v.is_null()).unwrap_or(true) && truthy(&row_status) {
        let ts = ledger_row_ts(row);
        {
            let o = run.as_object_mut().unwrap();
            o.insert("status".into(), row_status.clone());
            o.insert(
                "finished_ts".into(),
                or_falsy(o.get("finished_ts"), num_or_null(ts)),
            );
            o.insert(
                "finished_iso".into(),
                or_falsy(
                    o.get("finished_iso"),
                    iso(ts).map(Value::String).unwrap_or(Value::Null),
                ),
            );
            if o.get("duration_s").map(|v| v.is_null()).unwrap_or(true) {
                o.insert(
                    "duration_s".into(),
                    row.get("duration_s").cloned().unwrap_or(Value::Null),
                );
            }
        }
    }
    {
        let o = run.as_object_mut().unwrap();
        o.insert(
            "session".into(),
            or_falsy(
                o.get("session"),
                row.get("session").cloned().unwrap_or(Value::Null),
            ),
        );
        let tried_empty = o
            .get("models_tried")
            .and_then(|v| v.as_array())
            .map(|a| a.is_empty())
            .unwrap_or(false);
        if let Value::Array(items) = row.get("models_tried").cloned().unwrap_or(Value::Null) {
            if tried_empty {
                o.insert(
                    "models_tried".into(),
                    Value::Array(items.into_iter().filter(|t| t.is_object()).collect()),
                );
            }
        }
        if o.get("model").map(|v| v.is_null()).unwrap_or(true) {
            if let Some(m) = row.get("model") {
                if truthy(m) {
                    o.insert("model".into(), m.clone());
                }
            }
        }
        // The ledger row's own metadata (issue #117) backfills a run
        // whose start line carried none - post-rotation history still
        // names who dispatched it.
        backfill_run_metadata(o, row);
    }
}

/// `to_epoch(row.get("ts_epoch", row.get("ts")))` - the *default only applies
/// when the KEY is missing* (a present-but-null ts_epoch yields None).
fn ledger_row_ts(row: &Value) -> Option<f64> {
    let raw = match row.get("ts_epoch") {
        Some(_) => row.get("ts_epoch"),
        None => row.get("ts"),
    };
    to_epoch_scalar(raw)
}

/// Newest run matching pred; `at` = wall-clock of the log line - runs that
/// START after `at` are invisible (they don't exist yet on the daemon's
/// timeline; the agent_exit line carries no run_id, so a later reuse of the
/// same repo+issue must not steal an old exit).
fn find_open_idx<F: Fn(&Value) -> bool>(runs: &[Value], at: Option<f64>, pred: F) -> Option<usize> {
    for (i, run) in runs.iter().enumerate().rev() {
        if let Some(at) = at {
            let st = run.get("started_ts");
            if st.map(|v| !v.is_null()).unwrap_or(false) {
                if let Some(stv) = to_epoch_scalar(st) {
                    if stv > at {
                        continue;
                    }
                }
            }
        }
        if pred(run) {
            return Some(i);
        }
    }
    None
}

fn orphan_finish(entry: &Value, ts: Option<f64>) -> Value {
    let nul = Value::Null;
    let mut r = Map::new();
    r.insert(
        "run_id".into(),
        entry.get("run_id").cloned().unwrap_or(nul.clone()),
    );
    r.insert("repo".into(), nul.clone());
    r.insert("issue".into(), nul.clone());
    r.insert("event".into(), nul.clone());
    r.insert("action".into(), nul.clone());
    r.insert("models".into(), Value::Array(vec![]));
    r.insert("models_tried".into(), Value::Array(vec![]));
    r.insert("model_retries".into(), Value::Array(vec![]));
    r.insert("quota_retries".into(), Value::Array(vec![]));
    r.insert("exits".into(), Value::Array(vec![]));
    r.insert("queued_ts".into(), nul.clone());
    r.insert("queued_iso".into(), nul.clone());
    r.insert("queue_position".into(), nul.clone());
    r.insert("delivery".into(), nul.clone());
    r.insert("seen_ts".into(), nul.clone());
    r.insert("seen_iso".into(), nul.clone());
    r.insert("started_ts".into(), nul.clone());
    r.insert("started_iso".into(), nul.clone());
    r.insert(
        "log".into(),
        entry.get("log").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "session".into(),
        entry.get("session").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "model".into(),
        entry.get("model").cloned().unwrap_or(nul.clone()),
    );
    r.insert("exit_code".into(), nul.clone());
    r.insert("exit_ts".into(), nul.clone());
    r.insert("exit_iso".into(), nul.clone());
    r.insert("exit_duration_s".into(), nul.clone());
    r.insert(
        "status".into(),
        entry.get("status").cloned().unwrap_or(nul.clone()),
    );
    // The finish's own metadata (issue #117): an automation-dispatched
    // finish carries the same name (plain text, never markup) and the
    // same stage key the run's start did.
    r.insert("automation".into(), automation_display(entry));
    r.insert(
        "stage".into(),
        entry.get("stage").cloned().unwrap_or(nul.clone()),
    );
    // The run's origin (issue #289) - same dedicated-discriminator
    // rule as `new_run`: `run_type` passes through only when the
    // finish record carries it, null otherwise.
    r.insert(
        "run_type".into(),
        entry.get("run_type").cloned().unwrap_or(nul.clone()),
    );
    // The run's credential source (issue #357) - same pass-through
    // rule as `new_run`: the finish record's stamp wins when present.
    r.insert(
        "credential_source".into(),
        entry
            .get("credential_source")
            .cloned()
            .unwrap_or(nul.clone()),
    );
    r.insert("finished_ts".into(), num_or_null(ts));
    r.insert(
        "finished_iso".into(),
        entry.get("ts").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "duration_s".into(),
        entry.get("duration_s").cloned().unwrap_or(nul.clone()),
    );
    r.insert("in_flight".into(), Value::Bool(false));
    r.insert(
        "flagged".into(),
        Value::String("finished_without_started".into()),
    );
    r.insert("elapsed_s".into(), nul);
    // The fetch tool's requested URLs (issue #1965): an orphan finish
    // carries the same enrichment as a normal run.
    r.insert(
        "requested_urls".into(),
        entry
            .get("requested_urls")
            .cloned()
            .unwrap_or(Value::Array(vec![])),
    );
    Value::Object(r)
}

/// Pair daemon log entries into run lifecycle records.
///
/// Rules (derived from agent_daemon.py, not from the prototype):
/// - `run_started` opens a run; `queued`/`event_seen` pair to the run they
///   preceded (by delivery id + repo#issue + chronology).
/// - `agent_exit` has NO run_id - it attaches to the newest OPEN run with
///   the same repo+issue; every attempt exit is kept in `exits`.
/// - `run_finished(run_id)` closes the match: prefer an open run with that
///   run_id that received an exit; else the newest open run with that id;
///   colliding/stale run_ids are tolerated.
/// - `run_finished` for an unknown run_id yields an orphan record flagged
///   "finished_without_started".
/// - `runner_crash(repo)` attaches to the newest open run of that repo with
///   no exit yet and flags it "runner_crashed".
/// - A started run with an exit but no run_finished flags
///   "exited_not_recorded"; a started run with neither exit nor finish is
///   in-flight.
/// - `ledger_runs` (state/ledger.json rows) merge finish truth + models.
///
/// Returns all records (chronological, oldest first).
pub fn pair_runs(entries: &[Value], ledger_runs: &[Value], now: Option<f64>) -> Vec<Value> {
    let ledger_runs: Vec<&Value> = ledger_runs.iter().filter(|r| r.is_object()).collect();
    // by_run_id: LAST row per id wins (ledger keeps newest); Python-dict
    // insertion order preserved (run_id serialized as the Rust key).
    let mut by_run_id_keys: Vec<String> = Vec::new();
    let mut by_run_id: HashMap<String, &Value> = HashMap::new();
    for row in &ledger_runs {
        if let Some(rid) = row.get("run_id") {
            if rid.is_null() {
                continue; // Python: `if rid is not None`
            }
            let key = rid.to_string();
            if !by_run_id_keys.contains(&key) {
                by_run_id_keys.push(key.clone());
            }
            by_run_id.insert(key, row);
        }
    }
    let last_started_ts: Option<f64> = entries
        .iter()
        .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("started"))
        .filter_map(entry_ts)
        .fold(None, |acc: Option<f64>, t| {
            Some(acc.map_or(t, |a| a.max(t)))
        });

    // Owned clones so `_pair` can be attached like Python's `entry["_pair"]`.
    let mut owned: Vec<Value> = entries.to_vec();
    let mut runs: Vec<Value> = Vec::new();
    let mut claimed_by_row: HashSet<usize> = HashSet::new();
    let mut pending_seen: Vec<Value> = Vec::new(); // event_seen entries

    // ---- first pass: pair event_seen -> queued; open runs from run_started
    for (i, entry) in owned.iter_mut().enumerate() {
        if entry.get("kind").and_then(|k| k.as_str()) == Some("event_seen") {
            pending_seen.push(entry.clone());
            continue;
        }
        if entry.get("kind").and_then(|k| k.as_str()) == Some("queued") {
            let deliver = entry.get("delivery").cloned().unwrap_or(Value::Null);
            let mut pair: Map<String, Value> = Map::new();
            if !deliver.is_null() {
                for j in (0..pending_seen.len()).rev() {
                    let cand = &pending_seen[j];
                    if cand.get("delivery") == Some(&deliver) {
                        pair.insert("seen_ts".into(), num_or_null(entry_ts(cand)));
                        pair.insert(
                            "seen_iso".into(),
                            cand.get("ts").cloned().unwrap_or(Value::Null),
                        );
                        pending_seen.remove(j);
                        break;
                    }
                }
            }
            entry
                .as_object_mut()
                .unwrap()
                .insert("_pair".into(), Value::Object(pair));
        }
        let _ = i;
    }

    for entry in owned.iter() {
        let kind = entry.get("kind").and_then(Value::as_str);
        if kind != Some("run_started") && kind != Some(crate::inflight_reconcile::RUN_RESUMED_KIND)
        {
            continue;
        }
        if kind == Some(crate::inflight_reconcile::RUN_RESUMED_KIND) {
            let ts = entry_ts(entry);
            // Reconciled in-flight run (issue #841): merge into the run's
            // existing open row when one matches the exact call id (or the
            // run serial with no finish/exit recorded), so a restart never
            // duplicates the run in pairing; otherwise open a resumed row.
            let call_id = entry.get("call_id").cloned().unwrap_or(Value::Null);
            let child_run = entry.get("child_run").cloned().unwrap_or(Value::Null);
            let existing = runs.iter().position(|r| {
                if r.get("status").is_some_and(|v| !v.is_null()) {
                    return false;
                }
                let same_call = !call_id.is_null() && r.get("call_id") == Some(&call_id);
                let same_run = r.get("run_id").is_some_and(|v| !v.is_null())
                    && veq(r.get("run_id"), entry.get("run_id"));
                same_call || same_run
            });
            let target = match existing {
                Some(idx) => &mut runs[idx],
                None => {
                    runs.push(new_run(entry));
                    let idx = runs.len() - 1;
                    &mut runs[idx]
                }
            };
            let o = target.as_object_mut().unwrap();
            o.insert("resumed".into(), Value::Bool(true));
            if !call_id.is_null() {
                o.insert("call_id".into(), call_id);
            }
            if !child_run.is_null() {
                o.insert("child_run".into(), child_run);
            }
            o.insert("resumed_ts".into(), num_or_null(ts));
            o.insert(
                "resumed_iso".into(),
                entry.get("ts").cloned().unwrap_or(Value::Null),
            );
            continue;
        }
        let ts = entry_ts(entry);
        let mut run = new_run(entry);
        // queued phase: the latest queued (repo+issue) at/before this start
        for i in (0..owned.len()).rev() {
            let cand = &owned[i];
            if cand.get("kind").and_then(|k| k.as_str()) != Some("queued")
                || claimed_by_row.contains(&i)
            {
                continue;
            }
            let cand_ts = entry_ts(cand);
            if cand_ts.is_none() || ts.is_none() || cand_ts.unwrap() > ts.unwrap() {
                continue;
            }
            // Python parity (issue #140): a dict-get of an ABSENT key reads
            // as None - the same as an explicit null. A queued/log entry
            // without repo/issue keys must still pair with a run whose own
            // keys are null (the fleet's oldest log lines pre-date the
            // fields), so both sides normalise to explicit nulls here.
            let cand_repo = cand.get("repo").cloned().unwrap_or(Value::Null);
            let run_repo = run.get("repo").cloned().unwrap_or(Value::Null);
            let cand_issue = cand.get("issue").cloned().unwrap_or(Value::Null);
            let run_issue = run.get("issue").cloned().unwrap_or(Value::Null);
            if !veq(Some(&cand_repo), Some(&run_repo)) || !veq(Some(&cand_issue), Some(&run_issue))
            {
                continue;
            }
            let pair = cand
                .get("_pair")
                .cloned()
                .unwrap_or(Value::Object(Map::new()));
            {
                let o = run.as_object_mut().unwrap();
                o.insert("queued_ts".into(), num_or_null(cand_ts));
                o.insert(
                    "queued_iso".into(),
                    cand.get("ts").cloned().unwrap_or(Value::Null),
                );
                o.insert(
                    "queue_position".into(),
                    cand.get("queue_size").cloned().unwrap_or(Value::Null),
                );
                o.insert(
                    "delivery".into(),
                    cand.get("delivery").cloned().unwrap_or(Value::Null),
                );
                let seen_ts = pair.get("seen_ts");
                if seen_ts.map(|v| !v.is_null()).unwrap_or(false) {
                    o.insert("seen_ts".into(), seen_ts.unwrap().clone());
                    o.insert(
                        "seen_iso".into(),
                        pair.get("seen_iso").cloned().unwrap_or(Value::Null),
                    );
                }
                // A queued-by-automation record's own metadata (issue
                // #117) backfills the run's when the start carried none.
                backfill_run_metadata(o, cand);
            }
            claimed_by_row.insert(i);
            break;
        }
        runs.push(run);
    }

    // ---- second pass: attach progress to opened runs
    for entry in owned.iter() {
        let kind = entry.get("kind").and_then(|k| k.as_str());
        let ts = entry_ts(entry);

        if kind == Some("model_retry") {
            if let Some(ri) =
                find_open_idx(&runs, ts, |r| veq(r.get("run_id"), entry.get("run_id")))
            {
                let o = runs[ri].as_object_mut().unwrap();
                o.entry("model_retries".to_string())
                    .or_insert_with(|| Value::Array(vec![]))
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "model": entry.get("model").cloned().unwrap_or(Value::Null),
                        "exit_code": entry.get("exit_code").cloned().unwrap_or(Value::Null),
                        "ts": entry.get("ts").cloned().unwrap_or(Value::Null),
                    }));
            }
        } else if kind == Some("quota_wait") {
            // The quota pause's own line (issue #158): the wait rides
            // the paused run's row - the walk's exit evidence is
            // `run_finished`'s checkpoint status, this span names the
            // token, the window and the lineage number. An orphan
            // finish (a never-started walk) opened the row above; the
            // span pairs to it by run id exactly as the retries of a
            // started chain do.
            if let Some(ri) =
                find_open_idx(&runs, ts, |r| veq(r.get("run_id"), entry.get("run_id")))
            {
                let o = runs[ri].as_object_mut().unwrap();
                o.entry("quota_retries".to_string())
                    .or_insert_with(|| Value::Array(vec![]))
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "token": entry.get("token").cloned().unwrap_or(Value::Null),
                        "attempt": entry.get("attempt").cloned().unwrap_or(Value::Null),
                        "wait_seconds": entry.get("wait_seconds").cloned().unwrap_or(Value::Null),
                        "ts": entry.get("ts").cloned().unwrap_or(Value::Null),
                    }));
            }
        } else if kind == Some("agent_exit") {
            let want_repo = entry.get("repo").cloned().unwrap_or(Value::Null);
            let want_issue = entry.get("issue").cloned().unwrap_or(Value::Null);
            if let Some(ri) = find_open_idx(&runs, ts, |r| {
                r.get("repo").cloned().unwrap_or(Value::Null) == want_repo
                    && r.get("issue").cloned().unwrap_or(Value::Null) == want_issue
                    && r.get("status").map(|v| v.is_null()).unwrap_or(true)
            }) {
                let mut exit_line = serde_json::json!({
                    "model": entry.get("model").cloned().unwrap_or(Value::Null),
                    "exit_code": entry.get("exit_code").cloned().unwrap_or(Value::Null),
                    "duration_s": entry.get("duration_s").cloned().unwrap_or(Value::Null),
                    "session": entry.get("session").cloned().unwrap_or(Value::Null),
                    "effort": entry.get("effort").cloned().unwrap_or(Value::Null),
                    "advisor": entry.get("advisor").cloned().unwrap_or(Value::Null),
                    "ts": entry.get("ts").cloned().unwrap_or(Value::Null),
                });
                // Only where a level was asked for (issue #5259).
                if let Some(asked) = entry.get(crate::runner::ATTR_REQUESTED_EFFORT) {
                    exit_line[crate::runner::ATTR_REQUESTED_EFFORT] = asked.clone();
                }
                let o = runs[ri].as_object_mut().unwrap();
                o.entry("exits".to_string())
                    .or_insert_with(|| Value::Array(vec![]))
                    .as_array_mut()
                    .unwrap()
                    .push(exit_line);
                // keep the LATEST attempt's exit as the headline
                o.insert(
                    "exit_code".into(),
                    entry.get("exit_code").cloned().unwrap_or(Value::Null),
                );
                o.insert("exit_ts".into(), num_or_null(ts));
                o.insert(
                    "exit_iso".into(),
                    entry.get("ts").cloned().unwrap_or(Value::Null),
                );
                o.insert(
                    "exit_duration_s".into(),
                    entry.get("duration_s").cloned().unwrap_or(Value::Null),
                );
                if truthy(entry.get("session").unwrap_or(&Value::Null)) {
                    o.insert(
                        "session".into(),
                        entry.get("session").cloned().unwrap_or(Value::Null),
                    );
                }
            }
        } else if kind == Some("runner_crash") {
            let want_repo = entry.get("repo").cloned().unwrap_or(Value::Null);
            if let Some(ri) = find_open_idx(&runs, ts, |r| {
                r.get("repo").cloned().unwrap_or(Value::Null) == want_repo
                    && r.get("exit_code").map(|v| v.is_null()).unwrap_or(true)
                    && r.get("status").map(|v| v.is_null()).unwrap_or(true)
            }) {
                let o = runs[ri].as_object_mut().unwrap();
                o.insert("crashed_ts".into(), num_or_null(ts));
                o.insert(
                    "crash_detail".into(),
                    entry.get("detail").cloned().unwrap_or(Value::Null),
                );
            }
        } else if kind == Some("run_finished") {
            let rid = entry.get("run_id").cloned().unwrap_or(Value::Null);
            let close = find_open_idx(&runs, ts, |r| {
                veq(r.get("run_id"), Some(&rid))
                    && r.get("status").map(|v| v.is_null()).unwrap_or(true)
                    && !r.get("exit_code").map(|v| v.is_null()).unwrap_or(true)
            })
            .or_else(|| {
                find_open_idx(&runs, ts, |r| {
                    veq(r.get("run_id"), Some(&rid))
                        && r.get("status").map(|v| v.is_null()).unwrap_or(true)
                })
            });
            match close {
                Some(ri) => {
                    let o = runs[ri].as_object_mut().unwrap();
                    o.insert(
                        "status".into(),
                        entry.get("status").cloned().unwrap_or(Value::Null),
                    );
                    o.insert("finished_ts".into(), num_or_null(ts));
                    o.insert(
                        "finished_iso".into(),
                        entry.get("ts").cloned().unwrap_or(Value::Null),
                    );
                    o.insert(
                        "duration_s".into(),
                        entry.get("duration_s").cloned().unwrap_or(Value::Null),
                    );
                    if truthy(entry.get("session").unwrap_or(&Value::Null)) {
                        o.insert(
                            "session".into(),
                            entry.get("session").cloned().unwrap_or(Value::Null),
                        );
                    }
                    if truthy(entry.get("model").unwrap_or(&Value::Null)) {
                        o.insert(
                            "model".into(),
                            entry.get("model").cloned().unwrap_or(Value::Null),
                        );
                    }
                    // The producing step's resolved tuning (issue #213)
                    // backfills the run row's headline, the model and
                    // session's shape: what dispatched is legible on
                    // every surface that shows the run.
                    if truthy(entry.get("effort").unwrap_or(&Value::Null)) {
                        o.insert(
                            "effort".into(),
                            entry.get("effort").cloned().unwrap_or(Value::Null),
                        );
                    }
                    if truthy(entry.get("advisor").unwrap_or(&Value::Null)) {
                        o.insert(
                            "advisor".into(),
                            entry.get("advisor").cloned().unwrap_or(Value::Null),
                        );
                    }
                    // The finish's own metadata (issue #117) backfills a
                    // start that opened without the name.
                    backfill_run_metadata(o, entry);
                }
                None => runs.push(orphan_finish(entry, ts)),
            }
        }
    }

    let mut ledger_consumed: HashSet<String> = HashSet::new();
    classify_runs(
        &mut runs,
        &by_run_id,
        &mut ledger_consumed,
        now,
        last_started_ts,
    );
    merge_ledger_only_runs(&mut runs, &ledger_runs, &by_run_id, &ledger_consumed);
    // Issue #140: ledger-only records (and any record whose stamps a late
    // merge amended) get the canonical duration fields here too - one pass
    // over the final run set so every shipped record carries them.
    for run in runs.iter_mut() {
        if let Some(o) = run.as_object_mut() {
            set_run_duration_fields(o, now);
        }
    }
    runs.sort_by(|a, b| {
        run_sort_ts(a)
            .partial_cmp(&run_sort_ts(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    }); // stable, oldest first
    runs
}

/// Classify unclosed runs + merge ledger finish truth. Mutates runs.
///
/// Ledger-row targeting is exit-aware: with reused run_ids the row belongs
/// to the run whose agent_exit sits within a few seconds of the row's finish
/// ts; fallback = newest still-open run with that id.
fn classify_runs(
    runs: &mut [Value],
    by_run_id: &HashMap<String, &Value>,
    ledger_consumed: &mut HashSet<String>,
    now: Option<f64>,
    last_started_ts: Option<f64>,
) {
    // Python iterates by_run_id.items() - insertion order, so mirror it by
    // keeping that order in by_run_id_keys at the call site... by_run_id is a
    // plain HashMap; iterate a sorted key snapshot? Order only matters if a
    // row merge could affect another row's target; targets are filtered by
    // the row's own rid, so order is irrelevant. Iterate however.
    for (key, row) in by_run_id.iter() {
        if ledger_consumed.contains(key) {
            continue;
        }
        if let Some(t) = pick_ledger_target_idx(runs, row) {
            merge_ledger_row(&mut runs[t], row);
            ledger_consumed.insert(key.clone());
        } else {
            let _ = row;
        }
    }

    for run in runs.iter_mut() {
        let o = run.as_object_mut().unwrap();
        // Issue #140: the canonical run duration settles here - after all
        // truth (queued/started/exit/finished/status) has folded into the
        // record and before either view reads it. Live folds pass `now`
        // (an in-flight run's total ticks with the refresh); historical
        // folds pass None (a finished run's total is stamp-derived, so
        // both views read the same number for the same run).
        set_run_duration_fields(o, now);
        let is_resumed = o.get("resumed").map(truthy).unwrap_or(false);
        if !o.get("status").map(|v| v.is_null()).unwrap_or(true) {
            o.insert("in_flight".into(), Value::Bool(false));
        } else if is_resumed {
            // Verified live by exact output-bound reconciliation (issue #841):
            // predating the newest daemon start (or an earlier attempt exit
            // before the restart) is expected — the child was rebound live.
            if matches!(
                o.get("flagged").and_then(Value::as_str),
                Some("stale_restart") | Some("exited_not_recorded")
            ) {
                o.remove("flagged");
            }
            o.insert("resumed".into(), Value::Bool(true));
            o.insert("in_flight".into(), Value::Bool(true));
            if let (Some(st), Some(n)) = (to_epoch_scalar(o.get("started_ts")), now) {
                o.insert(
                    "elapsed_s".into(),
                    serde_json::json!(round1((n - st).max(0.0))),
                );
            }
        } else if !o.get("exit_code").map(|v| v.is_null()).unwrap_or(true) {
            // exit recorded but never followed by run_finished
            o.insert(
                "flagged".into(),
                Value::String("exited_not_recorded".into()),
            );
            o.insert("in_flight".into(), Value::Bool(false));
        } else if !o.get("crash_detail").map(|v| v.is_null()).unwrap_or(true) {
            // the runner loop crashed before spawning - the run never ran
            o.insert("flagged".into(), Value::String("runner_crashed".into()));
            o.insert("in_flight".into(), Value::Bool(false));
        } else {
            let started = to_epoch_scalar(o.get("started_ts"));
            if let (Some(st), Some(lst)) = (started, last_started_ts) {
                if st < lst {
                    // predates the newest daemon start: the process died with
                    // this run in flight - never finish; do not fake in-flight
                    o.insert("flagged".into(), Value::String("stale_restart".into()));
                    o.insert("in_flight".into(), Value::Bool(false));
                    continue;
                }
            }
            o.insert("in_flight".into(), Value::Bool(true));
            if let (Some(st), Some(n)) = (started, now) {
                o.insert(
                    "elapsed_s".into(),
                    serde_json::json!(round1((n - st).max(0.0))),
                );
            }
        }
    }
}

/// The run whose exit timestamp matches the ledger row's finish time.
fn pick_ledger_target_idx(runs: &[Value], row: &Value) -> Option<usize> {
    if row.get("status").map(|v| v.is_null()).unwrap_or(true) {
        return None; // partial row: carry no finish truth
    }
    let rid = row.get("run_id");
    let row_ts = ledger_row_ts(row);
    let exited: Vec<usize> = runs
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            !r.get("exit_ts").map(|v| v.is_null()).unwrap_or(true) && veq(r.get("run_id"), rid)
        })
        .map(|(i, _)| i)
        .collect();
    if let Some(rts) = row_ts {
        let near: Vec<usize> = exited
            .iter()
            .copied()
            .filter(|i| {
                (to_epoch_scalar(runs[*i].get("exit_ts")).unwrap_or(0.0) - rts).abs() <= 5.0
            })
            .collect();
        if near.len() == 1 {
            return Some(near[0]);
        }
    }
    let open_runs: Vec<usize> = runs
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            veq(r.get("run_id"), rid) && r.get("status").map(|v| v.is_null()).unwrap_or(true)
        })
        .map(|(i, _)| i)
        .collect();
    if !open_runs.is_empty() {
        // Python max(key=...) -> the FIRST maximal element
        return max_first(open_runs.into_iter(), |i| {
            to_epoch_scalar(runs[i].get("started_ts")).unwrap_or(0.0)
        });
    }
    if !exited.is_empty() {
        return max_first(exited.into_iter(), |i| {
            to_epoch_scalar(runs[i].get("exit_ts")).unwrap_or(0.0)
        });
    }
    None
}

/// Python `max(iterable, key=...)` parity: the FIRST maximal element wins.
fn max_first<I: Iterator<Item = usize>>(it: I, key: impl Fn(usize) -> f64) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for x in it {
        let k = key(x);
        match best {
            None => best = Some((x, k)),
            Some((_bx, bk)) if k > bk => best = Some((x, k)),
            _ => {}
        }
    }
    best.map(|(x, _)| x)
}

/// Ledger rows with no `run_started` in the visible log window become
/// ledger-only records (post-rotation history) - never in-flight.
fn merge_ledger_only_runs(
    runs: &mut Vec<Value>,
    ledger_runs: &[&Value],
    by_run_id: &HashMap<String, &Value>,
    ledger_consumed: &HashSet<String>,
) {
    for row in ledger_runs {
        let rid = match row.get("run_id") {
            Some(v) if !v.is_null() => v,
            _ => continue,
        };
        let key = rid.to_string();
        if ledger_consumed.contains(&key) || !by_run_id.contains_key(&key) {
            continue;
        }
        if row.get("status").map(|v| v.is_null()).unwrap_or(true) {
            continue; // partial row: nothing truthful to show
        }
        let mut run = ledger_only_run(row);
        merge_ledger_row(&mut run, row);
        if run.get("status").map(|v| v.is_null()).unwrap_or(true) {
            continue;
        }
        runs.push(run);
        let _ = &key; // (borrow note: key consumed per-iteration)
    }
}

fn ledger_only_run(row: &Value) -> Value {
    let ts = ledger_row_ts(row);
    let iso_ts = |t: Option<f64>| iso(t).map(Value::String).unwrap_or(Value::Null);
    let started_iso = match ts {
        Some(t) if t != 0.0 => iso_ts(Some(t)),
        _ => Value::Null,
    };
    let models_tried: Vec<Value> = match row.get("models_tried").cloned().unwrap_or(Value::Null) {
        Value::Array(items) => items.into_iter().filter(|t| t.is_object()).collect(),
        _ => vec![],
    };
    let nul = Value::Null;
    let mut r = Map::new();
    r.insert(
        "run_id".into(),
        row.get("run_id").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "repo".into(),
        row.get("repo").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "issue".into(),
        row.get("issue").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "event".into(),
        row.get("event").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "action".into(),
        row.get("action").cloned().unwrap_or(nul.clone()),
    );
    r.insert("models".into(), Value::Array(vec![]));
    r.insert("models_tried".into(), Value::Array(models_tried));
    r.insert("model_retries".into(), Value::Array(vec![]));
    r.insert("quota_retries".into(), Value::Array(vec![]));
    r.insert("exits".into(), Value::Array(vec![]));
    r.insert("queued_ts".into(), nul.clone());
    r.insert("queued_iso".into(), nul.clone());
    r.insert("queue_position".into(), nul.clone());
    r.insert("delivery".into(), nul.clone());
    r.insert("seen_ts".into(), nul.clone());
    r.insert("seen_iso".into(), nul.clone());
    r.insert("started_ts".into(), num_or_null(ts));
    r.insert("started_iso".into(), started_iso);
    r.insert("log".into(), row.get("log").cloned().unwrap_or(nul.clone()));
    r.insert(
        "session".into(),
        row.get("session").cloned().unwrap_or(nul.clone()),
    );
    r.insert(
        "model".into(),
        row.get("model").cloned().unwrap_or(nul.clone()),
    );
    r.insert("exit_code".into(), nul.clone());
    r.insert("exit_ts".into(), nul.clone());
    r.insert("exit_iso".into(), nul.clone());
    r.insert("exit_duration_s".into(), nul.clone());
    r.insert("status".into(), nul.clone());
    // The ledger row's metadata (issue #117): same names, same rule -
    // the display label speaks its text, the stage stays machine data.
    r.insert("automation".into(), automation_display(row));
    r.insert(
        "stage".into(),
        row.get("stage").cloned().unwrap_or(nul.clone()),
    );
    // The run's origin (issue #289): same dedicated-discriminator rule -
    // passes through only when the ledger row carries it.
    r.insert(
        "run_type".into(),
        row.get("run_type").cloned().unwrap_or(nul.clone()),
    );
    // The run's credential source (issue #357): same rule - the
    // ledger row's stamp, null when the row carries none.
    r.insert(
        "credential_source".into(),
        row.get("credential_source").cloned().unwrap_or(nul.clone()),
    );
    r.insert("finished_ts".into(), num_or_null(ts));
    r.insert(
        "finished_iso".into(),
        match ts {
            Some(t) if t != 0.0 => iso_ts(Some(t)),
            _ => Value::Null,
        },
    );
    r.insert(
        "duration_s".into(),
        row.get("duration_s").cloned().unwrap_or(nul.clone()),
    );
    r.insert("in_flight".into(), Value::Bool(false));
    r.insert("flagged".into(), Value::String("ledger_only".into()));
    r.insert("elapsed_s".into(), nul);
    // The fetch tool's requested URLs (issue #1965): a ledger-only run
    // carries the same enrichment as any other run.
    r.insert(
        "requested_urls".into(),
        row.get("requested_urls")
            .cloned()
            .unwrap_or(Value::Array(vec![])),
    );
    Value::Object(r)
}

// --------------------------------------------------------------------------
// Snapshots
// --------------------------------------------------------------------------

/// Pending queue from `queued` lines.
///
/// - FIFO order (oldest first); the newest `limit` events are kept.
/// - position = the daemon's queue_size (honored verbatim).
/// - dedupe by delivery: the latest occurrence per delivery wins.
/// - dispatched events (consumed by a paired run_started with the same
///   repo+issue after the queued line) drop OUT of the pending list.
/// - entries older than the newest `started` line are marked stale=True.
pub fn queue_snapshot(entries: &[Value], limit: usize, now: Option<f64>) -> Vec<Value> {
    let now = now.unwrap_or(0.0);
    let queued_all: Vec<&Value> = entries
        .iter()
        .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("queued"))
        .collect();
    let queued: Vec<&&Value> = if limit > 0 && queued_all.len() > limit {
        queued_all[queued_all.len() - limit..].iter().collect()
    } else {
        queued_all.iter().collect()
    };

    // dedupe by delivery (keep the latest occurrence per delivery id)
    let delivery_key = |e: &Value, pos: usize| -> String {
        match truthy_get(e, "delivery") {
            Some(d) => py_str(d),
            None => format!("nodelivery@{}", pos),
        }
    };
    let mut by_delivery: HashMap<String, usize> = HashMap::new();
    for (pos, e) in queued.iter().enumerate() {
        by_delivery.insert(delivery_key(e, pos), pos);
    }
    let deduped: Vec<&&Value> = (0..queued.len())
        .filter(|pos| by_delivery.get(&delivery_key(queued[*pos], *pos)).copied() == Some(*pos))
        .map(|pos| queued[pos])
        .collect();

    // dispatched: a run_started (or a reconciled run_resumed, issue #841 —
    // without this a resumed item would ALSO sit in the queue snapshot,
    // double-counting its dispatch) with same repo+issue at/after the queued ts
    let starts: Vec<(Value, Value, Option<f64>)> = entries
        .iter()
        .filter(|e| {
            matches!(
                e.get("kind").and_then(Value::as_str),
                Some("run_started") | Some(crate::inflight_reconcile::RUN_RESUMED_KIND)
            )
        })
        .map(|e| {
            (
                e.get("repo").cloned().unwrap_or(Value::Null),
                e.get("issue").cloned().unwrap_or(Value::Null),
                entry_ts(e),
            )
        })
        .collect();
    let last_started: Option<f64> = entries
        .iter()
        .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("started"))
        .map(|e| entry_ts(e).unwrap_or(0.0))
        .fold(None, |acc: Option<f64>, t| {
            Some(acc.map_or(t, |a| if t > a { t } else { a }))
        });

    let mut out: Vec<Value> = Vec::new();
    for e in deduped {
        let ts = entry_ts(e);
        let dispatched = starts.iter().any(|(rk, ri, rt)| {
            matches!((rt, ts), (Some(rt), Some(qts)) if *rt >= qts)
                && rk == &e.get("repo").cloned().unwrap_or(Value::Null)
                && ri == &e.get("issue").cloned().unwrap_or(Value::Null)
        });
        if dispatched {
            continue;
        }
        out.push(serde_json::json!({
            "ts": e.get("ts").cloned().unwrap_or(Value::Null),
            "ts_epoch": num_or_null(ts),
            "event": e.get("event").cloned().unwrap_or(Value::Null),
            "repo": e.get("repo").cloned().unwrap_or(Value::Null),
            "issue": e.get("issue").cloned().unwrap_or(Value::Null),
            "owner": e.get("owner").cloned().unwrap_or(Value::Null),
            "action": e.get("action").cloned().unwrap_or(Value::Null),
            "delivery": e.get("delivery").cloned().unwrap_or(Value::Null),
            // The queued pin, when the producer names one (issue #210):
            // the member the event's turn is riding and the turn number
            // - surfaced verbatim, null when the queued line carries
            // neither (the pre-#210 logs serialise exactly as before).
            "agent": e.get("agent").cloned().unwrap_or(Value::Null),
            "turn": e.get("turn").cloned().unwrap_or(Value::Null),
            // The resolved owner and runner (issues #126, #208): the
            // queue's own record of who the run rides for and the
            // fleet it resolved onto - null when the queue carried
            // neither (the pre-#208 logs serialise exactly as before).
            "owner": e.get("owner").cloned().unwrap_or(Value::Null),
            "runner": e.get("runner").cloned().unwrap_or(Value::Null),
            // The requested model (issue #190): the chain entry the
            // planning edge resolved at enqueue - the run's own record
            // of what was queued for it, decided then, never recomputed
            // from live config on the fold. Null when the queue carried
            // none (the pre-#190 logs serialise exactly as before).
            "model": e.get("model").cloned().unwrap_or(Value::Null),
            // The stage metadata (issue #200): the stage the dispatch
            // enters and, when the record set it, the step its row
            // is - the snapshot of a multi-stage line reports where
            // in the pipeline each entry waits. Absent keys stay
            // null: the pre-#200 logs serialise exactly as before.
            "stage": e.get("stage").cloned().unwrap_or(Value::Null),
            "step": e.get("step").cloned().unwrap_or(Value::Null),
            "position": e.get("queue_size").cloned().unwrap_or(Value::Null),
            "elapsed_s": match (ts, Some(now)) {
                (Some(t), Some(n)) => serde_json::json!(round1((n - t).max(0.0))),
                _ => Value::Null,
            },
            "stale": Value::Bool(match last_started {
                Some(lst) => matches!(ts, Some(t) if t < lst),
                None => false,
            }),
            // The environment identifier (issue #1816): the daemon
            // endpoint this queued event was ingested from. Null when
            // the entry predates the field or the deployment is
            // single-environment.
            "environment": e.get("environment").cloned().unwrap_or(Value::Null),
        }));
    }
    // Surface reconciled in-flight runs in the queue snapshot with a distinct
    // `resumed` marker (issue #841). Only computed when reconciliation produced
    // such entries, so legacy snapshots keep their exact shape and cost.
    let has_resumed = entries.iter().any(|e| {
        e.get("kind").and_then(Value::as_str) == Some(crate::inflight_reconcile::RUN_RESUMED_KIND)
    });
    let resumed_runs = if has_resumed {
        pair_runs(entries, &[], Some(now))
    } else {
        Vec::new()
    };
    for run in resumed_runs.iter().filter(|r| {
        r.get("resumed").map(truthy).unwrap_or(false)
            && r.get("in_flight").map(truthy).unwrap_or(false)
    }) {
        let started = to_epoch_scalar(run.get("started_ts"));
        out.push(serde_json::json!({
            "ts": run.get("resumed_iso").cloned().unwrap_or(Value::Null),
            "ts_epoch": num_or_null(to_epoch_scalar(run.get("resumed_ts"))),
            "event": run.get("event").cloned().unwrap_or(Value::Null),
            "repo": run.get("repo").cloned().unwrap_or(Value::Null),
            "issue": run.get("issue").cloned().unwrap_or(Value::Null),
            "action": run.get("action").cloned().unwrap_or(Value::Null),
            "delivery": run.get("delivery").cloned().unwrap_or(Value::Null),
            "position": Value::Null,
            "elapsed_s": match (started, Some(now)) {
                (Some(t), Some(n)) => serde_json::json!(round1((n - t).max(0.0))),
                _ => Value::Null,
            },
            "stale": Value::Bool(false),
            "resumed": Value::Bool(true),
            "in_flight": Value::Bool(true),
            "run_id": run.get("run_id").cloned().unwrap_or(Value::Null),
            "call_id": run.get("call_id").cloned().unwrap_or(Value::Null),
        }));
    }
    out.sort_by(|a, b| {
        let ka = (
            a.get("ts_epoch").map(|v| v.is_null()).unwrap_or(true),
            to_epoch_scalar(a.get("ts_epoch")).unwrap_or(0.0),
        );
        let kb = (
            b.get("ts_epoch").map(|v| v.is_null()).unwrap_or(true),
            to_epoch_scalar(b.get("ts_epoch")).unwrap_or(0.0),
        );
        ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// Recent queue_full_drop events (enqueue declined), newest first.
pub fn queue_drops(entries: &[Value], limit: usize) -> Vec<Value> {
    let mut out: Vec<Value> = entries
        .iter()
        .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("queue_full_drop"))
        .map(|e| {
            serde_json::json!({
                "ts": e.get("ts").cloned().unwrap_or(Value::Null),
                "repo": e.get("repo").cloned().unwrap_or(Value::Null),
                "issue": e.get("issue").cloned().unwrap_or(Value::Null),
                // The environment identifier (issue #1816).
                "environment": e.get("environment").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    if limit > 0 && out.len() > limit {
        out = out.split_off(out.len() - limit);
    }
    out.reverse();
    out
}

/// Smee stream health from open/error timestamps only.
///
/// - health: "down" if the newest bad (error/closed/reconnect) line is newer
///   than the newest good (open/ready/recovered) line; "up" if a good line
///   exists; "no-data" if no smee lines at all.
/// - gap_s: after an open→error→open recovery, `gap_s = last_open -
///   last_error` (the down stretch that just ended); while down, `gap_s =
///   now - last_error` (ongoing). `missed_window`: human string for the span.
pub fn stream_health(entries: &[Value], now: Option<f64>) -> Value {
    let now = now.unwrap_or(0.0);
    let mut last_open: Option<f64> = None;
    let mut last_ready: Option<f64> = None;
    let mut last_error: Option<f64> = None;
    let mut last_error_detail: Option<Value> = None;
    let mut last_recovered: Option<Value> = None;
    let (mut reconnects, mut errors_n) = (0i64, 0i64);

    for entry in entries {
        let kind = entry.get("kind").and_then(|k| k.as_str());
        let ts = entry_ts(entry);
        if kind == Some(SMEE_OPEN_KIND) {
            last_open = ts;
        } else if kind == Some(SMEE_READY_KIND) {
            last_ready = ts;
        } else if STREAM_ERROR_KINDS.iter().any(|k| kind == Some(*k)) && ts.is_some() {
            errors_n += 1;
            if kind == Some("smee_reconnect") {
                reconnects += 1;
            }
            let is_newer = match (ts, last_error) {
                (Some(t), Some(le)) => t >= le,
                _ => true,
            };
            if is_newer {
                last_error = ts;
                let mut detail = serde_json::json!({
                    "kind": entry.get("kind").cloned().unwrap_or(Value::Null),
                    "error": entry.get("error").cloned().unwrap_or(Value::Null),
                    "retry_in": entry.get("retry_in").cloned().unwrap_or(Value::Null),
                });
                // The classified fields when the emitting edge carried
                // them (issue #123): the class variant name, the status
                // code and the concise message - the dashboard renders
                // the classification, never a raw error body.
                if let Some(detail_obj) = detail.as_object_mut() {
                    for key in ["class", "status", "message"] {
                        if let Some(value) = entry.get(key) {
                            if !value.is_null() {
                                detail_obj.insert(key.into(), value.clone());
                            }
                        }
                    }
                }
                last_error_detail = Some(detail);
            }
        } else if kind == Some(SMEE_RECOVERED_KIND) && ts.is_some() {
            last_recovered = Some(serde_json::json!({
                "ts": entry.get("ts").cloned().unwrap_or(Value::Null),
                "ts_epoch": num_or_null(ts),
                "gap_s": entry.get("gap_s").cloned().unwrap_or(Value::Null),
                "missed_window": entry.get("missed_window").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    let mut goods: Vec<f64> = Vec::new();
    if let Some(t) = last_open {
        goods.push(t);
    }
    if let Some(t) = last_ready {
        goods.push(t);
    }
    if let Some(lr) = &last_recovered {
        if let Some(t) = to_epoch_scalar(lr.get("ts_epoch")) {
            goods.push(t);
        }
    }
    let last_good: Option<f64> = goods
        .iter()
        .copied()
        .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |x| x.max(t))));

    let health = if last_good.is_none() && last_error.is_none() {
        "no-data"
    } else if last_error.is_some()
        && (last_good.is_none() || last_error.unwrap() > last_good.unwrap())
    {
        "down"
    } else {
        "up"
    };

    let recovered = match (last_open, last_error) {
        (Some(lo), Some(le)) if health == "up" && lo >= le => Some((lo, le)),
        _ => None,
    };
    let (gap_s, missed_window) = if let (true, Some(le)) = (health == "down", last_error) {
        let gap = round1((now - le).max(0.0));
        let err = last_error_detail
            .as_ref()
            .and_then(|d| truthy_get(d, "error"))
            .map(py_str)
            .unwrap_or_else(|| "unknown error".into());
        (
            Some(gap),
            Some(format!(
                "ongoing {} (down since {})",
                fmt_duration(Some(now - le)).unwrap_or_default(),
                err
            )),
        )
    } else if let Some((lo, le)) = recovered {
        // contract: gap_s = last_open - last_error (the just-ended down stretch)
        let gap = round1((lo - le).max(0.0));
        (
            Some(gap),
            Some(format!(
                "{} ({} → {})",
                fmt_duration(Some(gap)).unwrap_or_default(),
                iso(Some(le)).unwrap_or_default(),
                iso(Some(lo)).unwrap_or_default()
            )),
        )
    } else {
        (None, None)
    };

    let mut health_obj = serde_json::json!({
        "health": health,
        "last_open": iso(last_open).map(Value::String).unwrap_or(Value::Null),
        "last_error": iso(last_error).map(Value::String).unwrap_or(Value::Null),
        "gap_s": num_or_null(gap_s),
        "missed_window": missed_window.map(Value::String).unwrap_or(Value::Null),
        "last_ready": iso(last_ready).map(Value::String).unwrap_or(Value::Null),
        "last_error_detail": last_error_detail.unwrap_or(Value::Null),
        "last_recovered": last_recovered.unwrap_or(Value::Null),
        "errors": errors_n,
        "reconnects": reconnects,
    });
    // Reconciled in-flight runs (issue #841) ride stream health when present;
    // legacy health objects without any reconciliation are untouched.
    let resumed_count = entries
        .iter()
        .filter(|e| crate::inflight_reconcile::is_resumed_entry(e))
        .count();
    if resumed_count > 0 {
        let last_resumed = entries
            .iter()
            .filter(|e| crate::inflight_reconcile::is_resumed_entry(e))
            .filter_map(entry_ts)
            .fold(None, |acc: Option<f64>, t| {
                Some(acc.map_or(t, |a| a.max(t)))
            });
        if let Some(o) = health_obj.as_object_mut() {
            o.insert("resumed_runs".into(), serde_json::json!(resumed_count));
            o.insert(
                "last_resumed".into(),
                iso(last_resumed).map(Value::String).unwrap_or(Value::Null),
            );
        }
    }
    health_obj
}

/// PID/version/model_chain/uptime from the newest `started` line.
pub fn daemon_info(entries: &[Value], now: Option<f64>) -> Option<Value> {
    let now = now.unwrap_or(0.0);
    let mut started: Option<&Value> = None;
    let mut startup_env: Option<&Value> = None;
    for entry in entries {
        if entry.get("kind").and_then(|k| k.as_str()) == Some("started") {
            started = Some(entry);
        } else if entry.get("kind").and_then(|k| k.as_str()) == Some("startup_env") {
            startup_env = Some(entry);
        }
    }
    let started = started?;
    let chain_raw = started.get("model_chain").cloned().unwrap_or(Value::Null);
    let chain = match &chain_raw {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|m| {
                    if m.is_null() {
                        Value::String("opencode-default".into())
                    } else {
                        m.clone()
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    };
    let repos = match started.get("repos").cloned().unwrap_or(Value::Null) {
        // Python: repos if isinstance(repos, int) else None (bool IS an int)
        v @ (Value::Number(_) | Value::Bool(_)) => match &v {
            Value::Number(n) if !n.is_i64() && !n.is_u64() => Value::Null,
            _ => v,
        },
        _ => Value::Null,
    };
    let ts = entry_ts(started);
    let uptime_s = match ts {
        Some(t) if now != 0.0 => Some(round1(now - t)),
        _ => None,
    };
    Some(serde_json::json!({
        "pid": started.get("pid").cloned().unwrap_or(Value::Null),
        "version": started.get("version").cloned().unwrap_or(Value::Null),
        "model_chain": if chain_raw.is_null() { Value::Array(vec![]) } else { chain },
        "repos": repos,
        "started_iso": started.get("ts").cloned().unwrap_or(Value::Null),
        "uptime_s": num_or_null(uptime_s),
        "path_env": startup_env.and_then(|se| se.get("path")).cloned().unwrap_or(Value::Null),
        "secrets_hardening": crate::secrets::latest_in_entries(entries.iter())
            .map(|h| serde_json::to_value(h).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    }))
}

/// The executed model of one run row (issue #190): the latest attempt's
/// producing model the row's own `exits` carry - what executed, never
/// what was requested (the run row spells the requested chain in its
/// `models`). The newest exit wins; a run whose exits recorded no model
/// (nothing produced yet, or ever) carries null.
fn executed_model_of_run(run: &Value) -> Value {
    run.get("exits")
        .and_then(Value::as_array)
        .and_then(|exits| {
            exits.iter().rev().find_map(|exit| {
                match exit.get("model").cloned().unwrap_or(Value::Null) {
                    model if truthy(&model) => Some(model),
                    _ => None,
                }
            })
        })
        .unwrap_or(Value::Null)
}

/// `repo#issue` -> in-flight run (pure run-state derivation).
pub fn assignment_map(runs: &[Value], _now: Option<f64>) -> Value {
    let mut out = Map::new();
    for run in runs {
        let in_flight = run.get("in_flight").map(truthy).unwrap_or(false);
        if in_flight && truthy_get(run, "repo").is_some() && truthy_get(run, "issue").is_some() {
            let key = format!(
                "{}#{}",
                py_str(run.get("repo").unwrap()),
                py_str(run.get("issue").unwrap())
            );
            let mut row = serde_json::json!({
                "run_id": run.get("run_id").cloned().unwrap_or(Value::Null),
                "issue": run.get("issue").cloned().unwrap_or(Value::Null),
                "repo": run.get("repo").cloned().unwrap_or(Value::Null),
                "event": run.get("event").cloned().unwrap_or(Value::Null),
                "action": run.get("action").cloned().unwrap_or(Value::Null),
                "started_iso": run.get("started_iso").cloned().unwrap_or(Value::Null),
                "elapsed_s": run.get("elapsed_s").cloned().unwrap_or(Value::Null),
                // The pinned ownership (issue #210): the member whose
                // credentials fund the in-flight run and the turn it
                // rode - the queue snapshot's own answer to "who is
                // next", never a guess off the queue's order.
                "agent": run.get("agent").cloned().unwrap_or(Value::Null),
                "turn": run.get("turn").cloned().unwrap_or(Value::Null),
                // The runner fleet (issue #184): the fleet the
                // in-flight run resolved onto, the run row's own
                // stamp - the map's answer to "which runner pool is
                // this run holding". Null on a fleet-less run (the
                // pre-#208 logs), so every existing row is additive.
                "runner": run.get("runner").cloned().unwrap_or(Value::Null),
                // The executed model (issue #190): the latest
                // attempt's producing model the run's own trace
                // carries (its exits) - the model attribution rides
                // the map, never a guess off the requested chain.
                // Null while no exit has recorded one.
                "model": executed_model_of_run(run),
                // The environment identifier (issue #1816).
                "environment": run.get("environment").cloned().unwrap_or(Value::Null),
            });
            if run.get("resumed").map(truthy).unwrap_or(false) {
                if let Some(o) = row.as_object_mut() {
                    o.insert("resumed".into(), Value::Bool(true));
                    if let Some(cid) = run.get("call_id") {
                        o.insert("call_id".into(), cid.clone());
                    }
                }
            }
            out.insert(key, row);
        }
    }
    Value::Object(out)
}

// --------------------------------------------------------------------------
// Payload assembly (the /api/lifecycle contract)
// --------------------------------------------------------------------------

/// The Python `except`-payload (bad outer shapes degrade, never crash).
fn error_payload(now_raw: Option<f64>, msg: &str) -> Value {
    serde_json::json!({
        "generated_ts": iso(now_raw).map(Value::String).unwrap_or(Value::Null),
        "in_flight": [],
        "assignments": {},
        "queue": [],
        "queue_drops": [],
        "recent_runs": [],
        "stream": {
            "health": "no-data", "last_open": null, "last_error": null,
            "gap_s": null, "missed_window": null,
        },
        "daemon": null,
        "ledger_stats": {},
        "ledger_sources": [],
        "log_sources": [],
        "parse_errors": -1,
        "error": msg.chars().take(200).collect::<String>(),
    })
}

/// Python `len(ledger.get(key) or {})` on a JSON value: falsy values count
/// 0; dicts/strings/arrays have len(); truthy numbers/bools raise
/// `TypeError: object of type '<type>' has no len()` (returned as Err).
fn py_len_stat(v: Option<&Value>) -> Result<usize, String> {
    match v {
        None => Ok(0),
        Some(x) if !truthy(x) => Ok(0), // None/0/""/[]/{} -> `or {}` -> len 0
        Some(Value::Object(o)) => Ok(o.len()),
        Some(Value::Array(a)) => Ok(a.len()),
        Some(Value::String(s)) => Ok(s.chars().count()),
        Some(Value::Bool(_)) => Err("TypeError: object of type 'bool' has no len()".into()),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => {
            Err("TypeError: object of type 'int' has no len()".into())
        }
        Some(Value::Number(_)) => Err("TypeError: object of type 'float' has no len()".into()),
        Some(_) => Ok(0),
    }
}

/// Python type() name for the TypeError messages.
fn type_name_of(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        _ => "int",
    }
}

/// Assemble the /api/lifecycle payload. Takes data, never I/O.
///
/// Contract keys (plus informational extras): {in_flight, queue,
/// recent_runs(25 newest first), stream:{health, last_open, last_error,
/// gap_s}, daemon:{pid, version, model_chain, uptime_s}, parse_errors}.
/// Missing/empty inputs produce empty sections and stream.health "no-data".
pub fn build_lifecycle(
    log_texts: &[String],
    ledger_data: Option<&Value>,
    now: Option<f64>,
    ledger_sources: Option<Value>,
    tail: usize,
) -> Value {
    // Python: now = to_epoch(now) if now is not None else time.time()
    // ADR D2: the core has no clock. Python resolved `now=None` to
    // time.time(); here the edge layer always passes the wall-clock now
    // (spiral-cli::serve), so None falls back to the epoch for direct
    // library calls.
    let now_resolved = now.unwrap_or(0.0);
    // Python degrades to the exception payload inside the try; the `now`
    // local is only unassigned if resolution itself raised - impossible
    // here, so the raw arg suffices for the degraded branch.
    let now_raw = now;

    // Python: ledger = ledger_data if isinstance(ledger_data, dict) else {}
    let coerced = Value::Object(Map::new());
    let ledger = match ledger_data {
        Some(v) if v.is_object() => v,
        _ => &coerced,
    };

    // runs: [r for r in (ledger.get("runs") or []) if isinstance(r, dict)] -
    // truthy non-iterable (numbers/bools) raise TypeError in Python and land
    // in the degraded payload; strings/dicts merely iterate to non-dicts.
    let ledger_runs: Vec<Value> = match truthy_get(ledger, "runs") {
        Some(Value::Array(items)) => items.iter().filter(|r| r.is_object()).cloned().collect(),
        Some(Value::Object(_)) | Some(Value::String(_)) => vec![],
        Some(other) if truthy(other) => {
            return error_payload(
                now_raw,
                &format!(
                    "TypeError: '{}' object is not iterable",
                    type_name_of(other)
                ),
            );
        }
        _ => vec![],
    };

    // Python: len(ledger.get("deliveries") or {}) - truthy numbers/bools have
    // no len() and raise into the degraded payload (strings/arrays do have).
    let deliveries_len = match py_len_stat(truthy_get(ledger, "deliveries")) {
        Ok(n) => n,
        Err(msg) => return error_payload(now_raw, &msg),
    };
    let issue_last_run_len = match py_len_stat(truthy_get(ledger, "issue_last_run")) {
        Ok(n) => n,
        Err(msg) => return error_payload(now_raw, &msg),
    };

    let (entries, parse_errors, per_source) = parse_logs(log_texts, tail);

    let runs = pair_runs(&entries, &ledger_runs, Some(now_resolved));
    let in_flight: Vec<Value> = runs
        .iter()
        .filter(|r| r.get("in_flight").map(truthy).unwrap_or(false))
        .cloned()
        .collect();

    // Issue #1570: stamp each in-flight run with its derived liveness
    // (working/stalled/idle), computed from span ingest freshness. This
    // is the single source of truth every view reads - the desktop UI's
    // working indicator and Stop control, the JSON API, the CLI tables -
    // so they can never disagree (pitfall 1).
    let in_flight: Vec<Value> = in_flight
        .into_iter()
        .map(|mut run| {
            let liveness = crate::run_liveness::derive_liveness_from_run(&run, now_resolved, None);
            if let Some(obj) = run.as_object_mut() {
                obj.insert(
                    "liveness".into(),
                    serde_json::Value::String(liveness.word().to_string()),
                );
            }
            run
        })
        .collect();

    let mut ranked: Vec<Value> = runs.clone();
    ranked.sort_by(|a, b| {
        run_sort_ts(a)
            .partial_cmp(&run_sort_ts(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    }); // stable, oldest first (Python parity)
    ranked.reverse();
    let recent: Vec<Value> = ranked.into_iter().take(RECENT_RUNS).collect();
    let queue = queue_snapshot(&entries, QUEUE_LIMIT, Some(now_resolved));
    let drops = queue_drops(&entries, QUEUE_DROPS_LIMIT);

    let mut p = Map::new();
    p.insert(
        "generated_ts".into(),
        iso(Some(now_resolved))
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    p.insert("in_flight".into(), Value::Array(in_flight));
    p.insert(
        "assignments".into(),
        assignment_map(&runs, Some(now_resolved)),
    );
    p.insert("queue".into(), Value::Array(queue));
    p.insert("queue_drops".into(), Value::Array(drops));
    p.insert("recent_runs".into(), Value::Array(recent));
    p.insert("stream".into(), stream_health(&entries, Some(now_resolved)));
    p.insert(
        "daemon".into(),
        daemon_info(&entries, Some(now_resolved)).unwrap_or(Value::Null),
    );
    p.insert(
        "ledger_stats".into(),
        serde_json::json!({
            "deliveries_tracked": deliveries_len,
            "issue_last_run": issue_last_run_len,
            "runs_recorded": ledger_runs.len(),
        }),
    );
    p.insert(
        "ledger_sources".into(),
        ledger_sources.unwrap_or_else(|| Value::Array(vec![])),
    );
    p.insert("log_sources".into(), Value::Array(per_source));
    p.insert("parse_errors".into(), serde_json::json!(parse_errors));
    Value::Object(p)
}

// --------------------------------------------------------------------------
// Owner grouping (issue #360)
// --------------------------------------------------------------------------

/// The owner-grouping modes the API accepts for `group_by`.
pub const GROUP_BY_VALUES: [&str; 2] = ["owner", "status"];

/// Group the lifecycle payload by owner (issue #360): `recent_runs`,
/// `in_flight` and `queue` become owner sections - `{"owner": <id>,
/// "items": [...]}` - instead of flat lists. The caller resolves the
/// owner identities: `resolve_owner` takes the DISTINCT owner ids seen
/// in one pass and returns their display names (batched - never per
/// item); an id it has no name for reads back as the raw id string.
///
/// - Entries whose owner is null/empty share the `unnamed` bucket.
/// - `self_email` (the current user, case-insensitively) marks its
///   section's name with [`SELF_SUFFIX`].
/// - The payload gains `grouped_by: "owner"` (or `"status"` on the
///   fallback) so a client can tell what it got; `grouped_by` is the
///   only key added, every other key passes through untouched.
///
/// `group_by == "status"` (or anything else): zero owner lookups - the
/// payload passes through with `grouped_by: "status"` (the fallback the
/// UI keys off when owner data is absent). Never panics, never drops an
/// item: every entry lands in exactly one section.
pub fn group_lifecycle(
    payload: Value,
    group_by: &str,
    resolve_owner: &dyn Fn(&[String]) -> Vec<String>,
) -> Value {
    let Value::Object(mut p) = payload else {
        return payload;
    };
    if group_by != "owner" {
        p.insert("grouped_by".into(), Value::String("status".into()));
        return Value::Object(p);
    }

    // Distinct owner ids over the three grouped lists, first-seen order.
    let mut ids: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for key in ["recent_runs", "in_flight", "queue"] {
        if let Some(Value::Array(items)) = p.get(key) {
            for item in items {
                let id = owner_id_of(item);
                if !id.is_empty() && seen.insert(id.clone()) {
                    ids.push(id);
                }
            }
        }
    }
    let names: Vec<String> = if ids.is_empty() {
        Vec::new()
    } else {
        resolve_owner(&ids)
    };
    let name_of = |id: &str| -> String {
        ids.iter()
            .position(|x| x == id)
            .and_then(|i| names.get(i).cloned())
            .unwrap_or_else(|| id.to_string())
    };

    let group = |items: Vec<Value>| -> Value {
        // Section order: first-seen owner order, `unnamed` last.
        let mut order: Vec<Option<String>> = Vec::new(); // None = unnamed
        let mut sections: Vec<(Option<String>, Vec<Value>)> = Vec::new();
        for item in items {
            let id = owner_id_of(&item);
            let slot = if id.is_empty() { None } else { Some(id) };
            match sections.iter_mut().position(|(s, _)| *s == slot) {
                Some(i) => sections[i].1.push(item),
                None => {
                    order.push(slot.clone());
                    sections.push((slot, vec![item]));
                }
            }
        }
        // Keep first-seen order; unnamed bucket always last.
        sections.sort_by_key(|(slot, _)| match slot {
            None => (1usize, String::new()),
            Some(id) => (
                0usize,
                order
                    .iter()
                    .position(|x| x.as_deref() == Some(id.as_str()))
                    .unwrap_or(usize::MAX)
                    .to_string(),
            ),
        });
        Value::Array(
            sections
                .into_iter()
                .map(|(slot, items)| {
                    let id = slot.unwrap_or_else(|| UNNAMED_OWNER.to_string());
                    serde_json::json!({
                        "owner": id,
                        "items": items,
                    })
                })
                .collect(),
        )
    };

    for key in ["recent_runs", "in_flight", "queue"] {
        let items: Vec<Value> = p
            .get(key)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let grouped = group(items);
        p.insert(key.into(), grouped);
    }
    p.insert(
        "owner_names".into(),
        Value::Object(
            ids.iter()
                .map(|id| (id.clone(), Value::String(name_of(id))))
                .collect(),
        ),
    );
    p.insert("grouped_by".into(), Value::String("owner".into()));
    Value::Object(p)
}

/// The owner id an entry groups under: the non-empty `owner` string,
/// else empty (the shared `unnamed` bucket). Null, missing, and
/// non-string owners all read as "no owner" - never a panic, never a
/// dropped item.
fn owner_id_of(item: &Value) -> String {
    item.get("owner")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

/// Append the `(you)` suffix when `id` is the current user's email
/// (case-insensitive); the display name already carries whatever the
/// directory resolved, this only marks self (issue #360).
pub fn with_self_suffix(name: &str, self_email: Option<&str>) -> String {
    match self_email {
        Some(email) if !email.trim().is_empty() && name.eq_ignore_ascii_case(email.trim()) => {
            format!("{name}{SELF_SUFFIX}")
        }
        _ => name.to_string(),
    }
}
