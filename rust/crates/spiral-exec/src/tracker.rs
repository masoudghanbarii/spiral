//! spiral-exec::tracker - the external work tracker's recording half
//! (issue #284). The pure half ([`spiral_core::tracker`]) says what a
//! `tracker_event` span is and how an external state maps onto the
//! internal vocabulary; this module is the one call the API layer (and
//! any intake path the factory wires) takes: map the fact, build the
//! span, append it - and let the store's append-once rule make a
//! redelivered webhook a no-op.
//!
//! The append's answer is returned verbatim ([`AppendStatus`]):
//! `Appended` is a fresh fact (the caller may, where a fold rides the
//! event, hand the span to the state fold), `Duplicate` is the same
//! external fact already recorded - the idempotent word, nothing lands
//! twice. An unmapped external state is not an error: the span lands
//! without `internal_state`, honestly inert.

use spiral_core::factory::Tracker as TrackerConfig;
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::ItemState;
use spiral_core::tracker::{map_external_state, tracker_event_span};
use spiral_store::trace::{AppendStatus, TraceStore};

/// What one recorded tracker fact came back as.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerEventOutcome {
    /// The append's word: fresh (`Appended`) or already recorded
    /// (`Duplicate`) - the duplicate trap's idempotent answer.
    pub status: AppendStatus,
    /// The internal state the fact mapped to, when it maps at all; the
    /// span carries it as `internal_state` either way it is `None`.
    pub internal_state: Option<ItemState>,
    /// The span that landed (or that is already there - same id).
    pub span: Span,
}

/// The tracker recording error: the store's word, typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackerError {
    /// The trace store could not write the fact.
    Store(String),
}

impl std::fmt::Display for TrackerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackerError::Store(reason) => write!(f, "the trace store refused: {reason}"),
        }
    }
}

impl std::error::Error for TrackerError {}

/// Record one external tracker fact (issue #284): map the external state
/// through the factory's `[tracker].states` override first, then the
/// system's built-in map ([`map_external_state`]), build the
/// `tracker_event` span whose id rides on
/// `(system, external_id, external_state)`, and append it - a redelivery
/// answers [`AppendStatus::Duplicate`] and writes nothing. The mapping
/// is reported back even on a duplicate, so a caller that wants the
/// state word again gets the same honest answer without another append.
pub fn record_tracker_event(
    store: &TraceStore,
    config: &TrackerConfig,
    factory_version: &str,
    item: &ItemRef,
    external_id: &str,
    external_state: &str,
    ts: &str,
) -> Result<TrackerEventOutcome, TrackerError> {
    let system = config.system.as_deref().unwrap_or("linear");
    let internal = map_external_state(system, external_state, &config.states);
    let span = tracker_event_span(
        item,
        system,
        external_id,
        external_state,
        internal.as_deref(),
        ts,
        factory_version,
    );
    let status = store
        .append(&span)
        .map_err(|e| TrackerError::Store(e.to_string()))?;
    Ok(TrackerEventOutcome {
        status,
        internal_state: internal.as_deref().and_then(ItemState::parse_name),
        span,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    /// A unique temp path for one test's store (the house pattern).
    fn temp_dir(label: &str) -> PathBuf {
        let id = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spiral-exec-tracker-{}-{label}-{id}",
            std::process::id() as u64 + id * 1_000_000
        ));
        // The system uses process ids again: an old run may have left this one.
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn tracker_config() -> TrackerConfig {
        let mut states = BTreeMap::new();
        states.insert("Done".to_string(), "merged".to_string());
        TrackerConfig {
            system: Some("linear".to_string()),
            states,
        }
    }

    #[test]
    fn a_redelivered_fact_is_a_duplicate_not_a_second_span() {
        let store = TraceStore::open(temp_dir("dup")).expect("temp store opens");
        let config = tracker_config();
        let item = ItemRef::from_str("masoudghanbarii/spiral#284").expect("parses");
        let first = record_tracker_event(
            &store,
            &config,
            "f",
            &item,
            "LIN-9",
            "In Progress",
            "2026-01-01T00:00:00Z",
        )
        .expect("appends");
        assert_eq!(first.status, AppendStatus::Appended);
        assert_eq!(first.internal_state, Some(ItemState::Building));
        let replay = record_tracker_event(
            &store,
            &config,
            "f",
            &item,
            "LIN-9",
            "In Progress",
            "2026-01-03T00:00:02Z",
        )
        .expect("the read is fine");
        assert_eq!(replay.status, AppendStatus::Duplicate);
        assert_eq!(replay.span.id, first.span.id);
        assert_eq!(store.read_item(&item).spans.len(), 1);
        std::fs::remove_dir_all(store.home()).ok();
    }

    #[test]
    fn an_unmapped_state_records_honestly_inert() {
        let store = TraceStore::open(temp_dir("unmapped")).expect("temp store opens");
        let config = tracker_config();
        let item = ItemRef::from_str("masoudghanbarii/spiral#285").expect("parses");
        let outcome = record_tracker_event(
            &store,
            &config,
            "f",
            &item,
            "LIN-10",
            "Cancelled",
            "2026-01-01T00:00:00Z",
        )
        .expect("appends");
        assert_eq!(outcome.status, AppendStatus::Appended);
        assert_eq!(outcome.internal_state, None);
        assert!(outcome.span.attrs.get("internal_state").is_none());
        std::fs::remove_dir_all(store.home()).ok();
    }

    #[test]
    fn a_mapped_state_folds_the_item_where_the_map_names() {
        let store = TraceStore::open(temp_dir("fold")).expect("temp store opens");
        let config = tracker_config();
        let item = ItemRef::from_str("masoudghanbarii/spiral#286").expect("parses");
        let outcome = record_tracker_event(
            &store,
            &config,
            "f",
            &item,
            "LIN-11",
            "Done",
            "2026-01-01T00:00:00Z",
        )
        .expect("appends");
        assert_eq!(outcome.internal_state, Some(ItemState::Merged));
        // The span carries the attribute, and the state fold (the pure
        // crate's own test ground) can replay it onto the item.
        assert_eq!(
            outcome.span.attrs.get("internal_state"),
            Some(&serde_json::json!("merged"))
        );
        std::fs::remove_dir_all(store.home()).ok();
    }
}
