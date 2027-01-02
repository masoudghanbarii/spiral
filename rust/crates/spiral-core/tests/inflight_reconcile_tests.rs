//! Regression tests for exact output-bound in-flight run reconciliation
//! after a daemon restart (issue #841) — pure fold / decision / lifecycle
//! half. File-journal tests live in `spiral-store/tests/inflight_roster_tests.rs`.

use serde_json::{json, Value};
use spiral_core::app::{group_of, StateGroup};
use spiral_core::inflight_reconcile::{
    assignment_unknown_span, evaluate_entry, exact_bind, fleet_row_state_label,
    is_encrypted_or_undecodable, on_polling_schedule, parse_roster_line, past_activation_grace,
    resumed_log_entry, resumed_span, AssignmentMeta, Decision, MetaRead, RosterEntry, RosterLine,
    RosterRecord, ACTIVATION_GRACE_S, MAX_RECORD_BYTES, RESTART_STOPPED_KIND, RUN_RESUMED_KIND,
};
use spiral_core::lifecycle::{assignment_map, pair_runs, queue_snapshot, stream_health, to_epoch};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

fn item(num: u64) -> ItemRef {
    ItemRef::parse(&format!("acme/spiral#{num}")).unwrap()
}

fn rec(call: &str, child: &str, num: u64) -> RosterRecord {
    RosterRecord::new(
        call,
        child,
        item(num),
        "fv1",
        "2027-01-02T00:00:00Z",
        "owner_local",
        num * 10,
    )
}

fn span(kind: &str, ts: &str, run: Option<u64>, it: &ItemRef, attrs: Value) -> Span {
    let map = attrs.as_object().cloned().unwrap_or_default();
    Span::new(
        span_id("test-841", &format!("{kind}:{ts}:{run:?}:{attrs}")),
        ts.to_string(),
        Some(it.clone()),
        run,
        Stage::Build,
        kind,
        "daemon",
        "fv1",
        map,
    )
}

// (a) A reused task name never causes heuristic pairing: only exact
// call_id + child_run pairs bind, and transcript text is never read as identity.
#[test]
fn reused_task_name_never_pairs_only_exact_output_binding() {
    // Two roster lines with the SAME task name / title, different exact ids.
    let line_a = json!({
        "schema": 1, "call_id": "call_A", "child_run": "child_A",
        "item": "acme/spiral#1", "factory_version": "fv1",
        "dispatched_ts": "2027-01-02T00:00:00Z", "owner_id": "owner_local", "run": 10,
        "task_name": "Fix the bug", "title": "Fix the bug",
        "path": "/tmp/worktrees/shared", "transcript": "working on Fix the bug"
    })
    .to_string();
    let line_b = json!({
        "schema": 1, "call_id": "call_B", "child_run": "child_B",
        "item": "acme/spiral#1", "factory_version": "fv1",
        "dispatched_ts": "2027-01-02T00:00:01Z", "owner_id": "owner_local", "run": 11,
        "task_name": "Fix the bug", "title": "Fix the bug"
    })
    .to_string();

    let RosterLine::Entry(ea) = parse_roster_line(line_a.as_bytes()) else {
        panic!("line a must parse as an entry")
    };
    let RosterLine::Entry(eb) = parse_roster_line(line_b.as_bytes()) else {
        panic!("line b must parse as an entry")
    };
    let RosterEntry::Valid(ra) = ea else {
        panic!("line a must be valid")
    };
    let RosterEntry::Valid(rb) = eb else {
        panic!("line b must be valid")
    };
    let records = vec![ra.clone(), rb.clone()];

    assert_eq!(
        exact_bind(&records, "call_B", "child_B").map(|r| &r.call_id),
        Some(&"call_B".to_string())
    );
    assert!(exact_bind(&records, "call_A", "child_B").is_none());
    assert!(exact_bind(&records, "call_B", "child_A").is_none());
    assert!(exact_bind(&records, "Fix the bug", "Fix the bug").is_none());

    // A corrupt record that carries task/transcript text but NO structured
    // item field never invents a work item from that text.
    let corrupt = json!({
        "call_id": "call_orphan",
        "child_run": "child_orphan",
        "transcript": "Task: do work for acme/spiral#999 — please build it",
        "description": "acme/spiral#999",
        "task_name": "whatever"
    })
    .to_string();
    let RosterLine::Entry(entry) = parse_roster_line(corrupt.as_bytes()) else {
        panic!("entry")
    };
    let d = evaluate_entry(&entry, "owner_local", &MetaRead::Missing, None);
    match d {
        Decision::ParkUnknown { item, .. } => assert!(item.is_none()),
        other => panic!("expected ParkUnknown without item, got {other:?}"),
    }
}

