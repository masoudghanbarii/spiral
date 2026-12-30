//! Turn-scoped activity resolution for the live run view (issue #349).
//!
//! The problem this module exists to solve: a spinner keyed off the
//! top-level run status keeps spinning after a step inside the run has
//! already failed or been rejected. The execution status only leaves
//! `running` when the run is explicitly continued, so between "step
//! terminated" and "run status transitions" the operator watches a
//! false-positive "working" signal. In a fleet of autonomous coding
//! agents that erodes trust in the dashboard and delays incident
//! response - a stuck run looks like a working one.
//!
//! The fix is scope. Activity is decided **per turn**, from the spans
//! inside that turn, never from the run's aggregate status:
//!
//! - [`TurnBoundary`] partitions a run's spans into turns.
//! - [`classify`] resolves one turn to an [`Activity`].
//! - [`resolve`] walks a whole run and answers the activity of its
//!   latest turn - the answer the live run view paints.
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
//!    markers at all - every span this build sees today, since no
//!    producer stamps them yet - each span is its own turn. That is the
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
//! resolution never reads across turn boundaries - a stale observation
//! from turn N cannot settle turn N+1's indicator, and vice versa.
//!
//! This module is pure: spans in, activity out. It owns no store, no
//! clock and no I/O, so the desktop app and the CLI fold the same rules.

use std::collections::BTreeMap;

use serde_json::{json, Map};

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

/// The span kind that finalizes a turn (issue #4684): the record a
/// producer appends when a prompt request fails at the protocol layer.
/// One span closes the turn for new prompt input and carries the
/// continuation marker with the ids of the tool and subagent rows that
/// were still outstanding at the failure — the record [`Turn::finalization`]
/// reads back and [`reconcile`] heals the rows with.
pub const TURN_FINALIZE_KIND: &str = "agent_turn_finalized";

/// The `attrs` key a subagent observation carries its identity on
/// (issue #4684) — the way `attrs.tool_call` names a tool row.
pub const SUBAGENT_ATTR: &str = "subagent";

/// How long a finalized turn keeps accepting late updates from its
/// background work (issue #4684), when the finalization marked the
/// turn `continuation` and carried no window of its own. Past the
/// deadline [`reconcile`] heals every open row with an explicit
/// outcome; before it, a pending row's window stays open.
pub const BACKGROUND_DRAIN_SECS: u64 = 600;

/// The words a healed row carries when the run's own record settles it
/// at the drain (issue #4684): the turn failed, the row never answered.
pub const HEALED_AT_DRAIN: &str = "closed · turn failed";

/// The words a healed row carries when the continuation's window
/// passed without an answer (issue #4684).
pub const HEALED_AT_DEADLINE: &str = "closed · deadline passed";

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

/// The resolved activity of one turn - what the live run view paints.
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
    /// use - it is what makes the indicator turn-scoped rather than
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

/// Whether this kind closes the turn it runs in: the turn-end markers,
/// and the finalization a prompt error stamps (issue #4684).
fn closes_turn(kind: &str) -> bool {
    TURN_END_KINDS.contains(&kind) || kind == TURN_FINALIZE_KIND
}

