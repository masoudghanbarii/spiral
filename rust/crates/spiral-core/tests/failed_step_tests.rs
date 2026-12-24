//! failed-step tests (issue #212): one regression per precedence row —
//! the finish's own naming, the newest failed action, the measured
//! gates, the plain fail-finish fallback and the no-evidence `None`.
//! Pure fakes; hand-stamped timestamps.

use serde_json::{json, Value};
use spiral_core::failed_step::failed_step;
use spiral_core::span::{span_id, ItemRef, Span, Stage};

const ITEM: &str = "masoudghanbarii/spiral#212";

/// One span of the test item with a timestamp + kind + attrs.
fn sp(ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().expect("item ref")),
        Some(11),
        Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().expect("object attrs"),
    )
}

fn step(spans: &[Span]) -> Option<String> {
    let refs: Vec<&Span> = spans.iter().collect();
    failed_step(&refs)
}

/// The `run_finished`'s own `failed_step` attribute reads first —
/// whichever kind named it, the newest finish wins.
#[test]
fn the_finish_owns_failed_step() {
    let spans = vec![sp(
        "2026-12-14T09:00:00Z",
        "run_finished",
        json!({"status": "failed", "failed_step": "cargo_test"}),
    )];
    assert_eq!(
        step(&spans),
        Some("cargo_test".into()),
        "the finish's own attr"
    );
}

/// The newest FAILED `action_failed` names its step when the finish is
/// silent: its `failed_step` first, then `step`, then `action`.
#[test]
fn the_newest_failed_action_names_the_step() {
    let steps = [
        (
            json!({"status": "failed", "failed_step": "cargo_fmt"}),
            "cargo_fmt",
        ),
        (
            json!({"status": "failed", "step": "cargo_clippy"}),
            "cargo_clippy",
        ),
        (
            json!({"status": "failed", "action": "cargo_build"}),
            "cargo_build",
        ),
    ];
    for (attrs, expected) in steps {
        let spans = vec![
            sp("2026-12-14T09:00:00Z", "action_failed", attrs),
            sp(
                "2026-12-14T09:05:00Z",
                "run_finished",
                json!({"status": "failed"}),
            ),
        ];
        assert_eq!(step(&spans), Some(expected.into()), "attr fallback chain");
    }
}

/// An AMBIGUOUS action span (status not `failed`) is not evidence: the
/// newest failed one wins, a mere ambiguous one never names the step.
#[test]
fn only_failed_actions_are_evidence() {
    let spans = vec![
        sp(
            "2026-12-14T09:00:00Z",
            "action_failed",
            json!({"status": "failed", "step": "the_real_one"}),
        ),
        sp(
            "2026-12-14T09:01:00Z",
            "action_failed",
            json!({"status": "ambiguous", "step": "the_innocent_one"}),
        ),
    ];
    assert_eq!(step(&spans), Some("the_real_one".into()));
}

/// The measured gates read as the step when no action evidence is in
/// the spans, in the fold's own precedence order.
#[test]
fn measured_gates_name_the_step() {
    for gate in ["empty_run", "anti_churn", "diff_size_exceeded"] {
        let spans = vec![
            sp("2026-12-14T09:00:00Z", gate, json!({})),
            sp(
                "2026-12-14T09:05:00Z",
                "run_finished",
                json!({"status": "failed"}),
            ),
        ];
        assert_eq!(step(&spans), Some(gate.into()), "{gate} reads as the step");
    }
}

/// A fail finish with no finer evidence is `run_finished` — the trace
/// says a failure happened, no more.
#[test]
fn a_bare_fail_finish_is_the_fallback() {
    let spans = vec![sp(
        "2026-12-14T09:05:00Z",
        "run_finished",
        json!({"status": "failed"}),
    )];
    assert_eq!(step(&spans), Some("run_finished".into()));
}

/// A retried round's fresh failure outranks its first round's: the
/// newest failed action is the step, whichever round it rode.
#[test]
fn the_freshest_failure_wins() {
    let spans = vec![
        sp(
            "2026-12-14T09:00:00Z",
            "action_failed",
            json!({"status": "failed", "step": "round_one_step"}),
        ),
        sp(
            "2026-12-14T09:04:00Z",
            "run_finished",
            json!({"status": "failed"}),
        ),
        // The second round's red — the newest failed action.
        sp(
            "2026-12-14T09:10:00Z",
            "action_failed",
            json!({"status": "failed", "step": "round_two_step"}),
        ),
        sp(
            "2026-12-14T09:11:00Z",
            "run_finished",
            json!({"status": "failed"}),
        ),
    ];
    assert_eq!(step(&spans), Some("round_two_step".into()));
}

/// Nothing failed → `None`: an empty trace, or spans with no failure
/// evidence in them.
#[test]
fn no_evidence_is_none() {
    assert_eq!(step(&[]), None);

    let peaceful = vec![
        sp("2026-12-14T09:00:00Z", "run_started", json!({})),
        sp(
            "2026-12-14T09:05:00Z",
            "run_finished",
            json!({"status": "success"}),
        ),
    ];
    assert_eq!(step(&peaceful), None);
}
