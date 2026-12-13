//! The task-to-run provenance (issue #113): the stamp survives the
//! store, the index observes and caches it, and each of the four known
//! pitfalls holds — retroactively deleted run records, one run with
//! many tasks, a cancelled creating run, and a timeline that shows only
//! the task's own spans.

use spiral_core::provenance::{creating_run, RunFlight, RunProvenance};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::fold;
use spiral_store::provenance::ProvenanceIndex;
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction, removed on drop —
/// even when the test body panics (the trace tests' pattern).
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-provenance-test-{}-{}-{label}-{id}",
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

const CREATED: &str = "masoudghanbarii/spiral#114";
const FIRST: &str = "masoudghanbarii/spiral#112";
const SECOND: &str = "masoudghanbarii/spiral#116";
const THIRD: &str = "masoudghanbarii/spiral#118";
const MARKER: &str = "<!-- issue-agent:autonomous-run -->";

fn item(text: &str) -> ItemRef {
    text.parse().expect("item parses")
}

/// One span of `item`; `run` is the run the span itself is part of,
/// which on a created task's intake spans is nothing — the two name
/// different runs, and that is the point (issue #113).
fn span(ts: &str, item: &ItemRef, run: Option<u64>, kind: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(item.clone()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

/// The creation stamp for `item`: a self-identified `issues.opened`
/// judged while run `run` is in flight — the intake path's pure half.
fn stamp(ts: &str, item: &ItemRef, run: u64, agent: Option<&str>) -> Span {
    let body = format!("follow-up opened by run {run}\n{MARKER}");
    let body =
        serde_json::json!({ "action": "opened", "issue": { "number": item.issue, "body": body } });
    let event = spiral_core::intake::WebhookEvent {
        event: "issues".into(),
        delivery: format!("delivery-{ts}-{run}"),
        signature: None,
        body: Some(body),
    };
    let provenance = creating_run(
        &event,
        MARKER,
        Some(RunFlight {
            run,
            agent: agent.map(str::to_string),
        }),
    )
    .expect("a stamped creation");
    let mut span = span(ts, item, None, "event_seen");
    provenance.apply_to(&mut span);
    span
}

/// Pitfall 1 (retroactive loss): the provenance is written on the new
/// task's very first span, so deleting or archiving the creating run's
/// whole record changes nothing — the task's own file still answers,
/// cold index and warm.
#[test]
fn provenance_survives_a_retroactively_deleted_run_record() {
    let home = TempHome::new("pitfall1");
    let store = home.store();
    // The creating run's own record on disk, before it created anything.
    store
        .append(&span(
            "2026-12-13T00:00:00Z",
            &item(FIRST),
            Some(452),
            "run_started",
        ))
        .unwrap();
    store
        .append(&span(
            "2026-12-13T00:01:00Z",
            &item(FIRST),
            Some(452),
            "run_finished",
        ))
        .unwrap();
    // The run creates the task: the stamp is on its first span.
    store
        .append(&stamp(
            "2026-12-13T00:05:00Z",
            &item(CREATED),
            452,
            Some("agent-1"),
        ))
        .unwrap();
    store
        .append(&span(
            "2026-12-13T00:06:00Z",
            &item(CREATED),
            Some(453),
            "queued",
        ))
        .unwrap();

    // The run's whole record — its item file, its fleet trail, its
    // everything — is deleted afterwards.
    let record = home.path.join("traces/masoudghanbarii__spiral/112.jsonl");
    assert!(record.exists(), "the creating run's record is on disk");
    fs::remove_file(&record).unwrap();

    // The link still answers, and the index never needed the record:
    let index = ProvenanceIndex::new();
    assert_eq!(
        index.lookup(&store, &item(CREATED)),
        Some(RunProvenance {
            created_by_run: Some(452),
            created_by_automation: Some("agent-1".into()),
        }),
        "the task's own spans carry the link without the run's record"
    );
    assert!(index.lookup(&store, &item(FIRST)).is_none());
    assert!(
        index.lookup(&store, &item(FIRST)).is_none(),
        "a miss is never cached"
    );
}

/// Pitfall 2 (multi-task linking): one run creating three tasks links
/// each task independently — no overwrite, no first-only stamping, and
/// the reverse mapping names all three.
#[test]
fn one_run_links_three_tasks_independently() {
    let home = TempHome::new("pitfall2");
    let store = home.store();
    let index = ProvenanceIndex::new();
    for (n, target) in [CREATED, SECOND, THIRD].iter().enumerate() {
        let task = item(target);
        let seen = stamp(
            &format!("2026-12-13T00:07:0{n}Z"),
            &task,
            452,
            Some("agent-1"),
        );
        store.append(&seen).unwrap();
        index.observe(&seen);
        // A further span of the task's own run lands after: it must not
        // move the creating run.
        store
            .append(&span(
                &format!("2026-12-13T00:08:0{n}Z"),
                &task,
                Some(460 + n as u64),
                "queued",
            ))
            .unwrap();
    }

    for target in [CREATED, SECOND, THIRD] {
        let task = item(target);
        let found = index.lookup(&store, &task).expect("each task answers");
        assert_eq!(found.created_by_run, Some(452), "{target}");
        assert_eq!(
            found.created_by_automation.as_deref(),
            Some("agent-1"),
            "{target}"
        );
    }
    let tasks = index.tasks_of(452);
    assert_eq!(tasks.len(), 3, "the run created three tasks: {tasks:?}");
    let names: std::collections::HashSet<String> = tasks.iter().map(ItemRef::to_string).collect();
    for target in [CREATED, SECOND, THIRD] {
        assert!(names.contains(target), "tasks_of names {target}");
    }
}

/// Pitfall 3 (cancelled run): after the creating run's record ends —
/// cancelled or otherwise gone from the queue — the task's link still
/// resolves to the run id and the automation name, and the view the
/// dashboard serves renders it without error.
#[test]
fn provenance_outlives_a_cancelled_creating_run() {
    let home = TempHome::new("pitfall3");
    let store = home.store();
    store
        .append(&stamp(
            "2026-12-13T00:09:00Z",
            &item(CREATED),
            452,
            Some("agent-2"),
        ))
        .unwrap();
    store
        .append(&span(
            "2026-12-13T00:10:00Z",
            &item(CREATED),
            Some(453),
            "queued",
        ))
        .unwrap();

    // The run is cancelled: its record stops (no run_finished, the slot
    // cleared), and the queue forgets the in-flight run entirely.
    let index = ProvenanceIndex::new();
    index.warm(&store).unwrap();
    let found = index.lookup(&store, &item(CREATED)).expect("still answers");
    assert_eq!(found.created_by_run, Some(452));
    assert_eq!(found.created_by_automation.as_deref(), Some("agent-2"));

    // The view the dashboard serves is the same fold, over the task's
    // own spans: the link renders, nothing else about the dead run does.
    let view = fold(&store.read_item(&item(CREATED)).spans);
    assert_eq!(view.created_by_run, Some(452));
    assert_eq!(view.created_by_automation.as_deref(), Some("agent-2"));
    let json = serde_json::to_value(&view).unwrap();
    assert_eq!(json["created_by_run"], serde_json::json!(452));
    assert_eq!(json["created_by_automation"], serde_json::json!("agent-2"));
}

/// Pitfall 4 (history scoping): the created task's timeline is its own
/// file and nothing more — the creating run's spans (and its many-span
/// history) never fold into the task's view.
#[test]
fn the_created_tasks_timeline_carries_only_its_own_spans() {
    let home = TempHome::new("pitfall4");
    let store = home.store();
    // Run 452's own history lives entirely on its item's file: many
    // spans, long after the task was created too.
    for (n, kind) in ["run_started", "model_retry", "run_finished"]
        .iter()
        .enumerate()
    {
        store
            .append(&span(
                &format!("2026-12-13T01:{n}0:00Z"),
                &item(FIRST),
                Some(452),
                kind,
            ))
            .unwrap();
    }
    // The created task: its stamp and its own run's spans.
    store
        .append(&stamp(
            "2026-12-13T01:30:00Z",
            &item(CREATED),
            452,
            Some("agent-1"),
        ))
        .unwrap();
    store
        .append(&span(
            "2026-12-13T01:31:00Z",
            &item(CREATED),
            Some(453),
            "queued",
        ))
        .unwrap();
    store
        .append(&span(
            "2026-12-13T01:32:00Z",
            &item(CREATED),
            Some(453),
            "run_started",
        ))
        .unwrap();

    let trace = store.read_item(&item(CREATED));
    assert_eq!(trace.parse_errors, 0);
    for span in &trace.spans {
        assert!(
            span.run.is_none() || span.run == Some(453),
            "the task's timeline carries its own runs only: {span:?}"
        );
        assert_eq!(
            span.item.as_ref().map(ItemRef::to_string).as_deref(),
            Some(CREATED)
        );
        assert!(
            span.kind != "run_finished",
            "the creating run's history never folds in: {span:?}"
        );
    }
    assert_eq!(trace.spans.len(), 3, "three of its own spans, not 452's");

    // The view answers the link and the task's own state — 452's
    // verdicts are not in it.
    let view = fold(&trace.spans);
    assert_eq!(view.created_by_run, Some(452));
    assert_eq!(view.state, Some(spiral_core::state::ItemState::Building));
}

/// The index is a cache the spans outrank: a stamp that lands after a
/// lookup is seen by the next one, and a keep-first observation never
/// lets a later span rewrite the creation link.
#[test]
fn the_index_stays_consistent_with_the_span_data() {
    let home = TempHome::new("cache");
    let store = home.store();
    let index = ProvenanceIndex::new();

    // A lookup before anything lands: no provenance, no caching of
    // that absence.
    assert!(index.lookup(&store, &item(CREATED)).is_none());
    assert!(index.is_empty(), "a miss is never cached");

    // The stamp lands after the lookup — in this process, through the
    // store's file. The next lookup sees it.
    store
        .append(&stamp(
            "2026-12-13T02:00:00Z",
            &item(CREATED),
            452,
            Some("agent-1"),
        ))
        .unwrap();
    let found = index.lookup(&store, &item(CREATED)).expect("seen now");
    assert_eq!(found.created_by_run, Some(452));
    assert_eq!(index.len(), 1);

    // A later observation — a re-queue, a stray stamp — never rewrites
    // the creation link (keep-first; issue #113).
    let mut stray = stamp("2026-12-13T02:01:00Z", &item(CREATED), 999, Some("other"));
    stray.kind = "queued".into();
    index.observe(&stray);
    let found = index.lookup(&store, &item(CREATED)).expect("still there");
    assert_eq!(found.created_by_run, Some(452), "first-carried wins");
    assert_eq!(
        found.created_by_automation.as_deref(),
        Some("agent-1"),
        "filled per field"
    );
    assert_eq!(index.len(), 1);
}

/// A cold index warms over the store with one scan: every stamped task
/// becomes an entry, unstamped ones stay out, and `tasks_of` answers
/// from it (the fast reverse mapping, issue #113).
#[test]
fn a_cold_index_warms_from_the_store_in_one_scan() {
    let home = TempHome::new("warm");
    let store = home.store();
    store
        .append(&stamp(
            "2026-12-13T02:30:00Z",
            &item(CREATED),
            452,
            Some("agent-1"),
        ))
        .unwrap();
    store
        .append(&span(
            "2026-12-13T02:31:00Z",
            &item(CREATED),
            Some(453),
            "queued",
        ))
        .unwrap();
    // A task the owner filed by hand: no provenance, no entry.
    store
        .append(&span(
            "2026-12-13T02:32:00Z",
            &item(FIRST),
            Some(460),
            "event_seen",
        ))
        .unwrap();

    let index = ProvenanceIndex::new();
    assert_eq!(index.warm(&store).unwrap(), 1, "only the stamped task");
    let found = index.lookup(&store, &item(CREATED)).expect("warmed answer");
    assert_eq!(found.created_by_run, Some(452));
    assert!(index.tasks_of(999).is_empty());
    assert_eq!(index.tasks_of(452).len(), 1);
}
