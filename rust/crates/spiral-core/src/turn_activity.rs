//! Turn-scoped activity resolution for the live run view (issue #349).
//!
//! The problem this module exists to solve: a spinner keyed off the
//! top-level run status keeps spinning after a step inside the run has
//! already failed or been rejected. The execution status only leaves
//! `running` when the run is explicitly continued, so between "step
//! terminated" and "run status transitions" the operator watches a
//! false-positive "working" signal. In a fleet of autonomous coding
//! agents that erodes trust in the dashboard and delays incident
//! response — a stuck run looks like a working one.
//!
//! The fix is scope. Activity is decided **per turn**, from the spans
//! inside that turn, never from the run's aggregate status:
//!
//! - [`TurnBoundary`] partitions a run's spans into turns.
//! - [`classify`] resolves one turn to an [`Activity`].
//! - [`resolve`] walks a whole run and answers the activity of its
//!   latest turn — the answer the live run view paints.
//!
//! ## Turn boundary model
//!
//! The trace store's spans carry no turn field, so a turn is delimited
//! by *markers* rather than by an identifier the producer already
//! stamps. Two rules, applied in order:
//!
//! 1. **Explicit marker.** A span whose `kind` is a turn boundary
//!    ([`TURN_START_KIND`] `agent_turn_started`, or the end kinds
//!    [`TURN_END_KINDS`]) opens or closes a turn. This is the
//!    authoritative path: when a producer stamps turn markers the
//!    partition follows them exactly.
//! 2. **Fallback: one span, one turn.** When a run carries no turn
//!    markers at all — every span this build sees today, since no
//!    producer stamps them yet — each span is its own turn. That is the
//!    conservative reading: it never merges an error into a neighbouring
//!    turn's indicator, which is the failure mode the issue is about.
//!    A run with no markers therefore resolves its activity from the
//!    *last span*, not from the run status.
//!
//! Grouping is by *first appearance in span order*, never by timestamp
//! alone: spans are appended to the trace in execution order, and a
//! marker that arrives late (batched ingestion) must still close the
//! turn it terminates. Ties keep insertion order, which is why the
//! partition is a fold over the slice rather than a sort.
//!
//! ## Tool call ID reuse
//!
//! Observations from a later turn can reuse a `tool_call` identifier
//! that appeared in an earlier turn. [`ActionState`] therefore keeps
//! only the **last** observation per action id *within a turn*, and
//! resolution never reads across turn boundaries — a stale observation
//! from turn N cannot settle turn N+1's indicator, and vice versa.
//!
//! This module is pure: spans in, activity out. It owns no store, no
//! clock and no I/O, so the desktop app and the CLI fold the same rules.

use std::collections::BTreeMap;

use crate::span::Span;

/// The span kind that opens an explicitly delimited turn.
pub const TURN_START_KIND: &str = "agent_turn_started";

/// The span kinds that close an explicitly delimited turn.
pub const TURN_END_KINDS: &[&str] = &["agent_turn_finished"];

/// The `attrs` key carrying an explicit turn identifier, when a
/// producer stamps one. Preferred over marker kinds when present.
pub const TURN_ID_ATTR: &str = "turn_id";

/// The `attrs` key carrying an observation's tool call identifier.
pub const TOOL_CALL_ATTR: &str = "tool_call";

/// Span kinds that settle a turn as a failure.
const ERROR_KINDS: &[&str] = &["run_failed", "step_failed", "action_failed", "error"];

/// Span kinds that settle a turn as a rejection.
const REJECT_KINDS: &[&str] = &[
    "run_rejected",
    "step_rejected",
    "action_rejected",
    "rejected",
    "verdict",
];

/// Span kinds that settle a turn as a success.
const SUCCESS_KINDS: &[&str] = &[
    "run_completed",
    "run_finished",
    "step_completed",
    "action_done",
];

/// The resolved activity of one turn — what the live run view paints.
///
/// The distinction that matters: [`Activity::Active`] means *evidence of
/// ongoing progress inside this turn*, never "the run has not finished".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// The turn has produced no settling event: keep the spinner.
    Active,
    /// The turn settled cleanly.
    SettledSuccess,
    /// The turn settled on an error.
    SettledFailure,
    /// The turn settled on a rejection.
    SettledRejection,
}

