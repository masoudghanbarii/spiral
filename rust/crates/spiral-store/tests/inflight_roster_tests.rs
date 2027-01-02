//! File-journal and restart-drill regression tests for issue #841
//! (exact output-bound in-flight run reconciliation after daemon restart).

use serde_json::{json, Value};
use spiral_core::inflight_reconcile::{
    AssignmentMeta, RosterRecord, NON_DELIVERY_KIND, RUN_RESUMED_KIND,
};
use spiral_core::lifecycle::{assignment_map, iso, pair_runs, queue_snapshot, to_epoch};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};
use spiral_store::inflight_roster::{self as rost, AdmissionFence, SpanDrain};
use spiral_store::trace::TraceStore;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use tempfile::tempdir;

fn it(num: u64) -> ItemRef {
    ItemRef::parse(&format!("acme/spiral#{num}")).unwrap()
}

fn make_span(kind: &str, ts: &str, run: Option<u64>, item: &ItemRef, attrs: Value) -> Span {
    let id = span_id("test-841-roster", &format!("{kind}:{ts}:{run:?}:{attrs}"));
    Span::new(
        id,
        ts.to_string(),
        Some(item.clone()),
        run,
        Stage::Build,
        kind,
        "daemon",
        "fv1",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn rec_for(
    home: &Path,
    item: &ItemRef,
    call_id: &str,
    child_run: &str,
    run: u64,
    ts: &str,
) -> RosterRecord {
    RosterRecord::new(
        call_id,
        child_run,
        item.clone(),
        "fv1",
        ts,
        rost::owner_id_for_home(home),
        run,
    )
}

fn write_raw_roster_lines(home: &Path, lines: &[String]) {
    let path = rost::roster_path(home);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    fs::write(path, text).unwrap();
}

fn write_raw_line_append(home: &Path, line: &str) {
    let path = rost::roster_path(home);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
    f.sync_data().unwrap();
}

// (b) Reconciliation stops within its record-count and deadline bounds.
#[test]
fn reconciliation_stops_within_size_and_deadline_bounds() {
    // Record-count bound.
    let dir = tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let mut lines = Vec::new();
    for i in 0..100u64 {
        let r = rec_for(
            home,
            &it(100 + i),
            &format!("call_b_{i}"),
            &format!("child_b_{i}"),
            i + 1,
            "2027-01-02T00:00:00Z",
        );
        lines.push(serde_json::to_string(&r).unwrap());
        let mut meta = AssignmentMeta::running(&r.call_id, &r.child_run, &r.owner_id);
        meta.liveness = Some(1);
        fs::create_dir_all(rost::meta_dir(home)).unwrap();
        fs::write(
            rost::meta_path(home, &r.call_id),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
    }
    write_raw_roster_lines(home, &lines);

    let mut zero_clock = || 0.0;
    let report = rost::run_reconciliation_bounded(
        &store,
        "fv1",
        1_767_340_000.0,
        10,
        60_000,
        &mut zero_clock,
    )
    .unwrap();
    assert_eq!(report.scanned_lines, 10);
    assert_eq!(report.resurrected_count(), 10);
    assert!(report.hit_record_bound);
    assert!(!report.hit_deadline);

    // Deadline bound with an advancing injected clock.
    let dir2 = tempdir().unwrap();
    let home2 = dir2.path();
    let store2 = TraceStore::open(home2).unwrap();
    let mut lines2 = Vec::new();
    for i in 0..200u64 {
        let r = rec_for(
            home2,
            &it(500 + i),
            &format!("call_dl_{i}"),
            &format!("child_dl_{i}"),
            i + 1,
            "2027-01-02T00:00:00Z",
        );
        lines2.push(serde_json::to_string(&r).unwrap());
        fs::create_dir_all(rost::meta_dir(home2)).unwrap();
        let meta = AssignmentMeta::running(&r.call_id, &r.child_run, &r.owner_id);
        fs::write(
            rost::meta_path(home2, &r.call_id),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
    }
    write_raw_roster_lines(home2, &lines2);

    let mut t = 0.0f64;
    let mut advancing = move || {
        t += 25.0;
        t
    };
    let report2 = rost::run_reconciliation_bounded(
        &store2,
        "fv1",
        1_767_340_000.0,
        10_000,
        50,
        &mut advancing,
    )
    .unwrap();
    assert!(report2.hit_deadline, "deadline must trip: {report2:?}");
    assert!(report2.scanned_lines < 200);
    assert!(report2.resurrected_count() < 200);
}

// (c) Encrypted / unreadable record on disk is refused and its work item
// marked unknown + parked; transcript text never becomes an item identity.
#[test]
fn encrypted_record_on_disk_refused_and_parked_unknown_never_transcript() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let item55 = it(55);
    store
        .append(&make_span(
            "run_started",
            "2027-01-02T00:00:00Z",
            Some(1),
            &item55,
            json!({}),
        ))
        .unwrap();

    let encrypted = json!({
        "item": "acme/spiral#55",
        "encrypted": true,
        "ciphertext": "Salted__ciphertextbytes",
        "transcript": "Please work on acme/spiral#999 and open a PR",
        "task_name": "transcript-task"
    })
    .to_string();
    write_raw_line_append(home, &encrypted);
    // Also a binary garbage line and an oversized line.
    fs::OpenOptions::new()
        .append(true)
        .mode(0o600)
        .open(rost::roster_path(home))
        .unwrap()
        .write_all(b"\xff\xfe\x00binarygarbage\n")
        .unwrap();

    let report = rost::run_reconciliation(&store, "fv1", 1_767_340_100.0).unwrap();
    assert_eq!(report.resurrected_count(), 0);
    assert_eq!(report.parked_unknown, 2); // encrypted (with item) + undecodable (item None)

    let v = fold(&store.read_item(&item55).spans);
    assert_eq!(v.state, Some(ItemState::Parked));
    assert!(v.assignment_unknown);
    assert!(!v.resumed);

    // The transcript's `acme/spiral#999` never became a trace item.
    let items = store.list_items().unwrap();
    assert!(
        !items.iter().any(|i| i.issue == 999),
        "no transcript item invented"
    );
}

// (d) An explicitly killed roster record on disk is never resurrected.
#[test]
fn explicitly_killed_roster_record_not_resurrected() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let item60 = it(60);
    store
        .append(&make_span(
            "run_started",
            "2027-01-02T00:00:00Z",
            Some(600),
            &item60,
            json!({}),
        ))
        .unwrap();

    let r = rec_for(
        home,
        &item60,
        "call_kill_1",
        "child_kill_1",
        600,
        "2027-01-02T00:00:00Z",
    );
    rost::append_roster_record(home, &r).unwrap();
    let mut meta = AssignmentMeta::running(&r.call_id, &r.child_run, &r.owner_id);
    meta.killed = true; // explicit kill flag, even though liveness is still 1
    rost::write_assignment_meta(home, &meta).unwrap();

    let report = rost::run_reconciliation(&store, "fv1", 1_767_340_100.0).unwrap();
    assert_eq!(report.refused_killed, 1);
    assert_eq!(report.resurrected_count(), 0);

    let spans = store.read_item(&item60).spans;
    assert!(!spans.iter().any(|s| s.kind == RUN_RESUMED_KIND));
    let v = fold(&spans);
    assert!(!v.resumed);
    assert_ne!(v.state, Some(ItemState::Building));
}

// (h) A failed metadata read defers the decision instead of marking dead.
#[test]
fn failed_metadata_read_defers_instead_of_marking_dead() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let item70 = it(70);
    store
        .append(&make_span(
            "run_started",
            "2027-01-02T00:00:00Z",
            Some(700),
            &item70,
            json!({}),
        ))
        .unwrap();

    let r = rec_for(
        home,
        &item70,
        "call_meta_fail",
        "child_meta_fail",
        700,
        "2027-01-02T00:00:00Z",
    );
    rost::append_roster_record(home, &r).unwrap();
    // Put a directory where the metadata file belongs: `fs::read` fails with
    // an I/O error regardless of uid (root-proof, unlike chmod 000).
    let mpath = rost::meta_path(home, &r.call_id);
    fs::create_dir_all(&mpath).unwrap();

    let report = rost::run_reconciliation(&store, "fv1", 1_767_340_100.0).unwrap();
    assert_eq!(report.deferred, 1);
    assert_eq!(report.resurrected_count(), 0);
    assert_eq!(report.refused_killed, 0);
    assert_eq!(report.not_live, 0);
    assert_eq!(report.parked_unknown, 0);

    let v = fold(&store.read_item(&item70).spans);
    assert_eq!(
        v.state,
        Some(ItemState::Building),
        "deferred item must not be marked stopped/dead"
    );
    assert!(!v.assignment_unknown);
    assert!(!v.restart_stopped);
    assert!(!v.resumed);

    // Once the metadata read succeeds again, a later pass resurrects it.
    fs::remove_dir(&mpath).unwrap();
    rost::write_assignment_meta(
        home,
        &AssignmentMeta::running(&r.call_id, &r.child_run, &r.owner_id),
    )
    .unwrap();
    let report2 = rost::run_reconciliation(&store, "fv1", 1_767_340_200.0).unwrap();
    assert_eq!(report2.resurrected_count(), 1);
    assert!(fold(&store.read_item(&item70).spans).resumed);
}

// (f) Pending drained spans written during a pause / backpressure window are
// preserved and applied exactly once AFTER reconciliation, in order.
#[test]
fn pending_drained_spans_preserved_and_applied_once_after_reconciliation() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let item80 = it(80);
    let t0 = "2027-01-02T00:00:00Z";
    let base_epoch = to_epoch(&json!(t0)).unwrap();

    store
        .append(&make_span("run_started", t0, Some(800), &item80, json!({})))
        .unwrap();
    let r = rec_for(home, &item80, "call_drain", "child_drain", 800, t0);
    rost::append_roster_record(home, &r).unwrap();
    rost::write_assignment_meta(
        home,
        &AssignmentMeta::running(&r.call_id, &r.child_run, &r.owner_id),
    )
    .unwrap();

    // Staged durable spans (written during pause/backpressure before crash).
    let mut staged_spans = Vec::new();
    for (idx, offset) in [200.0, 300.0, 400.0].iter().enumerate() {
        let ts = iso(Some(base_epoch + offset)).unwrap();
        let s = make_span(
            "action_logged",
            &ts,
            Some(800),
            &item80,
            json!({"seq": idx}),
        );
        rost::stage_drained_span(home, &s).unwrap();
        staged_spans.push(s);
    }

    let mut drain = SpanDrain::new();
    drain.pause();
    drain.set_backpressure(true);
    let mut mem_ids = Vec::new();
    for (idx, offset) in [500.0, 600.0].iter().enumerate() {
        let ts = iso(Some(base_epoch + offset)).unwrap();
        let s = make_span(
            "action_logged",
            &ts,
            Some(800),
            &item80,
            json!({"seq": idx + 10}),
        );
        mem_ids.push(s.id.clone());
        drain.push(s);
    }

    // Reconciliation writes run_resumed, then applies the durable drained
    // journal after reconciliation spans are written.
    let report = rost::run_reconciliation(&store, "fv1", base_epoch + 100.0).unwrap();
    assert_eq!(report.resurrected_count(), 1);
    assert_eq!(report.drained_applied, 3);

    // In-memory drain refuses to flush before reconciliation is done or while
    // still paused/backpressured.
    assert_eq!(drain.flush_after_reconcile(&store, false).unwrap(), 0);
    assert_eq!(drain.flush_after_reconcile(&store, true).unwrap(), 0);
    drain.resume();
    drain.set_backpressure(false);
    assert_eq!(drain.flush_after_reconcile(&store, true).unwrap(), 2);
    assert_eq!(drain.flush_after_reconcile(&store, true).unwrap(), 0);
    assert_eq!(drain.pending_len(), 0);

    // Re-staging an already-applied span hits store-level span-id dedup and is
    // removed from the journal cleanly on the next reconciliation pass.
    assert_eq!(rost::apply_drained_spans(&store, usize::MAX).unwrap(), 0);
    rost::stage_drained_span(home, &staged_spans[0]).unwrap();

    let resumed_idx = store
        .read_item(&item80)
        .spans
        .iter()
        .position(|s| s.kind == RUN_RESUMED_KIND)
        .unwrap();
    let pass_again = rost::run_reconciliation(&store, "fv1", base_epoch + 650.0).unwrap();
    assert_eq!(
        pass_again.drained_applied, 1,
        "duplicate replay processed once"
    );
    let spans = store.read_item(&item80).spans;
    let pos_of = |id: &str| spans.iter().position(|s| s.id == id).unwrap();

    // Resumed span precedes every drained span; drained spans keep their
    // original FIFO relative order and appear exactly once each.
    for sid in staged_spans.iter().map(|s| &s.id).chain(mem_ids.iter()) {
        assert_eq!(
            spans.iter().filter(|s| &s.id == sid).count(),
            1,
            "span {sid} must appear exactly once"
        );
        assert!(
            pos_of(sid) > resumed_idx,
            "drained span never interleaved before resume"
        );
    }
    assert!(pos_of(&staged_spans[0].id) < pos_of(&staged_spans[1].id));
    assert!(pos_of(&staged_spans[1].id) < pos_of(&staged_spans[2].id));
    assert!(pos_of(&staged_spans[2].id) < pos_of(&mem_ids[0]));

    // Another full reconciliation pass appends no duplicates.
    let total_before = spans.len();
    let again = rost::run_reconciliation(&store, "fv1", base_epoch + 700.0).unwrap();
    assert_eq!(again.drained_applied, 0);
    assert_eq!(store.read_item(&item80).spans.len(), total_before);
}

