//! Turn-finalization fold contract tests (issue #4684): the fold rule a
//! prompt-error finalization follows - a mid-flight item goes terminal
//! for input, the record of the open background work rides the view,
//! and a late tool or subagent answer folds after it, never discarded.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState, TurnBackground};
use spiral_core::turn_activity::{reconcile, HEALED_AT_DEADLINE};

use serde_json::{json, Map, Value};

const TS: &str = "2026-12-02T08:00:00Z";

fn item() -> ItemRef {
    ItemRef::parse("masoudghanbarii/spiral#4684").unwrap()
}

/// One span of `kind`, one item, one run, at `ts`.
fn span(kind: &str, ts: &str, attrs: Value) -> Span {
    Span::new(
        span_id("spiral", &(kind.to_string() + ts)),
        ts.to_string(),
        Some(item()),
        Some(7),
        Stage::Run,
        kind,
        "spiral",
        "turn-finalization-tests",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// A tool row observation: open while it answers nothing, closed by
/// its own `status: "success"` result.
fn tool(id: &str, ts: &str, success: bool) -> Span {
    let mut attrs = Map::new();
    attrs.insert("tool_call".into(), json!(id));
    if success {
        attrs.insert("status".into(), json!("success"));
    }
    span("tool_result", ts, Value::Object(attrs))
}

/// A subagent row observation: the subagent's identity on `attrs.subagent`.
fn subagent(id: &str, ts: &str, success: bool) -> Span {
    let mut attrs = Map::new();
    attrs.insert("subagent".into(), json!(id));
    if success {
        attrs.insert("status".into(), json!("success"));
    }
    span("subagent_result", ts, Value::Object(attrs))
}

/// The finalization a prompt error stamps.
fn finalized(ts: &str, continuation: bool, outstanding: &[&str]) -> Span {
    let mut attrs = Map::new();
    attrs.insert("error".into(), json!(true));
    attrs.insert("turn_id".into(), json!("1"));
    attrs.insert("continuation".into(), json!(continuation));
    attrs.insert(
        "outstanding".into(),
        json!(outstanding
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()),
    );
    span("agent_turn_finalized", ts, Value::Object(attrs))
}

/// The issue's handoff item 2: a finalization span moves the work item
/// to a terminal state for input while keeping the open background
/// record on the view.
#[test]
fn a_prompt_error_finalization_folds_terminal_for_input() {
    let spans = vec![
        span("run_started", TS, json!({})),
        tool("tc-1", "2026-12-02T08:00:10Z", false),
        subagent("sa-1", "2026-12-02T08:00:11Z", false),
        finalized("2026-12-02T08:00:12Z", false, &["tc-1", "sa-1"]),
    ];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Failed));
    assert_eq!(
        view.turn_background,
        Some(TurnBackground {
            turn: Some("1".into()),
            outstanding: 2,
            continuation: false,
        })
    );
}

/// Handoff item 3: a terminal update after a continuation's
/// finalization is applied, not discarded by any finalized-context
/// guard - the fold keeps the terminal-for-input state and the
/// background's late answer resolves its row, so nothing dangles.
#[test]
fn a_terminal_update_after_a_continuation_finalization_is_applied() {
    let spans = vec![
        span("run_started", TS, json!({})),
        tool("tc-1", "2026-12-02T08:00:10Z", false),
        finalized("2026-12-02T08:00:12Z", true, &["tc-1", "sa-1"]),
        subagent("sa-1", "2026-12-02T08:00:20Z", true),
    ];
    let view = fold(&spans);
    // The state stays terminal for input: the late answer reopens
    // nothing mid-flight.
    assert_eq!(view.state, Some(ItemState::Failed));
    assert_eq!(
        view.turn_background,
        Some(TurnBackground {
            turn: Some("1".into()),
            outstanding: 1,
            continuation: true,
        })
    );
    // Past the drain, every row that never answered heals with its
    // explicit outcome - and the subagent's answer stands: the healed
    // set carries neither's duplication.
    let past = spiral_core::scorecard::rfc3339_utc_to_epoch("2026-12-02T08:20:00Z").unwrap() as u64;
    let healed = reconcile(&spans, Some(past));
    assert_eq!(
        healed,
        vec![spiral_core::turn_activity::RowOutcome {
            id: "tc-1".into(),
            kind: "tool",
            outcome: spiral_core::turn_activity::HEALED_AT_DEADLINE,
        }],
        "the subagent answered late; it never dangles"
    );
}

/// Handoff item 8: the simulated error path - a run whose prompt
/// failed with a tool and a subagent still open - ends in a terminal
/// state with no dangling rows once the window drains.
#[test]
fn an_error_path_with_open_work_ends_terminal_and_heals() {
    let spans = vec![
        span("run_started", TS, json!({})),
        tool("tc-1", "2026-12-02T08:00:10Z", false),
        subagent("sa-1", "2026-12-02T08:00:11Z", false),
        finalized("2026-12-02T08:00:12Z", true, &["tc-1", "sa-1"]),
        tool("tc-1", "2026-12-02T08:01:00Z", true),
    ];
    let view = fold(&spans);
    assert_eq!(
        view.turn_background,
        Some(TurnBackground {
            turn: Some("1".into()),
            outstanding: 2,
            continuation: true,
        })
    );
    // Inside the window the subagent still owns its row; past it
    // nothing dangles: the late tool answer holds its own outcome and
    // the subagent's row healed at the deadline.
    let inside =
        spiral_core::scorecard::rfc3339_utc_to_epoch("2026-12-02T08:02:00Z").unwrap() as u64;
    assert!(reconcile(&spans, Some(inside)).is_empty());
    let past = spiral_core::scorecard::rfc3339_utc_to_epoch("2026-12-02T08:15:13Z").unwrap() as u64;
    let healed = reconcile(&spans, Some(past));
    assert_eq!(
        healed,
        vec![spiral_core::turn_activity::RowOutcome {
            id: "sa-1".into(),
            kind: "subagent",
            outcome: HEALED_AT_DEADLINE,
        }]
    );
}

/// A pre-#4684 trace folds byte-identically: no finalization span, no
/// record on the view.
#[test]
fn a_trace_without_finalization_carries_no_background() {
    let view = fold(&[span("run_started", TS, json!({}))]);
    assert_eq!(view.turn_background, None);
    assert_eq!(view.state, Some(ItemState::Building));
}
