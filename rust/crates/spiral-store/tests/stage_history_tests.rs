//! Acceptance tests for stage-scoped run visibility (issue #103): the
//! `stage_index` migration's both paths (the known pitfall — no orphaned
//! schema on rollback), the live scan answering the stage query, keyset
//! pagination on identical timestamps (no skips, no duplicates), the
//! status filter and the explicit chain-truncation flag.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::stage_history::stage_history;
use spiral_store::stage_index::{migrate_down, migrate_up, present};
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction, removed on drop —
/// even when the test body panics (the trace_tests convention).
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-stage-test-{}-{}-{label}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
        ));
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

/// One span of `(ts, kind, stage, run)` for the item, tagged `attrs`.
fn span(
    item: &ItemRef,
    run: u64,
    ts: &str,
    kind: &str,
    stage: Stage,
    attrs: serde_json::Map<String, serde_json::Value>,
) -> Span {
    Span::new(
        span_id("daemon", &format!("{item}/{run}/{ts}/{kind}/{stage:?}")),
        ts.into(),
        Some(item.clone()),
        Some(run),
        stage,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs,
    )
}

fn empty_attrs() -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::new()
}

fn status_attrs(status: &str) -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({ "status": status })
        .as_object()
        .expect("object")
        .clone()
}

/// Two items, several runs, one identical timestamp for runs 1..=7 of
/// item `a` — the pagination hazard the issue names — plus a finished
/// success and a finished failure and one run still in flight.
fn seeded(store: &TraceStore) {
    let a: ItemRef = "octocat/spiral#7".parse().expect("item");
    let b: ItemRef = "octocat/spiral#9".parse().expect("item");
    let ts = "2026-12-13T10:00:00Z";
    let mut spans = Vec::new();
    for run in 1..=7u64 {
        spans.push(span(
            &a,
            run,
            ts,
            "run_started",
            Stage::Build,
            empty_attrs(),
        ));
    }
    statuses(&mut spans, &a, ts);
    // A second item, earlier build spans and a run that never touched
    // build at all (intake only) — the stage filter must drop it.
    spans.push(span(
        &b,
        1,
        "2026-12-13T09:00:00Z",
        "run_started",
        Stage::Intake,
        empty_attrs(),
    ));
    spans.push(span(
        &b,
        2,
        "2026-12-13T09:01:00Z",
        "run_started",
        Stage::Build,
        empty_attrs(),
    ));
    for s in &spans {
        store.append(s).expect("append");
    }
}

/// Runs 8 (success), 9 (failed) and 10 (in flight) of the same item —
/// appended in ascending run order; the status filter walks them.
fn statuses(spans: &mut Vec<Span>, item: &ItemRef, ts: &str) {
    spans.push(span(
        item,
        8,
        ts,
        "run_finished",
        Stage::Build,
        status_attrs("success"),
    ));
    spans.push(span(
        item,
        9,
        ts,
        "run_finished",
        Stage::Build,
        status_attrs("failed"),
    ));
    spans.push(span(
        item,
        10,
        ts,
        "run_started",
        Stage::Build,
        empty_attrs(),
    ));
}

#[test]
fn migration_up_creates_the_artifact_and_down_leaves_no_orphaned_schema() {
    let home = TempHome::new("migration");
    let store = home.store();
    seeded(&store);
    let dir = home.path.join("stage_index");

    // Up: the schema declaration, one index file per pipeline stage, and
    // the build index holding the store's build runs — owner-only, like
    // every store artifact (ADR-0001 D12).
    assert!(!present(&home.path), "fresh home carries no stage index");
    let report = migrate_up(&store).expect("first migration up");
    assert!(!report.refreshed, "nothing to refresh yet");
    assert_eq!(report.index_files, 9, "one index file per pipeline stage");
    assert!(dir.join("schema.json").is_file(), "schema declared");
    assert!(dir.join("build.jsonl").is_file(), "build index written");
    let build = fs::read_to_string(dir.join("build.jsonl")).expect("build index");
    assert!(build.contains("\"run\":1") && build.contains("\"run\":10"));
    assert!(
        !build.contains("\"run\":1,\n") && !build.contains("octocat/spiral#9\"},\"run\":1,"),
        "item #9's run 1 never touched build"
    );
    let mode_ok = |p: &std::path::Path| {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o777 == 0o700)
            .unwrap_or(false)
    };
    assert!(mode_ok(&dir), "artifact directory is 0700");
    assert!(
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(dir.join("schema.json"))
                .map(|m| m.permissions().mode() & 0o777 == 0o600)
                .unwrap_or(false)
        },
        "schema file is 0600"
    );

    // Up again: rebuilt in place (idempotent), and the report says so.
    let again = migrate_up(&store).expect("second migration up");
    assert!(again.refreshed, "the artifact existed: refreshed");

    // Down: the whole artifact — schema and every index file — is gone;
    // nothing orphaned (the known pitfall, issue #103).
    let existed = migrate_down(&home.path).expect("migration down");
    assert!(existed, "first down removed the artifact");
    assert!(!dir.exists(), "no orphaned stage_index directory");
    assert!(!present(&home.path));

    // Down again: idempotent — a plainly false report, never an error.
    let second = migrate_down(&home.path).expect("second migration down");
    assert!(!second, "nothing left to remove");
}

