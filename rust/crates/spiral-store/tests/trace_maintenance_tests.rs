//! The trace store's maintenance pass (issue #4680): one regression test
//! per pitfall - the wall-clock cap stops cleanly, the rewrites batch
//! into bounded commits, the backoff grows under capped passes and
//! resets under clean ones, ingestion latency stays flat during a pass,
//! the state fold is identical before and after compaction (for the
//! reduced store, for new spans after it, and across a soak), and the
//! scheduler converges on a settled store instead of looping.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};
use spiral_store::trace::TraceStore;
use spiral_store::trace_index;
use spiral_store::trace_maintenance::{
    is_delivered, maintenance_value, read_state, reduce_for_fold, run_pass, MaintenanceConfig,
    MaintenanceState,
};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn item_of(issue: u64) -> ItemRef {
    ItemRef::parse(&format!("octo/work#{issue}")).unwrap_or(ItemRef {
        owner: String::from("octo"),
        repo: String::from("work"),
        issue,
    })
}

fn attrs_json(pairs: &[(&str, serde_json::Value)]) -> serde_json::Map<String, serde_json::Value> {
    let mut attrs = serde_json::Map::new();
    for (key, value) in pairs {
        attrs.insert((*key).into(), value.clone());
    }
    attrs
}

fn empty_attrs() -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::new()
}

/// The delivered item's corpus: a full pipeline to `deploy_healthy` (the
/// fold lands on `Live`, delivered), padded with ablation-noise - a
/// duplicate `event_seen`, a label-less second `queued` (the newest
/// labelled one wins; both keep the same ts, so the last-ts read is
/// identical either way), an early chat span (the fold's write barrier
/// skips it whole) and a late `event_seen` (only sets a state where
/// none exists). None of the noise is dropped by rule; each drop comes
/// out of an ablation proof in the pass.
fn delivered_corpus(tag: &str, issue: u64) -> Vec<Span> {
    let item = item_of(issue);
    let mk = |minute: u32,
              run: Option<u64>,
              kind: &str,
              salt: &str,
              stage: Stage,
              attrs: serde_json::Map<String, serde_json::Value>| {
        Span::new(
            span_id("test", &format!("{tag}:{kind}:{minute}:{run:?}:{salt}")),
            format!("2026-12-20T10:{minute:02}:00Z"),
            Some(item.clone()),
            run,
            stage,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            attrs,
        )
    };
    vec![
        mk(0, None, "event_seen", "a", Stage::Intake, empty_attrs()),
        mk(0, None, "event_seen", "b", Stage::Intake, empty_attrs()),
        mk(
            2,
            None,
            "queued",
            "labelled",
            Stage::Plan,
            attrs_json(&[("labels", serde_json::json!(["P2-normal", "enhancement"]))]),
        ),
        mk(2, None, "queued", "plain", Stage::Plan, empty_attrs()),
        mk(
            4,
            Some(1),
            "run_started",
            "r1",
            Stage::Build,
            attrs_json(&[("log", serde_json::json!("runs/1.jsonl"))]),
        ),
        mk(
            9,
            Some(1),
            "run_finished",
            "r1",
            Stage::Build,
            attrs_json(&[("status", serde_json::json!("success"))]),
        ),
        mk(12, Some(1), "pr_opened", "r1", Stage::Merge, empty_attrs()),
        mk(14, Some(1), "pr_merged", "r1", Stage::Merge, empty_attrs()),
        mk(
            16,
            Some(1),
            "release_published",
            "r1",
            Stage::Release,
            empty_attrs(),
        ),
        mk(
            20,
            Some(1),
            "deploy_healthy",
            "r1",
            Stage::Deploy,
            empty_attrs(),
        ),
        Span {
            attrs: attrs_json(&[("session_kind", serde_json::json!("chat"))]),
            ..mk(0, Some(1), "chat_message", "c1", Stage::Run, empty_attrs())
        },
        mk(20, None, "event_seen", "late", Stage::Intake, empty_attrs()),
    ]
}