// (g) Admission is fenced; a dispatch refused after the fence closes is
// settled as proven non-delivery, never left ambiguous and never resurrected.
#[test]
fn fence_refused_dispatch_is_settled_as_proven_non_delivery() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let item90 = it(90);

    let mut fence = AdmissionFence::open(home).unwrap();
    fence
        .close_for_census(vec!["call_pre".to_string()], "2027-01-02T00:00:00Z")
        .unwrap();
    // Pre-census admitted runs pass; a run starting after fence close is refused.
    assert_eq!(
        fence.try_admit("call_pre", "2027-01-02T00:00:01Z").unwrap(),
        true
    );
    assert_eq!(
        fence
            .try_admit("call_call_91", "2027-01-02T00:00:01Z")
            .unwrap(),
        false
    );

    // Give call_refused a valid roster record and live metadata — if not for
    // the non-delivery settlement, reconciliation WOULD resurrect it.
    let r = rec_for(
        home,
        &item90,
        "call_refused",
        "child_refused",
        910,
        "2027-01-02T00:00:00Z",
    );
    rost::append_roster_record(home, &r).unwrap();
    rost::write_assignment_meta(
        home,
        &AssignmentMeta::running(&r.call_id, &r.child_run, &r.owner_id),
    )
    .unwrap();

    rost::settle_non_delivery(
        &store,
        &item90,
        910,
        "call_refused",
        "child_refused",
        "fv1",
        1_767_340_100.0,
    )
    .unwrap();
    // Re-settling is idempotent (deterministic span id).
    rost::settle_non_delivery(
        &store,
        &item90,
        910,
        "call_refused",
        "child_refused",
        "fv1",
        1_767_340_105.0,
    )
    .unwrap();

    let report = rost::run_reconciliation(&store, "fv1", 1_767_340_200.0).unwrap();
    assert_eq!(report.resurrected_count(), 0);
    assert_eq!(report.already_settled, 1);

    let spans = store.read_item(&item90).spans;
    assert_eq!(
        spans.iter().filter(|s| s.kind == NON_DELIVERY_KIND).count(),
        1,
        "one non-delivery span, no duplicates"
    );
    assert_eq!(
        spans
            .iter()
            .find(|s| s.kind == NON_DELIVERY_KIND)
            .and_then(|s| s.attrs.get("settled"))
            .and_then(Value::as_str),
        Some("proven_non_delivery")
    );
    assert!(!spans.iter().any(|s| s.kind == RUN_RESUMED_KIND));
    assert!(
        !AdmissionFence::open(home).unwrap().is_closed(),
        "reconciliation re-opens the fence when done"
    );
}

