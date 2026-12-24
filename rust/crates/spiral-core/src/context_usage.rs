//! spiral_core::context_usage — context-fill metering (issue #295).
//!
//! Every agent invocation sends a prompt whose size varies with the
//! profile the run resolved to and the history it carries, and a run's
//! context window gets *compacted* mid-flight when it overflows. Nothing
//! recorded that. The run looked healthy in the trace while its prompt
//! silently tripled, and a compaction was indistinguishable from a
//! context that had genuinely shrunk. This module meters the fill:
//!
//!   - a [`ContextUsageSnapshot`] is one observation — how many tokens
//!     the bucket `bucket_key` held at `timestamp`, reported by the
//!     `role` that observed it (the agent itself or its condenser),
//!   - a [`ContextUsageLedger`] appends snapshots per run in arrival
//!     order (insertion order, timestamps may repeat or regress — the
//!     log is the truth, not the clock),
//!   - [`ContextUsageLedger::selected_snapshot`] picks the bucket a
//!     later dispatch should read: condenser-role entries are filtered
//!     out and the latest agent-role entry wins; only when *every*
//!     entry is condenser-role does the selection fall back to the
//!     max token count across all roles.
//!
//! The selection rule is the fix for two measurement pitfalls the
//! issue names:
//!
//!   - **Max-across-all-buckets pins the meter pre-compaction.** Taking
//!     the max over every entry keeps reporting the pre-compaction
//!     high-water even after the context was compacted to a third of
//!     its size. The selection filters condenser entries and takes the
//!     *latest* agent entry, so a post-compaction snapshot reports the
//!     compacted size.
//!   - **A hardcoded default bucket key freezes the meter on a profile
//!     switch.** When the run resolves a profile whose bucket key
//!     carries a UUID suffix, the old default bucket's entries stay in
//!     the ledger forever. Latest-by-role selection reads the profile
//!     bucket's newer snapshot; the stale default entry loses on both
//!     the role filter and the recency.
//!
//! Compaction detection: within one bucket, a same-role drop of more
//! than [`DEFAULT_COMPACTION_DROP`] (30%) of the prior same-role high-
//! water emits a [`ContextCompacted`] event — the caller appends it to
//! the trace store as a span. Per (bucket, role) baselines keep a
//! condenser's small footprint from reading as the agent's compaction,
//! and growth never counts.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). Time is passed in by the caller, and the ledger is
//! append-only per run: nothing here rewrites or removes history.

use crate::runner::RUNNER_SOURCE;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Span kind for a recorded context-usage observation.
pub const CONTEXT_USAGE_KIND: &str = "context_usage";
/// Span kind for a detected compaction event.
pub const CONTEXT_COMPACTED_KIND: &str = "context_compacted";

/// The drop ratio (fraction of the prior high-water) that reads as a
/// compaction: a same-bucket, same-role drop of more than 30% is one.
/// Callers may widen or narrow it per run; the detection math is the
/// same.
pub const DEFAULT_COMPACTION_DROP: f64 = 0.30;

/// Who reported a snapshot. The condenser's reports are the meter's
/// blind spot: its footprint is the post-compaction remainder, never
/// the fill the run is driving toward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextUsageRole {
    /// The agent's own invocation reported the fill.
    Agent,
    /// A condenser pass reported the fill after compacting.
    Condenser,
}

impl ContextUsageRole {
    /// The role as a string key for span attributes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Condenser => "condenser",
        }
    }

    /// The role a span attr names — the two spellings
    /// [`Self::as_str`] writes; anything else is not a role the
    /// fold accepts (an observation without a readable role touches
    /// nothing, never a silent agent default).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "agent" => Some(Self::Agent),
            "condenser" => Some(Self::Condenser),
            _ => None,
        }
    }
}

/// One context-usage observation: how full a bucket was, when, and who
/// reported it. Snapshots are recorded in [`ContextUsageLedger`] in
/// arrival order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextUsageSnapshot {
    /// The bucket the observation is about. A run may resolve several
    /// profiles; each profile's bucket key is distinct (the dynamic
    /// profile key carries a UUID suffix), and the selection below is
    /// what keeps a stale default bucket from freezing the meter.
    pub bucket_key: String,
    /// Tokens the bucket held at `timestamp`.
    pub token_count: u64,
    /// RFC 3339 UTC observation time, as the caller reports it. The
    /// ledger orders by insertion, not by this field; selection breaks
    /// timestamp ties by insertion.
    pub timestamp: String,
    /// Who observed the fill.
    pub role: ContextUsageRole,
}