/// Partition `spans` into turns by the boundary model documented at the
/// module header.
///
/// One extra rule the boundary model grew (issue #4684): a stamped
/// span naming a turn the run already saw — even one long closed with
/// a finalization — is a **continuation**, and appends into the very
/// same bucket. A turn identity lives across its continuations, so the
/// tool and subagent rows update in place and no duplicate turn (and
/// no duplicate row) resurfaces from a turn that errored and was
/// re-asked.
pub fn partition(spans: &[Span]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    // The index of the turn the span stream flows into, and whether
    // that turn's identity came from a stamp. A closed turn is never
    // popped: its `seen` entry keeps finding it for continuations.
    let mut open: Option<(usize, bool)> = None;
    // Every stamped turn id mapped to its bucket, so a continuation
    // can find the turn it names.
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();

    for span in spans {
        let kind = span.kind.as_str();
        let closing = closes_turn(kind);
        let stamped = span.attrs.get(TURN_ID_ATTR).and_then(|v| v.as_str());
        let marked = has_markers(spans);

        // A continuation re-opening (issue #4684): a stamped span whose
        // turn exists but is not the open one appends into the stamped
        // bucket — the same identity, updated in place — and the turn
        // it opens is that same bucket again.
        if let Some(id) = stamped {
            let other = match open {
                Some((idx, _)) => turns[idx].id != id,
                None => true,
            };
            if other && seen.contains_key(id) {
                let idx = seen[id];
                turns[idx].spans.push(span.clone());
                open = Some((idx, true));
                continue;
            }
        }

        match open {
            // A stamped span that names the open turn continues it; an
            // unstamped span keeps flowing into it.
            Some((idx, _)) if stamped == Some(turns[idx].id.as_str()) => {
                turns[idx].spans.push(span.clone());
            }
            // The open turn closes on a marker, on a different stamp, or
            // when no marker scheme is in play at all (one span, one
            // turn). One exception (issue #4684): the turn the reader's
            // finalization marked `continuation` stays open for its
            // background - its rows update in place until the next
            // marker closes them - so the late tool and subagent
            // observations land in the failing turn's own bucket. Every
            // stamped id stays findable for continuations.
            Some((idx, open_stamped)) if closing || !marked => {
                turns[idx].spans.push(span.clone());
                let background = kind == TURN_FINALIZE_KIND
                    && attr_bool(span, "continuation")
                    && stamped != Some(turns[idx].id.as_str());
                if let Some(id) = stamped {
                    seen.insert(id.to_string(), idx);
                } else if open_stamped {
                    seen.insert(turns[idx].id.clone(), idx);
                }
                open = if background { Some((idx, true)) } else { None };
            }
            // A different stamp starts a new turn that this span opens;
            // the older turn closes for good, its id recorded.
            Some((idx, _)) if stamped.is_some() => {
                seen.insert(turns[idx].id.clone(), idx);
                let id = stamped.unwrap().to_string();
                seen.insert(id.clone(), turns.len());
                turns.push(Turn {
                    id,
                    spans: vec![span.clone()],
                });
                open = Some((turns.len() - 1, true));
            }
            Some((idx, _)) => turns[idx].spans.push(span.clone()),
            None => {
                let id = stamped
                    .map(str::to_string)
                    .unwrap_or_else(|| turns.len().to_string());
                // With no marker scheme every span stands alone; a
                // closing marker never opens a turn, it only ends one.
                if stamped.is_some() || !closing && marked {
                    seen.insert(id.clone(), turns.len());
                    turns.push(Turn {
                        id,
                        spans: vec![span.clone()],
                    });
                    open = Some((turns.len() - 1, true));
                } else {
                    turns.push(Turn {
                        id,
                        spans: vec![span.clone()],
                    });
                }
            }
        }
    }

    turns
}

/// Whether this span set uses any explicit turn marker scheme.
fn has_markers(spans: &[Span]) -> bool {
    spans.iter().any(|span| {
        span.kind == TURN_START_KIND
            || closes_turn(span.kind.as_str())
            || span.attrs.get(TURN_ID_ATTR).is_some()
    })
}

/// Classify one turn's spans.
///
/// Rejection beats error beats success; any settle found wins over
/// [`Activity::Active`]. Tool call reuse is handled here by reading only
/// this turn's spans - never the run's.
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
        } else if SUCCESS_KINDS.contains(&kind)
            || span.attrs.get("status").and_then(|v| v.as_str()) == Some("success")
        {
            // The neutral kind's own `status: "success"` (issue #4684):
            // a row observation's answer settles the row as it answered,
            // the same word every other status read speaks.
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

/// The non-empty string a span's `attrs` carry for one key.
fn attr_str(span: &Span, key: &str) -> Option<String> {
    span.attrs
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|text| !text.is_empty())
        .map(str::to_string)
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

/// One background-work row of a turn (issue #4684): a tool invocation
/// (`tool`) or a subagent (`subagent`) the observations name by id.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The identity every observation of the row carries.
    pub id: String,
    /// `tool` or `subagent` — what the row names.
    pub kind: &'static str,
    /// The row's own last observation, resolved alone: the same
    /// resolution [`classify`] gives one span.
    pub activity: Activity,
}

impl Row {
    /// Whether the row's last observation settled it.
    pub fn settled(&self) -> bool {
        self.activity.settled()
    }
}

/// The row one background observation names (issue #4684): a subagent
/// stamp wins over a tool-call stamp (a subagent's own record may ride
/// a legacy tool id), and `None` for any span without one. An empty
/// stamp is no stamp.
pub fn row_of(span: &Span) -> Option<(String, &'static str)> {
    let subagent = span
        .attrs
        .get(SUBAGENT_ATTR)
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .map(|id| (id.to_string(), "subagent"));
    subagent.or_else(|| {
        span.attrs
            .get(TOOL_CALL_ATTR)
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(|id| (id.to_string(), "tool"))
    })
}