fn config(quiescence_ms: u64) -> MaintenanceConfig {
    MaintenanceConfig {
        quiescence_ms,
        ..MaintenanceConfig::default()
    }
}

/// A deadline already gone: the pass sees its cap on the first item.
fn gone_deadline() -> Instant {
    Instant::now()
}

fn temp_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "spiral-4680-{name}-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos() as u64
    ));
    let _ = fs::remove_dir_all(&base);
    match fs::create_dir_all(&base) {
        Ok(()) => base,
        Err(e) => panic!("the test home creates: {e}"),
    }
}

fn open_store(dir: &PathBuf) -> TraceStore {
    match TraceStore::open(dir) {
        Ok(store) => store,
        Err(e) => panic!("the store opens: {e}"),
    }
}

fn append_all(store: &TraceStore, spans: &[Span]) {
    for span in spans {
        match store.append(span) {
            Ok(spiral_store::trace::AppendStatus::Appended)
            | Ok(spiral_store::trace::AppendStatus::Duplicate) => {}
            other => panic!("the span appends: {other:?}"),
        }
    }
}

fn item_bytes(dir: &PathBuf, issue: u64) -> Option<Vec<u8>> {
    let store = TraceStore::open(dir).ok()?;
    fs::read(store.item_file_path(&item_of(issue))).ok()
}

macro_rules! run_pass_or {
    ($store:expr, $config:expr, $deadline:expr) => {
        match run_pass($store, $config, $deadline) {
            Ok(outcome) => outcome,
            Err(e) => panic!("the pass runs: {e}"),
        }
    };
}

// --------------------------------------------------------------------------
// Pitfall: a pass that overruns its window / page-count caps
// --------------------------------------------------------------------------

#[test]
fn a_pass_ended_past_its_deadline_reports_the_cap_and_writes_nothing() {
    let dir = temp_dir("cap-writes-nothing");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("cap", 4680));
    let before = item_bytes(&dir, 4680);

    let outcome = run_pass_or!(&store, &config(0), gone_deadline());

    assert!(outcome.cap_hit, "the expired deadline is the cap");
    assert_eq!(outcome.items_compacted, 0, "nothing rewrote past the cap");
    assert_eq!(outcome.spans_dropped, 0);
    assert_eq!(outcome.commits, 0);
    assert_eq!(
        item_bytes(&dir, 4680),
        before,
        "the pass writes nothing when it stops at the cap"
    );
    // The scheduler recorded the cap: the first one backs off double.
    let state = read_state(&dir);
    assert_eq!(state.scheduler.consecutive_capped, 1);
    assert_eq!(state.scheduler.last_outcome.map(|o| o.cap_hit), Some(true));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_ablation_cut_by_the_deadline_reduces_nothing() {
    // One big span list and an already-gone deadline: the ablation loop
    // bails at its first probe - a slow file never overruns the pass's
    // window. Whatever the cut leaves is only fold-verified work: the
    // kept list still folds to the original, and the caller (the pass)
    // defers the file when the analysis was cut.
    let spans: Vec<Span> = (0..400)
        .map(|n| {
            Span::new(
                span_id("test", &format!("big:{n}")),
                format!("2026-12-20T10:{:02}:00Z", n % 60),
                Some(item_of(1)),
                Some((n / 10) as u64),
                Stage::Run,
                "event_seen",
                "daemon",
                "3fa9c1e2b7d0",
                empty_attrs(),
            )
        })
        .collect();
    let (cut, hit) = reduce_for_fold(&spans, Some(Instant::now()));
    assert!(hit, "the gone deadline cuts the ablations");
    assert!(
        cut.verified,
        "a cut analysis still ships only a fold-verified set"
    );
    let fold_target = fold(&spans);
    assert_eq!(
        fold(&cut.kept),
        fold_target,
        "the kept list folds identically"
    );
    // The full analysis (a far deadline) reports no hit either way.
    let (whole, hit) = reduce_for_fold(&spans, Some(Instant::now() + Duration::from_secs(600)));
    assert!(!hit, "the wide deadline never cuts");
    assert_eq!(
        fold(&whole.kept),
        fold_target,
        "the full analysis is fold-identical"
    );
}

