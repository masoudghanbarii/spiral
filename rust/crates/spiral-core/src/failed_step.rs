//! spiral_core::failed_step - which step of a failed run failed (issue
//! #212). The failure taxonomy (issues #257/#217) already separates an
//! interrupted or no-change stop from a real failure; what it never
//! named is the failing step - the operator (and the revise round the
//! feedback loop builds) had to page through the run's logs to find
//! whether the edit, the command or the tool call went wrong. This
//! module reads that name off the run's own spans, in one pure
//! function: [`failed_step`], the failing step of one run.
//!
//! Precedence, newest-first where it counts:
//!
//!   * the `run_finished`'s own `failed_step` attribute - the emitter
//!     names the failing step when it knows it;
//!   * the newest `action_failed` span of the run with a failed status
//!     (issue #151) - its `failed_step`, its `step`, its `action`, or
//!     plainly `action_failed`;
//!   * the measured gates the fold flips a `Building` item on (issue
//!     #177's `empty_run`, issue #180's `anti_churn`, issue #243's
//!     `diff_size_exceeded`) - the gate name is the step;
//!   * a fail finish with no finer evidence is `run_finished`.
//!
//! A retried round's fresh failure outranks its first round's (the
//! newest failed action wins), and an empty change list reads as the
//! gate that reported it (`empty_run`), never as silence.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::Span;
use serde_json::Value;

/// The `attrs` key naming the failing step (the emitter's own spelling,
/// read first everywhere).
pub const FAILED_STEP_ATTR: &str = "failed_step";

/// An attribute as a trimmed, non-empty string.
fn attr_str(attrs: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A span-attrs' step label, when the attrs name one: its
/// `failed_step`, then its `step`, then its `action`.
pub(crate) fn step_of_attrs(attrs: &serde_json::Map<String, Value>) -> Option<String> {
    attr_str(attrs, FAILED_STEP_ATTR)
        .or_else(|| attr_str(attrs, "step"))
        .or_else(|| attr_str(attrs, "action"))
}

/// The failing step of one run's spans; `None` when no failure evidence
/// is in them. The slice is one of borrowed span refs - the fold's
/// chronological spans and the scorecard's windowed run spans pass
/// their windows without re-owning them.
pub fn failed_step(spans: &[&Span]) -> Option<String> {
    // The finish's own naming first: the runner may have read the
    // failure before any action span landed.
    if let Some(step) = spans
        .iter()
        .rev()
        .find(|span| span.kind == "run_finished")
        .and_then(|span| step_of_attrs(&span.attrs))
    {
        return Some(step);
    }
    // The newest failed action inside the run.
    if let Some(step) = spans
        .iter()
        .rev()
        .find(|span| {
            span.kind == "action_failed"
                && span.attrs.get("status").and_then(Value::as_str) == Some("failed")
        })
        .and_then(|span| step_of_attrs(&span.attrs))
    {
        return Some(step);
    }
    // The measured gates: the span the fold flipped the item on.
    for gate in ["empty_run", "anti_churn", "diff_size_exceeded"] {
        if spans.iter().any(|span| span.kind == gate) {
            return Some(gate.into());
        }
    }
    // A fail finish with no action or gate evidence is a failure the
    // trace cannot name finer than the finish itself; a plain success
    // finish is not failure evidence and names nothing.
    spans
        .iter()
        .any(|span| {
            span.kind == "run_finished"
                && span.attrs.get("status").and_then(Value::as_str) != Some("success")
        })
        .then(|| "run_finished".into())
}