impl Activity {
    /// Whether the live run view should show a spinner for this state.
    ///
    /// Only [`Activity::Active`] spins; every settled variant paints a
    /// terminal indicator. This is the single predicate the view must
    /// use — it is what makes the indicator turn-scoped rather than
    /// run-scoped.
    pub fn spinning(&self) -> bool {
        matches!(self, Activity::Active)
    }

    /// Whether this activity is terminal (not [`Activity::Active`]).
    pub fn settled(&self) -> bool {
        !self.spinning()
    }

    /// The stable label the status row paints.
    pub fn label(&self) -> &'static str {
        match self {
            Activity::Active => "working",
            Activity::SettledSuccess => "done",
            Activity::SettledFailure => "failed",
            Activity::SettledRejection => "rejected",
        }
    }
}

/// One turn's spans, in trace order.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// The turn's key: its explicit [`TURN_ID_ATTR`] when stamped,
    /// otherwise its zero-based position in the run.
    pub id: String,
    /// The turn's spans, oldest first in trace order.
    pub spans: Vec<Span>,
}

impl Turn {
    /// The resolved activity of this turn alone.
    ///
    /// A rejection outranks an error, which outranks a success: a turn
    /// that was rejected is rejected regardless of work it completed
    /// beforehand, and the operator's action ("this was refused") is the
    /// one they must not lose under a success label.
    pub fn activity(&self) -> Activity {
        classify(&self.spans)
    }
}

/// The last observation of one action id inside a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionState {
    /// The tool call identifier the observation carries.
    pub tool_call: String,
    /// The kind of the observation that settled it (last one wins).
    pub kind: String,
    /// The resolved activity of this action's last observation.
    pub activity: Activity,
}

/// Partition `spans` into turns by the boundary model documented at the
/// module header.
pub fn partition(spans: &[Span]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut open: Option<Turn> = None;

    for span in spans {
        let kind = span.kind.as_str();
        let closing = TURN_END_KINDS.contains(&kind);

        // An explicit turn id keeps its own bucket even without markers.
        let stamped = span.attrs.get(TURN_ID_ATTR).and_then(|v| v.as_str());

        match open.take() {
            // A stamped span that belongs to the open turn continues it.
            Some(turn) if stamped == Some(turn.id.as_str()) => {
                open = Some(continue_turn(turn, span));
            }
            // The open turn closes on a marker, on a different stamp, or
            // when no marker scheme is in play at all (one span, one turn).
            // A different stamp starts a new turn that this span opens;
            // a marker or the unmarked fallback closes it for good.
            Some(turn) if closing || !has_markers(spans) => {
                turns.push(continue_turn(turn, span));
            }
            Some(turn) if stamped.is_some() => {
                turns.push(turn);
                open = Some(Turn {
                    id: stamped.unwrap().to_string(),
                    spans: vec![span.clone()],
                });
            }
            Some(turn) => open = Some(continue_turn(turn, span)),
            None => {
                let id = stamped
                    .map(str::to_string)
                    .unwrap_or_else(|| turns.len().to_string());
                // With no marker scheme in play every span stands alone;
                // a closing marker never opens a turn, it only ends one.
                if stamped.is_some() || !closing && has_markers(spans) {
                    open = Some(Turn {
                        id,
                        spans: vec![span.clone()],
                    });
                } else {
                    turns.push(Turn {
                        id,
                        spans: vec![span.clone()],
                    });
                }
            }
        }
    }

    if let Some(turn) = open {
        turns.push(turn);
    }
    turns
}

/// Whether this span set uses any explicit turn marker scheme.
fn has_markers(spans: &[Span]) -> bool {
    spans.iter().any(|span| {
        span.kind == TURN_START_KIND
            || TURN_END_KINDS.contains(&span.kind.as_str())
            || span.attrs.get(TURN_ID_ATTR).is_some()
    })
}

/// Append `span` to `turn` and hand it back.
fn continue_turn(mut turn: Turn, span: &Span) -> Turn {
    turn.spans.push(span.clone());
    turn
}

