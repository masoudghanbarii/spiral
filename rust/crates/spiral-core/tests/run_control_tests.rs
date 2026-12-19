//! Run-control plan tests (issue #339) — the pure lifecycle gate the
//! pause/resume/cancel endpoints consult, and the span they record:
//!
//!   - [`plan`]: pause needs an in-flight run (queued/building/
//!     verifying), resume and cancel accept any live state, and every
//!     terminal state refuses all three commands;
//!   - [`latest_run`]: the run number the span echoes;
//!   - [`control_span`]: the trail record — kind per command, the
//!     command/actor/reason/lease attrs, the run number, and the
//!     truncated actor and reason.
//!
//! The six failure modes the issue names are covered where they live:
//! stale-lease recovery and cache expiry in the module's own tests
//! (pure), cancel timeout / session migration / workspace cleanup /
//! mid-turn cancellation in the edge-layer contract tests.

use spiral_core::run_control::{
    command_kind, command_name, control_span, latest_command, latest_run, parse_command, plan,
    Rejection, RunCommand,
};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::state::{fold, ItemState};

/// One span of one item's trace; `attrs` merged in. The ts strings are
/// all distinct, so store order equals the order the tests spell.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}:{run:?}:{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Run,
        kind,
        "test",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The spans of an item whose run is in flight — queued, started,
/// building: the state pause, resume and cancel all accept.
fn in_flight(item: &str, run: u64) -> Vec<Span> {
    vec![
        span(
            item,
            Some(run),
            "2026-12-19T10:00:00Z",
            "event_seen",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            "2026-12-19T10:00:05Z",
            "queued",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            "2026-12-19T10:00:10Z",
            "run_started",
            serde_json::json!({}),
        ),
    ]
}

/// The spans of an item whose run finished in `status` — the trail the
/// runner leaves when a run closes.
fn finished(item: &str, run: u64, status: &str) -> Vec<Span> {
    let mut spans = in_flight(item, run);
    spans.push(span(
        item,
        Some(run),
        "2026-12-19T10:05:00Z",
        "run_finished",
        serde_json::json!({"status": status}),
    ));
    spans
}

#[test]
fn pause_of_an_in_flight_run_is_permitted() {
    let spans = in_flight("spiral/lifecycle#339", 7);
    assert_eq!(plan(&spans, RunCommand::Pause), Ok(()));
}

#[test]
fn queued_item_accepts_pause() {
    let spans = vec![span(
        "spiral/lifecycle#339",
        Some(3),
        "2026-12-19T10:00:00Z",
        "queued",
        serde_json::json!({}),
    )];
    assert_eq!(plan(&spans, RunCommand::Pause), Ok(()));
}

