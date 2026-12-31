//! spiral_core::background_failure - a step that ran beside a run,
//! failed, and did not stop it (issue #4905). The record names the step
//! only: an error's text can carry paths or secrets.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::span::{ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The span kind of one failed background step.
pub const BACKGROUND_STEP_FAILED: &str = "background_step_failed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundFailure {
    /// The failure record's identity (the span id).
    pub id: String,
    pub run: u64,
    pub step: String,
    pub ts: String,
}

/// The record of one step of `run` that failed.
#[must_use]
pub fn failed_span(item: &ItemRef, run: u64, step: &str, ts: &str, factory_version: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("step".into(), json!(step));
    let mut span = Span::new(
        crate::span::span_id(
            "runner",
            &format!("{BACKGROUND_STEP_FAILED}:{item}:{run}:{step}"),
        ),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Run,
        BACKGROUND_STEP_FAILED,
        "runner",
        factory_version,
        attrs,
    );
    span.origin_ticket = Some(item.to_string());
    span
}

/// The failures still open: those of the item's newest run. A newer run
/// walks the same steps again and records its own.
#[must_use]
pub fn open(spans: &[Span]) -> Vec<BackgroundFailure> {
    let newest = spans
        .iter()
        .filter(|span| span.kind == "run_started")
        .filter_map(|span| span.run)
        .max();
    spans
        .iter()
        .filter(|span| span.kind == BACKGROUND_STEP_FAILED)
        .filter_map(|span| {
            let run = span.run?;
            newest.is_none_or(|newest| run >= newest).then(|| {
                Some(BackgroundFailure {
                    id: span.id.clone(),
                    run,
                    step: span.attrs.get("step").and_then(Value::as_str)?.to_string(),
                    ts: span.ts.clone(),
                })
            })?
        })
        .collect()
}