// --------------------------------------------------------------------------
// Pitfall: hundreds of tiny commits / write amplification
// --------------------------------------------------------------------------

#[test]
fn a_pass_over_many_small_files_commits_in_batches() {
    let dir = temp_dir("batched-commits");
    let store = open_store(&dir);
    for issue in 1..=100 {
        append_all(&store, &delivered_corpus(&format!("b{issue}"), issue));
    }
    let bytes_before: u64 = (1..=100)
        .map(|issue| item_bytes(&dir, issue).map_or(0, |bytes| bytes.len() as u64))
        .sum();

    let mut batch_config = config(0);
    batch_config.chunk_items = 8;
    let outcome = run_pass_or!(
        &store,
        &batch_config,
        Instant::now() + Duration::from_secs(600)
    );

    assert!(!outcome.cap_hit, "a fleet this small fits the budget");
    assert_eq!(
        outcome.items_compacted, 100,
        "every delivered file compacts"
    );
    assert!(outcome.spans_dropped > 100, "the noise is gone");
    assert!(
        outcome.bytes_reclaimed > 0,
        "the rewrites reclaim bytes: {} from {}",
        outcome.bytes_reclaimed,
        bytes_before
    );
    // 100 items at 8 per chunk is at most 13 chunk flushes: a bounded
    // number of commits for a pass over many small files, never one per
    // file.
    assert!(
        outcome.commits <= 13,
        "commits are chunk-bounded, got {}",
        outcome.commits
    );
    // The fold of a compacted item still lands delivered.
    let view = fold(&store.read_item(&item_of(1)).spans);
    assert!(
        is_delivered(&view),
        "the compacted item still folds to a delivered state"
    );
    let _ = fs::remove_dir_all(&dir);
}

// --------------------------------------------------------------------------
// Pitfall: no backoff after consecutive capped passes
// --------------------------------------------------------------------------

#[test]
fn consecutive_capped_passes_back_off_to_the_ceiling_then_a_clean_pass_resets() {
    let dir = temp_dir("backoff");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("off", 4680));

    // Three forced caps in a row: the intervals double from the base and
    // clamp at the ceiling.
    for doubled in [2u64, 4, 8] {
        let outcome = run_pass_or!(&store, &config(0), gone_deadline());
        assert!(outcome.cap_hit);
        let state = read_state(&dir);
        let span_ms = state
            .scheduler
            .last_outcome
            .map(|o| state.scheduler.next_due_ms - o.started_ms)
            .unwrap_or(0);
        // next_due = now + interval; started = now at the pass's head -
        // the two clock reads differ by the (tiny) pass itself.
        assert!(
            span_ms >= (60_000 * doubled) as i64,
            "cap streak {doubled}: the interval is at least {doubled}x the base, got {span_ms}ms"
        );
        assert!(
            span_ms < (60_000 * doubled + 2_000) as i64,
            "cap streak {doubled}: the interval does not overshoot, got {span_ms}ms"
        );
    }

    // A pass that completes under budget resets the cadence to the base.
    let outcome = run_pass_or!(
        &store,
        &config(0),
        Instant::now() + Duration::from_secs(600)
    );
    assert!(!outcome.cap_hit);
    let state = read_state(&dir);
    assert_eq!(state.scheduler.consecutive_capped, 0, "the reset");
    assert_eq!(
        state.scheduler.last_outcome.map(|o| o.items_compacted),
        Some(1),
        "the clean pass also compacted the cap-starved file"
    );

    // The ceiling is the maximum: a ceiling below the first cap's double
    // clamps the very first capped pass, and a ten-cap streak clamps to
    // the same value.
    let mut ceiling_config = config(0);
    ceiling_config.backoff_ceiling_ms = 90_000;
    let short = MaintenanceState::default()
        .scheduler
        .next_interval_after(true, &ceiling_config);
    let mut long = MaintenanceState::default();
    long.scheduler.consecutive_capped = 10;
    let long = long.scheduler.next_interval_after(true, &ceiling_config);
    assert_eq!(
        short, long,
        "the first cap and a ten-cap streak clamp to the same ceiling"
    );
    let _ = fs::remove_dir_all(&dir);
}