#[test]
fn pause_of_a_seen_item_is_not_in_flight() {
    let spans = vec![span(
        "spiral/lifecycle#339",
        None,
        "2026-12-19T10:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    assert_eq!(plan(&spans, RunCommand::Pause), Err(Rejection::NotInFlight));
}

#[test]
fn resume_and_cancel_accept_the_in_flight_states() {
    let spans = in_flight("spiral/lifecycle#339", 7);
    assert_eq!(plan(&spans, RunCommand::Resume), Ok(()));
    assert_eq!(plan(&spans, RunCommand::Cancel), Ok(()));
}

#[test]
fn every_terminal_state_refuses_every_command() {
    // Each entry: a trace whose fold lands on the named terminal state,
    // spelled with the kinds the fold really reads.
    let traces: Vec<(&str, Vec<Span>)> = vec![
        (
            "merged",
            vec![
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:00Z",
                    "queued",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:05Z",
                    "pr_merged",
                    serde_json::json!({"pr": 5}),
                ),
            ],
        ),
        (
            "released",
            vec![
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:00Z",
                    "queued",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:05Z",
                    "pr_merged",
                    serde_json::json!({"pr": 5}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:10Z",
                    "release_published",
                    serde_json::json!({"tag": "v1"}),
                ),
            ],
        ),
        (
            "closed",
            vec![span(
                "spiral/lifecycle#339",
                None,
                "2026-12-19T10:00:00Z",
                "issue_closed",
                serde_json::json!({}),
            )],
        ),
        ("failed", finished("spiral/lifecycle#339", 9, "failed")),
        (
            "parked",
            vec![
                span(
                    "spiral/lifecycle#339",
                    None,
                    "2026-12-19T10:00:00Z",
                    "event_seen",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    None,
                    "2026-12-19T10:00:05Z",
                    "parked",
                    serde_json::json!({}),
                ),
            ],
        ),
        (
            "rolled_back",
            vec![
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:00Z",
                    "queued",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:05Z",
                    "pr_merged",
                    serde_json::json!({"pr": 5}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:10Z",
                    "rolled_back",
                    serde_json::json!({}),
                ),
            ],
        ),
        (
            "answered",
            vec![
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:00Z",
                    "queued",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:05Z",
                    "run_started",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    Some(9),
                    "2026-12-19T10:00:10Z",
                    "run_finished",
                    serde_json::json!({"status": "success"}),
                ),
            ],
        ),
        (
            "archived",
            vec![
                span(
                    "spiral/lifecycle#339",
                    None,
                    "2026-12-19T10:00:00Z",
                    "event_seen",
                    serde_json::json!({}),
                ),
                span(
                    "spiral/lifecycle#339",
                    None,
                    "2026-12-19T10:00:05Z",
                    "archived",
                    serde_json::json!({}),
                ),
            ],
        ),
    ];
    for (name, spans) in &traces {
        // Sanity: the trace really folds to the named state.
        let state = fold(spans).state;
        assert_eq!(state.as_ref().map(ItemState::as_name), Some(*name));
        for command in [RunCommand::Pause, RunCommand::Resume, RunCommand::Cancel] {
            assert!(
                plan(spans, command).is_err(),
                "command {} on a {name} item must be refused",
                command_name(command)
            );
        }
    }
}

#[test]
fn an_empty_trace_refuses_every_command() {
    for command in [RunCommand::Pause, RunCommand::Resume, RunCommand::Cancel] {
        assert_eq!(plan(&[], command), Err(Rejection::NoRun));
    }
}

#[test]
fn rejection_codes_are_the_api_spellings() {
    assert_eq!(Rejection::NoRun.code(), "no_run");
    assert_eq!(
        Rejection::RunFinished { state: None }.code(),
        "run_finished"
    );
    assert_eq!(Rejection::NotInFlight.code(), "not_in_flight");
}

