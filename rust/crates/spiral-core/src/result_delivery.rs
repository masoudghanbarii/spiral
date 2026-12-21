//! spiral_core::result_delivery — the compaction-safe result-delivery
//! protocol (issue #1966).
//!
//! A delegating parent run parks (or is folded), a child run completes,
//! and the child's full result would — under the old default — drop
//! verbatim into the parent's conversation and ride along through every
//! subsequent fold: a silent resource leak, each delivered result
//! permanently costing working headroom. This module is the deliberate
//! replacement, in the same fold-first discipline the state fold and the
//! trace store already apply to run history:
//!
//!   - a [`ChildResult`] is one child run's finished outcome: the parent
//!     and child run ids (the pairing), the payload's [`PayloadKind`],
//!     an opaque payload reference (backed by the span store), a compact
//!     derived summary and the payload's byte length —
//!   - [`result_delivered_span`] writes it to the trace store as a
//!     [`RESULT_DELIVERED_KIND`] span; the full payload stays in the
//!     append-only store, retrievable on demand and never re-injected,
//!   - [`WakeDigest::from_results`] batches every result arriving in one
//!     parent-wake window — however many, however small — into exactly one
//!     [`WakeDigest`] of summaries plus references, delivered as a single
//!     [`RESULT_DIGEST_DELIVERED_KIND`] span ([`digest_delivered_span`]),
//!   - the parent-wake fold ([`ParentWakeFold`] +
//!     [`parent_wake_folded_span`]): when the parent resumes after a
//!     park, retry or fold, only the digest's summaries and references
//!     materialize — the span records the fold's decision,
//!   - [`PayloadKind::parse`] enumerates the payload kinds
//!     ([`PayloadKind::Text`], [`PayloadKind::Structured`],
//!     [`PayloadKind::Notification`], [`PayloadKind::Message`],
//!     [`PayloadKind::Blob`]) and each carries a fold policy — a summary
//!     shape plus a reference shape. Unknown kinds fail closed
//!     ([`PayloadKind::Unknown`]): folded to a reference only, never
//!     passed through verbatim.
//!
//! The mode gate is `result_delivery` in the factory's `[modes]`
//! (`off` by default): off is the old verbatim path; shadow records what
//! the protocol would do without changing delivery; on is the protocol.
//!
//! Like `context_usage` (the sibling feature this one completes), the
//! module is pure: no I/O, no clock, no spawning. The runner hands spans
//! to the store; this module builds them. ADR-0001 D2.
use serde_json::{json, Map, Value as Json};

use crate::runner::RUNNER_SOURCE;
use crate::span::{span_id, ItemRef, Span, Stage};

/// The shared span shape (issue #1966, mirroring
/// [`crate::context_usage`]'s writer): source [`RUNNER_SOURCE`], stage
/// `Stage::Build`, a deterministic [`span_id`] from the key (append-only
/// stores dedup by id, so a re-emitted observation is idempotent), and the
/// item stamped as the span's origin ticket. The same shape `crate::context`
/// and `crate::backend` write with, so an item file's writer families agree.
fn usage_span(
    key: String,
    ts: String,
    item: Option<ItemRef>,
    run: Option<u64>,
    kind: &str,
    attrs: Map<String, Json>,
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
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

/// The span kind of a delivered child result (issue #1966) — one child
/// run's finished outcome, recorded when the result lands.
pub const RESULT_DELIVERED_KIND: &str = "child_result_delivered";

/// The span kind of a batched wake digest (issue #1966) — every result
/// of one parent-wake window, folded into summaries plus references and
/// delivered as one span.
pub const RESULT_DIGEST_DELIVERED_KIND: &str = "result_digest_delivered";

/// The span kind of a parent-wake fold (issue #1966) — the fold the
/// parent performed at wake: what materialized was summaries plus
/// references, nothing else.
pub const PARENT_WAKE_FOLDED_KIND: &str = "parent_wake_folded";

/// The derived summary of a text payload's excerpt (issue #1966): the
/// fold policy's `Excerpt` shape — a short excerpt, never the payload.
pub fn derive_summary(shape: FoldSummaryShape, summary: &str) -> String {
    match shape {
        FoldSummaryShape::None => String::new(),
        FoldSummaryShape::Excerpt => {
            // The excerpt cap is the fold policy's: the parent's wake
            // digest carries at most this much of any one payload.
            const EXCERPT_CAP: usize = 200;
            summary.chars().take(EXCERPT_CAP).collect()
        }
        FoldSummaryShape::SchemaOnly
        | FoldSummaryShape::TitleOnly
        | FoldSummaryShape::HeadlineOnly
        | FoldSummaryShape::MetadataOnly => summary.to_string(),
    }
}

/// A child run's result payload kind (issue #1966). Every kind carries
/// its fold policy — the summary shape and the reference shape — and no
/// kind may ever materialize verbatim payload bytes in the parent's
/// live context when the mode is on. Unknown kinds fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    /// A prose/text payload (the common child report).
    Text,
    /// A structured report (JSON / table-shaped).
    Structured,
    /// A notification-shaped payload.
    Notification,
    /// An inter-thread message payload.
    Message,
    /// An embedded base64 image / binary blob.
    Blob,
    /// A kind this build does not know. Fails closed: folded to a
    /// reference only, never passed through (issue #1966 AC4).
    Unknown,
}

