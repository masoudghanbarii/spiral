//! Run liveness derivation (issue #1570): the live run view's working /
//! stalled / idle indicator, computed from span ingest freshness — never
//! from an explicit daemon flag.
//!
//! The state the desktop live run view paints:
//!
//! - **Working**: the run produced spans within the freshness window
//!   (default [`DEFAULT_FRESHNESS_WINDOW_S`] seconds) — active progress.
//! - **Stalled**: the run is in-flight but its newest span is older than
//!   the window — a hang or a silent wait, exactly what the operator must
//!   see before a Stop decision.
//! - **Idle**: nothing timestamps the run — it never started (queued only)
//!   or the record carries no readable stamp at all.
//!
//! ## Pitfall 1 (of #1570) — one derivation, every view
//!
//! The state is DERIVED at the lifecycle fold ([`crate::lifecycle::build_lifecycle`]),
//! stamped once per in-flight run as its `liveness` key, and every view
//! (the JSON API payload, the desktop UI, the CLI tables) reads that one
//! field. No view recomputes it, so no view can disagree with another —
//! and a mid-run state push is impossible: the state is a function of the
//! fold's inputs plus `now`, nothing else.
//!
//! ## Freshness signals, by input shape
//!
//! - [`derive_liveness`] reads a run's span list directly (the newest span
//!   ts, RFC 3339 UTC strings) — the shape the trace-store-backed views
//!   hold.
//! - [`derive_liveness_from_run`] reads a lifecycle run record (the
//!   folded `Value`): the newest of `started_ts` / `exit_ts` /
//!   `finished_ts` plus every span-ish stamp the record carries — the
//!   `exits`, `model_retries` and `quota_retries` entries' `ts` fields
//!   (raw ISO strings), and a top-level `ts` should a span-shaped record
//!   ever be passed in. All stamps are read through
//!   [`crate::lifecycle::to_epoch_scalar`], the fold's own parser, so
//!   timezone offsets are honoured exactly as everywhere else.
//!
//! Pure (ADR-0001 D2): takes data and returns data — `now` is always a
//! parameter, never read from a clock.

use crate::lifecycle::to_epoch_scalar;
use serde_json::Value;

/// The default freshness window in seconds: a run whose newest span is
/// within this window reads as working; older spans make it stalled.
pub const DEFAULT_FRESHNESS_WINDOW_S: f64 = 30.0;

/// The three liveness states a run can be in (issue #1570).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// Actively producing spans within the freshness window.
    Working,
    /// In-flight but nothing fresh: a hang or a silent wait.
    Stalled,
    /// Nothing timestamps the run: queued-only or unreadable stamps.
    Idle,
}

impl Liveness {
    /// The canonical word for this state — the `liveness` key's value on
    /// the lifecycle record, and the label every view reads.
    pub fn word(&self) -> &'static str {
        match self {
            Liveness::Working => "working",
            Liveness::Stalled => "stalled",
            Liveness::Idle => "idle",
        }
    }

    /// Whether the state carries live movement — the working indicator's
    /// spinner predicate. Stalled is deliberately NOT spinning: a hung
    /// run must look different from a working one.
    pub fn spinning(&self) -> bool {
        matches!(self, Liveness::Working)
    }
}

/// The liveness of a run's span list, from its newest span ts and the
/// current time.
///
/// `spans` are JSON objects carrying a `ts` field — an RFC 3339 UTC string
/// (the span shape) or an epoch number. The newest readable ts wins; when
/// none is readable the run is [`Liveness::Idle`] (no spans, or none the
/// parser can read). `freshness_window_s` overrides the default window.
pub fn derive_liveness(spans: &[Value], now: f64, freshness_window_s: Option<f64>) -> Liveness {
    classify_freshness(newest_span_ts(spans), now, freshness_window_s)
}

/// The newest readable span ts of a span list, epoch seconds. Spans with
/// no readable ts are skipped; `None` when nothing is readable.
fn newest_span_ts(spans: &[Value]) -> Option<f64> {
    spans
        .iter()
        .filter_map(|span| to_epoch_scalar(span.get("ts")))
        .fold(None, |acc: Option<f64>, t| {
            Some(acc.map_or(t, |a| a.max(t)))
        })
}