#[test]
fn latest_run_reads_the_traces_last_run() {
    let spans = in_flight("spiral/lifecycle#339", 7);
    assert_eq!(latest_run(&spans), Some(7));
    assert_eq!(latest_run(&[]), None);
    let none = vec![span(
        "spiral/lifecycle#339",
        None,
        "2026-12-19T10:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    assert_eq!(latest_run(&none), None);
}

#[test]
fn the_recorded_span_carries_the_command_and_the_actors() {
    let item: spiral_core::span::ItemRef = "spiral/lifecycle#339".parse().unwrap();
    let ts = 1766140800.0_f64;
    let span = control_span(
        &item,
        ts,
        RunCommand::Cancel,
        Some(7),
        Some("  operator  "),
        Some("  stop it now  "),
        Some(" lease-1 "),
    );
    assert_eq!(span.kind, "run_cancelled");
    assert_eq!(
        span.attrs.get("command").and_then(|v| v.as_str()),
        Some("cancel")
    );
    assert_eq!(span.attrs.get("run").and_then(|v| v.as_u64()), Some(7));
    assert_eq!(
        span.attrs.get("actor").and_then(|v| v.as_str()),
        Some("operator")
    );
    assert_eq!(
        span.attrs.get("reason").and_then(|v| v.as_str()),
        Some("stop it now")
    );
    assert_eq!(
        span.attrs.get("lease_id").and_then(|v| v.as_str()),
        Some("lease-1")
    );
    assert_eq!(span.item, Some(item));
    assert_eq!(span.source, "spiral");
}

#[test]
fn the_span_omits_the_absent_actors_and_truncates_the_long_ones() {
    let item: spiral_core::span::ItemRef = "spiral/lifecycle#339".parse().unwrap();
    let span = control_span(
        &item,
        1766140800.0,
        RunCommand::Pause,
        None,
        None,
        None,
        None,
    );
    assert_eq!(span.kind, "run_paused");
    assert_eq!(span.attrs.get("actor"), None);
    assert_eq!(span.attrs.get("reason"), None);
    assert_eq!(span.attrs.get("lease_id"), None);
    assert_eq!(span.attrs.get("run"), None);

    let long_actor = "a".repeat(300);
    let long_reason = "b".repeat(600);
    let span = control_span(
        &item,
        1766140800.0,
        RunCommand::Resume,
        None,
        Some(&long_actor),
        Some(&long_reason),
        None,
    );
    assert_eq!(
        span.attrs
            .get("actor")
            .and_then(|v| v.as_str())
            .map(str::len),
        Some(200)
    );
    assert_eq!(
        span.attrs
            .get("reason")
            .and_then(|v| v.as_str())
            .map(str::len),
        Some(500)
    );
}

#[test]
fn command_kinds_and_names_round_trip() {
    for (command, kind, name) in [
        (RunCommand::Pause, "run_paused", "pause"),
        (RunCommand::Resume, "run_resumed", "resume"),
        (RunCommand::Cancel, "run_cancelled", "cancel"),
    ] {
        assert_eq!(command_kind(command), kind);
        assert_eq!(command_name(command), name);
        assert_eq!(parse_command(name), Some(command));
    }
    assert_eq!(parse_command("stop"), None);
}

#[test]
fn the_fold_ignores_the_command_kinds_today() {
    // The commands steer the runner; they do not rewrite the item's
    // state (the append-only fold keeps reading the run's own trail).
    let mut spans = in_flight("spiral/lifecycle#339", 7);
    let item: spiral_core::span::ItemRef = "spiral/lifecycle#339".parse().unwrap();
    let pause = control_span(
        &item,
        1766140810.0,
        RunCommand::Pause,
        Some(7),
        None,
        None,
        None,
    );
    spans.push(pause);
    assert_eq!(fold(&spans).state, Some(ItemState::Building));
}

#[test]
fn latest_command_reads_the_trails_newest_lifecycle_span() {
    let item: spiral_core::span::ItemRef = "spiral/lifecycle#339".parse().unwrap();
    let control =
        |ts: f64, command: RunCommand| control_span(&item, ts, command, Some(7), None, None, None);

    // No lifecycle span on the trail: nothing recorded to steer.
    let plain = in_flight("spiral/lifecycle#339", 7);
    assert_eq!(latest_command(&plain), None);
    assert_eq!(latest_command(&[]), None);

    // A pause is the newest (and only) command on the trail.
    let mut spans = plain.clone();
    spans.push(control(1766140810.0, RunCommand::Pause));
    assert_eq!(latest_command(&spans), Some(RunCommand::Pause));

    // The newest wins: a resume after the pause clears the hold, and
    // a cancel after the resume outranks both.
    spans.push(control(1766140820.0, RunCommand::Resume));
    assert_eq!(latest_command(&spans), Some(RunCommand::Resume));
    spans.push(control(1766140830.0, RunCommand::Cancel));
    assert_eq!(latest_command(&spans), Some(RunCommand::Cancel));
}

#[test]
fn latest_command_ignores_unrelated_kinds_and_reads_the_store_order() {
    // The command kinds are open vocabulary; unrelated spans on the
    // trail do not answer the question, and store order (not span id)
    // decides the newest.
    let mut spans = in_flight("spiral/lifecycle#339", 7);
    let item: spiral_core::span::ItemRef = "spiral/lifecycle#339".parse().unwrap();
    spans.push(span(
        "spiral/lifecycle#339",
        Some(7),
        "2026-12-19T10:00:20Z",
        "action_done",
        serde_json::json!({"key": "verify"}),
    ));
    spans.push(control_span(
        &item,
        1766140810.0,
        RunCommand::Pause,
        Some(7),
        None,
        None,
        None,
    ));
    assert_eq!(latest_command(&spans), Some(RunCommand::Pause));
}