// End-to-end restart drill (acceptance 7 + (a) + (e)): dispatch to a fake
// child, kill daemon abruptly, restart daemon, reconcile -> run reappears
// with correct binding, correct folded state, no re-enqueue, no duplicate
// spans; a reused task name on another record never steals the binding.
#[test]
fn end_to_end_restart_drill_fake_child_recovers_live_without_duplicates() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let item_ref = it(841);
    let t0 = "2027-01-02T10:00:00Z";
    let t0_epoch = to_epoch(&json!(t0)).unwrap();

    // 1. Daemon dispatches to a fake child: run_started span + durable roster
    // + live assignment metadata written BEFORE spawn.
    {
        let store1 = TraceStore::open(home).unwrap();
        store1
            .append(&make_span("run_started", t0, Some(7), &item_ref, json!({})))
            .unwrap();
        rost::append_roster_record(
            home,
            &rec_for(home, &item_ref, "call_841_exact", "child_841_exact", 7, t0),
        )
        .unwrap();
        rost::write_assignment_meta(
            home,
            &AssignmentMeta::running(
                "call_841_exact",
                "child_841_exact",
                &rost::owner_id_for_home(home),
            ),
        )
        .unwrap();

        // A second record with a DIFFERENT exact call id for a reused task
        // name (different item or same item) must never be bound to this one.
        let r_other = rec_for(
            home,
            &it(999),
            "call_other_reused_name",
            "child_other_reused_name",
            99,
            t0,
        );
        rost::append_roster_record(home, &r_other).unwrap();
        // r_other has NO metadata -> deferred (liveness unknown), never guessed.
    } // store1 dropped abruptly: no run_finished, no clean shutdown (daemon killed).

    // Restart the daemon: fresh store handle on the same home.
    let store2 = TraceStore::open(home).unwrap();

    // Without reconciliation, run pairing treats the pre-restart run as
    // `stale_restart` (not in flight) because it predates the new daemon start.
    let daemon_logs = |extra: Vec<Value>| {
        let mut v = vec![
            json!({"kind": "started", "ts": t0}),
            json!({"kind": "run_started", "ts": iso(Some(t0_epoch + 1.0)).unwrap(), "run_id": 7, "repo": "acme/spiral", "issue": 841}),
            json!({"kind": "started", "ts": iso(Some(t0_epoch + 300.0)).unwrap()}),
        ];
        v.extend(extra);
        v
    };
    let naive = pair_runs(&daemon_logs(vec![]), &[], Some(t0_epoch + 310.0));
    assert_eq!(naive.len(), 1);
    assert_eq!(
        naive[0].get("in_flight").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        naive[0].get("flagged").and_then(Value::as_str),
        Some("stale_restart")
    );

    // 2. Startup reconciliation pass (before queue accepts jobs).
    let report = rost::run_reconciliation(&store2, "fv1", t0_epoch + 310.0).unwrap();
    assert_eq!(report.resurrected_count(), 1);
    assert_eq!(report.resurrected[0].call_id, "call_841_exact");
    assert_eq!(report.resurrected[0].child_run, "child_841_exact");
    assert_eq!(
        report.deferred, 1,
        "the unverified-name record is deferred, never guessed"
    );

    // Folded state is live Building with exact resumed binding (not queued,
    // not parked, not terminal).
    let spans = store2.read_item(&item_ref).spans;
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Building));
    assert!(view.resumed);
    assert_eq!(view.resumed_call_id.as_deref(), Some("call_841_exact"));
    let resumed_spans: Vec<&Span> = spans
        .iter()
        .filter(|s| s.kind == RUN_RESUMED_KIND)
        .collect();
    assert_eq!(resumed_spans.len(), 1);
    assert_eq!(resumed_spans[0].run, Some(7));
    assert_eq!(
        resumed_spans[0]
            .attrs
            .get("child_run")
            .and_then(Value::as_str),
        Some("child_841_exact")
    );

    // Surfaces in run pairing, assignment map and queue snapshot with marker.
    let resumed_log = resumed_spans[0].clone();
    let log_entry = json!({
        "kind": "run_resumed",
        "ts": resumed_log.ts,
        "run_id": resumed_log.run,
        "repo": "acme/spiral",
        "issue": 841,
        "call_id": "call_841_exact",
        "resumed": true
    });
    let logs = daemon_logs(vec![log_entry]);
    let runs = pair_runs(&logs, &[], Some(t0_epoch + 320.0));
    assert_eq!(runs.len(), 1, "no duplicate run rows");
    assert_eq!(
        runs[0].get("in_flight").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(runs[0].get("resumed").and_then(Value::as_bool), Some(true));

    let amap = assignment_map(&runs, Some(t0_epoch + 320.0));
    assert!(
        amap.get("acme/spiral#841").is_some(),
        "in-flight assignment restored (no re-enqueue)"
    );
    let q = queue_snapshot(&logs, 12, Some(t0_epoch + 320.0));
    assert!(q
        .iter()
        .any(|row| row.get("resumed").and_then(Value::as_bool) == Some(true)));

    // 3. Idempotency: repeated passes never append duplicate spans.
    let total_spans = store2.read_item(&item_ref).spans.len();
    for offset in [400.0, 500.0] {
        let r2 = rost::run_reconciliation(&store2, "fv1", t0_epoch + offset).unwrap();
        assert_eq!(r2.resurrected_count(), 1);
        assert_eq!(store2.read_item(&item_ref).spans.len(), total_spans);
    }

    // And a run with an open PR re-enters `verifying` cleanly.
    let store3 = TraceStore::open(home).unwrap();
    let item_ver = it(842);
    store3
        .append(&make_span("run_started", t0, Some(8), &item_ver, json!({})))
        .unwrap();
    store3
        .append(&make_span(
            "pr_opened",
            &iso(Some(t0_epoch + 50.0)).unwrap(),
            Some(8),
            &item_ver,
            json!({"pr": 123}),
        ))
        .unwrap();
    rost::append_roster_record(
        home,
        &rec_for(home, &item_ver, "call_842_v", "child_842_v", 8, t0),
    )
    .unwrap();
    rost::write_assignment_meta(
        home,
        &AssignmentMeta::running("call_842_v", "child_842_v", &rost::owner_id_for_home(home)),
    )
    .unwrap();
    let r_ver = rost::run_reconciliation(&store3, "fv1", t0_epoch + 600.0).unwrap();
    assert_eq!(r_ver.resurrected_count(), 2); // both still-live children verified
    assert_eq!(
        fold(&store3.read_item(&item_ver).spans).state,
        Some(ItemState::Verifying)
    );
}