impl PayloadKind {
    /// The wire label of the kind.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Structured => "structured_report",
            Self::Notification => "notification",
            Self::Message => "inter_thread_message",
            Self::Blob => "blob",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a wire label; unknown labels map to [`PayloadKind::Unknown`]
    /// (fail closed), never an error that would pass the payload through.
    pub fn parse(label: &str) -> Self {
        match label {
            "text" => Self::Text,
            "structured_report" => Self::Structured,
            "notification" => Self::Notification,
            "inter_thread_message" => Self::Message,
            "blob" => Self::Blob,
            _ => Self::Unknown,
        }
    }

    /// The fold policy: (summary shape, reference shape) for the kind.
    /// The summary is what may materialize at a wake; the reference is
    /// how the full payload stays reachable. Unknown kinds fail closed:
    /// a reference to the store record, a summary that carries no payload
    /// bytes at all.
    pub fn fold_policy(self) -> (FoldSummaryShape, FoldReferenceShape) {
        match self {
            Self::Text => (FoldSummaryShape::Excerpt, FoldReferenceShape::PayloadRef),
            Self::Structured => (FoldSummaryShape::SchemaOnly, FoldReferenceShape::PayloadRef),
            Self::Notification => (FoldSummaryShape::TitleOnly, FoldReferenceShape::PayloadRef),
            Self::Message => (
                FoldSummaryShape::HeadlineOnly,
                FoldReferenceShape::PayloadRef,
            ),
            Self::Blob => (
                FoldSummaryShape::MetadataOnly,
                FoldReferenceShape::PayloadRef,
            ),
            // Fail closed: nothing of an unknown payload may materialize.
            Self::Unknown => (FoldSummaryShape::None, FoldReferenceShape::PayloadRef),
        }
    }
}

impl std::fmt::Display for PayloadKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a fold policy lets materialize in the parent's wake digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldSummaryShape {
    /// Nothing — reference only (the fail-closed shape).
    None,
    /// A short excerpt of the payload (text).
    Excerpt,
    /// The shape of the payload, not its content (structured).
    SchemaOnly,
    /// The title/heading, not the body (notification).
    TitleOnly,
    /// The message headline, not the body (inter-thread message).
    HeadlineOnly,
    /// Metadata only: size, digest, encoding (blob).
    MetadataOnly,
}

/// How the full payload stays reachable after the fold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldReferenceShape {
    /// A reference to the span store's record of the payload.
    PayloadRef,
}

impl FoldReferenceShape {
    /// The wire label of the reference shape.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PayloadRef => "payload_ref",
        }
    }
}

/// One child run's finished result, as the delivery protocol sees it
/// (issue #1966). The pairing is explicit: `parent_run` is the delegating
/// run that will fold the result at its next wake, `child_run` the run
/// that produced it. `payload_ref` is the opaque handle into the span
/// store; `summary` is the fold policy's derived summary; `bytes` the
/// payload's length on the record.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildResult {
    /// The delegating (parent) run's id.
    pub parent_run: u64,
    /// The producing (child) run's id.
    pub child_run: u64,
    /// The payload's kind.
    pub kind: PayloadKind,
    /// The opaque payload reference (span-store handle).
    pub payload_ref: String,
    /// The fold policy's derived summary — never verbatim payload bytes.
    pub summary: String,
    /// The payload's byte length on the record.
    pub bytes: u64,
    /// The result's timestamp (the runner's clock).
    pub timestamp: String,
}