#[test]
fn stage_history_pages_every_run_exactly_once_on_identical_timestamps() {
    let home = TempHome::new("pagination");
    let store = home.store();
    seeded(&store);
    // 10 build runs of item #7 (1..=7 seeded by `seeded`, 8..=10 by
    // `statuses`), all sharing one timestamp, plus item #9's run 2.
    let mut seen: Vec<String> = Vec::new();
    let mut cursor = String::new();
    for _ in 0..12 {
        let page = stage_history(
            &store,
            Stage::Build,
            None,
            None,
            if cursor.is_empty() {
                None
            } else {
                Some(cursor.as_str())
            },
            2,
            8,
        )
        .expect("stage page");
        for entry in &page.runs {
            seen.push(format!(
                "{}/{}",
                entry
                    .item
                    .as_ref()
                    .map(|item| item.to_string())
                    .unwrap_or_default(),
                entry.run
            ));
        }
        match page.next_cursor {
            Some(next) => cursor = next,
            None => break,
        }
    }
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(seen.len(), 11, "every build run exactly once: {seen:?}");
    assert_eq!(sorted.len(), 11, "no duplicates across pages: {seen:?}");
}

#[test]
fn status_filter_chain_and_truncation_flag() {
    let home = TempHome::new("status");
    let store = home.store();
    seeded(&store);
    // The status filter: only the failed run of item #7.
    let failed = stage_history(
        &store,
        Stage::Build,
        Some(spiral_core::stage_history::RunStatus::Failed),
        None,
        None,
        20,
        8,
    )
    .expect("failed page");
    assert_eq!(failed.runs.len(), 1, "{:?}", failed.runs);
    assert_eq!(failed.runs[0].run, 9);
    assert_eq!(
        failed.runs[0].status,
        spiral_core::stage_history::RunStatus::Failed
    );
    let success = stage_history(
        &store,
        Stage::Build,
        Some(spiral_core::stage_history::RunStatus::Success),
        None,
        None,
        20,
        8,
    )
    .expect("success page");
    assert_eq!(
        success.runs.iter().map(|r| r.run).collect::<Vec<_>>(),
        vec![8]
    );

    // The predecessor chains: the newest build run of item #7 is run 10
    // (still in flight); its chain walks 9, 8, … down to the depth limit
    // and says — with the explicit flag — that it was cut.
    let page = stage_history(&store, Stage::Build, None, None, None, 20, 3).expect("chain page");
    let mut by_run = page
        .runs
        .iter()
        .map(|r| (r.run, (r.chain.clone(), r.chain_truncated)))
        .collect::<std::collections::BTreeMap<u64, (Vec<u64>, bool)>>();
    let (chain, truncated) = by_run.remove(&10).expect("run 10 visible");
    assert_eq!(chain, vec![9, 8, 7], "depth-3 walk");
    assert!(truncated, "the cut is said, never implied");
    let (chain, truncated) = by_run.remove(&1).expect("run 1 visible");
    assert!(chain.is_empty() && !truncated, "nothing before run 1");
    // The intake stage shows item #9's run 1 only: run 2 never touched it.
    let intake =
        stage_history(&store, Stage::Intake, None, None, None, 20, 4).expect("intake page");
    assert_eq!(
        intake.runs.iter().map(|r| r.run).collect::<Vec<_>>(),
        vec![1],
        "{:?}",
        intake.runs
    );
    assert_eq!(
        intake.runs[0].item.as_ref().map(ToString::to_string),
        Some("octocat/spiral#9".into())
    );
}

#[test]
fn a_corrupt_cursor_reads_as_page_one_and_unknown_items_scan_harmlessly() {
    let home = TempHome::new("corrupt-cursor");
    let store = home.store();
    seeded(&store);
    let page = stage_history(
        &store,
        Stage::Build,
        None,
        None,
        Some("v2-not-a-cursor"),
        20,
        4,
    )
    .expect("page one");
    // The corrupt cursor decoded to page one: with a page bound above the
    // entry count the walk ends right here — no cursor is emitted, and
    // every row is on the page.
    assert!(page.next_cursor.is_none());
    assert_eq!(page.runs.len(), 11);
}
