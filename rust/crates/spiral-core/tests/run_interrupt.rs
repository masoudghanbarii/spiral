//! Stop, resume and continue on the trail (issue #4678): what each
//! record does to the fold, and which requests are refused.

use spiral_core::run_control::{
    self as control, control_status, holds_queue, pickup, ControlAction,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

fn item() -> ItemRef {
    "octo/widget#1".parse().expect("item")
}

/// One runner span at second `at`.
fn span(at: u32, kind: &str, run: u64, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("spiral", &format!("{kind}:{run}:{at}")),
        format!("2026-01-01T00:00:{at:02}+00:00"),
        Some(item()),
        Some(run),
        Stage::Run,
        kind,
        "spiral",
        "test",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn started(at: u32, run: u64) -> Span {
    span(
        at,
        "run_started",
        run,
        serde_json::json!({"owner_lock": true}),
    )
}

fn exited(at: u32, run: u64) -> Span {
    span(
        at,
        "agent_exit",
        run,
        serde_json::json!({"session": "ses_1"}),
    )
}

fn request(at: u32, action: ControlAction, run: u64, attempt: u64) -> Span {
    control::record(&item(), f64::from(at), action.kind(), run, attempt, &[])
}

fn answer(at: u32, kind: &str, run: u64, attempt: u64, outcome: &str) -> Span {
    control::record(
        &item(),
        f64::from(at),
        kind,
        run,
        attempt,
        &[(control::OUTCOME_ATTR, outcome)],
    )
}

fn stopped() -> Vec<Span> {
    vec![
        started(1, 1),
        request(2, ControlAction::Stop, 1, 1),
        exited(3, 1),
        answer(4, control::STOP_ACKNOWLEDGED_KIND, 1, 1, "stopped"),
    ]
}

fn refused(spans: &[Span], action: ControlAction) -> Option<&'static str> {
    control::check(spans, action).err().map(|(code, _)| code)
}

#[test]
fn a_request_is_not_a_stop_until_the_runner_says_so() {
    let mut spans = vec![started(1, 1), request(2, ControlAction::Stop, 1, 1)];
    assert_eq!(fold(&spans).state, Some(ItemState::Building));
    assert!(fold(&spans).stop_pending);
    assert_eq!(refused(&spans, ControlAction::Stop), Some("stop_pending"));
    assert_eq!(
        refused(&spans, ControlAction::Resume),
        Some("not_interrupted")
    );
    spans.push(answer(
        3,
        control::STOP_ACKNOWLEDGED_KIND,
        1,
        1,
        "unconfirmed",
    ));
    assert_eq!(fold(&spans).state, Some(ItemState::Building));
    assert!(
        holds_queue(&fold(&spans)),
        "an unconfirmed stop still holds"
    );
}

#[test]
fn a_stop_is_refused_with_nothing_to_stop() {
    let queued = [span(1, "queued", 1, serde_json::json!({}))];
    assert_eq!(refused(&queued, ControlAction::Stop), Some("no_run"));
    let finished = [
        started(1, 1),
        span(
            2,
            "run_finished",
            1,
            serde_json::json!({"status": "success"}),
        ),
    ];
    assert_eq!(
        refused(&finished, ControlAction::Stop),
        Some("run_finished")
    );
    assert_eq!(
        refused(&stopped(), ControlAction::Stop),
        Some("already_stopped")
    );
}

#[test]
fn a_run_of_another_runner_cannot_be_stopped() {
    let mut other = started(1, 1);
    other.source = "daemon".to_string();
    assert_eq!(
        refused(&[other], ControlAction::Stop),
        Some("unsupported_runner")
    );
}

/// The pitfall: resume picking the head of the queue. The target comes
/// from the item's own trail and names the interrupted run.
#[test]
fn resume_and_continue_target_the_interrupted_run() {
    for action in [ControlAction::Resume, ControlAction::Continue] {
        let target = control::check(&stopped(), action).expect("allowed");
        assert_eq!((target.run, target.attempt), (1, 1));
        assert_eq!(target.session.as_deref(), Some("ses_1"));
    }
}

/// The pitfall: no continue path without native resume.
#[test]
fn a_run_without_a_session_continues_but_does_not_resume() {
    let mut spans = stopped();
    spans.remove(2);
    assert_eq!(
        refused(&spans, ControlAction::Resume),
        Some("native_resume_unavailable")
    );
    assert_eq!(refused(&spans, ControlAction::Continue), None);
}

/// A run its limit killed reads interrupted from its own finish, and the
/// request then moves the item even though the item file never had it.
#[test]
fn an_interrupted_run_can_be_resumed() {
    let mut spans = vec![
        started(1, 1),
        exited(2, 1),
        span(
            3,
            "run_finished",
            1,
            serde_json::json!({"status": "interrupted"}),
        ),
    ];
    assert_eq!(fold(&spans).state, Some(ItemState::Interrupted));
    assert_eq!(refused(&spans, ControlAction::Resume), None);
    spans.remove(2);
    spans.push(request(4, ControlAction::Resume, 1, 1));
    assert_eq!(fold(&spans).state, Some(ItemState::Resuming));
}

/// The pitfall: resume enabled while a resume is in flight.
#[test]
fn a_resume_in_flight_refuses_a_second_dispatch_until_acknowledged() {
    let mut spans = stopped();
    spans.push(request(5, ControlAction::Resume, 1, 1));
    assert_eq!(fold(&spans).state, Some(ItemState::Resuming));
    for action in [ControlAction::Resume, ControlAction::Continue] {
        assert_eq!(refused(&spans, action), Some("resume_in_flight"));
    }
    assert!(control_status(&spans).resume_reason.is_some());
    assert!(pickup(&spans).is_some());
    spans.push(started(6, 2));
    assert_eq!(fold(&spans).state, Some(ItemState::Resuming));
    assert!(pickup(&spans).is_none());
    // Another attempt's acknowledgement moves nothing.
    spans.push(answer(
        7,
        control::RESUME_ACKNOWLEDGED_KIND,
        1,
        9,
        "resumed",
    ));
    assert_eq!(fold(&spans).state, Some(ItemState::Resuming));
    spans.push(answer(
        8,
        control::RESUME_ACKNOWLEDGED_KIND,
        1,
        1,
        "resumed",
    ));
    assert_eq!(fold(&spans).state, Some(ItemState::Building));
}

#[test]
fn a_release_that_failed_to_start_holds_nothing() {
    for action in [ControlAction::Resume, ControlAction::Continue] {
        let mut spans = stopped();
        spans.push(request(5, action, 1, 1));
        spans.push(answer(6, control::RESUME_ACKNOWLEDGED_KIND, 1, 1, "failed"));
        assert_eq!(fold(&spans).state, Some(ItemState::Interrupted));
        assert!(!holds_queue(&fold(&spans)));
        assert!(pickup(&spans).is_none());
        assert_eq!(refused(&spans, ControlAction::Continue), None);
    }
}

#[test]
fn a_run_of_another_runner_is_not_released_and_an_unlocked_one_not_stopped() {
    let mut other = vec![
        started(1, 1),
        span(
            2,
            "run_finished",
            1,
            serde_json::json!({"status": "interrupted"}),
        ),
    ];
    other[0].source = "daemon".to_string();
    assert_eq!(fold(&other).state, Some(ItemState::Interrupted));
    assert_eq!(
        refused(&other, ControlAction::Continue),
        Some("unsupported_runner")
    );
    let unlocked = vec![span(1, "run_started", 1, serde_json::json!({}))];
    assert_eq!(
        refused(&unlocked, ControlAction::Stop),
        Some("unsupported_runner")
    );
}

/// The pitfall: the held queue deadlocking. Continue and cancel both
/// release it; ambient records do not.
#[test]
fn only_an_operator_releases_the_hold() {
    let mut spans = stopped();
    for kind in ["queued", "run_requeued", "event_seen"] {
        spans.push(span(5, kind, 9, serde_json::json!({})));
    }
    assert_eq!(fold(&spans).state, Some(ItemState::Stopped));
    assert!(holds_queue(&fold(&spans)));

    let mut continued = spans.clone();
    continued.push(request(6, ControlAction::Continue, 1, 1));
    assert_eq!(fold(&continued).state, Some(ItemState::Continued));
    assert!(pickup(&continued).is_some());
    continued.push(started(7, 2));
    assert!(!holds_queue(&fold(&continued)));

    spans.push(span(6, control::CANCEL_KIND, 1, serde_json::json!({})));
    assert!(!holds_queue(&fold(&spans)));
}

#[test]
fn every_control_record_names_the_item_and_the_attempt() {
    let record = request(1, ControlAction::Stop, 4, 2);
    assert_eq!(record.run, Some(4));
    assert_eq!(record.attrs[control::WORK_ITEM_ATTR], "octo/widget#1");
    assert_eq!(control::attempt_of(&record), Some(2));
}