impl ContextUsageSnapshot {
    /// Build one snapshot. Pure: the caller owns the clock and the
    /// bucket key; nothing here validates or derives either.
    pub fn new(
        bucket_key: impl Into<String>,
        token_count: u64,
        timestamp: impl Into<String>,
        role: ContextUsageRole,
    ) -> Self {
        Self {
            bucket_key: bucket_key.into(),
            token_count,
            timestamp: timestamp.into(),
            role,
        }
    }
}

/// The ledger of one run's context-usage observations: append-only,
/// ordered by insertion, with the selection rule and the compaction
/// detection on top.
///
/// The ledger is the pure core. The caller — the run pipeline — appends
/// snapshots as spans land in the trace store and appends the emitted
/// [`ContextCompacted`] events the same way. Nothing here touches the
/// store.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextUsageLedger {
    snapshots: Vec<ContextUsageSnapshot>,
    compactions: Vec<ContextCompacted>,
}

/// A detected compaction: one bucket, one role, the fill before and
/// after the drop, and how many tokens the compaction removed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextCompacted {
    /// The bucket that compacted.
    pub bucket_key: String,
    /// The role whose high-water dropped.
    pub role: ContextUsageRole,
    /// The prior same-role high-water, in tokens.
    pub before_tokens: u64,
    /// The post-drop fill, in tokens.
    pub after_tokens: u64,
    /// `before_tokens - after_tokens`: how much the compaction removed.
    pub dropped_tokens: u64,
}

impl ContextUsageLedger {
    /// An empty ledger: no observations, no compactions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one snapshot to the run's ledger, in arrival order.
    ///
    /// Returns the [`ContextCompacted`] event the snapshot triggered,
    /// if any: a same-bucket, same-role drop of more than
    /// [`DEFAULT_COMPACTION_DROP`] of the prior same-role high-water is
    /// a compaction; the first observation of a (bucket, role) pair,
    /// and any growth, is not. The caller appends returned events to
    /// the trace store as [`CONTEXT_COMPACTED_KIND`] spans; the ledger
    /// records them for the scorecard fold regardless.
    pub fn push(&mut self, snapshot: ContextUsageSnapshot) -> Option<ContextCompacted> {
        let event = self.detect_compaction(&snapshot);
        self.snapshots.push(snapshot);
        if let Some(ref event) = event {
            self.compactions.push(event.clone());
        }
        event
    }

    /// The recorded snapshots, in insertion order.
    pub fn snapshots(&self) -> &[ContextUsageSnapshot] {
        &self.snapshots
    }

    /// The compaction events detected so far, in detection order.
    pub fn compactions(&self) -> &[ContextCompacted] {
        &self.compactions
    }

    /// The number of compactions detected so far — the scorecard's
    /// `compaction_count` is this count.
    pub fn compaction_count(&self) -> usize {
        self.compactions.len()
    }

    /// The bucket a later dispatch should read: condenser-role entries
    /// are filtered out and the latest agent-role entry wins (timestamp
    /// ties break by insertion). Only when *every* entry is
    /// condenser-role does the selection fall back to the max token
    /// count across all roles — the pitfall the rule exists to avoid is
    /// the max over agent *and* condenser entries, which pins the meter
    /// at the pre-compaction high-water.
    ///
    /// `None` on an empty ledger.
    pub fn selected_snapshot(&self) -> Option<&ContextUsageSnapshot> {
        let agents: Vec<&ContextUsageSnapshot> = self
            .snapshots
            .iter()
            .filter(|s| s.role == ContextUsageRole::Agent)
            .collect();
        if !agents.is_empty() {
            // Latest timestamp wins; insertion order breaks ties. The
            // string compare is RFC 3339 UTC's lexicographic order.
            return agents
                .iter()
                .copied()
                .max_by(|a, b| a.timestamp.cmp(&b.timestamp));
        }
        // No agent entry: fall back to the max across all roles so a
        // condenser-only history still reports *something* rather than
        // reading the context as empty.
        self.snapshots.iter().max_by_key(|s| s.token_count)
    }

