//! spiral_core::model_pin - one work item's model choice (issue #4984).
//! The factory's `models.chain` picks a run's model for every item alike;
//! a pin moves one item's choice to the head of that chain for its later
//! runs, the rest staying behind it as the fallbacks. The pin is a span
//! on the item's own trail, so the work item, its history and its
//! scorecard are kept. It never widens the chain: a pinned model the
//! active chain no longer holds is ignored.
//!
//! Pure: data in, data out (ADR-0001 D2).

use crate::span::{span_id, ts_key, ItemRef, Span, Stage};
use crate::state::ItemState;
use serde_json::{json, Map, Value};

/// The span kind a switch records. The fold leaves the state alone.
pub const KIND_MODEL_SWITCHED: &str = "model_switched";

/// The newest switch of the item, by its own sequence number.
fn newest(spans: &[Span]) -> Option<&Span> {
    spans
        .iter()
        .filter(|span| span.kind == KIND_MODEL_SWITCHED)
        .max_by_key(|span| span.attrs.get("seq").and_then(Value::as_u64))
}

/// The model the item is pinned to; `None` when never pinned or cleared.
pub fn pinned(spans: &[Span]) -> Option<&str> {
    newest(spans)?
        .attrs
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
}

/// The chain the item's run walks: `chain` with the pinned entry first.
pub fn chain_for(chain: &[String], spans: &[Span]) -> Vec<String> {
    let mut chain = chain.to_vec();
    let at = pinned(spans).and_then(|model| chain.iter().position(|entry| entry == model));
    if let Some(at) = at {
        chain[..=at].rotate_right(1);
    }
    chain
}

/// The chain a run resumed from a pause walks (issue #5037): the entry the
/// paused run was bound to, alone, so a changed default never takes it
/// over. A switch of the item made since the pause is the operator's new
/// choice and walks `chain` as [`chain_for`] orders it. `None` when the
/// bound entry is no longer in `chain`: nothing may stand in for it.
pub fn resume_chain(
    chain: &[String],
    spans: &[Span],
    bound: &str,
    paused_at: &str,
) -> Option<Vec<String>> {
    if newest(spans).is_some_and(|span| ts_key(&span.ts) > ts_key(paused_at)) {
        return Some(chain_for(chain, spans));
    }
    let bound = chain.iter().find(|entry| *entry == bound)?;
    Some(vec![bound.clone()])
}

/// Whether an item in `state` may be switched: only an idle or waiting
/// one. The refusal says why not.
pub fn switchable(state: Option<ItemState>) -> Result<(), String> {
    use ItemState as S;
    let Some(state) = state else {
        return Err("the trace store has no such work item".into());
    };
    match state {
        S::Seen
        | S::Queued
        | S::Planning
        | S::ReviewPending
        | S::Failed
        | S::Parked
        | S::RolledBack
        | S::Interrupted
        | S::Partial
        | S::AwaitingInput
        | S::Blocked
        | S::Stopped
        | S::Continued
        | S::Cancelled
        | S::AwaitingApproval => Ok(()),
        S::Building | S::Verifying | S::Resuming => Err(format!(
            "the item is {}: a run holds it, switch once it is idle or waiting",
            state.as_name()
        )),
        S::Merged | S::Released | S::Live | S::Closed | S::Answered | S::Archived => Err(format!(
            "the item is {}: no further run is waiting on it",
            state.as_name()
        )),
    }
}

/// The span recording a switch to `model` (`""` clears the pin). Its id
/// is the item's switch sequence number, so two concurrent switches
/// compute the same id and the store keeps exactly one.
pub fn switch_span(
    item: &ItemRef,
    spans: &[Span],
    model: &str,
    factory_version: &str,
    ts: &str,
) -> Span {
    let seq = newest(spans)
        .and_then(|span| span.attrs.get("seq").and_then(Value::as_u64))
        .map_or(1, |seq| seq + 1);
    let mut attrs = Map::new();
    attrs.insert("seq".into(), json!(seq));
    attrs.insert("model".into(), json!(model));
    attrs.insert("previous".into(), json!(pinned(spans).unwrap_or_default()));
    Span::new(
        span_id(KIND_MODEL_SWITCHED, &format!("{item}:{seq}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Build,
        KIND_MODEL_SWITCHED,
        "spiral",
        factory_version,
        attrs,
    )
}
