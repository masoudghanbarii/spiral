//! compaction tests (issue #3911): the fleet-wide idle-compaction
//! policy — the thread-wide earliest next run votes, disabled tasks and
//! tasks of other threads never vote, the window gates, and every
//! decision records a span whose reason is readable.

use spiral_core::compaction::{
    compaction_decided_span, fleet_view, gate, CompactionDecision, ThreadTask,
};

fn task(thread: &str, name: &str, enabled: bool, next: Option<i64>) -> ThreadTask {
    ThreadTask {
        thread: thread.to_string(),
        task: name.to_string(),
        enabled,
        next_run_epoch: next,
    }
}

/// This thread's decision, on the fleet view the policy computes (the
/// caller's shape in the production path: view by thread, then gate).
fn thread_decision(
    now: i64,
    window: i64,
    tasks: &[ThreadTask],
    thread: &str,
) -> CompactionDecision {
    let view = fleet_view(tasks);
    let earliest = view
        .iter()
        .find(|(candidate, _)| candidate == thread)
        .map(|(_, earliest)| *earliest)
        .unwrap_or(None);
    gate(now, window, earliest)
}

/// The two reuse blockers one by one: a second enabled task due inside
/// the window keeps the cache even though the triggering task is idle —
/// the fleet's earliest time, never the trigger's own.
#[test]
fn a_task_due_inside_the_window_keeps_the_cache_from_another_tasks_trigger() {
    let tasks = vec![
        task("t-1", "auto/1", true, Some(1_000_000 - 3_600)),
        task("t-1", "auto/2", true, Some(1_000_000 + 30)),
        task("t-2", "auto/3", true, Some(1_000_000 + 5)),
    ];
    let view = fleet_view(&tasks);
    let t1 = view
        .iter()
        .find(|(thread, _)| thread == "t-1")
        .map(|(_, earliest)| *earliest)
        .unwrap_or(None);
    assert_eq!(t1, Some(1_000_000 - 3_600), "the thread's earliest vote");
    assert_eq!(
        view.iter()
            .find(|(thread, _)| thread == "t-2")
            .map(|(_, earliest)| *earliest),
        Some(Some(1_000_000 + 5)),
        "the other thread's view is its own"
    );
    let decision = thread_decision(1_000_000, 60, &tasks, "t-1");
    match &decision {
        CompactionDecision::Keep(reason) => {
            assert!(reason.contains("cache window"), "{reason}");
            assert!(!reason.contains("no enabled"), "{reason}");
        }
        other => panic!("expected a keep, got {other:?}"),
    }
    assert!(!decision.may_proceed());
}

/// Every enabled task due beyond the window: compaction proceeds, and a
/// thread with no enabled task at all proceeds on its own logic.
#[test]
fn compaction_proceeds_when_the_thread_is_idle_of_enabled_reuse() {
    let tasks = vec![task("t-1", "auto/1", true, Some(10_000_000))];
    let decision = thread_decision(1_000, 60, &tasks, "t-1");
    assert!(decision.may_proceed());
    assert!(
        decision.reason().contains("outside the"),
        "the reason names the window arithmetic: {}",
        decision.reason()
    );
    let none: Vec<ThreadTask> = Vec::new();
    let decision = thread_decision(1_000, 60, &none, "t-9");
    assert!(decision.may_proceed());
    assert!(
        decision.reason().contains("no enabled task"),
        "{}",
        decision.reason()
    );
}

/// (pitfall two) A disabled task due soon does not block compaction.
#[test]
fn a_disabled_task_does_not_block_compaction() {
    let tasks = vec![
        task("t-1", "auto/1", true, Some(10_000_000)),
        task("t-1", "auto/2", false, Some(1_050)),
    ];
    let view = fleet_view(&tasks);
    assert_eq!(
        view.first().map(|(_, earliest)| *earliest),
        Some(Some(10_000_000)),
        "the disabled task never votes"
    );
    let decision = thread_decision(1_000, 60, &tasks, "t-1");
    assert!(decision.may_proceed());
}

/// (pitfall two, other-thread half) A task on another thread due soon
/// does not block this thread's compaction — and its own thread stays
/// gated by it.
#[test]
fn another_threads_due_task_does_not_block_this_thread() {
    let tasks = vec![
        task("t-1", "auto/1", true, Some(10_000_000)),
        task("t-2", "auto/2", true, Some(1_050)),
    ];
    let decision = thread_decision(1_000, 60, &tasks, "t-1");
    assert!(decision.may_proceed());
    let decision = thread_decision(1_000, 60, &tasks, "t-2");
    assert!(!decision.may_proceed());
}

/// (handoff 4 + 5) The decision recorded as a span: kind, attrs —
/// thread, window, earliest next run, outcome and the reason text —
/// all in one store-shaped, reader-parsable record.
#[test]
fn every_decision_records_a_span_with_its_reason() {
    let item = "masoudghanbarii/spiral#3911"
        .parse()
        .map_err(|error| format!("item ref: {error}"));
    let item = match item {
        Ok(item) => item,
        Err(report) => panic!("{report}"),
    };
    let tasks = vec![task("t-1", "auto/1", true, Some(1_030))];
    let decision = thread_decision(1_000, 60, &tasks, "t-1");
    let span = compaction_decided_span(
        &item,
        "t-1",
        &decision,
        60,
        Some(1_030),
        1_000,
        "2026-12-26T00:40:00Z",
        "3fa9c1e2b7d0",
    );
    assert_eq!(span.kind, "compaction_decided");
    assert_eq!(span.attrs["thread"], serde_json::json!("t-1"));
    assert_eq!(span.attrs["compacted"], serde_json::json!(false));
    assert_eq!(span.attrs["earliest_next_run"], serde_json::json!(1_030));
    assert_eq!(span.attrs["cache_window_s"], serde_json::json!(60));
    let reason = span.attrs["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("cache window"),
        "a human-readable reason rides: {reason}"
    );
    // The span is store-shaped: it parses back through the reader.
    let line = spiral_core::span::to_line(&span);
    let read_back = spiral_core::span::parse_line(&line)
        .map_err(|error| format!("parse_back: {error}"))
        .unwrap_or_else(|report| panic!("{report}"));
    assert_eq!(read_back.kind, "compaction_decided");
    assert_eq!(read_back.attrs["thread"], serde_json::json!("t-1"));
    assert_eq!(
        read_back.attrs["reason"],
        serde_json::json!(decision.reason())
    );
}

/// The proceed decision's span records the same shape, compacted.
#[test]
fn a_proceed_decision_records_its_span_too() {
    let item = "masoudghanbarii/spiral#3911"
        .parse()
        .map_err(|error| format!("item ref: {error}"));
    let item = match item {
        Ok(item) => item,
        Err(report) => panic!("{report}"),
    };
    let decision = thread_decision(1_000, 60, &Vec::new(), "t-8");
    assert!(decision.may_proceed());
    let span = compaction_decided_span(
        &item,
        "t-8",
        &decision,
        60,
        None,
        1_000,
        "2026-12-26T00:40:00Z",
        "3fa9c1e2b7d0",
    );
    assert_eq!(span.attrs["compacted"], serde_json::json!(true));
    assert_eq!(span.attrs["earliest_next_run"], serde_json::Value::Null);
    assert!(
        span.attrs["reason"]
            .as_str()
            .unwrap_or_default()
            .starts_with("no enabled"),
        "{}",
        span.attrs["reason"]
    );
}