    /// The selected bucket's token count, or `None` when the ledger is
    /// empty. This is the "current fill" a dispatch would see.
    pub fn selected_tokens(&self) -> Option<u64> {
        self.selected_snapshot().map(|s| s.token_count)
    }

    /// The peak fill across every recorded snapshot — the high-water
    /// mark the run drove toward, compaction or not. The scorecard's
    /// `peak_context_fill`.
    pub fn peak_tokens(&self) -> Option<u64> {
        self.snapshots.iter().map(|s| s.token_count).max()
    }

    /// The final fill: the selected snapshot's token count. The
    /// scorecard's `final_context_fill`.
    pub fn final_tokens(&self) -> Option<u64> {
        self.selected_tokens()
    }

    /// The compaction detection for one candidate snapshot, computed
    /// against the per-(bucket, role) high-water of the snapshots
    /// already recorded. Pure: no mutation, no event recorded —
    /// [`Self::push`] is what records.
    fn detect_compaction(&self, candidate: &ContextUsageSnapshot) -> Option<ContextCompacted> {
        let baseline = self
            .snapshots
            .iter()
            .filter(|s| s.bucket_key == candidate.bucket_key && s.role == candidate.role)
            .map(|s| s.token_count)
            .max();
        let baseline = baseline?;
        if baseline == 0 {
            return None;
        }
        // A drop of more than the threshold of the prior high-water is
        // a compaction. The ratio is computed in f64 so a 30% threshold
        // is exact for the round numbers providers report; the
        // comparison is strict (>), so a drop of exactly the threshold
        // is growth-adjacent noise, not a compaction.
        let drop_ratio = (baseline - candidate.token_count.min(baseline)) as f64 / baseline as f64;
        if drop_ratio > DEFAULT_COMPACTION_DROP {
            return Some(ContextCompacted {
                bucket_key: candidate.bucket_key.clone(),
                role: candidate.role,
                before_tokens: baseline,
                after_tokens: candidate.token_count,
                dropped_tokens: baseline - candidate.token_count.min(baseline),
            });
        }
        None
    }
}

/// The snapshot one `context_usage` span carries — the scorecard
/// fold's reader. `None` when the span is misnamed kind or its attrs
/// name no readable observation (no bucket key, no token count, no
/// role) — a writer that misstamps an observation never silently
/// becomes a context reading, the trace's "one malformed line touches
/// nothing" posture.
pub fn snapshot_of_span(span: &Span) -> Option<ContextUsageSnapshot> {
    if span.kind != CONTEXT_USAGE_KIND {
        return None;
    }
    let tokens = span.attrs.get("token_count").and_then(Value::as_u64)?;
    let bucket = span
        .attrs
        .get("bucket_key")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())?;
    let role = span
        .attrs
        .get("role")
        .and_then(Value::as_str)
        .and_then(ContextUsageRole::parse)?;
    Some(ContextUsageSnapshot::new(
        bucket,
        tokens,
        span.ts.clone(),
        role,
    ))
}

/// Record one context-usage observation as a `context_usage` span —
/// the trace-store row the scorecard fold reads back. Attributes:
/// `bucket_key`, `token_count`, `timestamp`, `role`. The span id rides
/// on `(item, run, bucket, role, ts, tokens)`, so the same observation
/// replayed is the store's duplicate — the figure lands once, whatever
/// the reporter does (the `session_usage` rule, issue #284).
///
/// `run` is the dispatch's run number; `factory_version` is the factory
/// version string the run pipeline stamps everywhere. `snapshot`'s own
/// `timestamp` is the span's `ts`, so an observation without a usable
/// UTC timestamp is an append the store refuses — the writer's duty, as
/// for every span.
pub fn context_usage_span(
    item: &ItemRef,
    run: u64,
    snapshot: &ContextUsageSnapshot,
    factory_version: &str,
) -> Span {
    let key = format!(
        "context_usage:{item}:{run}:{}:{}:{}:{}",
        snapshot.bucket_key,
        snapshot.role.as_str(),
        snapshot.timestamp,
        snapshot.token_count
    );
    let mut attrs = Map::new();
    attrs.insert("bucket_key".into(), json!(snapshot.bucket_key));
    attrs.insert("token_count".into(), json!(snapshot.token_count));
    attrs.insert("timestamp".into(), json!(snapshot.timestamp));
    attrs.insert("role".into(), json!(snapshot.role.as_str()));
    usage_span(
        key,
        snapshot.timestamp.clone(),
        Some(item.clone()),
        Some(run),
        CONTEXT_USAGE_KIND,
        attrs,
        factory_version,
    )
}