// --------------------------------------------------------------------------
// The fold identity (the compaction's own invariant)
// --------------------------------------------------------------------------

#[test]
fn the_state_fold_is_identical_before_and_after_compaction() {
    let dir = temp_dir("fold-identity");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("id", 4680));
    let item = item_of(4680);
    let before = fold(&store.read_item(&item).spans);
    assert_eq!(before.state, Some(ItemState::Live));

    let outcome = run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));
    assert!(!outcome.cap_hit);
    assert_eq!(outcome.items_compacted, 1);
    assert!(
        outcome.spans_dropped >= 3,
        "the corpus carries noise to drop"
    );
    let after = fold(&store.read_item(&item).spans);
    assert_eq!(
        before, after,
        "the fold is byte-identical on the full ItemView"
    );
    let trace = store.read_item(&item);
    assert_eq!(trace.parse_errors, 0, "the rewritten file is clean JSONL");

    // The settled store: the next pass skips the file by fingerprint and
    // compacts nothing - the loop converges, it does not restart forever.
    let settled = run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));
    assert_eq!(settled.items_skipped, 1, "the fingerprint skip");
    assert_eq!(settled.items_compacted, 0, "nothing is rewritten twice");
    assert_eq!(
        fold(&store.read_item(&item).spans),
        before,
        "still identical"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn new_spans_after_compaction_keep_the_folds_identical() {
    let dir = temp_dir("growth");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("gr", 4680));

    // The twin: the same corpus, never compacted.
    let twin_dir = temp_dir("growth-twin");
    let twin = open_store(&twin_dir);
    append_all(&twin, &delivered_corpus("gr", 4680));

    run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));

    // The same post-compaction activity lands on both: an event, a chat
    // span, a re-queue drag (the operator's `issue_reopened` + `queued`)
    // and a fresh run's start. The reduced history folds the same future.
    let item = item_of(4680);
    let mk = |minute: u32,
              run: Option<u64>,
              kind: &str,
              attrs: serde_json::Map<String, serde_json::Value>| {
        Span::new(
            span_id("test", &format!("post:{kind}:{minute}")),
            format!("2026-12-21T10:{minute:02}:00Z"),
            Some(item.clone()),
            run,
            Stage::Run,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            attrs,
        )
    };
    let suffix = vec![
        mk(30, None, "event_seen", empty_attrs()),
        Span {
            attrs: attrs_json(&[("session_kind", serde_json::json!("chat"))]),
            ..mk(31, Some(3), "chat_message", empty_attrs())
        },
        mk(33, None, "issue_reopened", empty_attrs()),
        mk(34, None, "queued", empty_attrs()),
        mk(
            35,
            Some(3),
            "run_started",
            attrs_json(&[("log", serde_json::json!("runs/3.jsonl"))]),
        ),
    ];
    append_all(&store, &suffix);
    append_all(&twin, &suffix);

    let folded = fold(&store.read_item(&item).spans);
    let twin_folded = fold(&twin.read_item(&item).spans);
    assert_eq!(
        folded, twin_folded,
        "the compaction keeps the fold identical to the never-compacted twin under new spans"
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&twin_dir);
}

// --------------------------------------------------------------------------
// Pitfall: maintenance competing with foreground writes
// --------------------------------------------------------------------------

