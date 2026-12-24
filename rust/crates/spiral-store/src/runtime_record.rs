//! spiral_store::runtime_record — the durable runtime record for mobile
//! companion mirroring (issue #1582). A runtime record is a durable snapshot
//! of a work item's state, built from the JSONL span fold plus liveness
//! markers. It carries every field the mobile list row renders so rows survive
//! desktop sleep, suspend, restart, and re-pair without live queries.
//!
//! The record lifecycle:
//!   - On desktop wake, an awake heartbeat is written, marking liveness.
//!   - A companion that fails to see a recent heartbeat within a grace window
//!     marks rows asleep. Sleeping rows must carry the complete field set, not
//!     a stub.
//!   - Record deltas are emitted on span ingest (extend the state fold).
//!   - Replay is deterministic and idempotent: re-running the fold over the
//!     same JSONL yields identical record set and versions.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::{ItemState, ItemView};

/// The liveness of a record: whether the desktop process has confirmed it
/// recently with a heartbeat, or the record has aged past the grace window and
/// is marked asleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Liveness {
    /// The desktop sent an awake heartbeat within the grace window.
    Awake,
    /// No recent heartbeat; the item is asleep. The record is still complete.
    Asleep,
}

/// The durable runtime record of one work item: a snapshot of the folded state
/// plus liveness and provenance. This is the source for the mobile list —
/// never computed on request from a live desktop query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeRecord {
    /// The work item identity.
    pub item: ItemRef,
    /// The folded state (or `None` before any state-setting span arrived).
    pub state: Option<ItemState>,
    /// The liveness marking: awake or asleep.
    pub liveness: Liveness,
    /// The timestamp of the last state transition (the newest span's `ts`).
    pub last_transition: Option<String>,
    /// The run pairing: the distinct run numbers seen on this item.
    pub runs: Vec<u64>,
    /// The assignment (owner email), if any.
    pub assignment: Option<String>,
    /// The factory version stamped on spans (from the newest span's `attrs`).
    pub factory_version: Option<String>,
    /// The cost/usage so far (from span attrs, if present).
    pub cost_usd: Option<f64>,
    /// The overall verdict of the newest `verdict` span, if any.
    pub verdict: Option<String>,
    /// The pull request number, if any.
    pub pr: Option<u64>,
    /// The head SHA, if any.
    pub head_sha: Option<String>,
    /// The timestamp of the newest awake heartbeat (for grace-window
    /// calculation). `None` if no heartbeat has been recorded yet.
    pub last_heartbeat: Option<String>,
    /// The re-pair generation: incremented each time a companion re-pairs,
    /// used to deduplicate device records and avoid resurrecting stale
    /// assignments.
    pub pair_generation: u64,
    /// The schema version of this record (for forward compatibility).
    pub schema_version: u64,
}

/// Schema version of the runtime record. Increment when the record shape
/// changes in a backwards-incompatible way.
pub const RUNTIME_RECORD_SCHEMA_VERSION: u64 = 1;

/// The default grace window (in seconds) for liveness marking. If no heartbeat
/// has been seen within this window, the record is marked asleep.
pub const DEFAULT_GRACE_WINDOW_SECS: i64 = 300;

impl RuntimeRecord {
    /// Build a runtime record from a folded [`ItemView`] and span provenance.
    /// The `last_heartbeat` is set to the current time; `pair_generation` starts
    /// at 0 for a new item.
    pub fn from_view(view: &ItemView, now: DateTime<Utc>) -> Self {
        Self {
            item: view.item.clone().unwrap_or_else(|| ItemRef {
                owner: String::new(),
                repo: String::new(),
                issue: 0,
            }),
            state: view.state,
            liveness: Liveness::Awake,
            last_transition: view.last_ts.clone(),
            runs: view.runs.clone(),
            assignment: view.owner.clone(),
            factory_version: None, // Extract from span attrs if needed
            cost_usd: None,        // Extract from span attrs if needed
            verdict: view.verdict.map(|v| format!("{:?}", v)),
            pr: view.pr,
            head_sha: view.head_sha.clone(),
            last_heartbeat: Some(now.to_rfc3339()),
            pair_generation: 0,
            schema_version: RUNTIME_RECORD_SCHEMA_VERSION,
        }
    }

    /// Mark this record as asleep (no recent heartbeat). The record remains
    /// complete — all fields are preserved.
    pub fn mark_asleep(&mut self) {
        self.liveness = Liveness::Asleep;
    }

    /// Mark this record as awake (a heartbeat arrived). Update the heartbeat
    /// timestamp.
    pub fn mark_awake(&mut self, now: DateTime<Utc>) {
        self.liveness = Liveness::Awake;
        self.last_heartbeat = Some(now.to_rfc3339());
    }

    /// Check whether this record is stale (asleep) based on the grace window.
    /// Returns `true` if the last heartbeat is older than `grace_window_secs`
    /// before `now`.
    pub fn is_stale(&self, now: DateTime<Utc>, grace_window_secs: i64) -> bool {
        match &self.last_heartbeat {
            None => true, // No heartbeat ever: stale
            Some(ts) => {
                if let Ok(heartbeat_time) = DateTime::parse_from_rfc3339(ts) {
                    let age = now - heartbeat_time.with_timezone(&Utc);
                    age.num_seconds() > grace_window_secs
                } else {
                    true // Parse failure: assume stale
                }
            }
        }
    }
}