/// Record a detected compaction as a `context_compacted` span — the
/// event the issue's step (4) requires in the trace store. Attributes:
/// `bucket_key`, `before_tokens`, `after_tokens`, `dropped_tokens`,
/// `role`. `ts` is the triggering observation's time — the caller's
/// clock again, since the event itself carries none. The id rides on
/// `(item, run, bucket, role, ts, after)`, so a re-emitted event is the
/// store's duplicate, never a second compaction on the trail.
pub fn context_compacted_span(
    item: &ItemRef,
    run: u64,
    event: &ContextCompacted,
    ts: &str,
    factory_version: &str,
) -> Span {
    let key = format!(
        "context_compacted:{item}:{run}:{}:{}:{}:{}",
        event.bucket_key,
        event.role.as_str(),
        ts,
        event.after_tokens
    );
    let mut attrs = Map::new();
    attrs.insert("bucket_key".into(), json!(event.bucket_key));
    attrs.insert("before_tokens".into(), json!(event.before_tokens));
    attrs.insert("after_tokens".into(), json!(event.after_tokens));
    attrs.insert("dropped_tokens".into(), json!(event.dropped_tokens));
    attrs.insert("role".into(), json!(event.role.as_str()));
    usage_span(
        key,
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        CONTEXT_COMPACTED_KIND,
        attrs,
        factory_version,
    )
}