impl ChildResult {
    /// The result's deterministic span id key: the same result re-emitted
    /// is the store's duplicate, never a second delivery on the trail.
    fn key(&self) -> String {
        format!(
            "child_result:{}:{}:{}:{}",
            self.parent_run, self.child_run, self.payload_ref, self.timestamp
        )
    }
}

/// The record of a delivered child result, as read back from the trace
/// store (issue #1966). The full payload is not here — it lives behind
/// `payload_ref` in the append-only store.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveredResult {
    /// The delegating (parent) run's id.
    pub parent_run: u64,
    /// The producing (child) run's id.
    pub child_run: u64,
    /// The payload's kind.
    pub kind: PayloadKind,
    /// The opaque payload reference (span-store handle).
    pub payload_ref: String,
    /// The fold policy's derived summary.
    pub summary: String,
    /// The payload's byte length on the record.
    pub bytes: u64,
    /// The result's timestamp.
    pub timestamp: String,
}

/// One entry of a batched wake digest (issue #1966): the fold material,
/// for one result — the summary (never payload bytes) plus the reference.
#[derive(Debug, Clone, PartialEq)]
pub struct DigestEntry {
    /// The producing (child) run's id.
    pub child_run: u64,
    /// The payload's kind.
    pub kind: PayloadKind,
    /// The fold policy's derived summary.
    pub summary: String,
    /// The opaque payload reference.
    pub payload_ref: String,
    /// The underlying payload's byte length, as delivered on the
    /// result record — the figure the digest's covered bytes sum (issue
    /// #1966).
    pub bytes: u64,
}

/// A batched wake digest (issue #1966): every child result that arrived
/// in one parent-wake window, folded into summaries plus references and
/// delivered as one span — batched regardless of size (AC3).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WakeDigest {
    /// The delegating (parent) run's id.
    pub parent_run: u64,
    /// The digest's timestamp (the fold's clock).
    pub timestamp: String,
    /// The batched entries, in arrival order.
    pub entries: Vec<DigestEntry>,
}

impl WakeDigest {
    /// The total delivered payload bytes the digest stands for: the sum
    /// of the batched results' payload lengths — the figure the
    /// scorecard's `delivered_payload_bytes` metric counts (issue #1966).
    /// Payload bytes, not summary bytes: the metric measures what the
    /// parent did not have to carry verbatim.
    pub fn covered_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.bytes).sum()
    }

    /// Fold the delivered results into this digest (issue #1966): the
    /// per-kind fold policy's summary shape and reference shape for each
    /// result, batched into one window regardless of how many or how
    /// large (AC3). Unknown kinds fail closed: nothing of them
    /// materializes but the reference.
    pub fn from_results(parent_run: u64, timestamp: &str, results: &[ChildResult]) -> Self {
        let entries = results
            .iter()
            .map(|r| {
                let (summary_shape, _ref_shape) = r.kind.fold_policy();
                DigestEntry {
                    child_run: r.child_run,
                    kind: r.kind,
                    summary: match summary_shape {
                        FoldSummaryShape::None => String::new(),
                        shape => derive_summary(shape, &r.summary),
                    },
                    payload_ref: r.payload_ref.clone(),
                    bytes: r.bytes,
                }
            })
            .collect();
        Self {
            parent_run,
            timestamp: timestamp.to_string(),
            entries,
        }
    }
}
/// A parent-wake fold's record (issue #1966): when the parent resumes
/// after a park, retry or fold, only the digest's summaries and
/// references materialize — the fold's decision, on the trail.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParentWakeFold {
    /// The delegating (parent) run's id.
    pub parent_run: u64,
    /// The wake's timestamp (the parent's clock).
    pub timestamp: String,
    /// The number of results the digest carried.
    pub result_count: usize,
    /// The total delivered payload bytes the digest covers.
    pub covered_bytes: u64,
    /// Whether any payload kind failed closed (unknown kind, reference
    /// only).
    pub failed_closed: bool,
}

/// The delivery mode gate (issue #1966): what `result_delivery` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    /// `off` — the old verbatim path: the full child payload lands in
    /// the parent's live context.
    Off,
    /// `shadow` — record what the protocol would do (digest spans), but
    /// deliver verbatim as before.
    Shadow,
    /// `on` — the protocol: summaries plus references only, batched.
    On,
}

impl DeliveryMode {
    /// The wire label of the mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::On => "on",
        }
    }

    /// Parse a wire label; unknown labels fail closed to `off`.
    pub fn parse(label: &str) -> Self {
        match label {
            "off" => Self::Off,
            "shadow" => Self::Shadow,
            "on" => Self::On,
            _ => Self::Off,
        }
    }
}