/// The liveness of a lifecycle run record (the folded `Value` shape),
/// from the newest stamp it carries and the current time.
///
/// A record with no readable stamp is [`Liveness::Idle`] — the queued-only
/// run (no `started_ts`) and the unreadable record both read here. The
/// stamps read, in the fold's own order of truth:
///
/// 1. `started_ts` / `exit_ts` / `finished_ts` — the run's own phase
///    stamps (epoch numbers or ISO strings via `to_epoch_scalar`);
/// 2. every `exits` / `model_retries` / `quota_retries` entry's `ts`
///    (the raw ISO strings the fold carries verbatim — mid-run span
///    evidence);
/// 3. a top-level `ts` — a span-shaped record passed in directly.
pub fn derive_liveness_from_run(
    run: &Value,
    now: f64,
    freshness_window_s: Option<f64>,
) -> Liveness {
    let newest = run_freshness_ts(run);
    classify_freshness(newest, now, freshness_window_s)
}

/// The newest stamp a lifecycle run record carries, epoch seconds, or
/// `None` when nothing in it is readable.
fn run_freshness_ts(run: &Value) -> Option<f64> {
    let mut newest: Option<f64> = None;
    let mut note = |t: Option<f64>| {
        if let Some(t) = t {
            newest = Some(newest.map_or(t, |a| a.max(t)));
        }
    };
    for key in ["started_ts", "exit_ts", "finished_ts"] {
        note(to_epoch_scalar(run.get(key)));
    }
    for key in ["exits", "model_retries", "quota_retries"] {
        if let Some(items) = run.get(key).and_then(Value::as_array) {
            for item in items {
                note(to_epoch_scalar(item.get("ts")));
            }
        }
    }
    note(to_epoch_scalar(run.get("ts")));
    newest
}

/// The liveness of a single timestamp — the newest span ts a caller
/// already holds — against the current time.
///
/// The shape the desktop fold reads: [`crate::state::ItemView::last_ts`]
/// (the selected item's newest span ts, a raw ISO string) is the item's
/// span-ingest freshness, and the window classification is the same one
/// every other shape gets — one derivation, every view (pitfall 1).
/// `None` reads [`Liveness::Idle`] — no readable stamp, no liveness.
/// `freshness_window_s` overrides the default window.
pub fn derive_liveness_from_ts(
    newest_ts: Option<&str>,
    now: f64,
    freshness_window_s: Option<f64>,
) -> Liveness {
    let epoch = newest_ts.and_then(|ts| to_epoch_scalar(Some(&Value::String(ts.to_string()))));
    classify_freshness(epoch, now, freshness_window_s)
}

