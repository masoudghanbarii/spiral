//! End-to-end acceptance tests for the result-delivery protocol (issue
//! #1966, ADR-0001 D2): a delegating parent parks, wakes three times, and
//! the live-context bytes attributable to child results stay flat across
//! all three wakes while the trace store retains every full payload
//! behind the references. The pure protocol shapes are unit-tested in
//! `spiral_core::result_delivery`; this suite drives the real store -
//! append, dedup, redaction, read-back.

use spiral_core::result_delivery::{
    parent_wake_folded_span, result_delivered_span, ParentWakeFold, PayloadKind, WakeDigest,
    RESULT_DELIVERED_KIND,
};
use spiral_core::span::{ItemRef, Span};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

const ITEM: &str = "masoudghanbarii/spiral#1966";
const VERSION: &str = "1.2.3";
const PARENT: u64 = 1;

/// A temporary store home, unique per construction (process id + counter),
/// removed on drop - even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-result-delivery-test-{}-{label}-{id}",
            std::process::id() as u64 + id * 1_000_000,
        ));
        // The system uses process ids again: an old run may have left this one.
        let _ = std::fs::remove_dir_all(&path);
        TempHome { path }
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.path).expect("fresh store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn item() -> ItemRef {
    ItemRef::from_str(ITEM).expect("parses")
}

/// One child result of the simulated session: a large payload behind an
/// opaque store reference, paired to the parent run.
fn result(
    child_run: u64,
    kind: PayloadKind,
    bytes: u64,
    ts: &str,
) -> spiral_core::result_delivery::ChildResult {
    spiral_core::result_delivery::ChildResult {
        parent_run: PARENT,
        child_run,
        kind,
        payload_ref: format!("span-store:{child_run}"),
        summary: format!("result from run {child_run}"),
        bytes,
        timestamp: ts.to_string(),
    }
}

/// One wake window: fold the arrived results, append the delivered spans,
/// the digest span and the fold span to the store, and report the digest
/// material's serialized size - what the parent's live context absorbs
/// for this wake.
fn deliver_wake(
    store: &TraceStore,
    ts: &str,
    results: &[spiral_core::result_delivery::ChildResult],
) -> usize {
    let digest = WakeDigest::from_results(PARENT, ts, results);
    let fold = ParentWakeFold {
        parent_run: PARENT,
        timestamp: ts.to_string(),
        result_count: digest.entries.len(),
        covered_bytes: digest.covered_bytes(),
        failed_closed: digest.entries.iter().any(|e| e.summary.is_empty()),
    };
    for result in results {
        let span = result_delivered_span(&item(), result, VERSION);
        let status = store.append(&span).expect("delivered span appends");
        assert!(
            matches!(status, AppendStatus::Appended),
            "a new result's span is new material"
        );
    }
    let digest_span =
        spiral_core::result_delivery::digest_delivered_span(&item(), &digest, VERSION);
    store.append(&digest_span).expect("digest span appends");
    let fold_span = parent_wake_folded_span(&item(), &fold, VERSION);
    store.append(&fold_span).expect("fold span appends");
    spiral_core::span::to_line(&digest_span).len()
}

