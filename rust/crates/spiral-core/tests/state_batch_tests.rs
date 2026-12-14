//! Acceptance tests for the batch fold (issue #179): many items' spans
//! folded in one pass, with exact parity to per-item [`fold`].

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_batch, ItemState};
use std::collections::BTreeMap;

fn attrs(entry: &str) -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({ "entry": entry })
        .as_object()
        .unwrap()
        .clone()
}

fn span(ts: &str, item: &str, kind: &str, entry: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}-{kind}-{entry}")),
        ts.into(),
        item.parse().ok(),
        Some(3),
        Stage::Build,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs(entry),
    )
}

fn item(n: u64) -> ItemRef {
    ItemRef {
        owner: "owner".into(),
        repo: "repo".into(),
        issue: n,
    }
}

#[test]
fn the_batch_folds_exactly_what_one_fold_would_per_item() {
    let mut spans_by_item = BTreeMap::new();
    spans_by_item.insert(
        item(1),
        vec![
            span("2026-12-14T09:00:00Z", "owner/repo#1", "queued", "one"),
            span("2026-12-14T09:01:00Z", "owner/repo#1", "run_started", "one"),
        ],
    );
    spans_by_item.insert(
        item(2),
        vec![span(
            "2026-12-14T09:02:00Z",
            "owner/repo#2",
            "pr_merged",
            "one",
        )],
    );
    spans_by_item.insert(item(3), Vec::new()); // a never-spanned item

    let batch = fold_batch(
        spans_by_item
            .iter()
            .map(|(it, spans)| (it.clone(), spans.as_slice())),
    );

    let expected: Vec<(ItemRef, _)> = spans_by_item
        .iter()
        .map(|(it, spans)| (it.clone(), fold(spans)))
        .collect();
    assert_eq!(batch, expected);
    assert_eq!(batch[0].1.state, Some(ItemState::Building));
    assert_eq!(batch[1].1.state, Some(ItemState::Merged));
    assert_eq!(batch[2].1, fold(&[]));
}

#[test]
fn the_batch_keeps_the_input_order_and_an_empty_input_is_an_empty_batch() {
    let spans_by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    let empty = fold_batch(
        spans_by_item
            .iter()
            .map(|(it, spans)| (it.clone(), spans.as_slice())),
    );
    assert!(empty.is_empty(), "empty in, empty out");

    let mut spans_by_item = BTreeMap::new();
    spans_by_item.insert(
        item(9),
        vec![span(
            "2026-12-14T09:00:00Z",
            "owner/repo#9",
            "queued",
            "one",
        )],
    );
    spans_by_item.insert(
        item(1),
        vec![span(
            "2026-12-14T09:01:00Z",
            "owner/repo#1",
            "queued",
            "one",
        )],
    );
    let batch = fold_batch(
        spans_by_item
            .iter()
            .map(|(it, spans)| (it.clone(), spans.as_slice())),
    );
    // The map's own (sorted) order, never a shuffled one.
    assert_eq!(
        batch.into_iter().map(|(it, _)| it).collect::<Vec<_>>(),
        vec![item(1), item(9)]
    );
}
