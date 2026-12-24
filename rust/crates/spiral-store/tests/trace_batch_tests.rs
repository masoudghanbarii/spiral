//! Acceptance tests for the batch query layer (issue #179): the all-items
//! bulk fetch and the chunked explicit-identifier fetch — constant store
//! operation counts, complete results, per-item parity with `read_item`,
//! and the never-fail read semantics on absent items.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::{AppendStatus, TraceStore};
use spiral_store::trace_batch::DEFAULT_CHUNK;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// A temporary store home, unique per construction (process id + counter),
/// removed on drop — the trace_tests pattern.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> TempHome {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let uid = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "spiral-trace-batch-test-{}-{uid}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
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

fn span(ts: &str, item: Option<&str>, entry: &str) -> Span {
    let source = "daemon";
    let raw = format!("{ts}-{}", item.unwrap_or("_fleet"));
    Span::new(
        span_id(source, &raw),
        ts.into(),
        item.map(|i| i.parse().unwrap()),
        Some(11),
        Stage::Build,
        "run_started",
        source,
        "3fa9c1e2b7d0",
        serde_json::json!({ "entry": entry })
            .as_object()
            .unwrap()
            .clone(),
    )
}

fn item(n: u64) -> ItemRef {
    ItemRef {
        owner: "owner".into(),
        repo: "repo".into(),
        issue: n,
    }
}

/// Append `spans_per_file` spans to each of `count` items (issues 1..=count,
/// the store's canonical order by issue) and return the store.
fn seeded(count: u64, spans_per_file: usize) -> (TempHome, TraceStore) {
    let home = TempHome::new();
    let store = home.store();
    for n in 1..=count {
        for s in 0..spans_per_file {
            let ts = format!("2026-12-10T21:{:02}:{:02}Z", s % 60, n % 60);
            assert_eq!(
                AppendStatus::Appended,
                store
                    .append(&span(&ts, Some(&format!("owner/repo#{n}")), "x"))
                    .unwrap()
            );
        }
    }
    (home, store)
}

#[test]
fn read_all_items_is_one_store_op_for_the_whole_fleet() {
    let (_home, store) = seeded(100, 3);
    let batch = store.read_all_items().expect("listable store");
    // The regression seam: one bulk query replaced list_items + 100 reads.
    assert_eq!(batch.stats.store_ops, 1);
    assert_eq!(batch.stats.files_read, 100);
    assert_eq!(batch.traces.len(), 100);
    // Every item complete, nothing dropped.
    for n in 1..=100u64 {
        let trace = batch
            .traces
            .get(&item(n))
            .unwrap_or_else(|| panic!("item {n} missing"));
        assert_eq!(trace.spans.len(), 3);
        assert_eq!(trace.parse_errors, 0);
    }
    // The keys come out in the reader's canonical order (owner, repo, issue).
    let first = batch.traces.keys().next().unwrap();
    assert_eq!(first, &item(1));
}

#[test]
fn six_hundred_items_chunk_without_drops() {
    let (_home, store) = seeded(600, 1);
    let items: Vec<ItemRef> = (1..=600).map(item).collect();
    let batch = store.read_items(&items);
    // 600 identifiers at the default chunk boundary of 200 = exactly 3
    // chunk fetches, all merged transparently into one map.
    assert_eq!(DEFAULT_CHUNK, 200);
    assert_eq!(batch.stats.store_ops, 3);
    assert_eq!(batch.traces.len(), 600, "no item dropped by the chunking");
    for n in 1..=600u64 {
        assert_eq!(batch.traces[&item(n)].spans.len(), 1);
    }
    // The order is the map's canonical one, stable across runs.
    let keys: Vec<u64> = batch.traces.keys().map(|i| i.issue).collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted);
}

#[test]
fn read_items_parity_with_read_item_on_duplicates_and_absent() {
    let (_home, store) = seeded(4, 2); // issues 1..=4, two spans each
    let absent = item(99);
    // A repeated identifier is one fetch, not one per mention.
    let wanted = vec![item(2), absent.clone(), item(2), item(1)];
    let batch = store.read_items(&wanted);
    assert_eq!(batch.stats.store_ops, 1, "three unique items, one chunk");
    assert_eq!(batch.traces.len(), 3, "the duplicate never doubled");

    // Per-identifier parity: the batch result equals the single-item read.
    for want in [item(2), absent.clone(), item(1)] {
        let single = store.read_item(&want);
        let batched = &batch.traces[&want];
        assert_eq!(batched.spans, single.spans, "parity for {want}: spans");
        assert_eq!(
            batched.parse_errors, single.parse_errors,
            "parity for {want}: parse errors"
        );
    }
    // The absent item reads empty — never a failure.
    assert!(batch.traces[&absent].spans.is_empty());
}

#[test]
fn empty_input_issues_zero_queries() {
    let (_home, store) = seeded(3, 1);
    let batch = store.read_items(&[]);
    assert!(batch.traces.is_empty());
    assert_eq!(batch.stats.store_ops, 0, "no query for an empty set");
    assert_eq!(batch.stats.files_read, 0);
}

