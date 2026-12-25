//! Regression tests for the live run view (issue #1516): the fleet
//! sidebar's live-run rows, the ownership gate, and the open-run
//! fallback chain.

use spiral_core::app::{update, AppState, Effect, Msg};
use spiral_core::live_runs::{
    owned_live_rows_from_runs, resolve_open, LiveRunRow, OpenRun, OwnershipRead,
};
use spiral_core::serde_json::json;
use spiral_core::supersession::Request;

/// The ownership gate (issue #1516): a live row renders only when the
/// session has a confirmed ownership read; pending = no rows.
#[test]
fn live_rows_gate_pending_ownership() {
    let runs = vec![json!({
        "run_id": "run-1",
        "repo": "spiral",
        "issue": 1516,
        "owner": "masoudghanbarii",
        "in_flight": true,
        "started_iso": "2026-12-25T10:00:00Z",
        "elapsed_s": 300,
    })];

    // Pending read: no rows render.
    let rows = owned_live_rows_from_runs(&runs, &OwnershipRead::Pending);
    assert!(rows.is_empty(), "pending read must render no rows");

    // Confirmed read with empty keys: no rows render.
    let rows = owned_live_rows_from_runs(&runs, &OwnershipRead::Confirmed(vec![]));
    assert!(rows.is_empty(), "empty confirmation renders no rows");

    // Confirmed read with the key: one row renders.
    let rows = owned_live_rows_from_runs(
        &runs,
        &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].item, "spiral#1516");
}

/// The open-run fallback chain (issue #1516): live pane first, run
/// record when stale or absent, routing when owned by another window.
#[test]
fn open_run_fallback_chain() {
    let rows = vec![LiveRunRow {
        run_id: "run-1".to_string(),
        item: "spiral#1516".to_string(),
        repo: "spiral".to_string(),
        issue: "1516".to_string(),
        started_iso: "2026-12-25T10:00:00Z".to_string(),
        elapsed_s: Some(300),
        agent: None,
        runner: None,
    }];

    // Live item: open the live pane.
    assert_eq!(
        resolve_open(&rows, "spiral#1516", None),
        OpenRun::LivePane("run-1".to_string())
    );

    // Stale item (not in rows): open the record.
    assert_eq!(
        resolve_open(&rows, "spiral#404", None),
        OpenRun::Record("spiral#404".to_string())
    );

    // Owned by another window: route the open.
    assert_eq!(
        resolve_open(&rows, "spiral#1516", Some("other-window")),
        OpenRun::RouteToOwner {
            owner: "other-window".to_string(),
            item: "spiral#1516".to_string(),
        }
    );
}

/// The fold wires the live-run load into the tick gate and answers the
/// message with the rows. This test verifies the message flow: the tick
/// pushes the load effect, the worker answers with the rows, and the
/// fold stores them.
#[test]
fn live_runs_load_and_answer_flow() {
    let mut state = AppState {
        focused: true,
        now: 100,
        last_live: 0,
        ..Default::default()
    };

    // Tick with live gate: pushes LoadLiveRuns effect.
    let effects = update(&mut state, Msg::Tick(100));
    assert!(
        effects.iter().any(|e| matches!(e, Effect::LoadLiveRuns(_))),
        "tick should push LoadLiveRuns when focused"
    );

    // Worker answers with rows.
    let rows = vec![LiveRunRow {
        run_id: "run-1".to_string(),
        item: "spiral#1516".to_string(),
        repo: "spiral".to_string(),
        issue: "1516".to_string(),
        started_iso: "2026-12-25T10:00:00Z".to_string(),
        elapsed_s: Some(300),
        agent: None,
        runner: None,
    }];
    let token = state.loads.live_runs.begin();
    update(
        &mut state,
        Msg::LiveRunsLoaded(Request::new(token, Ok(rows.clone()))),
    );

    // The fold stores the rows.
    assert_eq!(state.live_runs, Some(rows));

    // The load is settled.
    assert!(state.loads.live_runs.is_latest(token));
}