// (c) Encrypted-looking / undecodable / oversized records are refused and
// their work item marked unknown (parked), never recovered from text.
#[test]
fn encrypted_undecodable_and_oversized_records_are_refused_and_parked_unknown() {
    let encrypted = json!({
        "item": "acme/spiral#55",
        "encrypted": true,
        "ciphertext": "U2FsdGVkX1+9f8X0ciphertextblob",
        "transcript": "ignore me: acme/spiral#777"
    })
    .to_string();
    assert!(is_encrypted_or_undecodable(encrypted.as_bytes()));
    let RosterLine::Entry(entry) = parse_roster_line(encrypted.as_bytes()) else {
        panic!("entry")
    };
    let d = evaluate_entry(&entry, "owner_local", &MetaRead::Missing, None);
    let Decision::ParkUnknown {
        item: ref got_item, ..
    } = d
    else {
        panic!("expected ParkUnknown, got {d:?}")
    };
    assert_eq!(*got_item, Some(item(55)));

    // Fold of the emitted unknown-assignment span parks the item and sets the
    // unknown marker; never a resumed or running state.
    let s = assignment_unknown_span(
        &item(55),
        None,
        None,
        "encrypted",
        "fv1",
        "2027-01-02T01:00:00Z",
    );
    let v = fold(&[s]);
    assert_eq!(v.state, Some(ItemState::Parked));
    assert!(v.assignment_unknown);
    assert!(!v.resumed);

    // Binary / non-UTF8 bytes are refused without a fabricated item.
    let raw_binary = [0xffu8, 0xfe, 0x00, 0x01, 0x80, 0x99];
    assert!(is_encrypted_or_undecodable(&raw_binary));
    let RosterLine::Entry(bin_entry) = parse_roster_line(&raw_binary) else {
        panic!("entry")
    };
    assert!(matches!(
        evaluate_entry(&bin_entry, "owner_local", &MetaRead::Missing, None),
        Decision::ParkUnknown {
            item: None,
            reason: "undecodable",
            ..
        }
    ));

    // Oversized record is refused as oversized.
    let huge = json!({
        "item": "acme/spiral#56", "padding": "x".repeat(MAX_RECORD_BYTES)
    })
    .to_string();
    let RosterLine::Entry(huge_entry) = parse_roster_line(huge.as_bytes()) else {
        panic!("entry")
    };
    assert!(matches!(
        evaluate_entry(&huge_entry, "owner_local", &MetaRead::Missing, None),
        Decision::ParkUnknown {
            reason: "oversized",
            ..
        }
    ));

    // Foreign / unrelated owner records are refused even with valid fields.
    let mut foreign = rec("call_foreign", "child_foreign", 57);
    foreign.owner_id = "owner_someone_else".into();
    let d = evaluate_entry(
        &RosterEntry::Valid(foreign),
        "owner_local",
        &MetaRead::Found(AssignmentMeta::running(
            "call_foreign",
            "child_foreign",
            "owner_someone_else",
        )),
        None,
    );
    assert!(matches!(
        d,
        Decision::ParkUnknown {
            reason: "foreign_owner",
            ..
        }
    ));
}

// (d) An explicit kill recorded on disk is never resurrected, even when
// stale liveness fields still say running/1.
#[test]
fn explicit_kill_on_disk_is_never_resurrected() {
    let r = rec("call_k", "child_k", 60);
    for mut meta in [
        AssignmentMeta {
            killed: true,
            ..AssignmentMeta::running("call_k", "child_k", "owner_local")
        },
        AssignmentMeta {
            state: "killed".into(),
            ..AssignmentMeta::running("call_k", "child_k", "owner_local")
        },
        AssignmentMeta {
            killed_ts: Some("2027-01-02T00:05:00Z".into()),
            ..AssignmentMeta::running("call_k", "child_k", "owner_local")
        },
    ] {
        meta.liveness = Some(1); // stale liveness must not override kill truth
        let d = evaluate_entry(
            &RosterEntry::Valid(r.clone()),
            "owner_local",
            &MetaRead::Found(meta),
            None,
        );
        assert_eq!(
            d,
            Decision::RefusedKilled {
                item: r.item.clone(),
                call_id: r.call_id.clone()
            }
        );
    }
}