#[test]
fn ingestion_latency_during_a_pass_stays_within_the_stated_bound() {
    let dir = temp_dir("latency");
    let store = open_store(&dir);
    // A fleet the pass chews on, plus one item that stays in flight and
    // takes the appends while the pass runs.
    for issue in 1..=40 {
        append_all(&store, &delivered_corpus(&format!("l{issue}"), issue));
    }
    let live = item_of(900);
    let live_for_builder = live.clone();
    let mk = move |minute: u32, run: Option<u64>, kind: &str, tag: &str| {
        Span::new(
            span_id("test", &format!("{tag}:{kind}:{minute}:{run:?}")),
            format!("2026-12-20T10:{minute:02}:00Z"),
            Some(live_for_builder.clone()),
            run,
            Stage::Build,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            empty_attrs(),
        )
    };
    append_all(&store, &[mk(0, None, "queued", "live")]);

    // The pass runs on a clone of the same store - one shared append
    // lock, exactly the two-thread shape the reactor and the manual
    // pass are in.
    let pass_store = store.clone();
    let worker = std::thread::spawn(move || {
        run_pass_or!(
            &pass_store,
            &config(0),
            Instant::now() + Duration::from_secs(300)
        );
    });
    // The foreground side: 120 appends straight into the live item while
    // the pass chews the fleet. Each measures its own latency.
    let (latencies, collector_done) = mpsc::channel::<u128>();
    let append_store = store.clone();
    let appender = std::thread::spawn(move || {
        for n in 0..120u32 {
            let start = Instant::now();
            match append_store.append(&mk(
                1,
                Some((n / 40) as u64 + 2),
                "run_started",
                &format!("live{n}"),
            )) {
                Ok(_) => {}
                Err(e) => panic!("the append lands: {e}"),
            }
            let _ = latencies.send(start.elapsed().as_millis());
        }
    });
    let _ = worker.join();
    let _ = appender.join();
    let mut max_ms = 0u128;
    let mut count = 0usize;
    while let Ok(latency) = collector_done.try_recv() {
        count += 1;
        if latency > max_ms {
            max_ms = latency;
        }
    }
    assert_eq!(count, 120, "every append reported a latency");
    assert!(
        max_ms <= 500,
        "the stated bound: the slowest append of 120 took {max_ms}ms during a pass"
    );
    assert_eq!(
        fold(&store.read_item(&live).spans).state,
        Some(ItemState::Building),
        "the live item kept folding through the pass"
    );
    let _ = fs::remove_dir_all(&dir);
}

// --------------------------------------------------------------------------
// The soak (issue #4680, step 8, bounded): ingest + maintenance rounds
// --------------------------------------------------------------------------

#[test]
fn a_soak_with_continuous_ingest_and_maintenance_stabilizes_and_keeps_the_folds() {
    let dir = temp_dir("soak");
    let store = open_store(&dir);
    let twin_dir = temp_dir("soak-twin");
    let twin = open_store(&twin_dir);
    let item = item_of(4680);
    let live = item_of(900);
    append_all(&store, &delivered_corpus("soak", 4680));
    append_all(&twin, &delivered_corpus("soak", 4680));

    let delivered_size =
        |home: &PathBuf| -> u64 { item_bytes(home, 4680).map_or(0, |bytes| bytes.len() as u64) };
    let mut sizes: Vec<u64> = Vec::new();
    for round in 1..=5u32 {
        // Continuous ingest: chat-span noise on the delivered item (old
        // timestamps, fresh ids) and real work on the in-flight one -
        // the same appends land in both stores.
        let noise = Span::new(
            span_id("test", &format!("soak:chat:{round}")),
            String::from("2026-12-20T10:59:00Z"),
            Some(item.clone()),
            Some(1),
            Stage::Run,
            "chat_message",
            "daemon",
            "3fa9c1e2b7d0",
            attrs_json(&[("session_kind", serde_json::json!("chat"))]),
        );
        let work = Span::new(
            span_id("test", &format!("soak:run:{round}")),
            format!("2026-12-26T09:{:02}:00Z", 10 + round),
            Some(live.clone()),
            Some(round as u64 + 1),
            Stage::Build,
            "run_started",
            "daemon",
            "3fa9c1e2b7d0",
            empty_attrs(),
        );
        append_all(&store, std::slice::from_ref(&noise));
        append_all(&store, std::slice::from_ref(&work));
        append_all(&twin, &[noise]);
        append_all(&twin, &[work]);
        run_pass_or!(
            &store,
            &config(0),
            Instant::now() + Duration::from_secs(300)
        );
        sizes.push(delivered_size(&dir));
    }
    // The delivered item's file stabilized at the first compaction and
    // never grows again: every round's noise is ablated right back off.
    for (earlier, later) in sizes.iter().zip(sizes.iter().skip(1)) {
        assert_eq!(
            earlier, later,
            "the maintained file's size is stable across rounds"
        );
    }
    // The twin's file grew with every round; the maintained one is the
    // smaller history.
    let twin_size = delivered_size(&twin_dir);
    assert!(
        twin_size > sizes[0],
        "the never-maintained twin grew past the maintained file"
    );
    assert!(
        sizes[0] < twin_size,
        "the compacted history is strictly smaller than the raw one"
    );
    // And the folds stay identical: the maintained store's delivered
    // item folds exactly as the twin's, and the live item's state is
    // whatever the appends made it - in both.
    assert_eq!(
        fold(&store.read_item(&item).spans),
        fold(&twin.read_item(&item).spans),
        "the soak keeps the delivered item's fold identical"
    );
    assert_eq!(
        fold(&store.read_item(&live).spans).state,
        fold(&twin.read_item(&live).spans).state,
        "the in-flight item is untouched by maintenance"
    );
    assert!(
        !is_delivered(&fold(&store.read_item(&live).spans)),
        "the in-flight item never enters the compaction scope"
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&twin_dir);
}