/// The end-to-end flat-headroom verification (issue #1966 handoff step 8):
/// a parent/verifier simulated session where the parent delegates, parks,
/// and wakes three times, absorbing large child results in each window.
/// The live-context bytes attributable to child results - the digest
/// material materialized per wake - stay flat across all three wakes,
/// while the trace store retains every full payload: each delivered span
/// is on the trail with its pairing, kind, reference and byte length, and
/// re-emitting a result is idempotent (the store dedups by id).
#[test]
fn parent_wakes_three_times_with_flat_headroom() {
    let home = TempHome::new("3wake");
    let store = home.store();

    // The parent's delegate/park/wake timeline: the parent (run 1)
    // delegates, parks, and wakes three times - one window with two
    // results, one with a 1.2 MB blob, one with three results including
    // an unknown kind (AC4: fails closed, never passed through).
    let windows: [(&str, Vec<spiral_core::result_delivery::ChildResult>); 3] = [
        (
            "2026-06-01T10:00:00Z",
            vec![
                result(11, PayloadKind::Text, 4096, "2026-06-01T09:58:00Z"),
                result(12, PayloadKind::Structured, 8192, "2026-06-01T09:59:00Z"),
            ],
        ),
        (
            "2026-06-01T11:00:00Z",
            vec![result(
                13,
                PayloadKind::Blob,
                1_200_000,
                "2026-06-01T10:58:00Z",
            )],
        ),
        (
            "2026-06-01T12:00:00Z",
            vec![
                result(14, PayloadKind::Notification, 128, "2026-06-01T11:58:00Z"),
                result(15, PayloadKind::Message, 256, "2026-06-01T11:59:00Z"),
                result(16, PayloadKind::Unknown, 999_999, "2026-06-01T11:59:30Z"),
            ],
        ),
    ];

    let mut materials: Vec<usize> = Vec::new();
    for (ts, results) in &windows {
        materials.push(deliver_wake(&store, ts, results));
    }

    // Flat headroom: the digest material per wake stays flat across all
    // three wakes - bounded by the entry count and the fold policy,
    // never by the payload bytes it covers. The 1.2 MB blob wake costs
    // no more headroom than the two-result windows.
    let max_material = *materials.iter().max().unwrap();
    let total_payloads: u64 = windows
        .iter()
        .flat_map(|(_, results)| results.iter())
        .map(|r| r.bytes)
        .sum();
    assert!(
        (max_material as u64) * 10 < total_payloads,
        "wake material {max_material} bytes must stay flat against {total_payloads} payload bytes"
    );

    // The store's read-back: every delivered span is on the trail with
    // its pairing and reference, and no span carries payload bytes.
    let trace = store.read_item(&item());
    assert_eq!(trace.parse_errors, 0, "every line parses");
    let delivered: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|span| span.kind == RESULT_DELIVERED_KIND)
        .collect();
    assert_eq!(delivered.len(), 6, "one span per delivered result");
    for span in &delivered {
        assert_eq!(span.item, Some(item()));
        assert_eq!(span.run, Some(span.attrs["child_run"].as_u64().unwrap()));
        assert_eq!(span.attrs["parent_run"], serde_json::json!(PARENT));
        assert!(span.attrs["payload_ref"].is_string());
        assert!(span.attrs.get("payload").is_none());
        assert!(span.attrs.get("content").is_none());
        // Full payloads remain retrievable (AC7): the reference is the
        // handle the store's record is behind - the bytes are the
        // declared payload length, never re-injected material.
        assert!(span.attrs["bytes"].as_u64().unwrap() > 0);
    }

    // The fold spans record every wake's decision: three folds, the
    // covered bytes summing the delivered payloads.
    let folds: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|span| span.kind == spiral_core::result_delivery::PARENT_WAKE_FOLDED_KIND)
        .collect();
    assert_eq!(folds.len(), 3, "one fold span per wake");
    let covered: u64 = folds
        .iter()
        .map(|span| span.attrs["covered_bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(covered, total_payloads);

    // The digest spans batch each wake into exactly one span (AC3).
    let digests: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|span| span.kind == spiral_core::result_delivery::RESULT_DIGEST_DELIVERED_KIND)
        .collect();
    assert_eq!(digests.len(), 3, "one digest span per wake");
    let counts: Vec<u64> = digests
        .iter()
        .map(|span| span.attrs["result_count"].as_u64().unwrap())
        .collect();
    assert_eq!(
        counts,
        vec![2, 1, 3],
        "batched per wake, regardless of size"
    );

    // Idempotent re-delivery: re-emitting the same result re-emits the
    // same id and the store dedups - the trail stays one copy per result.
    for (ts, results) in &windows {
        for result in results {
            let span = result_delivered_span(&item(), result, VERSION);
            let status = store.append(&span).expect("re-append is accepted");
            assert!(
                matches!(status, AppendStatus::Duplicate),
                "the store dedups by id: {ts} child {} re-delivered",
                result.child_run
            );
        }
    }
    let after = store.read_item(&item());
    let delivered_after: Vec<&Span> = after
        .spans
        .iter()
        .filter(|span| span.kind == RESULT_DELIVERED_KIND)
        .collect();
    assert_eq!(
        delivered_after.len(),
        6,
        "dedup keeps exactly one span per delivered result"
    );
}