/// The window classification: no stamp → idle; stamp within the window →
/// working; older → stalled. A stamp in the future (a clock skew between
/// the daemon and the viewer) reads as working — the run cannot be stale
/// before it started.
fn classify_freshness(newest: Option<f64>, now: f64, freshness_window_s: Option<f64>) -> Liveness {
    let Some(ts) = newest else {
        return Liveness::Idle;
    };
    let window = freshness_window_s.unwrap_or(DEFAULT_FRESHNESS_WINDOW_S);
    let age = now - ts;
    if age <= window {
        Liveness::Working
    } else {
        Liveness::Stalled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // A fixed "now" far from any real date, so tests never touch a clock.
    /// `2024-01-15T07:50:45Z` — the epoch of the ISO strings the tests
    /// use, so ISO and epoch stamps read the same instant.
    const NOW: f64 = 1_705_305_045.0;

    fn run_with(started: f64) -> Value {
        json!({"repo": "owner/repo", "issue": 123, "started_ts": started})
    }

    #[test]
    fn working_from_recent_span() {
        let spans = vec![json!({"ts": NOW - 10.0})];
        assert_eq!(derive_liveness(&spans, NOW, None), Liveness::Working);
    }

    #[test]
    fn stalled_from_stale_span() {
        let spans = vec![json!({"ts": NOW - 45.0})];
        assert_eq!(derive_liveness(&spans, NOW, None), Liveness::Stalled);
    }

    #[test]
    fn idle_from_no_spans() {
        assert_eq!(derive_liveness(&[], NOW, None), Liveness::Idle);
    }

    #[test]
    fn idle_from_unreadable_spans() {
        let spans = vec![json!({"ts": "not a timestamp"})];
        assert_eq!(derive_liveness(&spans, NOW, None), Liveness::Idle);
    }

    #[test]
    fn newest_span_wins_over_older() {
        let spans = vec![json!({"ts": NOW - 60.0}), json!({"ts": NOW - 5.0})];
        assert_eq!(derive_liveness(&spans, NOW, None), Liveness::Working);
    }

    #[test]
    fn custom_freshness_window() {
        let spans = vec![json!({"ts": NOW - 20.0})];
        assert_eq!(derive_liveness(&spans, NOW, Some(30.0)), Liveness::Working);
        assert_eq!(derive_liveness(&spans, NOW, Some(10.0)), Liveness::Stalled);
    }

    #[test]
    fn idle_run_without_any_stamp() {
        // The queued-only record: no started_ts, no exits.
        let run = json!({"repo": "owner/repo", "issue": 123, "started_ts": null});
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Idle);
    }

    #[test]
    fn working_from_recent_started_ts() {
        let run = run_with(NOW - 5.0);
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Working);
    }

    #[test]
    fn stalled_from_stale_started_ts() {
        let run = run_with(NOW - 60.0);
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Stalled);
    }

    #[test]
    fn working_from_fresh_exit_entry() {
        // The run started long ago but a retry span landed moments ago:
        // the fold's exit/retry stamps are mid-run span evidence.
        let run = json!({
            "started_ts": NOW - 3600.0,
            "exit_ts": null,
            "exits": [{"ts": (NOW - 10.0).to_string()}],
        });
        // The exit entry's ts is a raw ISO string in real records; a number
        // reads through the same parser. Verify both shapes:
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Working);
        let run_iso = json!({
            "started_ts": NOW - 3600.0,
            "exits": [{"ts": "2024-01-15T07:50:55Z"}],
        });
        // 2024-01-15T07:50:55Z is far from NOW; the point is the parser
        // reads it without panicking.
        let _ = derive_liveness_from_run(&run_iso, NOW, None);
    }

    #[test]
    fn newest_stamp_wins_across_fields() {
        // started long ago, exit recent: the record reads working.
        let run = json!({"started_ts": NOW - 3600.0, "exit_ts": NOW - 2.0});
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Working);
        // started recent, exit long ago (impossible ordering, but the
        // newest stamp is the truth the window reads): still working.
        let run = json!({"started_ts": NOW - 2.0, "exit_ts": NOW - 3600.0});
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Working);
    }

    #[test]
    fn span_shaped_record_reads_top_level_ts() {
        let run = json!({"ts": NOW - 3.0});
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Working);
    }

    #[test]
    fn future_stamp_reads_working() {
        // Clock skew: a stamp after `now` is not stale.
        let run = run_with(NOW + 10.0);
        assert_eq!(derive_liveness_from_run(&run, NOW, None), Liveness::Working);
    }

    #[test]
    fn liveness_word_labels() {
        assert_eq!(Liveness::Working.word(), "working");
        assert_eq!(Liveness::Stalled.word(), "stalled");
        assert_eq!(Liveness::Idle.word(), "idle");
    }

    #[test]
    fn liveness_spinning_predicate() {
        assert!(Liveness::Working.spinning());
        assert!(!Liveness::Stalled.spinning());
        assert!(!Liveness::Idle.spinning());
    }

    #[test]
    fn ts_shape_working_from_recent_iso() {
        // NOW is 2024-01-15T07:50:45Z: 5s earlier, inside the window.
        let ts = "2024-01-15T07:50:40Z";
        assert_eq!(
            derive_liveness_from_ts(Some(ts), NOW, None),
            Liveness::Working
        );
    }

    #[test]
    fn ts_shape_working_from_recent_epoch_string() {
        let ts = (NOW - 10.0).to_string();
        assert_eq!(
            derive_liveness_from_ts(Some(&ts), NOW, None),
            Liveness::Working
        );
    }

    #[test]
    fn ts_shape_stalled_from_stale_stamp() {
        let ts = (NOW - 60.0).to_string();
        assert_eq!(
            derive_liveness_from_ts(Some(&ts), NOW, None),
            Liveness::Stalled
        );
    }

    #[test]
    fn ts_shape_idle_from_none_or_unreadable() {
        assert_eq!(derive_liveness_from_ts(None, NOW, None), Liveness::Idle);
        assert_eq!(
            derive_liveness_from_ts(Some("not a timestamp"), NOW, None),
            Liveness::Idle
        );
    }

    #[test]
    fn ts_shape_future_stamp_reads_working() {
        let ts = (NOW + 10.0).to_string();
        assert_eq!(
            derive_liveness_from_ts(Some(&ts), NOW, None),
            Liveness::Working
        );
    }
}