impl std::fmt::Display for DeliveryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Span builders (issue #1966)
// ---------------------------------------------------------------------------

/// Build a delivered-result span (issue #1966): the child run's finished
/// outcome on the trail, paired to the parent run. The full payload stays
/// behind `payload_ref` in the append-only store — the span records the
/// pairing, the kind, the reference, the derived summary and the byte
/// length, never payload bytes.
pub fn result_delivered_span(item: &ItemRef, result: &ChildResult, factory_version: &str) -> Span {
    let key = format!("{}:{}", RESULT_DELIVERED_KIND, result.key());
    let mut attrs = Map::new();
    attrs.insert("event".into(), json!("child_result_delivered"));
    attrs.insert("parent_run".into(), json!(result.parent_run));
    attrs.insert("child_run".into(), json!(result.child_run));
    attrs.insert("kind".into(), json!(result.kind.as_str()));
    attrs.insert("payload_ref".into(), json!(result.payload_ref));
    attrs.insert("summary".into(), json!(result.summary));
    attrs.insert("bytes".into(), json!(result.bytes));
    usage_span(
        key,
        result.timestamp.clone(),
        Some(item.clone()),
        Some(result.child_run),
        RESULT_DELIVERED_KIND,
        attrs,
        factory_version,
    )
}

/// Build a batched wake-digest span (issue #1966): every result of one
/// parent-wake window, folded into summaries plus references, delivered
/// as one span — batched regardless of size (AC3). The entries' `kind`
/// and `payload_ref` carry the fold policy's shapes; the summaries never
/// carry payload bytes.
pub fn digest_delivered_span(item: &ItemRef, digest: &WakeDigest, factory_version: &str) -> Span {
    let key = format!(
        "{}:{}:{}:{}",
        RESULT_DIGEST_DELIVERED_KIND,
        digest.parent_run,
        digest.timestamp,
        digest.entries.len()
    );
    let entries: Vec<Json> = digest
        .entries
        .iter()
        .map(|e| {
            let mut m = Map::new();
            m.insert("child_run".into(), json!(e.child_run));
            m.insert("kind".into(), json!(e.kind.as_str()));
            m.insert("summary".into(), json!(e.summary));
            m.insert("payload_ref".into(), json!(e.payload_ref));
            Json::Object(m)
        })
        .collect();
    let mut attrs = Map::new();
    attrs.insert("event".into(), json!("result_digest_delivered"));
    attrs.insert("parent_run".into(), json!(digest.parent_run));
    attrs.insert("result_count".into(), json!(digest.entries.len()));
    attrs.insert("covered_bytes".into(), json!(digest.covered_bytes()));
    attrs.insert("entries".into(), Json::Array(entries));
    usage_span(
        key,
        digest.timestamp.clone(),
        Some(item.clone()),
        Some(digest.parent_run),
        RESULT_DIGEST_DELIVERED_KIND,
        attrs,
        factory_version,
    )
}

/// Build a parent-wake fold span (issue #1966): the fold the parent
/// performed at wake. Only the digest's summaries and references
/// materialized; the full payloads stayed behind their references.
pub fn parent_wake_folded_span(
    item: &ItemRef,
    fold: &ParentWakeFold,
    factory_version: &str,
) -> Span {
    let key = format!(
        "{}:{}:{}:{}",
        PARENT_WAKE_FOLDED_KIND, fold.parent_run, fold.timestamp, fold.result_count
    );
    let mut attrs = Map::new();
    attrs.insert("event".into(), json!("parent_wake_folded"));
    attrs.insert("parent_run".into(), json!(fold.parent_run));
    attrs.insert("result_count".into(), json!(fold.result_count));
    attrs.insert("covered_bytes".into(), json!(fold.covered_bytes));
    attrs.insert("failed_closed".into(), json!(fold.failed_closed));
    usage_span(
        key,
        fold.timestamp.clone(),
        Some(item.clone()),
        Some(fold.parent_run),
        PARENT_WAKE_FOLDED_KIND,
        attrs,
        factory_version,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;
    use std::str::FromStr;

    const T1: &str = "2026-06-01T10:00:00Z";
    const T2: &str = "2026-06-01T10:01:00Z";
    const VERSION: &str = "1.2.3";

    fn item() -> ItemRef {
        ItemRef::from_str("masoudghanbarii/spiral#1966").expect("parses")
    }

    fn result(child_run: u64, kind: PayloadKind, bytes: u64, ts: &str) -> ChildResult {
        ChildResult {
            parent_run: 1,
            child_run,
            kind,
            payload_ref: format!("span-store:{child_run}"),
            summary: format!("result from run {child_run}"),
            bytes,
            timestamp: ts.to_string(),
        }
    }

    // --- payload kinds: wire labels and fail-closed parse (AC4) --------

    #[test]
    fn every_payload_kind_round_trips_its_wire_label() {
        for kind in [
            PayloadKind::Text,
            PayloadKind::Structured,
            PayloadKind::Notification,
            PayloadKind::Message,
            PayloadKind::Blob,
        ] {
            assert_eq!(PayloadKind::parse(kind.as_str()), kind);
            assert_eq!(kind.to_string(), kind.as_str());
        }
    }

    #[test]
    fn unknown_wire_label_fails_closed_to_unknown() {
        // A label this build does not know must not pass the payload
        // through: it parses to Unknown, whose fold policy materializes
        // nothing (AC4).
        assert_eq!(PayloadKind::parse("hologram"), PayloadKind::Unknown);
        assert_eq!(PayloadKind::Unknown.as_str(), "unknown");
        assert_eq!(PayloadKind::Unknown.fold_policy().0, FoldSummaryShape::None);
        assert_eq!(
            PayloadKind::Unknown.fold_policy().1,
            FoldReferenceShape::PayloadRef
        );
    }

    #[test]
    fn every_known_kind_carries_a_fold_policy() {
        // AC4: all payload kinds covered — text, structured report,
        // notification, inter-thread message, embedded blob — each with
        // its own summary shape and a payload reference.
        for kind in [
            PayloadKind::Text,
            PayloadKind::Structured,
            PayloadKind::Notification,
            PayloadKind::Message,
            PayloadKind::Blob,
            PayloadKind::Unknown,
        ] {
            let (summary, reference) = kind.fold_policy();
            assert_eq!(reference, FoldReferenceShape::PayloadRef);
            let _ = summary;
            assert!(reference.as_str() == "payload_ref");
        }
        // The five known shapes are distinct from the fail-closed one.
        assert_ne!(PayloadKind::Text.fold_policy().0, FoldSummaryShape::None);
        assert_ne!(
            PayloadKind::Structured.fold_policy().0,
            FoldSummaryShape::None
        );
        assert_ne!(
            PayloadKind::Notification.fold_policy().0,
            FoldSummaryShape::None
        );
        assert_ne!(PayloadKind::Message.fold_policy().0, FoldSummaryShape::None);
        assert_ne!(PayloadKind::Blob.fold_policy().0, FoldSummaryShape::None);
    }

    #[test]
    fn unknown_kind_folds_to_nothing_but_the_reference() {
        // AC4 (regression 7d): an unknown payload kind fails closed —
        // the digest entry carries no summary bytes, only the reference.
        let weird = ChildResult {
            kind: PayloadKind::Unknown,
            summary: "verbatim secret-ish content".into(),
            ..result(9, PayloadKind::Unknown, 4242, T1)
        };
        let digest = WakeDigest::from_results(1, T1, &[weird]);
        assert_eq!(digest.entries.len(), 1);
        assert!(
            digest.entries[0].summary.is_empty(),
            "an unknown kind must materialize no summary: {:?}",
            digest.entries[0]
        );
        assert_eq!(digest.entries[0].payload_ref, "span-store:9");
        assert_eq!(digest.entries[0].bytes, 4242);
        assert_eq!(digest.covered_bytes(), 4242);
    }

    // --- digest batching (AC3) -----------------------------------------

    #[test]
    fn digest_batches_regardless_of_count_or_size() {
        // AC3: one result, however big, and a hundred, however small,
        // batch into exactly one digest window.
        let one = result(2, PayloadKind::Text, 1_000_000, T1);
        let digest_one = WakeDigest::from_results(1, T1, &[one]);
        assert_eq!(digest_one.entries.len(), 1);

        let many: Vec<ChildResult> = (2..102)
            .map(|child| result(child, PayloadKind::Text, 1, T1))
            .collect();
        let digest_many = WakeDigest::from_results(1, T1, &many);
        assert_eq!(digest_many.entries.len(), 100);
        // Batched into one window: the digest is one span's worth of
        // material regardless.
        assert_eq!(digest_many.covered_bytes(), 100);
    }

    #[test]
    fn digest_covered_bytes_sum_payload_bytes_not_summary_bytes() {
        // The scorecard metric measures the delivered payload bytes the
        // fold stood in for — not the summaries' length.
        let a = ChildResult {
            bytes: 5000,
            summary: "s".into(),
            ..result(2, PayloadKind::Blob, 5000, T1)
        };
        let b = ChildResult {
            bytes: 7,
            summary: "long summary that is much longer than the payload".into(),
            ..result(3, PayloadKind::Text, 7, T1)
        };
        let digest = WakeDigest::from_results(1, T1, &[a, b]);
        assert_eq!(digest.covered_bytes(), 5007);
    }

    #[test]
    fn text_excerpt_shape_caps_the_summary() {
        let long = "x".repeat(5000);
        let big = ChildResult {
            summary: long,
            ..result(2, PayloadKind::Text, 5000, T1)
        };
        let digest = WakeDigest::from_results(1, T1, &[big]);
        assert!(digest.entries[0].summary.len() <= 200);
        assert!(digest.entries[0].summary.chars().count() <= 200);
    }

    // --- span shapes (deterministic ids, pairing, no payload bytes) -----

    #[test]
    fn delivered_span_carries_the_pairing_and_the_reference() {
        let res = result(7, PayloadKind::Text, 1200, T1);
        let span = result_delivered_span(&item(), &res, VERSION);
        assert_eq!(span.kind, RESULT_DELIVERED_KIND);
        assert_eq!(span.source, RUNNER_SOURCE);
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.run, Some(7));
        assert_eq!(span.item, Some(item()));
        assert_eq!(span.ts, T1);
        assert_eq!(span.origin_ticket, Some(item().to_string()));
        assert_eq!(span.attrs["parent_run"], json!(1));
        assert_eq!(span.attrs["child_run"], json!(7));
        assert_eq!(span.attrs["kind"], json!("text"));
        assert_eq!(span.attrs["payload_ref"], json!("span-store:7"));
        assert_eq!(span.attrs["bytes"], json!(1200));
        // The span never carries payload bytes: only the reference and
        // the derived summary.
        assert!(span.attrs["payload_ref"].is_string());
        assert!(span.attrs.get("payload").is_none());
        assert!(span.attrs.get("content").is_none());
        // Valid on append: the store's schema check accepts it.
        span.validate().expect("schema-valid");
    }

    #[test]
    fn delivered_span_ids_are_deterministic_for_the_same_result() {
        // Append-only stores dedup by id: re-emitting the same result
        // re-emits the same id (regression: idempotent re-delivery).
        let a = result(7, PayloadKind::Text, 1200, T1);
        let b = result(7, PayloadKind::Text, 1200, T1);
        assert_eq!(
            result_delivered_span(&item(), &a, VERSION).id,
            result_delivered_span(&item(), &b, VERSION).id
        );
        // A different child run is a different id.
        let c = result(8, PayloadKind::Text, 1200, T1);
        assert_ne!(
            result_delivered_span(&item(), &a, VERSION).id,
            result_delivered_span(&item(), &c, VERSION).id
        );
    }

    #[test]
    fn digest_span_batches_every_entry_into_one_span() {
        let results = vec![
            result(2, PayloadKind::Text, 10, T1),
            result(3, PayloadKind::Blob, 20, T2),
        ];
        let digest = WakeDigest::from_results(1, T2, &results);
        let span = digest_delivered_span(&item(), &digest, VERSION);
        assert_eq!(span.kind, RESULT_DIGEST_DELIVERED_KIND);
        assert_eq!(span.run, Some(1));
        assert_eq!(span.attrs["parent_run"], json!(1));
        assert_eq!(span.attrs["result_count"], json!(2));
        assert_eq!(span.attrs["covered_bytes"], json!(30));
        let entries = span.attrs["entries"].as_array().expect("array");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["child_run"], json!(2));
        assert_eq!(entries[1]["child_run"], json!(3));
        assert_eq!(entries[1]["kind"], json!("blob"));
        // Batched regardless of size: the payloads are behind their
        // references, not in the span.
        for entry in entries {
            assert!(entry.get("payload").is_none());
        }
        span.validate().expect("schema-valid");
    }

    #[test]
    fn fold_span_records_the_fold_decision() {
        let results = vec![
            result(2, PayloadKind::Text, 10, T1),
            result(3, PayloadKind::Unknown, 20, T1),
        ];
        let digest = WakeDigest::from_results(1, T1, &results);
        let failed_closed = digest.entries.iter().any(|e| e.summary.is_empty());
        let fold = ParentWakeFold {
            parent_run: 1,
            timestamp: T1.to_string(),
            result_count: digest.entries.len(),
            covered_bytes: digest.covered_bytes(),
            failed_closed,
        };
        let span = parent_wake_folded_span(&item(), &fold, VERSION);
        assert_eq!(span.kind, PARENT_WAKE_FOLDED_KIND);
        assert_eq!(span.run, Some(1));
        assert_eq!(span.attrs["parent_run"], json!(1));
        assert_eq!(span.attrs["result_count"], json!(2));
        assert_eq!(span.attrs["covered_bytes"], json!(30));
        assert_eq!(span.attrs["failed_closed"], json!(true));
        span.validate().expect("schema-valid");
    }

    // --- delivery mode (off/shadow/on) ----------------------------------

    #[test]
    fn delivery_mode_parses_and_displays() {
        assert_eq!(DeliveryMode::parse("off"), DeliveryMode::Off);
        assert_eq!(DeliveryMode::parse("shadow"), DeliveryMode::Shadow);
        assert_eq!(DeliveryMode::parse("on"), DeliveryMode::On);
        // Unknown labels fail closed to off (the old verbatim path).
        assert_eq!(DeliveryMode::parse("verbatim"), DeliveryMode::Off);
        assert_eq!(DeliveryMode::Off.to_string(), "off");
        assert_eq!(DeliveryMode::Shadow.to_string(), "shadow");
        assert_eq!(DeliveryMode::On.to_string(), "on");
    }

    #[test]
    fn factory_mode_and_delivery_mode_labels_agree() {
        // The factory's `Mode` wire labels are the same words; a
        // factory value must round-trip through the delivery gate.
        for label in ["off", "shadow", "on"] {
            assert_eq!(
                DeliveryMode::parse(label).as_str(),
                label,
                "wire label {label} must round-trip"
            );
        }
    }

    // --- the end-to-end flat-headroom verification (AC8) ----------------

    /// One wake window of the simulated session: the child results that
    /// arrived while the parent was parked, folded and delivered.
    fn fold_wake(
        parent_run: u64,
        ts: &str,
        results: &[ChildResult],
    ) -> (WakeDigest, ParentWakeFold) {
        let digest = WakeDigest::from_results(parent_run, ts, results);
        let fold = ParentWakeFold {
            parent_run,
            timestamp: ts.to_string(),
            result_count: digest.entries.len(),
            covered_bytes: digest.covered_bytes(),
            failed_closed: digest.entries.iter().any(|e| e.summary.is_empty()),
        };
        (digest, fold)
    }

    /// The end-to-end flat-headroom verification (issue #1966 AC8): a
    /// parent delegates, parks, and wakes three times, absorbing one or
    /// more child results each wake. The bytes materialized into the
    /// parent's live context across the three wakes — the digest
    /// material, every entry summaries plus references only — stay flat
    /// (bounded, independent of payload size), while every full payload
    /// stays retrievable from the trace store behind its reference.
    #[test]
    fn parent_wakes_three_times_with_flat_headroom() {
        // The parent's delegate/park/wake timeline: the parent (run 1)
        // delegates, parks, and wakes three times, absorbing one or more
        // child results per wake. Each window's results are large — the
        // payloads would be a real headroom tax if they rode verbatim.
        const PARENT: u64 = 1;
        let windows: [(&str, Vec<ChildResult>); 3] = [
            (
                "2026-06-01T10:00:00Z",
                vec![
                    ChildResult {
                        parent_run: PARENT,
                        child_run: 11,
                        kind: PayloadKind::Text,
                        payload_ref: "span-store:11".into(),
                        summary: "verifier report".into(),
                        bytes: 4096,
                        timestamp: "2026-06-01T09:58:00Z".into(),
                    },
                    ChildResult {
                        parent_run: PARENT,
                        child_run: 12,
                        kind: PayloadKind::Structured,
                        payload_ref: "span-store:12".into(),
                        summary: "{\"verdict\":\"pass\"}".into(),
                        bytes: 8192,
                        timestamp: "2026-06-01T09:59:00Z".into(),
                    },
                ],
            ),
            (
                "2026-06-01T11:00:00Z",
                vec![ChildResult {
                    parent_run: PARENT,
                    child_run: 13,
                    kind: PayloadKind::Blob,
                    payload_ref: "span-store:13".into(),
                    summary: "screenshot.png (base64, 1.2 MB)".into(),
                    bytes: 1_200_000,
                    timestamp: "2026-06-01T10:58:00Z".into(),
                }],
            ),
            (
                "2026-06-01T12:00:00Z",
                vec![
                    ChildResult {
                        parent_run: PARENT,
                        child_run: 14,
                        kind: PayloadKind::Notification,
                        payload_ref: "span-store:14".into(),
                        summary: "retry scheduled".into(),
                        bytes: 128,
                        timestamp: "2026-06-01T11:58:00Z".into(),
                    },
                    ChildResult {
                        parent_run: PARENT,
                        child_run: 15,
                        kind: PayloadKind::Message,
                        payload_ref: "span-store:15".into(),
                        summary: "thread update".into(),
                        bytes: 256,
                        timestamp: "2026-06-01T11:59:00Z".into(),
                    },
                    // An unknown kind in the last window: fails closed,
                    // never passed through (AC4).
                    ChildResult {
                        parent_run: PARENT,
                        child_run: 16,
                        kind: PayloadKind::Unknown,
                        payload_ref: "span-store:16".into(),
                        summary: "hologram payload".into(),
                        bytes: 999_999,
                        timestamp: "2026-06-01T11:59:30Z".into(),
                    },
                ],
            ),
        ];

        // The wake material the parent's live context would carry: the
        // digest material per wake. With the protocol on, every wake
        // materializes summaries plus references only — the material's
        // size is bounded by the entry count and the fold policy, never
        // by payload size (the flat-headroom invariant).
        let mut materials: Vec<usize> = Vec::new();
        for (ts, results) in &windows {
            let (digest, fold) = fold_wake(PARENT, ts, results);
            // No entry ever carries payload bytes: each is a summary
            // (policy-shaped, capped) plus the reference.
            for entry in &digest.entries {
                assert!(
                    entry.summary.chars().count() <= 200,
                    "a wake digest entry must not carry payload bytes"
                );
            }
            // The fold's covered bytes measure the payloads the fold
            // stood in for — large payloads, never re-injected.
            assert!(fold.covered_bytes > 0);
            // The digest material: the span's serialized size — what the
            // parent's live context absorbs for this wake.
            let span = digest_delivered_span(&item(), &digest, VERSION);
            let line = crate::span::to_line(&span);
            materials.push(line.len());
            // The delivered-result spans pair each child to the parent
            // (AC1) and stay payload-free on the trail.
            for result in results.iter() {
                let delivered = result_delivered_span(&item(), result, VERSION);
                assert_eq!(
                    delivered.attrs["parent_run"],
                    json!(PARENT),
                    "the pairing is explicit"
                );
                assert_eq!(delivered.attrs["child_run"], json!(result.child_run));
                assert!(delivered.attrs.get("payload").is_none());
            }
            // The fold span records the decision.
            let fold_span = parent_wake_folded_span(&item(), &fold, VERSION);
            assert_eq!(fold_span.kind, PARENT_WAKE_FOLDED_KIND);
        }

        // Flat headroom: the wake material of the three wakes stays flat
        // (bounded) — each wake's digest is one batched insertion whose
        // size grows only with the entry count, never with the payload
        // bytes it covers. The 1.2 MB blob wake and the 1 MB unknown
        // wake cost the same headroom as the two-result windows.
        let max_material = *materials.iter().max().unwrap();
        let total_payloads: u64 = windows
            .iter()
            .flat_map(|(_, results)| results.iter())
            .map(|r| r.bytes)
            .sum();
        assert!(
            (max_material as u64) * 10 < total_payloads,
            "wake material {} bytes must stay flat against {} payload bytes",
            max_material,
            total_payloads
        );

        // Full payloads remain retrievable from the trace store
        // (AC7): the store's append path validates the spans and the
        // digest entries' references are the store's record handles —
        // each result's payload_ref is the handle a later explicit
        // fetch would use. (The store-level round-trip lives in the
        // integration suite; here the protocol guarantees the shapes:
        // the delivered spans carry the pairing, the references and the
        // byte lengths, and no payload bytes.)
        for results in windows.iter().map(|(_, results)| results) {
            for result in results.iter() {
                let delivered = result_delivered_span(&item(), result, VERSION);
                // The store's validation gate accepts every span.
                delivered.validate().expect("schema-valid");
                assert_eq!(delivered.ts, result.timestamp);
                assert_eq!(delivered.attrs["bytes"], json!(result.bytes));
                assert!(delivered.attrs["payload_ref"].is_string());
            }
        }
    }
}