/// Fold a slice of spans into a [`RuntimeRecord`]. The fold is deterministic:
/// the same spans always yield the same record (modulo the heartbeat timestamp,
/// which is set by the caller).
pub fn fold_to_record(spans: &[Span], now: DateTime<Utc>) -> Option<RuntimeRecord> {
    if spans.is_empty() {
        return None;
    }

    let view = spiral_core::state::fold(spans);
    let mut record = RuntimeRecord::from_view(&view, now);

    // Extract factory version and cost from span attrs (first non-empty
    // occurrence).
    for span in spans {
        if record.factory_version.is_none() {
            if let Some(fv) = span.attrs.get("factory_version").and_then(|v| v.as_str()) {
                record.factory_version = Some(fv.to_string());
            }
        }
        if record.cost_usd.is_none() {
            if let Some(cost) = span.attrs.get("cost_usd").and_then(|v| v.as_f64()) {
                record.cost_usd = Some(cost);
            }
        }
    }

    Some(record)
}

/// Update a [`RuntimeRecord`] incrementally with new spans. This is the
/// "emit record deltas on span ingest" step: when new spans arrive, update the
/// record rather than re-folding from scratch. The update is deterministic and
/// idempotent: applying the same spans twice yields the same record.
///
/// Returns `true` if the record was updated, `false` if the spans were empty
/// or all duplicates (no change).
pub fn apply_spans_to_record(
    record: &mut RuntimeRecord,
    spans: &[Span],
    now: DateTime<Utc>,
) -> bool {
    if spans.is_empty() {
        return false;
    }

    // Re-fold the record from scratch (deterministic). This is the simplest
    // approach and ensures idempotence. A future optimization could do
    // incremental updates, but the fold is cheap and correctness first.
    let view = spiral_core::state::fold(spans);
    let old_state = record.state;
    let old_runs = record.runs.clone();
    let old_verdict = record.verdict.clone();
    let old_pr = record.pr;
    let old_head_sha = record.head_sha.clone();

    record.state = view.state;
    record.last_transition = view.last_ts;
    record.runs = view.runs;
    record.verdict = view.verdict.map(|v| format!("{:?}", v));
    record.pr = view.pr;
    record.head_sha = view.head_sha;

    // Update factory version and cost from span attrs (newest non-empty wins).
    for span in spans {
        if let Some(fv) = span.attrs.get("factory_version").and_then(|v| v.as_str()) {
            record.factory_version = Some(fv.to_string());
        }
        if let Some(cost) = span.attrs.get("cost_usd").and_then(|v| v.as_f64()) {
            record.cost_usd = Some(cost);
        }
    }

    // Mark the record as awake (a heartbeat just arrived).
    record.mark_awake(now);

    // Check if anything actually changed.
    record.state != old_state
        || record.runs != old_runs
        || record.verdict != old_verdict
        || record.pr != old_pr
        || record.head_sha != old_head_sha
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::span::Stage;

    fn make_span(kind: &str, item: Option<ItemRef>, attrs: serde_json::Value) -> Span {
        let attrs_map = if let serde_json::Value::Object(map) = attrs {
            map
        } else {
            serde_json::Map::new()
        };
        Span {
            v: 1,
            id: format!("{:016x}", rand::random::<u64>()),
            ts: Utc::now().to_rfc3339(),
            item,
            run: None,
            stage: Stage::Build,
            kind: kind.to_string(),
            source: "test".to_string(),
            factory: "test-factory".to_string(),
            attrs: attrs_map,
            source_identity: None,
            source_label: None,
            creator_identity: None,
            origin_ticket: None,
            cost_scope: None,
            created_by_run: None,
            created_by_automation: None,
            run_context: None,
            extensions: serde_json::Map::new(),
            principal: None,
            environment: None,
        }
    }

    #[test]
    fn test_runtime_record_from_view() {
        let item = ItemRef {
            owner: "test".to_string(),
            repo: "repo".to_string(),
            issue: 42,
        };
        let view = ItemView {
            item: Some(item.clone()),
            state: Some(ItemState::Building),
            last_ts: Some("2026-12-24T00:00:00Z".to_string()),
            runs: vec![1, 2],
            owner: Some("test@example.com".to_string()),
            ..Default::default()
        };

        let now = Utc::now();
        let record = RuntimeRecord::from_view(&view, now);

        assert_eq!(record.item, item);
        assert_eq!(record.state, Some(ItemState::Building));
        assert_eq!(record.liveness, Liveness::Awake);
        assert_eq!(record.runs, vec![1, 2]);
        assert_eq!(record.assignment, Some("test@example.com".to_string()));
        assert_eq!(record.pair_generation, 0);
        assert_eq!(record.schema_version, RUNTIME_RECORD_SCHEMA_VERSION);
    }

    #[test]
    fn test_mark_asleep_preserves_fields() {
        let item = ItemRef {
            owner: "test".to_string(),
            repo: "repo".to_string(),
            issue: 1,
        };
        let view = ItemView {
            item: Some(item.clone()),
            state: Some(ItemState::Queued),
            last_ts: Some("2026-12-24T00:00:00Z".to_string()),
            runs: vec![10],
            owner: Some("owner@example.com".to_string()),
            ..Default::default()
        };

        let now = Utc::now();
        let mut record = RuntimeRecord::from_view(&view, now);
        record.mark_asleep();

        assert_eq!(record.liveness, Liveness::Asleep);
        // All fields still present:
        assert_eq!(record.item, item);
        assert_eq!(record.state, Some(ItemState::Queued));
        assert_eq!(record.runs, vec![10]);
        assert_eq!(record.assignment, Some("owner@example.com".to_string()));
    }

    #[test]
    fn test_is_stale() {
        let now = Utc::now();
        let old_time = now - chrono::Duration::seconds(600);

        let mut record = RuntimeRecord {
            item: ItemRef {
                owner: "a".to_string(),
                repo: "b".to_string(),
                issue: 1,
            },
            state: Some(ItemState::Seen),
            liveness: Liveness::Awake,
            last_transition: None,
            runs: vec![],
            assignment: None,
            factory_version: None,
            cost_usd: None,
            verdict: None,
            pr: None,
            head_sha: None,
            last_heartbeat: Some(old_time.to_rfc3339()),
            pair_generation: 0,
            schema_version: 1,
        };

        assert!(record.is_stale(now, 300)); // 600s old > 300s grace window
        record.last_heartbeat = Some(now.to_rfc3339());
        assert!(!record.is_stale(now, 300)); // Just updated
    }

    #[test]
    fn test_fold_to_record_empty() {
        let spans: Vec<Span> = vec![];
        let record = fold_to_record(&spans, Utc::now());
        assert!(record.is_none());
    }

    #[test]
    fn test_fold_to_record_with_spans() {
        let item = ItemRef {
            owner: "test".to_string(),
            repo: "repo".to_string(),
            issue: 99,
        };
        let span1 = make_span("event_seen", Some(item.clone()), serde_json::json!({}));
        let span2 = make_span(
            "queued",
            Some(item.clone()),
            serde_json::json!({"factory_version": "v1.2.3"}),
        );

        let now = Utc::now();
        let record = fold_to_record(&[span1, span2], now).unwrap();

        assert_eq!(record.item, item);
        assert_eq!(record.state, Some(ItemState::Queued));
        assert_eq!(record.factory_version, Some("v1.2.3".to_string()));
    }

    #[test]
    fn test_apply_spans_to_record_empty() {
        let item = ItemRef {
            owner: "test".to_string(),
            repo: "repo".to_string(),
            issue: 1,
        };
        let mut record = RuntimeRecord {
            item: item.clone(),
            state: Some(ItemState::Queued),
            liveness: Liveness::Awake,
            last_transition: None,
            runs: vec![],
            assignment: None,
            factory_version: None,
            cost_usd: None,
            verdict: None,
            pr: None,
            head_sha: None,
            last_heartbeat: None,
            pair_generation: 0,
            schema_version: 1,
        };

        let spans: Vec<Span> = vec![];
        let updated = apply_spans_to_record(&mut record, &spans, Utc::now());

        assert!(!updated); // Empty spans: no change
        assert_eq!(record.state, Some(ItemState::Queued)); // Unchanged
    }

    #[test]
    fn test_apply_spans_to_record_updates_state() {
        let item = ItemRef {
            owner: "test".to_string(),
            repo: "repo".to_string(),
            issue: 42,
        };
        let mut record = RuntimeRecord {
            item: item.clone(),
            state: Some(ItemState::Queued),
            liveness: Liveness::Awake,
            last_transition: None,
            runs: vec![],
            assignment: None,
            factory_version: None,
            cost_usd: None,
            verdict: None,
            pr: None,
            head_sha: None,
            last_heartbeat: None,
            pair_generation: 0,
            schema_version: 1,
        };

        // "run_started" span sets state to Building
        let span = make_span("run_started", Some(item.clone()), serde_json::json!({}));
        let updated = apply_spans_to_record(&mut record, &[span], Utc::now());

        assert!(updated); // State changed from Queued to Building
        assert_eq!(record.state, Some(ItemState::Building));
        assert_eq!(record.liveness, Liveness::Awake); // mark_awake called
    }

    #[test]
    fn test_apply_spans_to_record_idempotent() {
        let item = ItemRef {
            owner: "test".to_string(),
            repo: "repo".to_string(),
            issue: 100,
        };
        let span1 = make_span("queued", Some(item.clone()), serde_json::json!({}));
        let span2 = make_span("building", Some(item.clone()), serde_json::json!({}));
        let spans = vec![span1, span2];

        let mut record = fold_to_record(&spans, Utc::now()).unwrap();
        let state_before = record.state;

        // Apply the same spans again.
        apply_spans_to_record(&mut record, &spans, Utc::now());

        // State should be unchanged (idempotent).
        assert_eq!(record.state, state_before);
    }
}
