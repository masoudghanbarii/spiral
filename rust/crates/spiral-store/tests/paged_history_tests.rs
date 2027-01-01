//! Acceptance and pitfall regression tests for oversized-response
//! pagination recovery on trace-history backfills (issue #1590).

use serde_json::{json, Map};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::fold;
use spiral_store::paged_history::{
    backfill_history, BackfillErrorKind, BackfillMetrics, HistoryPage, HistoryPageSource,
    KeysetPageSource, PageBudget, PageFetchError, PageRequest, SizeLimitError, IDEMPOTENCY_FILE,
};
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-paged-history-test-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        Self { path }
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.path).expect("store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn item() -> ItemRef {
    ItemRef {
        owner: "acme".into(),
        repo: "spiral".into(),
        issue: 1590,
    }
}

const FACTORY: &str = "0123456789ab";

fn make_span(seq: u64, kind: &str) -> Span {
    let h = seq / 3600;
    let m = (seq % 3600) / 60;
    let s = seq % 60;
    let ts = format!("2027-01-01T{h:02}:{m:02}:{s:02}Z");
    Span::new(
        span_id("paged-history-test", &format!("{seq}:{kind}")),
        ts,
        Some(item()),
        Some(1),
        Stage::Build,
        kind,
        "daemon",
        FACTORY,
        Map::new(),
    )
}

/// Realistic lifecycle kinds so the fold moves through real states.
fn lifecycle_kind(seq: u64) -> &'static str {
    match seq % 8 {
        0 => "queued",
        1 => "run_started",
        2 => "pr_opened",
        3 => "ci_finished",
        4 => "pr_merged",
        5 => "release_published",
        6 => "deploy_finished",
        _ => "run_finished",
    }
}

fn batch(n: u64) -> Vec<Span> {
    (0..n).map(|i| make_span(i, lifecycle_kind(i))).collect()
}

fn sorted_ids(spans: &[Span]) -> Vec<String> {
    let mut v: Vec<&Span> = spans.iter().collect();
    v.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    v.into_iter().map(|s| s.id.clone()).collect()
}

fn store_item_ids(store: &TraceStore) -> Vec<String> {
    store
        .read_item(&item())
        .spans
        .iter()
        .map(|s| s.id.clone())
        .collect()
}

fn fold_bytes(store: &TraceStore) -> Vec<u8> {
    let trace = store.read_item(&item());
    serde_json::to_vec(&fold(&trace.spans)).expect("fold serialises")
}

fn direct_ingest(home: &TempHome, spans: &[Span]) -> TraceStore {
    let store = home.store();
    for span in spans {
        store.append(span).expect("append succeeds");
    }
    store
}