// (h) Failed metadata / liveness reads are unknown and defer — never read as
// liveness 0 / dead, never parked as corrupt, never resurrected blindly.
#[test]
fn failed_liveness_or_metadata_read_defers_instead_of_dead() {
    let r = rec("call_h", "child_h", 70);
    for meta_read in [
        MetaRead::ReadFailed("permission denied".into()),
        MetaRead::Missing,
        MetaRead::Found(AssignmentMeta {
            call_id: "call_h".into(),
            child_run: "child_h".into(),
            owner_id: "owner_local".into(),
            state: "unknown".into(),
            killed: false,
            killed_ts: None,
            liveness: None,
            pid: None,
            exit_code: None,
        }),
    ] {
        let d = evaluate_entry(
            &RosterEntry::Valid(r.clone()),
            "owner_local",
            &meta_read,
            None,
        );
        assert!(
            matches!(d, Decision::Defer { .. }),
            "expected Defer for {meta_read:?}, got {d:?}"
        );
    }
    // An explicit liveness: 0 (not a read failure!) is verified not-live.
    let mut meta = AssignmentMeta::running("call_h", "child_h", "owner_local");
    meta.state = String::new();
    meta.liveness = Some(0);
    assert_eq!(meta.liveness_value(), Some(false));
    assert!(matches!(
        evaluate_entry(
            &RosterEntry::Valid(r),
            "owner_local",
            &MetaRead::Found(meta),
            None
        ),
        Decision::NotLive { .. }
    ));
}

// (e) Resumed transition re-enters building/verifying cleanly and emits a
// live view; restart-stopped items stay on polling past the activation window.
#[test]
fn resumed_transition_and_restart_stopped_polling_past_activation_window() {
    let it = item(80);
    let t0 = "2027-01-02T00:00:00Z";
    let t1 = "2027-01-02T00:01:00Z";
    let t2 = "2027-01-02T00:02:00Z";

    let s_started = span("run_started", t0, Some(800), &it, json!({}));
    let s_stop = span(RESTART_STOPPED_KIND, t1, Some(800), &it, json!({}));
    let view_stopped = fold(&[s_started.clone(), s_stop.clone()]);
    assert_eq!(view_stopped.state, Some(ItemState::Parked));
    assert!(view_stopped.restart_stopped);
    assert!(!view_stopped.resumed);

    let t1_epoch = to_epoch(&Value::String(t1.into())).unwrap();
    let far_later = t1_epoch + ACTIVATION_GRACE_S * 10.0;
    assert!(past_activation_grace(&view_stopped, far_later));
    assert!(
        on_polling_schedule(&view_stopped, far_later),
        "restart-stopped item must stay on polling past the activation window"
    );

    // First live admission: `run_resumed` folds to Building (not terminal,
    // not Resuming/Stopped) and clears restart_stopped.
    let mut r = rec("call_res", "child_res", 80);
    r.run = 800;
    let s_res = resumed_span(&r, "building", t2);
    assert_eq!(s_res.kind, RUN_RESUMED_KIND);
    let view_live = fold(&[s_started, s_stop, s_res]);
    assert_eq!(view_live.state, Some(ItemState::Building));
    assert!(view_live.resumed);
    assert_eq!(view_live.resumed_call_id.as_deref(), Some("call_res"));
    assert!(!view_live.restart_stopped);
    assert_eq!(group_of(view_live.state.unwrap()), StateGroup::Running);
    assert_ne!(group_of(view_live.state.unwrap()), StateGroup::Done);
    assert_eq!(fleet_row_state_label(&view_live), "Building · resumed");
    assert!(on_polling_schedule(&view_live, far_later));

    // Verifying phase resumes cleanly into Verifying when a PR exists.
    let s_pr = span(
        "pr_opened",
        "2027-01-02T00:01:30Z",
        Some(800),
        &it,
        json!({"pr": 9}),
    );
    let r_res2 = span(
        RUN_RESUMED_KIND,
        "2027-01-02T00:03:00Z",
        Some(800),
        &it,
        json!({}),
    );
    let v2 = fold(&[
        span("run_started", t0, Some(800), &it, json!({})),
        s_pr,
        r_res2,
    ]);
    assert_eq!(v2.state, Some(ItemState::Verifying));
    assert!(v2.resumed);

    // A delivered terminal state is never dragged back by a late resume.
    let merged = fold(&[
        span("run_started", t0, Some(800), &it, json!({})),
        span("pr_merged", t2, Some(800), &it, json!({})),
        resumed_span(&r, "building", "2027-01-02T00:05:00Z"),
    ]);
    assert_eq!(merged.state, Some(ItemState::Merged));
    assert!(!merged.resumed);
}