/// The shared span shape — the runner's family (ADR-0001 D3): source
/// [`RUNNER_SOURCE`], stage `Stage::Build`, a deterministic [`span_id`]
/// from the key (append-only stores dedup by id, so a re-emitted
/// observation is idempotent), and the item stamped as the span's
/// origin ticket. The same shape `crate::context` and
/// `crate::backend` write with, so an item file's writer families
/// agree.
fn usage_span(
    key: String,
    ts: String,
    item: Option<ItemRef>,
    run: Option<u64>,
    kind: &str,
    attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    let mut span = Span::new(
        span_id(RUNNER_SOURCE, &key),
        ts,
        item,
        run,
        Stage::Build,
        kind,
        RUNNER_SOURCE,
        factory_version,
        attrs,
    );
    // Like the runner's routed spans: an item file's span carries the
    // item as its origin ticket (the two writer families agree).
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;
    use std::str::FromStr;

    const T1: &str = "2026-06-01T10:00:00Z";
    const T2: &str = "2026-06-01T10:01:00Z";
    const T3: &str = "2026-06-01T10:02:00Z";
    const T4: &str = "2026-06-01T10:03:00Z";
    const VERSION: &str = "1.2.3";

    fn item() -> ItemRef {
        ItemRef::from_str("masoudghanbarii/spiral#295").expect("parses")
    }

    fn agent(bucket: &str, tokens: u64, ts: &str) -> ContextUsageSnapshot {
        ContextUsageSnapshot::new(bucket, tokens, ts, ContextUsageRole::Agent)
    }

    fn condenser(bucket: &str, tokens: u64, ts: &str) -> ContextUsageSnapshot {
        ContextUsageSnapshot::new(bucket, tokens, ts, ContextUsageRole::Condenser)
    }

    // --- selection: the profile-switch regression ---------------------

    #[test]
    fn selection_prefers_latest_agent_bucket_over_stale_default() {
        // The issue's step (5) regression: the run resolved a profile
        // whose bucket key carries a UUID suffix. The default bucket's
        // older 8000-token entry must not freeze the meter.
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 8000, T1));
        ledger.push(agent("profile-9f3a2b", 3000, T2));
        let selected = ledger.selected_snapshot().expect("selected");
        assert_eq!(selected.bucket_key, "profile-9f3a2b");
        assert_eq!(selected.token_count, 3000);
        assert_eq!(ledger.final_tokens(), Some(3000));
    }

    #[test]
    fn selection_takes_latest_agent_entry_not_the_max() {
        // The max-across-all-buckets pitfall, agent-role only: the
        // latest entry is smaller than an earlier one. Latest wins.
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 9000, T1));
        ledger.push(agent("default", 2000, T2));
        let selected = ledger.selected_snapshot().expect("selected");
        assert_eq!(selected.token_count, 2000);
    }

    #[test]
    fn selection_falls_back_to_max_when_only_condenser_entries() {
        let mut ledger = ContextUsageLedger::new();
        ledger.push(condenser("default", 2000, T1));
        ledger.push(condenser("default", 5000, T2));
        let selected = ledger.selected_snapshot().expect("selected");
        assert_eq!(selected.token_count, 5000);
    }

    #[test]
    fn selection_prefers_agent_role_over_newer_condenser_entry() {
        // The max-pinned pitfall, step (6): agent 10000, condenser
        // 2000, post-compaction agent 3000 — the selection reports
        // 3000, never 10000.
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 10000, T1));
        ledger.push(condenser("default", 2000, T2));
        ledger.push(agent("default", 3000, T3));
        let selected = ledger.selected_snapshot().expect("selected");
        assert_eq!(selected.token_count, 3000);
        assert_eq!(ledger.final_tokens(), Some(3000));
        // The peak still reports the pre-compaction high-water: that is
        // what peak means.
        assert_eq!(ledger.peak_tokens(), Some(10000));
    }

    #[test]
    fn selection_empty_ledger_is_none() {
        let ledger = ContextUsageLedger::new();
        assert_eq!(ledger.selected_snapshot(), None);
        assert_eq!(ledger.peak_tokens(), None);
        assert_eq!(ledger.final_tokens(), None);
        assert_eq!(ledger.compaction_count(), 0);
    }

    #[test]
    fn selection_timestamp_ties_break_by_insertion() {
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 4000, T1));
        ledger.push(agent("default", 7000, T1));
        let selected = ledger.selected_snapshot().expect("selected");
        assert_eq!(selected.token_count, 7000);
    }

    // --- compaction detection ------------------------------------------

    #[test]
    fn compaction_detected_on_large_same_bucket_drop() {
        // The issue's step (4) regression: 12000 -> 4000 on one bucket
        // is a 66.7% drop, past the 30% threshold: one event.
        let mut ledger = ContextUsageLedger::new();
        assert_eq!(ledger.push(agent("default", 12000, T1)), None);
        let event = ledger.push(agent("default", 4000, T2)).expect("compaction");
        assert_eq!(event.bucket_key, "default");
        assert_eq!(event.before_tokens, 12000);
        assert_eq!(event.after_tokens, 4000);
        assert_eq!(event.dropped_tokens, 8000);
        assert_eq!(ledger.compaction_count(), 1);
    }

    #[test]
    fn compaction_count_reaches_two_for_two_events() {
        // The issue's step (7) regression: two compaction events make
        // the scorecard count 2.
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 12000, T1));
        ledger.push(agent("default", 4000, T2));
        ledger.push(agent("default", 9000, T3));
        ledger.push(agent("default", 2000, T4));
        assert_eq!(ledger.compaction_count(), 2);
    }

    #[test]
    fn growth_and_small_drops_are_not_compactions() {
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 1000, T1));
        // Growth: never a compaction.
        assert_eq!(ledger.push(agent("default", 5000, T2)), None);
        // A 25% drop: under the 30% threshold.
        assert_eq!(ledger.push(agent("default", 3750, T3)), None);
        assert_eq!(ledger.compaction_count(), 0);
    }

    #[test]
    fn condenser_baseline_isolated_from_agent_high_water() {
        // The condenser's 2000-token footprint must not read as the
        // agent's compaction when the agent drops from its own
        // high-water past the threshold.
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 10000, T1));
        // Condenser's small footprint: a drop against the condenser's
        // own baseline (none yet), not the agent's 10000.
        assert_eq!(ledger.push(condenser("default", 2000, T2)), None);
        // A further condenser drop under 30%: still nothing.
        assert_eq!(ledger.push(condenser("default", 1600, T3)), None);
        // The agent's own 70% drop: one event, before 10000.
        let event = ledger.push(agent("default", 3000, T4)).expect("compaction");
        assert_eq!(event.before_tokens, 10000);
        assert_eq!(event.after_tokens, 3000);
        assert_eq!(ledger.compaction_count(), 1);
    }

    #[test]
    fn cross_bucket_drops_never_trigger() {
        // A different bucket's smaller count is a different bucket, not
        // a compaction of this one.
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 10000, T1));
        assert_eq!(ledger.push(agent("profile-1", 100, T2)), None);
        assert_eq!(ledger.compaction_count(), 0);
    }

    #[test]
    fn zero_baseline_never_triggers() {
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 0, T1));
        assert_eq!(ledger.push(agent("default", 100, T2)), None);
        assert_eq!(ledger.compaction_count(), 0);
    }

    // --- span builders --------------------------------------------------

    #[test]
    fn context_usage_span_shape() {
        let snapshot = agent("default", 12000, T1);
        let span = context_usage_span(&item(), 7, &snapshot, VERSION);
        assert_eq!(span.kind, CONTEXT_USAGE_KIND);
        assert_eq!(span.source, RUNNER_SOURCE);
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.run, Some(7));
        assert_eq!(span.item, Some(item()));
        assert_eq!(span.ts, T1);
        assert_eq!(span.origin_ticket, Some(item().to_string()));
        assert_eq!(span.attrs["bucket_key"], json!("default"));
        assert_eq!(span.attrs["token_count"], json!(12000));
        assert_eq!(span.attrs["timestamp"], json!(T1));
        assert_eq!(span.attrs["role"], json!("agent"));
        // Valid on append: the store's schema check accepts what the
        // builder writes (v, id, RFC 3339 UTC ts).
        span.validate().expect("schema-valid");
    }

    #[test]
    fn context_compacted_span_shape() {
        let event = ContextCompacted {
            bucket_key: "default".into(),
            role: ContextUsageRole::Agent,
            before_tokens: 12000,
            after_tokens: 4000,
            dropped_tokens: 8000,
        };
        let span = context_compacted_span(&item(), 7, &event, T2, VERSION);
        assert_eq!(span.kind, CONTEXT_COMPACTED_KIND);
        assert_eq!(span.ts, T2);
        assert_eq!(span.attrs["before_tokens"], json!(12000));
        assert_eq!(span.attrs["after_tokens"], json!(4000));
        assert_eq!(span.attrs["dropped_tokens"], json!(8000));
        span.validate().expect("schema-valid");
    }

    #[test]
    fn span_ids_are_deterministic_and_distinct() {
        let a = context_usage_span(&item(), 7, &agent("default", 1, T1), VERSION);
        let b = context_usage_span(&item(), 7, &agent("default", 1, T1), VERSION);
        assert_eq!(a.id, b.id, "the same observation replayed dedupes");
        // A different run, bucket, time or count is a different
        // observation — never the store's duplicate.
        let c = context_usage_span(&item(), 7, &agent("default", 1, T2), VERSION);
        assert_ne!(a.id, c.id);
        let d = context_usage_span(&item(), 7, &agent("profile-1", 1, T1), VERSION);
        assert_ne!(a.id, d.id);
        let e = context_usage_span(&item(), 8, &agent("default", 1, T1), VERSION);
        assert_ne!(a.id, e.id);
        let f = context_usage_span(&item(), 7, &condenser("default", 1, T1), VERSION);
        assert_ne!(a.id, f.id);
    }

    #[test]
    fn role_spellings_round_trip() {
        assert_eq!(
            ContextUsageRole::parse("agent"),
            Some(ContextUsageRole::Agent)
        );
        assert_eq!(
            ContextUsageRole::parse("condenser"),
            Some(ContextUsageRole::Condenser)
        );
        assert_eq!(ContextUsageRole::Agent.as_str(), "agent");
        assert_eq!(
            serde_json::from_str::<ContextUsageRole>("\"condenser\"").ok(),
            Some(ContextUsageRole::Condenser)
        );
    }

    // --- purity / serde round trips --------------------------------------

    #[test]
    fn ledger_serde_round_trip() {
        let mut ledger = ContextUsageLedger::new();
        ledger.push(agent("default", 12000, T1));
        ledger.push(agent("default", 4000, T2));
        let text = serde_json::to_string(&ledger).expect("serialize");
        let back: ContextUsageLedger = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back.snapshots(), ledger.snapshots());
        assert_eq!(back.compactions(), ledger.compactions());
        assert_eq!(back.selected_tokens(), Some(4000));
    }
}