// Handoff #3 / Pitfall #1 / Pitfall #4 / Acceptance #1, #2:
// A batch with one monster span splits in bounded steps, rejects ONLY the
// monster span with an explicit record, and ingests the rest of the batch.
#[test]
fn oversized_single_span_is_rejected_and_rest_of_batch_committed() {
    let mut spans = batch(40);
    let mut monster = make_span(5000, "run_started");
    let mut attrs = Map::new();
    attrs.insert("payload".into(), json!("x".repeat(12_000)));
    monster.attrs = attrs;
    let monster_id = monster.id.clone();
    // Put the monster in the middle of the batch (position 5 by timestamp
    // order: give it a ts between seq 5 and seq 6, and an ordered id).
    monster.ts = "2027-01-01T00:00:05.500Z".to_string();
    spans.push(monster);
    spans.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    // With .5s fractional ts, ts_key puts it right after seq 5 — confirm.
    let normal_spans: Vec<Span> = spans
        .iter()
        .filter(|s| s.id != monster_id)
        .cloned()
        .collect();
    assert_eq!(normal_spans.len(), 40);
    let monster_pos = sorted_ids(&spans)
        .iter()
        .position(|id| id == &monster_id)
        .unwrap();
    assert!(
        monster_pos > 0 && monster_pos < 40,
        "monster is inside the batch"
    );

    let source = KeysetPageSource::new(spans.clone(), 1_200);
    let budget = PageBudget {
        max_page_items: 16,
        max_page_bytes: 1_200,
        max_split_depth: 10,
        ..PageBudget::default()
    };
    let calls = RefCell::new(0usize);
    let counting = |req: &PageRequest| {
        *calls.borrow_mut() += 1;
        source.fetch_page(req)
    };

    let home = TempHome::new("monster-reject");
    let store = home.store();
    let report = backfill_history(&store, &counting, &budget, None).expect("backfill recovers");

    assert!(report.finished);
    assert_eq!(report.metrics.rejected_items, 1);
    assert_eq!(report.metrics.skipped_items, 1);
    assert_eq!(report.metrics.appended_spans, 40);
    assert_eq!(report.metrics.duplicate_spans, 0);
    assert!(report.metrics.oversized_retries > 0);
    assert!(report.metrics.max_split_depth >= 3, "split to single item");
    assert_eq!(report.rejected.len(), 1);
    assert_eq!(
        report.rejected[0].span_id.as_deref(),
        Some(monster_id.as_str())
    );
    assert!(report.errors.iter().any(|e| {
        e.kind == "oversized_item_rejected" && e.span_id.as_deref() == Some(monster_id.as_str())
    }));

    // Bounded steps: far fewer requests than an unbounded loop, and each
    // normal span appears exactly once in the store.
    assert!(
        *calls.borrow() < 120,
        "bounded fetch steps: {}",
        *calls.borrow()
    );
    assert_eq!(store_item_ids(&store), sorted_ids(&normal_spans));

    // Fold matches single-shot ingestion of the non-oversized spans.
    let single_home = TempHome::new("monster-single");
    let single_store = direct_ingest(&single_home, &normal_spans);
    assert_eq!(fold_bytes(&store), fold_bytes(&single_store));
    assert!(fold(&store.read_item(&item()).spans).state.is_some());
}

