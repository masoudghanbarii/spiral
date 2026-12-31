//! Work types (issue #4972) and background-step failures (issue #4905).

use serde_json::{json, Map, Value};
use spiral_core::background_failure::failed_span;
use spiral_core::scorecard::scorecards;
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_core::state::fold;
use spiral_core::work_type::{classification_span, current, WorkType};

fn item() -> ItemRef {
    ItemRef {
        owner: "o".into(),
        repo: "r".into(),
        issue: 1,
    }
}

fn span(kind: &str, run: Option<u64>, ts: &str, attrs: Value) -> Span {
    Span::new(
        format!("{kind}-{ts}"),
        ts.to_string(),
        Some(item()),
        run,
        Stage::Run,
        kind,
        "test",
        "v",
        attrs.as_object().cloned().unwrap_or_else(Map::new),
    )
}

fn decide(spans: &mut Vec<Span>, kind: Option<WorkType>, ts: &str) {
    let next = classification_span(&item(), spans, kind, "human", ts, "v");
    spans.push(next);
}

const T1: &str = "2026-01-01T00:00:01Z";
const T2: &str = "2026-01-01T00:00:02Z";

#[test]
fn labels_propose_and_a_decision_supersedes_and_removes() {
    let mut spans = vec![span("queued", None, T1, json!({"labels": ["bug", "P1"]}))];
    assert_eq!(current(&spans), Some(WorkType::Fix));
    // A revised decision inside one second still leaves exactly one.
    decide(&mut spans, Some(WorkType::Docs), T2);
    decide(&mut spans, Some(WorkType::Chore), T2);
    spans.reverse();
    assert_eq!(fold(&spans).work_type, Some(WorkType::Chore));
    decide(&mut spans, None, T2);
    assert_eq!(current(&spans), None);
}

#[test]
fn an_unreadable_or_absent_category_leaves_the_item_unclassified_and_moving() {
    let mut spans = vec![span(
        "queued",
        None,
        T1,
        json!({"labels": ["bug", "enhancement"]}),
    )];
    assert_eq!(current(&spans), None);
    spans.push(span(
        "work_classified",
        None,
        T2,
        json!({"work_type": "Fix", "revision": 1}),
    ));
    let view = fold(&spans);
    assert_eq!(view.work_type, None);
    assert_eq!(view.state, fold(&spans[..1]).state);
    assert_eq!(WorkType::parse("Fix"), None);
    for kind in WorkType::ALL {
        assert_eq!(WorkType::parse(kind.as_str()), Some(kind));
    }
}

#[test]
fn scorecards_carry_the_category() {
    let spans = vec![
        span("queued", None, T1, json!({"labels": ["enhancement"]})),
        span("run_started", Some(1), T2, json!({})),
    ];
    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 1);
    assert!(cards
        .iter()
        .all(|card| card.work_type == Some(WorkType::Feature)));
}

#[test]
fn a_failed_step_is_open_until_a_newer_run_starts_in_any_order() {
    let mut spans = vec![
        failed_span(&item(), 1, "in-flight label", T1, "v"),
        span("run_started", Some(1), T1, json!({})),
    ];
    let open = fold(&spans).background_failures;
    assert_eq!(open.len(), 1);
    assert!(open
        .iter()
        .all(|f| f.step == "in-flight label" && f.run == 1));
    spans.push(span("run_started", Some(2), T2, json!({})));
    assert!(fold(&spans).background_failures.is_empty());
}