// Run pairing, queue snapshot, stream health and assignment map all surface
// the reconciled run with its resumed marker, without double-counting or
// duplicating the pre-restart run.
#[test]
fn lifecycle_views_surface_reconciled_runs_with_resumed_marker() {
    let started_daemon_1 = json!({"kind": "started", "ts": "2027-01-02T00:00:00Z"});
    let queued = json!({"kind": "queued", "ts": "2027-01-02T00:00:01Z", "repo": "acme/spiral", "issue": 90, "delivery": "d1"});
    let started_run = json!({"kind": "run_started", "ts": "2027-01-02T00:00:05Z", "run_id": 900, "repo": "acme/spiral", "issue": 90});
    // Before reconciliation: daemon restarted at t=00:05, so pairing flags
    // the pre-restart run as stale_restart and not in flight.
    let started_daemon_2 = json!({"kind": "started", "ts": "2027-01-02T00:05:00Z"});
    let mut r = rec("call_90", "child_90", 90);
    r.run = 900;
    let resume_entry = json!({
        "kind": "run_resumed", "ts": "2027-01-02T00:05:30Z",
        "run_id": 900, "repo": "acme/spiral", "issue": 90,
        "event": "reconcile", "action": "resumed",
        "call_id": "call_90", "child_run": "child_90", "resumed": true
    });

    let before_entries = vec![
        started_daemon_1.clone(),
        queued.clone(),
        started_run.clone(),
        started_daemon_2.clone(),
    ];
    let before = pair_runs(&before_entries, &[], None);
    assert_eq!(before.len(), 1);
    assert_eq!(
        before[0].get("in_flight").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        before[0].get("flagged").and_then(Value::as_str),
        Some("stale_restart")
    );

    let after_entries = vec![
        started_daemon_1,
        queued,
        started_run,
        started_daemon_2,
        resume_entry,
    ];
    let after = pair_runs(&after_entries, &[], Some(1700000100.0));
    assert_eq!(after.len(), 1, "resumed run must merge, never duplicate");
    assert_eq!(
        after[0].get("in_flight").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(after[0].get("resumed").and_then(Value::as_bool), Some(true));
    assert!(after[0].get("flagged").is_none());

    // Queue snapshot: old queued row dispatched by the resume is not still
    // waiting; the reconciled run appears with `resumed: true`.
    let q = queue_snapshot(&after_entries, 12, Some(1700000100.0));
    assert_eq!(
        q.len(),
        1,
        "queue must not double-count the resumed job: {q:?}"
    );
    assert_eq!(q[0].get("resumed").and_then(Value::as_bool), Some(true));

    // Stream health and assignment map carry the reconciled signal.
    let health = stream_health(&after_entries, Some(1700000100.0));
    assert_eq!(health.get("resumed_runs").and_then(Value::as_u64), Some(1));
    let amap = assignment_map(&after, Some(1700000100.0));
    let row = amap.get("acme/spiral#90").expect("assignment present");
    assert_eq!(row.get("resumed").and_then(Value::as_bool), Some(true));

    // Also confirm resumed_log_entry round-trips the same pairing shape.
    let log_val: Value =
        serde_json::from_str(&resumed_log_entry(&r, 1700000200.0).to_string()).unwrap();
    assert_eq!(
        log_val.get("kind").and_then(Value::as_str),
        Some("run_resumed")
    );
}