// Server does not enforce a byte limit itself, but our local byte budget
// must still isolate and reject the single oversized span — never dropping
// the rest of the page silently.
#[test]
fn oversized_item_without_server_error_is_caught_by_local_byte_budget() {
    let mut spans = batch(20);
    let mut monster = make_span(5001, "run_started");
    monster.ts = "2027-01-01T00:00:07.500Z".into();
    monster
        .attrs
        .insert("blob".into(), json!("y".repeat(10_000)));
    let monster_id = monster.id.clone();
    spans.push(monster);

    // Closure source that returns up to `max_items` spans without SizeLimit.
    let mut sorted = spans.clone();
    sorted.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    let src_spans = sorted.clone();
    let closure = move |req: &PageRequest| {
        let start = req
            .cursor
            .as_deref()
            .map(|c| {
                src_spans
                    .iter()
                    .position(|s| spiral_store::paged_history::cursor_after(s) == c)
                    .map(|i| i + 1)
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let end = (start + req.max_items.max(1)).min(src_spans.len());
        let slice = src_spans[start..end].to_vec();
        let next = slice.last().map(spiral_store::paged_history::cursor_after);
        Ok(HistoryPage {
            cursor: req.cursor.clone(),
            next_cursor: next,
            spans: slice,
            done: end >= src_spans.len(),
        })
    };

    let home = TempHome::new("local-byte-cap");
    let store = home.store();
    let budget = PageBudget {
        max_page_items: 16,
        max_page_bytes: 1_200,
        max_split_depth: 12,
        ..PageBudget::default()
    };
    let report = backfill_history(&store, &closure, &budget, None).expect("recovers locally");
    assert_eq!(report.metrics.rejected_items, 1);
    assert_eq!(
        report.rejected[0].span_id.as_deref(),
        Some(monster_id.as_str())
    );
    let normal: Vec<Span> = sorted.into_iter().filter(|s| s.id != monster_id).collect();
    assert_eq!(store_item_ids(&store), sorted_ids(&normal));
}

// Pitfall #2 / Acceptance #2: only typed size-limit errors split.
// Arbitrary errors abort immediately, commit nothing from that page, and
// record an explicit error.
#[test]
fn non_size_fetch_errors_never_split() {
    let spans = batch(30);
    let source = KeysetPageSource::new(spans, 300);
    let calls = RefCell::new(0usize);
    let flaky = |req: &PageRequest| {
        *calls.borrow_mut() += 1;
        if *calls.borrow() == 1 {
            return Err(PageFetchError::Other(
                "HTTP 503 upstream unavailable".into(),
            ));
        }
        source.fetch_page(req)
    };
    let home = TempHome::new("no-split-on-503");
    let store = home.store();
    let failure =
        backfill_history(&store, &flaky, &PageBudget::default(), None).expect_err("503 must abort");
    assert_eq!(failure.kind, BackfillErrorKind::Fetch);
    assert_eq!(*calls.borrow(), 1, "never retried/split on 503");
    assert_eq!(failure.report.metrics.oversized_retries, 0);
    assert_eq!(failure.report.metrics.max_split_depth, 0);
    assert!(failure.report.metrics.splits_by_depth.is_empty());
    assert_eq!(failure.report.metrics.aborted_pages, 1);
    assert_eq!(failure.report.metrics.committed_pages, 0);
    assert!(store_item_ids(&store).is_empty());
    assert!(failure.message.contains("HTTP 503"));

    // Also mid-stream: page 1 commits, page 2 gets a 503 -> page 2 commits nothing.
    let home2 = TempHome::new("no-partial-on-503");
    let store2 = home2.store();
    let calls2 = RefCell::new(0usize);
    // Page 1 fits comfortably and commits; every request after page 1
    // fails with a non-size error and must not split.
    let source2 = KeysetPageSource::new(batch(30), 100_000);
    let fail_after_first = |req: &PageRequest| {
        *calls2.borrow_mut() += 1;
        if req.cursor.is_some() {
            return Err(PageFetchError::Other("connection reset".into()));
        }
        source2.fetch_page(req)
    };
    let budget = PageBudget {
        max_page_items: 4,
        max_page_bytes: 100_000,
        max_split_depth: 6,
        ..PageBudget::default()
    };
    let failure2 = backfill_history(&store2, &fail_after_first, &budget, None)
        .expect_err("second page 503 aborts");
    assert_eq!(failure2.kind, BackfillErrorKind::Fetch);
    assert_eq!(failure2.report.metrics.committed_pages, 1);
    assert_eq!(failure2.report.metrics.aborted_pages, 1);
    assert_eq!(*calls2.borrow(), 2, "never split on mid-stream 503");
    let committed = store_item_ids(&store2);
    assert_eq!(committed.len(), 4, "only page 1 committed");
    assert_eq!(
        committed.iter().collect::<BTreeSet<_>>().len(),
        4,
        "distinct spans committed"
    );
}

// Depth cap halts halving on multi-item pages with an explicit abort,
// rather than dropping good spans or looping forever.
#[test]
fn max_split_depth_cap_aborts_multi_item_page_without_commit() {
    let spans = batch(64);
    let source = KeysetPageSource::new(spans, 800);
    let budget = PageBudget {
        max_page_items: 32,
        max_page_bytes: 800,
        max_split_depth: 1, // 32 -> 16 allowed (depth 1), 16 still too big -> abort
        ..PageBudget::default()
    };
    let home = TempHome::new("depth-cap");
    let store = home.store();
    let failure =
        backfill_history(&store, &source, &budget, None).expect_err("depth cap must abort");
    assert_eq!(failure.kind, BackfillErrorKind::MaxSplitDepth);
    assert_eq!(failure.report.metrics.max_split_depth, 1);
    assert_eq!(failure.report.metrics.aborted_pages, 1);
    assert_eq!(failure.report.metrics.committed_pages, 0);
    assert!(store_item_ids(&store).is_empty());
}

// Handoff #4 / Pitfall #3 / Acceptance #3: ID, order, or cursor validation
// failure never commits the page, never splits, and produces an explicit error.
#[test]
fn validation_failures_abort_without_commit_or_split() {
    let base = batch(6);

    // Helper to run a one-page custom source and assert nothing committed.
    let check_bad_page = |name: &str, page: HistoryPage, budget: PageBudget| {
        let home = TempHome::new(name);
        let store = home.store();
        let src = |req: &PageRequest| {
            let cursor = if name == "cursor_echo" {
                Some("v1-bogus".to_string())
            } else {
                req.cursor.clone()
            };
            Ok(HistoryPage {
                cursor,
                ..page.clone()
            })
        };
        let failure = match backfill_history(&store, &src, &budget, None) {
            Ok(_) => panic!("{name}: expected validation failure, got Ok"),
            Err(f) => f,
        };
        assert_eq!(
            failure.kind,
            BackfillErrorKind::Validation,
            "{name}: {}",
            failure.message
        );
        assert_eq!(failure.report.metrics.validation_failures, 1, "{name}");
        assert_eq!(failure.report.metrics.aborted_pages, 1, "{name}");
        assert_eq!(failure.report.metrics.committed_pages, 0, "{name}");
        assert_eq!(
            failure.report.metrics.oversized_retries, 0,
            "{name} must not split"
        );
        assert!(failure.report.metrics.splits_by_depth.is_empty(), "{name}");
        assert!(
            store_item_ids(&store).is_empty(),
            "{name}: invalid page must not commit"
        );
        assert!(
            !failure.report.errors.is_empty(),
            "{name}: explicit error record"
        );
    };

    // 1. Out-of-order timestamps.
    let mut out_of_order_ts = base[..4].to_vec();
    out_of_order_ts[2].ts = "2026-12-31T23:59:00Z".into();
    check_bad_page(
        "order_ts",
        HistoryPage {
            cursor: None,
            next_cursor: out_of_order_ts
                .last()
                .map(spiral_store::paged_history::cursor_after),
            spans: out_of_order_ts,
            done: true,
        },
        PageBudget::default(),
    );

    // 2. Out-of-order ids at equal timestamp (non-decreasing id tiebreak).
    let mut eq_ts: Vec<Span> = Vec::new();
    let mut a = make_span(10, "queued");
    let mut b = make_span(11, "queued");
    a.ts = "2027-01-01T00:00:10Z".into();
    b.ts = a.ts.clone();
    if a.id > b.id {
        std::mem::swap(&mut a, &mut b);
    }
    // Now a.id < b.id; put higher id first -> decreasing order.
    eq_ts.push(b.clone());
    eq_ts.push(a.clone());
    check_bad_page(
        "order_id",
        HistoryPage {
            cursor: None,
            next_cursor: eq_ts.last().map(spiral_store::paged_history::cursor_after),
            spans: eq_ts,
            done: true,
        },
        PageBudget::default(),
    );

    // 3. Duplicate span ids within one page.
    let mut dup = base[..3].to_vec();
    dup[2].id = dup[0].id.clone();
    check_bad_page(
        "dup_id",
        HistoryPage {
            cursor: None,
            next_cursor: dup.last().map(spiral_store::paged_history::cursor_after),
            spans: dup,
            done: true,
        },
        PageBudget::default(),
    );

    // 4. Malformed / out-of-range span id (fails hex id schema).
    let mut bad_hex = base[..3].to_vec();
    bad_hex[1].id = "ZZZ-not-hex".into();
    check_bad_page(
        "bad_id",
        HistoryPage {
            cursor: None,
            next_cursor: bad_hex
                .last()
                .map(spiral_store::paged_history::cursor_after),
            spans: bad_hex,
            done: true,
        },
        PageBudget::default(),
    );

    // 5. Out-of-range span id (at or before requested cursor key).
    let home = TempHome::new("out-of-range-cursor");
    let store = home.store();
    let first_page = HistoryPage {
        cursor: None,
        next_cursor: Some(spiral_store::paged_history::cursor_after(&base[2])),
        spans: base[..3].to_vec(),
        done: false,
    };
    let bad_second = HistoryPage {
        cursor: first_page.next_cursor.clone(),
        next_cursor: None,
        // Replays base[1], which is BEFORE the cursor (out of range).
        spans: vec![base[1].clone(), base[3].clone()],
        done: true,
    };
    let calls = RefCell::new(0usize);
    let src = |_: &PageRequest| {
        let n = *calls.borrow();
        *calls.borrow_mut() += 1;
        if n == 0 {
            Ok(first_page.clone())
        } else {
            Ok(bad_second.clone())
        }
    };
    let failure = backfill_history(&store, &src, &PageBudget::default(), None)
        .expect_err("out-of-range span must abort");
    assert_eq!(failure.kind, BackfillErrorKind::Validation);
    assert_eq!(
        *calls.borrow(),
        2,
        "no splitting on range validation failure"
    );
    assert_eq!(failure.report.metrics.committed_pages, 1);
    // Page 1 committed in full; page 2 committed nothing (not even base[3]).
    assert_eq!(store_item_ids(&store), sorted_ids(&base[..3]));
    assert_eq!(
        fold_bytes(&store),
        serde_json::to_vec(&fold(&{
            let mut s = base[..3].to_vec();
            s.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
            s
        }))
        .unwrap()
    );

    // 6. Cursor echo mismatch.
    check_bad_page(
        "cursor_echo",
        HistoryPage {
            cursor: None,
            next_cursor: base.get(2).map(spiral_store::paged_history::cursor_after),
            spans: base[..3].to_vec(),
            done: true,
        },
        PageBudget::default(),
    );

    // 7. next_cursor gap (skips a span in keyset continuity).
    check_bad_page(
        "cursor_gap",
        HistoryPage {
            cursor: None,
            next_cursor: base.get(3).map(spiral_store::paged_history::cursor_after),
            spans: base[..2].to_vec(),
            done: false,
        },
        PageBudget::default(),
    );

    // 8. Factory-version stamp mismatch.
    check_bad_page(
        "factory_mismatch",
        HistoryPage {
            cursor: None,
            next_cursor: base.get(1).map(spiral_store::paged_history::cursor_after),
            spans: base[..2].to_vec(),
            done: true,
        },
        PageBudget {
            expected_factory: Some("ffffffffffff".into()),
            ..PageBudget::default()
        },
    );
}

// Handoff #5 / Acceptance #4: commit-once idempotency — running the same
// validated backfill twice yields one copy of each span and identical fold.
#[test]
fn rerunning_backfill_is_idempotent_both_by_page_key_and_span_id() {
    let spans = batch(25);
    let source = KeysetPageSource::new(spans.clone(), 1_200);
    let budget = PageBudget {
        max_page_items: 10,
        max_page_bytes: 1_200,
        max_split_depth: 8,
        ..PageBudget::default()
    };
    let home = TempHome::new("idempotent2");
    let store = home.store();

    let first = backfill_history(&store, &source, &budget, None).expect("first run");
    let fold_first = fold_bytes(&store);
    let file_first = fs::read(store.item_file_path(&item())).unwrap();

    let second = backfill_history(&store, &source, &budget, None).expect("second run");
    assert!(second.finished);
    assert_eq!(second.metrics.appended_spans, 0);
    assert_eq!(second.metrics.duplicate_spans, 0);
    assert_eq!(second.metrics.committed_pages, 0);
    assert_eq!(second.metrics.deduped_pages, first.metrics.committed_pages);
    assert_eq!(fold_bytes(&store), fold_first);
    assert_eq!(fs::read(store.item_file_path(&item())).unwrap(), file_first);

    // Even if the page idempotency ledger is lost, TraceStore's span-id
    // dedup still guarantees exactly one copy of each span in the fold.
    fs::remove_file(home.path.join("cursors").join(IDEMPOTENCY_FILE)).unwrap();
    let third = backfill_history(&store, &source, &budget, None).expect("third run");
    assert_eq!(third.metrics.appended_spans, 0);
    assert_eq!(third.metrics.duplicate_spans, 25);
    assert_eq!(fold_bytes(&store), fold_first);
    assert_eq!(fs::read(store.item_file_path(&item())).unwrap(), file_first);
    assert_eq!(store_item_ids(&store).len(), 25);
}

// Handoff #6 / Acceptance #6 & #7: a batch split three deep ingests every
// span exactly once in order, no gaps, fold byte-identical to single-shot.
#[test]
fn three_deep_split_is_gapless_ordered_and_fold_byte_identical() {
    // Each span is ~200 bytes of JSONL; force deeper splits with chunky
    // but ingestible attrs so 32 -> ~9KB, 16 -> ~4.5KB, 8 -> ~2.3KB,
    // 4 -> ~1.1KB under a 1_300-byte server byte limit.
    let mut spans = Vec::new();
    for i in 0..64u64 {
        let mut s = make_span(i, lifecycle_kind(i));
        s.attrs.insert("note".into(), json!("a".repeat(180)));
        spans.push(s);
    }
    let expected_sorted = {
        let mut v = spans.clone();
        v.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
        v
    };
    // Server byte limit sits strictly between a 4-span page and an 8-span
    // page: 32 -> 16 -> 8 all exceed it, 4 fits -> exactly depth 3.
    let sorted_for_sizes = {
        let mut v = spans.clone();
        v.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
        v
    };
    let b4 = spiral_store::paged_history::estimate_page_bytes(&sorted_for_sizes[..4]);
    let b8 = spiral_store::paged_history::estimate_page_bytes(&sorted_for_sizes[..8]);
    let server_cap = (b4 + b8) / 2;
    let source = KeysetPageSource::new(spans.clone(), server_cap);
    let budget = PageBudget {
        max_page_items: 32,
        max_page_bytes: server_cap,
        max_split_depth: 10,
        ..PageBudget::default()
    };
    let home = TempHome::new("three-deep");
    let store = home.store();
    let report = backfill_history(&store, &source, &budget, None).expect("backfill completes");

    assert!(report.finished);
    assert_eq!(
        report.metrics.max_split_depth, 3,
        "32 -> 16 -> 8 -> 4 is exactly three halvings deep; splits={:?}",
        report.metrics.splits_by_depth
    );
    assert!(
        report.metrics.splits_by_depth.get(&3).copied().unwrap_or(0) >= 15,
        "full 32-item pages split three deep (tail 4-item page fits directly): {:?}",
        report.metrics.splits_by_depth
    );
    assert!(!report.metrics.splits_by_depth.contains_key(&4));
    assert_eq!(report.metrics.rejected_items, 0);
    assert_eq!(report.metrics.appended_spans, 64);
    assert_eq!(report.metrics.duplicate_spans, 0);
    assert_eq!(report.metrics.committed_pages, 16);

    // Every span exactly once in canonical order — no gaps, no duplicates.
    let read_back = store.read_item(&item());
    assert_eq!(read_back.parse_errors, 0);
    assert_eq!(
        read_back.spans.iter().map(|s| &s.id).collect::<Vec<_>>(),
        expected_sorted.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
    assert_eq!(
        store_item_ids(&store).len(),
        store_item_ids(&store).iter().collect::<BTreeSet<_>>().len()
    );

    // Compare with unsplit ingestion of the same data into another store:
    // state fold must be byte-identical (and even the JSONL files match,
    // since both were appended in canonical order).
    let single_home = TempHome::new("unsplit");
    let single_store = direct_ingest(&single_home, &expected_sorted);
    assert_eq!(fold_bytes(&store), fold_bytes(&single_store));
    assert_eq!(
        fs::read(store.item_file_path(&item())).unwrap(),
        fs::read(single_store.item_file_path(&item())).unwrap()
    );
    // Scorecard/fold parity on specific fields too.
    assert_eq!(
        fold(&read_back.spans),
        fold(&single_store.read_item(&item()).spans)
    );
}

// Pitfall #4 / Handoff #3: a monster item with no safe resume cursor fails
// fast with an explicit error and never loops or silently skips.
#[test]
fn single_oversize_without_resume_cursor_fails_fast_no_loop() {
    let calls = RefCell::new(0usize);
    let src = |_: &PageRequest| {
        *calls.borrow_mut() += 1;
        Err(PageFetchError::SizeLimit(SizeLimitError {
            message: "response exceeds max frame size".into(),
            item_id: Some("deadbeefdeadbeef".into()),
            resume_cursor: None,
        }))
    };
    let home = TempHome::new("no-resume");
    let store = home.store();
    let budget = PageBudget {
        max_page_items: 8,
        max_page_bytes: 100_000,
        max_split_depth: 20,
        ..PageBudget::default()
    };
    let failure = backfill_history(&store, &src, &budget, None).expect_err("must fail fast");
    assert_eq!(failure.kind, BackfillErrorKind::UnrecoverableOversize);
    // 8 -> 4 -> 2 -> 1 (three splits, four fetches) then fail — never 20+.
    assert_eq!(
        *calls.borrow(),
        4,
        "bounded halving then fail-fast: {}",
        *calls.borrow()
    );
    assert_eq!(failure.report.metrics.max_split_depth, 3);
    assert_eq!(failure.report.metrics.aborted_pages, 1);
    assert!(store_item_ids(&store).is_empty());
}

// Cursor-loop guard: a server that echoes cursors or hands out a resume
// cursor pointing backwards never loops the backfill.
#[test]
fn cursor_loop_guard_aborts_backwards_resume_cursor() {
    // Current position is AFTER make_span(0); server offers resume_cursor
    // pointing back at or before it -> must refuse immediately, never loop.
    let anchor = spiral_store::paged_history::cursor_after(&make_span(0, "queued"));
    let same = anchor.clone();
    let src = move |_: &PageRequest| {
        Err(PageFetchError::SizeLimit(SizeLimitError {
            message: "too big".into(),
            item_id: None,
            resume_cursor: Some(same.clone()),
        }))
    };
    let home = TempHome::new("cursor-loop");
    let store = home.store();
    let budget = PageBudget {
        max_page_items: 2,
        max_split_depth: 5,
        ..PageBudget::default()
    };
    let failure = backfill_history(&store, &src, &budget, Some(anchor)).expect_err("aborts");
    assert_eq!(failure.kind, BackfillErrorKind::UnrecoverableOversize);
    assert_eq!(failure.report.metrics.pages_requested, 2);
    assert_eq!(failure.report.metrics.aborted_pages, 1);
}

// Metrics surface every required dimension: split depth, retries, and
// rejected items alongside committed vs aborted pages.
#[test]
fn metrics_capture_depth_retries_and_rejections() {
    let mut spans = batch(12);
    let mut monster = make_span(9000, "run_started");
    monster.ts = "2027-01-01T00:00:03.500Z".into();
    monster
        .attrs
        .insert("huge".into(), json!("z".repeat(20_000)));
    spans.push(monster);
    let source = KeysetPageSource::new(spans, 1_000);
    let budget = PageBudget {
        max_page_items: 8,
        max_page_bytes: 1_000,
        max_split_depth: 10,
        ..PageBudget::default()
    };
    let home = TempHome::new("metrics");
    let store = home.store();
    let report = backfill_history(&store, &source, &budget, None).expect("ok");
    let m: BackfillMetrics = report.metrics;
    assert!(m.oversized_retries >= 4);
    assert!(m.max_split_depth >= 3);
    assert!(!m.splits_by_depth.is_empty());
    assert_eq!(m.rejected_items, 1);
    assert!(m.committed_pages + m.deduped_pages > 0);
    assert_eq!(m.aborted_pages, 0);
    assert_eq!(m.appended_spans, 12);
}