/// The turn's background-work rows (issue #4684), the last observation
/// per id across tool and subagent observations: what a finalization's
/// `outstanding` set and [`reconcile`]'s healing read. A later
/// observation of the same id wins, so a row the background answers
/// after the turn's failure keeps its own answer.
pub fn rows(spans: &[Span]) -> BTreeMap<String, Row> {
    let mut out: BTreeMap<String, Row> = BTreeMap::new();
    for span in spans {
        if let Some((id, kind)) = row_of(span) {
            out.insert(
                id.clone(),
                Row {
                    id,
                    kind,
                    activity: classify(std::slice::from_ref(span)),
                },
            );
        }
    }
    out
}

/// A turn's finalization (issue #4684): the prompt error the producer
/// closed the turn with, the continuation marker, and the rows that
/// were still outstanding at the moment of failure.
#[derive(Debug, Clone, PartialEq)]
pub struct Finalization {
    /// Whether the finalization settles an error — a prompt error. A
    /// producer that closes a turn while the prompt was answered
    /// stamps `false`.
    pub error: bool,
    /// The failure's own reason, when the producer carried one.
    pub reason: Option<String>,
    /// Whether background work may still report back (the continuation
    /// marker): `false` heals every outstanding row with the turn.
    pub continuation: bool,
    /// The row ids outstanding at the moment of failure.
    pub outstanding: Vec<String>,
    /// Seconds the late updates keep applying after the finalization,
    /// when [`Self::continuation`] holds.
    pub drain_secs: u64,
    /// The finalization span's own timestamp, the drain's zero.
    pub ts: String,
}