#[test]
fn parse_errors_ride_along_and_are_summed() {
    let (home, store) = seeded(3, 2);
    // Two malformed lines over two items; the tolerant reader counts them.
    let p1 = home.path.join("traces/owner__repo/1.jsonl");
    let p2 = home.path.join("traces/owner__repo/2.jsonl");
    {
        use std::io::Write;
        let mut f1 = fs::OpenOptions::new().append(true).open(&p1).unwrap();
        writeln!(f1, "{{\"ts\": broken").unwrap();
        let mut f2 = fs::OpenOptions::new().append(true).open(&p2).unwrap();
        writeln!(f2, "not json at all").unwrap();
    }
    let batch = store.read_all_items().expect("listable");
    // Parity with the per-item sums: the same count the old loop reported.
    let single_sum: usize = (1..=3)
        .map(item)
        .map(|i| store.read_item(&i).parse_errors)
        .sum();
    assert_eq!(batch.parse_errors(), single_sum);
    assert_eq!(batch.parse_errors(), 2);
    // And the consumed form carries the sum for the payloads.
    let (_, parse_errors) = batch.into_spans();
    assert_eq!(parse_errors, 2);
}

#[test]
fn read_named_on_a_missing_repository_reads_empty_not_fail() {
    let (_home, store) = seeded(2, 1);
    let ghost = ItemRef {
        owner: "ghost".into(),
        repo: "nowhere".into(),
        issue: 7,
    };
    let batch = store.read_items(&[ghost.clone(), item(1)]);
    assert!(batch.traces[&ghost].spans.is_empty());
    assert_eq!(batch.traces[&item(1)].spans.len(), 1);
    assert_eq!(batch.stats.store_ops, 1);
}

#[test]
fn read_all_items_preserves_reader_ordering_within_a_file() {
    let home = TempHome::new();
    let store = home.store();
    // Out-of-order timestamps in one file come back ts-then-id sorted,
    // the reader's canonical order (parity with read_item).
    let the_item = item(9);
    let late = span("2026-12-10T22:00:00Z", Some("owner/repo#9"), "late");
    let early = span("2026-12-10T21:00:00Z", Some("owner/repo#9"), "early");
    store.append(&late).unwrap();
    store.append(&early).unwrap();
    let batch = store.read_all_items().unwrap();
    let batched: Vec<String> = batch.traces[&the_item]
        .spans
        .iter()
        .map(|s| s.ts.clone())
        .collect();
    assert_eq!(
        batched,
        vec!["2026-12-10T21:00:00Z", "2026-12-10T22:00:00Z"]
    );
    let single: Vec<String> = store
        .read_item(&the_item)
        .spans
        .iter()
        .map(|s| s.ts.clone())
        .collect();
    assert_eq!(batched, single);
}

/// The fleet day directory holds item-less spans and must not be mistaken
/// for a repository in the all-items pass (`_fleet` is skipped by name).
#[test]
fn read_all_items_skips_the_fleet_directory() {
    let home = TempHome::new();
    let store = home.store();
    store
        .append(&span("2026-12-10T21:00:00Z", None, "fleet"))
        .unwrap();
    store
        .append(&span("2026-12-10T21:01:00Z", Some("owner/repo#3"), "item"))
        .unwrap();
    let batch = store.read_all_items().unwrap();
    assert_eq!(batch.traces.len(), 1, "only the item, never the fleet");
    assert!(batch.traces.contains_key(&item(3)));
    assert_eq!(batch.stats.files_read, 1);
}

/// A map-shaped sanity check that the consumed form groups by item — the
/// shape every rewire reads.
#[test]
fn into_spans_groups_spans_by_item() {
    let (_home, store) = seeded(2, 2);
    let (spans_by_item, parse_errors) = store.read_all_items().unwrap().into_spans();
    assert_eq!(parse_errors, 0);
    let map: BTreeMap<ItemRef, usize> = spans_by_item
        .iter()
        .map(|(item, spans)| (item.clone(), spans.len()))
        .collect();
    assert_eq!(map[&item(1)], 2);
    assert_eq!(map[&item(2)], 2);
}

/// Operational benchmark evidence (issue #179, non-deterministic —
/// asserted is only the query count): a 100-item listing's wall time,
/// the per-item loop against the bulk fetch on the same store, both
/// warmed once before timing. CI records the printed factor; the
/// invariant stays the store_ops seam.
#[test]
fn benchmark_hundred_item_listing_wall_time_prints_the_factor() {
    let (_home, store) = seeded(100, 20);
    // Warm both paths once (page cache, allocator, resolver) so the
    // comparison is the pattern, not the cold start.
    let warm_old: usize = store
        .list_items()
        .unwrap()
        .iter()
        .map(|item| store.read_item(item).spans.len())
        .sum();
    let warm_new: usize = store
        .read_all_items()
        .unwrap()
        .traces
        .values()
        .map(|trace| trace.spans.len())
        .sum();
    assert_eq!(warm_old, warm_new);
    // The old pattern: the listing walk + one read per item.
    let start = std::time::Instant::now();
    let mut old_spans = 0usize;
    for item in store.list_items().unwrap() {
        old_spans += store.read_item(&item).spans.len();
    }
    let old_elapsed = start.elapsed();
    // The new pattern: one bulk fetch.
    let start = std::time::Instant::now();
    let batch = store.read_all_items().unwrap();
    let new_elapsed = start.elapsed();
    let new_spans: usize = batch.traces.values().map(|t| t.spans.len()).sum();
    assert_eq!(old_spans, new_spans, "identical data, only cheaper");
    assert_eq!(batch.stats.store_ops, 1);
    let factor = old_elapsed.as_secs_f64().max(1e-9) / new_elapsed.as_secs_f64().max(1e-9);
    println!(
        "issue #179 benchmark: 100-item listing per-item {:>8.2?} vs bulk {:>8.2?} — {:>5.1}x",
        old_elapsed, new_elapsed, factor
    );
}