// --------------------------------------------------------------------------
// The sidecar, the state file and the scope
// --------------------------------------------------------------------------

#[test]
fn the_kind_index_sidecar_rides_the_rewrite() {
    let dir = temp_dir("sidecar");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("idx", 4680));
    let item = item_of(4680);
    let path = store.item_file_path(&item);
    run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => panic!("the file reads: {e}"),
    };
    let rebuilt = trace_index::build(&bytes);
    let on_disk = match trace_index::read_sidecar(&path) {
        Some(index) => index,
        None => panic!("the rewrite leaves a readable sidecar"),
    };
    assert_eq!(
        on_disk, rebuilt,
        "the sidecar's offsets index exactly the rewritten bytes"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_wrecked_state_file_reads_as_fresh_and_the_pass_rewrites_it() {
    let dir = temp_dir("state-file");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("wreck", 4680));
    let _ = fs::write(dir.join("maintenance.json"), b"{not json at all");
    assert_eq!(maintenance_value(&dir), serde_json::Value::Null);
    run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));
    let value = maintenance_value(&dir);
    assert!(
        value
            .get("scheduler")
            .map(|scheduler| !scheduler.is_null())
            .unwrap_or(false),
        "the state file is a fresh parsed record again"
    );
    let state = read_state(&dir);
    assert_eq!(
        state.scheduler.last_outcome.map(|o| o.items_compacted),
        Some(1),
        "the wrecked record did not stall the pass"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_api_value_carries_the_scheduler_and_not_the_file_map() {
    let dir = temp_dir("api-value");
    let store = open_store(&dir);
    append_all(&store, &delivered_corpus("api", 4680));
    run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));
    let value = maintenance_value(&dir);
    assert!(
        value
            .get("scheduler")
            .map(|scheduler| !scheduler.is_null())
            .unwrap_or(false),
        "the API record carries the scheduler"
    );
    assert!(
        value.get("files").is_none(),
        "the convergence cache stays out of the payload"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn in_flight_items_are_outside_the_pass_scope() {
    let dir = temp_dir("scope");
    let store = open_store(&dir);
    let item = item_of(4681); // still queued, never delivered
    let queued = Span::new(
        span_id("test", "scope:queued"),
        String::from("2026-12-20T10:00:00Z"),
        Some(item.clone()),
        None,
        Stage::Plan,
        "queued",
        "daemon",
        "3fa9c1e2b7d0",
        empty_attrs(),
    );
    append_all(&store, &[queued]);
    let before = item_bytes(&dir, 4681);
    run_pass_or!(&store, &config(0), Instant::now() + Duration::from_secs(60));
    assert_eq!(
        item_bytes(&dir, 4681),
        before,
        "an in-flight item is never rewritten"
    );
    let state = read_state(&dir);
    assert_eq!(
        state.scheduler.last_outcome.map(|o| o.items_compacted),
        Some(0)
    );
    let _ = fs::remove_dir_all(&dir);
}