impl Turn {
    /// The record of the turn's finalization span, when one closes it.
    /// The newest finalization wins: a continuation's own failure
    /// replaces the one it continued.
    pub fn finalization(&self) -> Option<Finalization> {
        let span = self
            .spans
            .iter()
            .rev()
            .find(|span| span.kind == TURN_FINALIZE_KIND)?;
        let outstanding = span
            .attrs
            .get("outstanding")
            .and_then(|v| v.as_array())
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .filter(|id| !id.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Some(Finalization {
            error: attr_bool(span, "error"),
            reason: attr_str(span, "reason"),
            continuation: attr_bool(span, "continuation"),
            outstanding,
            drain_secs: span
                .attrs
                .get("drain_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(BACKGROUND_DRAIN_SECS),
            ts: span.ts.clone(),
        })
    }

    /// Whether the turn's finalization still keeps the background
    /// window open at `now` (unix seconds, issue #4684): the turn
    /// carries a continuation, and `now` has not passed its drain
    /// deadline. `None` for a turn with no finalization.
    pub fn background_open(&self, now: Option<u64>) -> bool {
        let Some(finalization) = self.finalization() else {
            return false;
        };
        if !finalization.continuation {
            return false;
        }
        match (
            now,
            crate::scorecard::rfc3339_utc_to_epoch(&finalization.ts),
        ) {
            (Some(now), Some(stamp)) => (now as f64) < stamp + finalization.drain_secs as f64,
            // A now the reader cannot place, or a timestamp it cannot
            // parse: the deadline cannot be shown to have passed, so
            // the window stays open.
            _ => true,
        }
    }
}

/// The explicit outcome an outstanding row is healed with (issue
/// #4684). The healing happens at the drain — the turn failed with the
/// row unanswered — or at the deadline, when the window passed; a row
/// the background already answered never appears here.
#[derive(Debug, Clone, PartialEq)]
pub struct RowOutcome {
    /// The id the finalization named.
    pub id: String,
    /// `tool` or `subagent`.
    pub kind: &'static str,
    /// [`HEALED_AT_DRAIN`] or [`HEALED_AT_DEADLINE`] — the words the
    /// row's card says instead of spinning forever.
    pub outcome: &'static str,
}

/// The outstanding rows of every finalized turn in `spans`, healed the
/// way the finalization allows (issue #4684): a row the finalization
/// named that no observation settled — in this turn or any of its
/// continuations, the bucket reads them in place — is closed with an
/// explicit outcome, at once on a turn without a continuation (the
/// drain) and past the continuation's drain deadline (`now`, unix
/// seconds). Every other row keeps silent: a row the background
/// answered carries its own answer, and a pending row inside its
/// window keeps its window. A `now` of `None`, or a finalization
/// timestamp the reader cannot parse, means the deadline cannot be
/// shown to have passed: only the no-continuation turns heal.
pub fn reconcile(spans: &[Span], now: Option<u64>) -> Vec<RowOutcome> {
    let mut out = Vec::new();
    for turn in partition(spans) {
        let Some(finalization) = turn.finalization() else {
            continue;
        };
        let rows = rows(&turn.spans);
        // The healing moment of this turn (issue #4684): a turn that
        // closed without a continuation heals at once — the drain; a
        // continuation keeps the window open until its deadline.
        let expired = match finalization.continuation {
            false => true,
            true => now
                .zip(crate::scorecard::rfc3339_utc_to_epoch(&finalization.ts))
                .is_some_and(|(now, stamp)| (now as f64) >= stamp + finalization.drain_secs as f64),
        };
        if !expired {
            continue;
        }
        let outcome = if finalization.continuation {
            HEALED_AT_DEADLINE
        } else {
            HEALED_AT_DRAIN
        };
        for id in &finalization.outstanding {
            match rows.get(id) {
                // A row the background answered keeps its answer: the
                // late update applied, the pitfall never ships.
                Some(row) if row.settled() => {}
                Some(row) => out.push(RowOutcome {
                    id: id.clone(),
                    kind: row.kind,
                    outcome,
                }),
                // An id the producer recorded with no row observation
                // the trace carries: still a row of the turn, and it
                // heals too, under the wider class.
                None => out.push(RowOutcome {
                    id: id.clone(),
                    kind: "tool",
                    outcome,
                }),
            }
        }
        // The continuation's own unanswered rows (issue #4684): the
        // rows the window let start after the failure heal the same
        // way - still open at the deadline is still dangling.
        for (id, row) in &rows {
            if finalization.outstanding.iter().any(|named| named == id) {
                continue;
            }
            if !row.settled() {
                out.push(RowOutcome {
                    id: id.clone(),
                    kind: row.kind,
                    outcome,
                });
            }
        }
    }
    out
}

/// The failed turn's own record (issue #4684): what the producer knows
/// the moment it closes the turn on a prompt error.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnFinalized {
    /// The turn's identity, when the producer stamps one - the key its
    /// continuations reuse.
    pub turn_id: Option<String>,
    /// The failure's own reason, when it names one.
    pub reason: Option<String>,
    /// The ids of the tool and subagent rows still outstanding.
    pub outstanding: Vec<String>,
    /// Whether background work may still report back. `false` heals
    /// every row with the turn; `true` keeps the drain window
    /// ([`BACKGROUND_DRAIN_SECS`]) open for late answers.
    pub continuation: bool,
}

/// The finalization span a producer appends the moment a prompt
/// request fails at the protocol layer (issue #4684): the turn closed
/// for new input, the error named, the continuation marker set and the
/// ids of the tool and subagent rows still outstanding recorded. The
/// same shape [`Turn::finalization`] and [`reconcile`] read back, so
/// the write and the read cannot disagree.
pub fn finalization_span(
    item: Option<&crate::span::ItemRef>,
    run: Option<u64>,
    what: &TurnFinalized,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("error".into(), json!(true));
    if let Some(id) = &what.turn_id {
        attrs.insert(TURN_ID_ATTR.into(), json!(id));
    }
    attrs.insert("continuation".into(), json!(what.continuation));
    attrs.insert("outstanding".into(), json!(what.outstanding));
    if let Some(reason) = &what.reason {
        attrs.insert("reason".into(), json!(reason));
    }
    if what.continuation {
        attrs.insert("drain_secs".into(), json!(BACKGROUND_DRAIN_SECS));
    }
    let mut span = Span::new(
        crate::span::span_id(
            crate::runner::RUNNER_SOURCE,
            &format!("{TURN_FINALIZE_KIND}:{ts}"),
        ),
        ts.to_string(),
        item.cloned(),
        run,
        crate::span::Stage::Run,
        TURN_FINALIZE_KIND,
        crate::runner::RUNNER_SOURCE,
        factory_version,
        attrs,
    );
    // The runner's routed spans carry the item as their origin ticket
    // (issue #106), the same attribution every runner span spells.
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

/// The activity of a run's **latest** turn - what the live run view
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
    use serde_json::{json, Map, Value};

    /// A span of `kind` under the same item and run as the fixtures the
    /// rest of the core's tests use.
    fn span(kind: &str, attrs: serde_json::Value) -> Span {
        span_at(kind, attrs, FIXED_TS)
    }

    /// One span of `kind` at its own timestamp: the deadline tests read
    /// the finalization's stamp against it.
    fn span_at(kind: &str, attrs: serde_json::Value, ts: &str) -> Span {
        Span::new(
            crate::span::span_id(kind, ts),
            ts.into(),
            Some(crate::span::ItemRef::parse("r/x#1").expect("valid item")),
            Some(7),
            crate::span::Stage::Run,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// The timestamp every default fixture carries; the deadline tests
    /// sit their `now` around it.
    const FIXED_TS: &str = "2026-12-01T08:00:00Z";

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

    // ---- The finalization projection (issue #4684). ----

    fn turn_start(id: &str) -> Span {
        span(TURN_START_KIND, json!({TURN_ID_ATTR: id}))
    }

    fn tool(id: &str, attrs: serde_json::Value) -> Span {
        let mut attrs = attrs.as_object().cloned().unwrap_or_default();
        attrs.insert(TOOL_CALL_ATTR.into(), json!(id));
        span("tool_result", Value::Object(attrs))
    }

    fn subagent(id: &str, attrs: serde_json::Value) -> Span {
        let mut attrs = attrs.as_object().cloned().unwrap_or_default();
        attrs.insert(SUBAGENT_ATTR.into(), json!(id));
        span("subagent_result", Value::Object(attrs))
    }

    /// The issue's error finalization, stamped with a fixed timestamp
    /// the deadline tests can sit before or after.
    fn finalized(
        turn_id: Option<&str>,
        continuation: bool,
        outstanding: &[&str],
        ts: &str,
    ) -> Span {
        let outstanding: Vec<String> = outstanding.iter().map(|id| id.to_string()).collect();
        crate::span::Span::new(
            crate::span::span_id("test", "finalize"),
            ts.into(),
            Some(crate::span::ItemRef::parse("r/x#1").expect("valid item")),
            Some(7),
            crate::span::Stage::Run,
            TURN_FINALIZE_KIND,
            "test",
            "3fa9c1e2b7d0",
            {
                let mut attrs = Map::new();
                attrs.insert("error".into(), json!(true));
                if let Some(id) = turn_id {
                    attrs.insert(TURN_ID_ATTR.into(), json!(id));
                }
                attrs.insert("continuation".into(), json!(continuation));
                attrs.insert("outstanding".into(), json!(outstanding));
                attrs
            },
        )
    }

    #[test]
    fn pitfall_late_update_after_finalization_is_retained() {
        // A continuation finalization, then the background answers:
        // the late observation lands in the very same turn, so the
        // view paints it and nothing rejects it.
        let spans = vec![
            turn_start("1"),
            tool("tc-1", json!({})),
            finalized(Some("1"), true, &["tc-1"], FIXED_TS),
            turn_start("1"),
            tool("tc-1", json!({"failed": true})),
            tool("tc-2", json!({})),
        ];
        let turns = partition(&spans);
        assert_eq!(turns.len(), 1, "one identity, updated in place");
        assert_eq!(turns[0].id, "1");
        assert_eq!(resolve(&spans), Activity::SettledFailure);
        let rows = rows(&turns[0].spans);
        assert_eq!(rows["tc-2"].activity, Activity::Active);
        assert!(rows["tc-1"].settled(), "the late answer settles the row");
    }

    #[test]
    fn pitfall_a_terminal_update_after_finalization_is_not_discarded() {
        // The finalized-context guard blocks new prompt input only:
        // a terminal update that arrives after the finalization
        // applies, and the row's outcome is the tool's, not the
        // finalization's blanket note.
        let spans = vec![
            turn_start("1"),
            finalized(Some("1"), false, &["tc-9"], FIXED_TS),
            tool("tc-9", json!({"status": "success"})),
        ];
        assert_eq!(resolve(&spans), Activity::SettledFailure);
        let outcome = reconcile(&spans, Some(0));
        assert!(
            outcome.is_empty(),
            "the row answered late; nothing heals it: {outcome:?}"
        );
        assert_eq!(actions(&spans)["tc-9"].activity, Activity::SettledSuccess);
    }

    #[test]
    fn pitfall_an_open_tool_row_heals() {
        // The turn failed with the tool unanswered: the row is closed
        // with an explicit outcome at the drain, whatever `now` says.
        let spans = vec![
            turn_start("1"),
            tool("tc-1", json!({})),
            subagent("sa-1", json!({})),
            finalized(Some("1"), false, &["tc-1", "sa-1"], FIXED_TS),
        ];
        let healed = reconcile(&spans, Some(0));
        assert_eq!(
            healed,
            vec![
                RowOutcome {
                    id: "tc-1".into(),
                    kind: "tool",
                    outcome: HEALED_AT_DRAIN,
                },
                RowOutcome {
                    id: "sa-1".into(),
                    kind: "subagent",
                    outcome: HEALED_AT_DRAIN,
                },
            ]
        );
        // A answered row that rides the finalization's set keeps its
        // own outcome.
        let answered = vec![
            turn_start("1"),
            tool("tc-1", json!({})),
            tool("tc-1", json!({"status": "success"})),
            finalized(Some("1"), false, &["tc-1"], FIXED_TS),
        ];
        assert!(reconcile(&answered, Some(0)).is_empty());
    }

    #[test]
    fn pitfall_a_subagent_row_heals() {
        // Subagent carryover is complete: every open subagent row the
        // finalization names closes, not only the first.
        let spans = vec![
            turn_start("1"),
            subagent("sa-1", json!({})),
            subagent("sa-2", json!({})),
            subagent("sa-2", json!({"status": "success"})),
            finalized(Some("1"), false, &["sa-1", "sa-2"], FIXED_TS),
        ];
        let healed = reconcile(&spans, None);
        assert_eq!(
            healed,
            vec![RowOutcome {
                id: "sa-1".into(),
                kind: "subagent",
                outcome: HEALED_AT_DRAIN,
            }]
        );
    }

    #[test]
    fn pitfall_continuation_turn_creates_no_duplicate_rows() {
        // A continuation re-asks the turn; the rows update in place:
        // one bucket, the same identity, no duplicate row for either
        // the old or the new id.
        let spans = vec![
            turn_start("1"),
            tool("tc-1", json!({})),
            finalized(Some("1"), true, &["tc-1"], FIXED_TS),
            turn_start("1"),
            tool("tc-2", json!({})),
            tool("tc-1", json!({"status": "success"})),
        ];
        let turns = partition(&spans);
        assert_eq!(turns.len(), 1, "the continuation is the same turn");
        let rows = rows(&turns[0].spans);
        assert_eq!(rows.len(), 2, "one row per id: {rows:?}");
        assert!(rows["tc-1"].settled() && !rows["tc-2"].settled());
        // The window: open at the drain, expired past the deadline,
        // and the still-open continuation row heals only then.
        let now = crate::scorecard::rfc3339_utc_to_epoch(FIXED_TS).unwrap() as u64;
        assert!(turns[0].background_open(Some(now)));
        assert_eq!(reconcile(&spans, Some(now)), Vec::<RowOutcome>::new());
        let healed: Vec<_> = reconcile(&spans, Some(now + BACKGROUND_DRAIN_SECS));
        assert_eq!(
            healed,
            vec![RowOutcome {
                id: "tc-2".into(),
                kind: "tool",
                outcome: HEALED_AT_DEADLINE,
            }]
        );
    }

    #[test]
    fn the_builder_and_the_reader_agree() {
        // The span the producer stamps is the record the fold reads:
        // write and read agree byte for byte (the write path's
        // contract).
        let item = crate::span::ItemRef::parse("r/x#1").unwrap();
        let span = finalization_span(
            Some(&item),
            Some(7),
            &TurnFinalized {
                turn_id: Some("1".into()),
                reason: Some("the model chain failed".into()),
                outstanding: vec!["tc-1".into(), "sa-1".into()],
                continuation: true,
            },
            FIXED_TS,
            "3fa9c1e2b7d0",
        );
        assert_eq!(span.kind, TURN_FINALIZE_KIND);
        assert!(span
            .attrs
            .get("error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false));
        assert_eq!(
            span.attrs
                .get("outstanding")
                .and_then(|v| v.as_array())
                .map(|ids| ids.len()),
            Some(2)
        );
        assert!(span
            .attrs
            .get("continuation")
            .and_then(|v| v.as_bool())
            .unwrap_or(false));
        assert_eq!(span.origin_ticket.as_deref(), Some("r/x#1"));
        // One marker scheme in play: the finalization closes the turn,
        // the projection reads it, and the drain heals.
        let turn = partition(&[turn_start("1"), span])[0].clone();
        let record = turn.finalization().expect("the finalization reads");
        assert!(record.error && record.continuation);
        assert_eq!(record.outstanding, ["tc-1", "sa-1"]);
        assert_eq!(record.drain_secs, BACKGROUND_DRAIN_SECS);
        assert!(!record.reason.as_deref().unwrap_or("").is_empty());
    }
}
