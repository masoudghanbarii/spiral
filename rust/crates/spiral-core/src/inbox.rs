//! spiral_core::inbox - the dashboard's unread activity feed (issue #5049).
//! The list and the badge count are one value, so they cannot disagree.
//! Read marks key on an identity derived from the work item and the span
//! that put it into its condition, never on a view.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span};
use crate::state::{fold_traced, ItemState};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// An in-flight run silent for this long has stopped making progress.
pub const STALL_AFTER_S: f64 = 900.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub id: String,
    pub item: String,
    /// `failed`, `parked`, `rolled_back`, `blocked`, `awaiting_input`,
    /// `stalled` or `needs_you`.
    pub kind: &'static str,
    pub since: String,
    pub read: bool,
    /// The repository's local checkout is gone.
    pub detached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inbox {
    pub entries: Vec<Entry>,
    pub unread: usize,
}

/// The conditions one item is in now, as `(kind, since, causing span)`.
fn conditions(spans: &[Span], now: f64) -> Vec<(&'static str, String, String)> {
    let mut moves = Vec::new();
    let view = fold_traced(spans, Some(&mut moves));
    let mut found = Vec::new();
    let kind = match view.state {
        Some(ItemState::Failed) => Some("failed"),
        Some(ItemState::Parked) => Some("parked"),
        Some(ItemState::RolledBack) => Some("rolled_back"),
        Some(ItemState::AwaitingInput) => Some("awaiting_input"),
        // No timed wait ends this one (issue #5188): it sits until a retry.
        Some(ItemState::Blocked) if view.quota_pause.is_none() => Some("blocked"),
        _ => None,
    };
    if let Some(kind) = kind {
        // A wait to be confirmed reads as a question only after the fold's
        // last move, which was into `Blocked`.
        let confirming = view.quota_pause.as_ref().is_some_and(|pause| {
            pause.state == crate::quota_hold::PauseState::AwaitingConfirmation
        });
        let moved_to = if confirming && view.state == Some(ItemState::AwaitingInput) {
            Some(ItemState::Blocked)
        } else {
            view.state
        };
        if let Some(cause) = moves.iter().rev().find(|step| step.to == moved_to) {
            found.push((kind, cause.ts.clone(), cause.span_id.clone()));
        }
    }
    if matches!(view.state, Some(ItemState::Building | ItemState::Verifying)) {
        if let Some(last) = spans.last() {
            let at = crate::lifecycle::to_epoch_scalar(Some(&serde_json::json!(last.ts)));
            if at.is_some_and(|at| now - at > STALL_AFTER_S) {
                found.push(("stalled", last.ts.clone(), last.id.clone()));
            }
        }
    }
    if crate::needs_you::fold(spans).is_some() {
        let raised = spans
            .iter()
            .rev()
            .find(|span| span.kind == crate::needs_you::RAISED_KIND);
        if let Some(span) = raised {
            found.push(("needs_you", span.ts.clone(), span.id.clone()));
        }
    }
    found
}

/// The feed over every item's spans, newest first.
#[must_use]
pub fn inbox(
    spans_by_item: &BTreeMap<ItemRef, Vec<Span>>,
    now: f64,
    read: &BTreeSet<String>,
    detached: &dyn Fn(&ItemRef) -> bool,
) -> Inbox {
    let mut entries: Vec<Entry> = spans_by_item
        .iter()
        .flat_map(|(item, spans)| {
            conditions(spans, now)
                .into_iter()
                .map(move |(kind, since, cause)| {
                    let id = span_id("inbox", &format!("{item}:{kind}:{cause}"));
                    Entry {
                        read: read.contains(&id),
                        id,
                        item: item.to_string(),
                        kind,
                        since,
                        detached: detached(item),
                    }
                })
        })
        .collect();
    entries.sort_by(|a, b| b.since.cmp(&a.since).then_with(|| a.id.cmp(&b.id)));
    let unread = entries.iter().filter(|entry| !entry.read).count();
    Inbox { entries, unread }
}