/// Classify one turn's spans.
///
/// Rejection beats error beats success; any settle found wins over
/// [`Activity::Active`]. Tool call reuse is handled here by reading only
/// this turn's spans — never the run's.
pub fn classify(spans: &[Span]) -> Activity {
    let mut activity = Activity::Active;
    let mut success = false;

    for span in spans {
        let kind = span.kind.as_str();
        if REJECT_KINDS.contains(&kind) || is_reject_attr(span) {
            return Activity::SettledRejection;
        }
        if ERROR_KINDS.contains(&kind) || is_error_attr(span) {
            activity = Activity::SettledFailure;
        } else if SUCCESS_KINDS.contains(&kind) {
            success = true;
        }
    }

    if activity.settled() {
        activity
    } else if success {
        Activity::SettledSuccess
    } else {
        Activity::Active
    }
}

/// A span whose `attrs` carry an error, even under a neutral kind.
fn is_error_attr(span: &Span) -> bool {
    attr_bool(span, "error") || attr_bool(span, "failed")
}

/// A span whose `attrs` carry a rejection, even under a neutral kind.
fn is_reject_attr(span: &Span) -> bool {
    attr_bool(span, "rejected")
}

fn attr_bool(span: &Span, key: &str) -> bool {
    span.attrs
        .get(key)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// The last observation per tool call id **within** `spans`.
///
/// Later turns reusing an identifier cannot reach this: callers pass one
/// turn's spans, so a stale observation never settles the wrong turn.
pub fn actions(spans: &[Span]) -> BTreeMap<String, ActionState> {
    let mut out: BTreeMap<String, ActionState> = BTreeMap::new();
    for span in spans {
        let Some(id) = span.attrs.get(TOOL_CALL_ATTR).and_then(|v| v.as_str()) else {
            continue;
        };
        out.insert(
            id.to_string(),
            ActionState {
                tool_call: id.to_string(),
                kind: span.kind.clone(),
                activity: classify(std::slice::from_ref(span)),
            },
        );
    }
    out
}

/// The activity of a run's **latest** turn — what the live run view
/// paints, regardless of the run's own status.
pub fn resolve(spans: &[Span]) -> Activity {
    let turns = partition(spans);
    turns.last().map_or(Activity::Active, Turn::activity)
}

/// The activity of every turn, in trace order.
pub fn resolve_all(spans: &[Span]) -> Vec<Activity> {
    partition(spans).iter().map(Turn::activity).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A span of `kind` under the same item and run as the fixtures the
    /// rest of the core's tests use.
    fn span(kind: &str, attrs: serde_json::Value) -> Span {
        Span::new(
            crate::span::span_id(kind, "2026-12-01T08:00:00Z"),
            "2026-12-01T08:00:00Z".into(),
            Some(crate::span::ItemRef::parse("r/x#1").expect("valid item")),
            Some(7),
            crate::span::Stage::Run,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    #[test]
    fn a_turn_with_no_settling_event_is_active() {
        let spans = vec![
            span("agent_turn_started", json!({})),
            span("step_started", json!({})),
        ];
        assert_eq!(classify(&spans), Activity::Active);
        assert!(Activity::Active.spinning());
    }

    #[test]
    fn a_settled_turn_carries_its_outcome() {
        let ok = vec![span("step_completed", json!({}))];
        assert_eq!(classify(&ok), Activity::SettledSuccess);
        let bad = vec![span("step_failed", json!({}))];
        assert_eq!(classify(&bad), Activity::SettledFailure);
        let refused = vec![span("step_rejected", json!({}))];
        assert_eq!(classify(&refused), Activity::SettledRejection);
    }

    #[test]
    fn rejection_outranks_error_which_outranks_success() {
        let both = vec![
            span("step_completed", json!({})),
            span("step_rejected", json!({})),
        ];
        assert_eq!(classify(&both), Activity::SettledRejection);
        let err_then_ok = vec![
            span("step_failed", json!({})),
            span("step_completed", json!({})),
        ];
        assert_eq!(classify(&err_then_ok), Activity::SettledFailure);
    }

    // ---- Pitfall 1: raw run status is not enough. ----

    #[test]
    fn pitfall_1_a_failed_step_in_a_running_run_settles_not_spins() {
        // The run-level status stays "running" until the run is
        // explicitly continued; the turn already settled on a failure.
        // Resolution must say SettledFailure, never Active.
        let spans = vec![
            span("run_started", json!({"run": 7})),
            span("step_started", json!({})),
            span("step_failed", json!({"error": true})),
        ];
        assert_eq!(resolve(&spans), Activity::SettledFailure);
        assert!(!resolve(&spans).spinning());
    }

    #[test]
    fn pitfall_1_a_rejected_step_settles_even_after_earlier_progress() {
        let spans = vec![
            span("run_started", json!({"run": 7})),
            span("action_done", json!({})),
            span("step_rejected", json!({"rejected": true})),
        ];
        assert_eq!(resolve(&spans), Activity::SettledRejection);
        assert!(!resolve(&spans).spinning());
    }

    #[test]
    fn an_attr_only_error_settles_under_a_neutral_kind() {
        let spans = vec![span("tool_result", json!({"error": true}))];
        assert_eq!(resolve(&spans), Activity::SettledFailure);
    }

    // ---- Pitfall 2: tool call id reuse across turns. ----

    #[test]
    fn pitfall_2_later_turn_reuse_does_not_settle_the_earlier_turn() {
        let turn_one = vec![
            span(TURN_START_KIND, json!({})),
            span("tool_result", json!({})),
        ];
        let turn_two = vec![
            span(TURN_START_KIND, json!({})),
            span("step_failed", json!({})),
        ];

        // Turn one stays active on its own: nothing settled it.
        assert_eq!(classify(&turn_one), Activity::Active);
        // Turn two's failure belongs to turn two alone.
        assert_eq!(classify(&turn_two), Activity::SettledFailure);
    }

    #[test]
    fn pitfall_2_a_stale_observation_cannot_retroactively_settle() {
        // Turn one ends active with a pending observation; turn two
        // reuses the same tool call id and fails. Each turn resolves
        // from its own spans only.
        let turn_one = vec![
            span(TURN_START_KIND, json!({"turn_id": "1"})),
            span(
                "tool_result",
                json!({TOOL_CALL_ATTR: "tc-9", "error": false}),
            ),
        ];
        let turn_two = vec![
            span(TURN_START_KIND, json!({"turn_id": "2"})),
            span(
                "tool_result",
                json!({TOOL_CALL_ATTR: "tc-9", "error": true}),
            ),
        ];

        assert_eq!(classify(&turn_one), Activity::Active);
        assert_eq!(classify(&turn_two), Activity::SettledFailure);

        let joined: Vec<Span> = [turn_one, turn_two].concat();
        let all = resolve_all(&joined);
        assert_eq!(all, vec![Activity::Active, Activity::SettledFailure]);
    }

    #[test]
    fn only_the_last_observation_per_action_id_wins() {
        let spans = vec![
            span(
                "tool_result",
                json!({TOOL_CALL_ATTR: "tc-1", "error": true}),
            ),
            span("tool_result", json!({TOOL_CALL_ATTR: "tc-1"})),
        ];
        let actions = actions(&spans);
        assert_eq!(actions.len(), 1);
        let state = actions.get("tc-1").expect("one action");
        assert_eq!(state.activity, Activity::Active);
    }

    // ---- Boundary model. ----

    #[test]
    fn explicit_turn_ids_bucket_spans() {
        let spans = vec![
            span("step_started", json!({TURN_ID_ATTR: "1"})),
            span("step_completed", json!({TURN_ID_ATTR: "1"})),
            span("step_started", json!({TURN_ID_ATTR: "2"})),
        ];
        let turns = partition(&spans);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].spans.len(), 2);
        assert_eq!(turns[0].id, "1");
        assert_eq!(turns[1].id, "2");
        assert_eq!(
            resolve_all(&spans),
            vec![Activity::SettledSuccess, Activity::Active]
        );
    }

    #[test]
    fn markers_delimit_turns() {
        let spans = vec![
            span(TURN_START_KIND, json!({})),
            span("tool_result", json!({})),
            span(TURN_END_KINDS[0], json!({})),
            span(TURN_START_KIND, json!({})),
            span("step_failed", json!({})),
        ];
        let turns = partition(&spans);
        assert_eq!(turns.len(), 2);
        assert_eq!(
            resolve_all(&spans),
            vec![Activity::Active, Activity::SettledFailure]
        );
    }

    #[test]
    fn no_markers_falls_back_to_one_span_one_turn() {
        let spans = vec![
            span("run_started", json!({})),
            span("step_failed", json!({})),
        ];
        let turns = partition(&spans);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "0");
        assert_eq!(turns[1].id, "1");
    }

    #[test]
    fn an_empty_run_is_active() {
        assert_eq!(resolve(&[]), Activity::Active);
        assert!(resolve_all(&[]).is_empty());
    }
}
