//! End-to-end post-settle continuation tests over recorded real-provider
//! sessions (issue #3075). Every wire frame below is replayed through
//! `RecordedCorpus::replay`, which rejects any frame not present in the
//! recorded corpus — none of these traces inject hand-authored agent frames.

use serde_json::{json, Value};
use spiral_core::app::{self, StateGroup};
use spiral_core::continuation as cont;
use spiral_core::desk::{DaemonSnapshot, Desk};
use spiral_core::live_runs;
use spiral_core::post_settle_wire::{
    classify_frame, detect_post_settle, FrameKind, RecordedCorpus, WireDialect,
};
use spiral_core::scorecard::{rfc3339_utc_to_epoch, scorecards, Outcome};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

const CHAIN_A: &str = "ollama-cloud/glm-5.3-flash:cloud";
const CHAIN_B: &str = "llamacpp/qwen4";

const GLM_RESUME: &str = include_str!("fixtures/post_settle/glm-5-3-flash-resume.json");
const GLM_LONG_GAP: &str = include_str!("fixtures/post_settle/glm-5-3-flash-long_gap.json");
const QWEN_RESUME: &str = include_str!("fixtures/post_settle/qwen4-resume.json");
const QWEN_LONG_GAP: &str = include_str!("fixtures/post_settle/qwen4-long_gap.json");

fn item() -> ItemRef {
    ItemRef::parse("masoudghanbarii/spiral#3075").expect("item")
}

fn mk_span(ts: &str, run: u64, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("test", &format!("{ts}:{kind}:{run}")),
        ts.to_string(),
        Some(item()),
        Some(run),
        Stage::Run,
        kind,
        "test",
        "factory-v1",
        serde_json::from_value(attrs).expect("attrs map"),
    )
}

fn frame_ts(line: &str) -> String {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|v| {
            v.get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .expect("recorded frame carries its recorded timestamp")
}

/// Replay one recorded real-provider session through the corpus gate and
/// project its wire events into trace spans:
/// `run_started` -> at first settle `agent_settled` + `run_finished` -> linked
/// continuation run with one `post_settle_activity` per post-settle output.
fn trace_from_recorded(
    fixture: &str,
    parent_run: u64,
    continuation_run: u64,
    window_secs: u64,
) -> (Vec<Span>, spiral_core::post_settle_wire::RecordedSession) {
    let session = RecordedCorpus::session_from_json(fixture).expect("fixture parses");
    let model = session.model.clone();
    let single =
        RecordedCorpus::from_sessions(vec![session.clone()]).expect("valid recorded session");
    // Gate: only frames present in this recorded session's corpus pass.
    let frames = single
        .replay(&model, &session.frames)
        .expect("all frames recorded");
    assert_eq!(model, session.model);

    let dialect = WireDialect::for_model(&model).expect("known model wire dialect");
    let det = detect_post_settle(dialect, &frames);
    assert!(
        det.resumed(),
        "chosen recorded session resumes after settle"
    );

    let first_ts = frame_ts(&frames[0]);
    let mut spans = vec![mk_span(&first_ts, parent_run, "run_started", json!({}))];
    let mut settled = false;
    let mut opened_continuation = false;

    for (idx, line) in frames.iter().enumerate() {
        let ts = frame_ts(line);
        match classify_frame(dialect, line) {
            FrameKind::Settle if !settled => {
                settled = true;
                // Both the settle span and a plain `run_finished` land at
                // settle — `run_finished` alone would fold to `Answered`.
                spans.push(cont::agent_settled_span(
                    Some(&item()),
                    parent_run,
                    window_secs,
                    &ts,
                    "factory-v1",
                ));
                spans.push(mk_span(
                    &ts,
                    parent_run,
                    "run_finished",
                    json!({"status": "success"}),
                ));
            }
            FrameKind::Settle | FrameKind::Prompt | FrameKind::Other => {}
            FrameKind::Output => {
                if det.post_settle_indices.contains(&idx) {
                    if !opened_continuation {
                        spans.push(cont::continuation_open_span(
                            Some(&item()),
                            parent_run,
                            continuation_run,
                            window_secs,
                            1,
                            Some(&model),
                            &ts,
                            "factory-v1",
                        ));
                        opened_continuation = true;
                    }
                    spans.push(cont::post_settle_span(
                        Some(&item()),
                        parent_run,
                        continuation_run,
                        Some(&model),
                        &ts,
                        "factory-v1",
                    ));
                }
            }
        }
    }
    (spans, session)
}

fn assert_non_terminal_settling(spans: &[Span]) {
    let view = fold(spans);
    assert_eq!(view.state, Some(ItemState::Settling));
    assert_ne!(view.state, Some(ItemState::Answered));
    assert_ne!(view.state, Some(ItemState::Merged));
    assert_ne!(view.state, Some(ItemState::Closed));
    assert_ne!(view.state, Some(ItemState::Failed));
    assert_eq!(app::group_of(ItemState::Settling), StateGroup::Running);
}

#[test]
fn fold_never_emits_terminal_state_while_continuation_window_open() {
    for fixture in [GLM_RESUME, QWEN_RESUME, GLM_LONG_GAP, QWEN_LONG_GAP] {
        let (spans, _) = trace_from_recorded(fixture, 10, 11, 30);

        // Control: run_started + run_finished alone would fold to Answered.
        let control: Vec<Span> = spans
            .iter()
            .filter(|s| s.kind == "run_started" || s.kind == "run_finished")
            .cloned()
            .collect();
        assert_eq!(fold(&control).state, Some(ItemState::Answered));
        assert_non_terminal_settling(&spans);

        // Even an external merge arriving while the continuation window is
        // open does not emit the terminal `Merged` state for the item.
        let last_ts = spans.last().map(|s| s.ts.clone()).unwrap_or_default();
        let mut with_merge = spans.clone();
        with_merge.push(mk_span(&last_ts, 10, "pr_merged", json!({"pr": 99})));
        assert_eq!(fold(&with_merge).state, Some(ItemState::Settling));

        // Explicit final completion restores the deferred outcome (`Merged`).
        let drain_ts = next_ts(&last_ts, 1);
        let mut explicit_final = with_merge;
        explicit_final.push(cont::agent_final_span(
            Some(&item()),
            10,
            &drain_ts,
            "factory-v1",
        ));
        assert_eq!(fold(&explicit_final).state, Some(ItemState::Merged));
    }

    // Vocabulary roundtrips for the new state.
    assert_eq!(ItemState::Settling.as_name(), "settling");
    assert_eq!(ItemState::parse_name("settling"), Some(ItemState::Settling));
    assert_eq!(
        ItemState::parse_event("settling"),
        Some(ItemState::Settling)
    );
    assert_eq!(ItemState::Settling.event_name(), "settling");
}

#[test]
fn long_thinking_gap_chains_into_one_linked_continuation_run() {
    // Real recorded quiet gaps: 607.6s and 204.3s — far longer than the 30s
    // window. Naive debounce would split these into several runs or finalize.
    for (fixture, min_outputs) in [(GLM_LONG_GAP, 3), (QWEN_LONG_GAP, 7)] {
        let (spans, session) = trace_from_recorded(fixture, 20, 21, 30);
        assert!(session.recorded_gap_after_settle_s > 120.0);

        let runs = cont::continuation_runs(&spans);
        assert_eq!(runs.len(), 1, "one continuation run, not one per quiet gap");
        assert_eq!(runs[0].run, 21);
        assert_eq!(runs[0].parent_run, 20);
        assert_eq!(runs[0].chain_depth, 1);
        assert!(runs[0].open);
        assert!(runs[0].activity_count >= min_outputs);

        // `ItemView` carries the link for list surfaces.
        let view = fold(&spans);
        assert_eq!(view.continuation_runs.len(), 1);
        assert_eq!(view.continuation_runs[0].run, 21);
        assert_eq!(view.continuation_runs[0].parent_run, 20);
        assert!(view.continuation_runs[0].open);
        assert_non_terminal_settling(&spans);
    }
}

#[test]
fn session_teardown_refused_while_continuation_open_even_after_window_elapses_on_clock() {
    let (mut spans, _) = trace_from_recorded(GLM_LONG_GAP, 30, 31, 30);
    // Even far in the future on a clock, an open continuation run blocks
    // session teardown until it is explicitly drained.
    let far_future = rfc3339_utc_to_epoch("2028-01-01T00:00:00Z").unwrap();
    let err = cont::session_teardown_check(&spans, Some(far_future), 30)
        .expect_err("open continuation run must block teardown");
    assert!(err.to_string().contains("continuation"));

    // Budget exhaustion drains it through `drain_due_spans`.
    let due = cont::drain_due_spans(&spans, far_future, 30, Some(far_future - 1.0), "factory-v1");
    assert_eq!(due.len(), 1);
    assert_eq!(
        due[0].attrs.get("reason").and_then(Value::as_str),
        Some(cont::REASON_BUDGET_EXHAUSTED)
    );
    spans.extend(due);
    assert!(cont::session_teardown_check(&spans, Some(far_future), 30).is_ok());
    assert_eq!(fold(&spans).state, Some(ItemState::Answered));
}

#[test]
fn window_expiry_drain_finalizes_parent_and_scorecard_covers_full_activity_window() {
    let (spans, _) = trace_from_recorded(GLM_LONG_GAP, 40, 41, 30);

    // While continuation is open, the scorecard is NOT completed/in-progress-done.
    let cards_open = scorecards(&spans);
    let card_open = cards_open
        .iter()
        .find(|c| c.run == 40)
        .expect("parent card");
    assert_eq!(card_open.outcome, Outcome::InFlight);
    assert!(card_open.finished_ts.is_none());
    assert!(card_open.duration_s.is_none());
    assert_non_terminal_settling(&spans);

    // Advance past the last activity's quiet window: `drain_due_spans` closes it.
    let last_activity_ts = cont::continuation_runs(&spans)[0].last_activity_ts.clone();
    let last_activity_epoch = rfc3339_utc_to_epoch(&last_activity_ts).unwrap();
    let now = last_activity_epoch + 31.0;
    let due = cont::drain_due_spans(&spans, now, 30, None, "factory-v1");
    assert_eq!(due.len(), 1);
    assert_eq!(
        due[0].attrs.get("reason").and_then(Value::as_str),
        Some(cont::REASON_WINDOW_EXPIRED)
    );
    let mut drained = spans.clone();
    drained.extend(due);

    assert_eq!(fold(&drained).state, Some(ItemState::Answered));
    assert!(cont::session_teardown_check(&drained, Some(now), 30).is_ok());

    // Scorecard now reflects the full activity window (well past the 607s
    // thinking gap), not just the pre-settle turn.
    let cards_done = scorecards(&drained);
    let card_done = cards_done
        .iter()
        .find(|c| c.run == 40)
        .expect("parent card");
    assert_eq!(card_done.outcome, Outcome::Answered);
    assert!(card_done.finished_ts.is_some());
    assert!(card_done.duration_s.unwrap() > 600.0);
}

#[test]
fn explicit_final_completion_signal_drains_immediately() {
    let (mut spans, _) = trace_from_recorded(QWEN_RESUME, 50, 51, 3600);
    let last_ts = spans.last().unwrap().ts.clone();
    // Explicit final signal arrives long before the 3600s window would expire.
    let final_ts = next_ts(&last_ts, 5);
    spans.push(cont::agent_final_span(
        Some(&item()),
        50,
        &final_ts,
        "factory-v1",
    ));
    assert_eq!(fold(&spans).state, Some(ItemState::Answered));
    assert!(cont::session_teardown_check(&spans, None, 3600).is_ok());
    let cards = scorecards(&spans);
    let card = cards.iter().find(|c| c.run == 50).unwrap();
    assert_ne!(card.outcome, Outcome::InFlight);
    assert_eq!(card.finished_ts.as_deref(), Some(final_ts.as_str()));
}

#[test]
fn continuation_runs_appear_in_timeline_and_fleet_list_linked_to_parent() {
    let (spans, _) = trace_from_recorded(GLM_RESUME, 60, 61, 30);

    // Item timeline: a group for the continuation run linked to parent 60.
    let groups = app::timeline(&spans);
    let group = groups
        .iter()
        .find(|g| g.run == Some(61))
        .expect("continuation run has its own timeline group");
    assert_eq!(group.parent_run, Some(60));
    assert!(!group.rows.is_empty());
    assert!(group.rows.iter().any(|r| {
        r.kind == cont::POST_SETTLE_KIND && r.summary.contains("continuation of run 60")
    }));
    let cards = scorecards(&spans);
    let header = app::group_header(group, &cards);
    assert!(
        header.contains("continuation of run 60"),
        "header: {header}"
    );

    // Desktop fleet list: even when the daemon's live registry no longer
    // lists the settled parent, the open continuation run is listed and
    // linked to its parent.
    let view = fold(&spans);
    let state = app::AppState {
        items: vec![view.clone()],
        now: 1_800_000_000,
        desk: Desk {
            daemon: Some(DaemonSnapshot {
                live: Vec::new(),
                queue: Vec::new(),
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let fleet_rows = live_runs::rows(&state);
    let cr_row = fleet_rows
        .iter()
        .find(|r| r.run == 61)
        .expect("continuation run in desktop fleet list");
    assert_eq!(cr_row.parent_run, Some(60));
    assert_eq!(cr_row.state, Some(ItemState::Settling));

    // Once drained, it leaves the fleet list and settles the item.
    let last_ts = spans.last().map(|s| s.ts.as_str()).unwrap();
    let mut drained = spans.clone();
    drained.push(cont::continuation_finalized_span(
        Some(&item()),
        60,
        None,
        cont::REASON_WINDOW_EXPIRED,
        &next_ts(last_ts, 60),
        "factory-v1",
    ));
    let drained_state = app::AppState {
        items: vec![fold(&drained)],
        ..state
    };
    assert!(live_runs::rows(&drained_state).iter().all(|r| r.run != 61));
}

#[test]
fn recorded_fixture_directory_loads_and_verifies_factory_chain() {
    let corpus = RecordedCorpus::load_dir(std::path::Path::new("tests/fixtures/post_settle"))
        .expect("load fixture directory");
    assert_eq!(corpus.sessions.len(), 9);
    let factory =
        spiral_core::factory::Factory::parse(include_str!("../../../../factory/factory.toml"))
            .expect("parse factory.toml");
    assert!(factory.models.chain.contains(&CHAIN_A.to_string()));
    assert!(factory.models.chain.contains(&CHAIN_B.to_string()));
    let report = corpus.verify_chain(&factory.models.chain);
    assert!(report.all_verified(), "chain wire verification: {report:?}");
}

fn next_ts(ts: &str, add_secs: u64) -> String {
    let epoch = rfc3339_utc_to_epoch(ts).expect("valid rfc3339 ts");
    spiral_core::lifecycle::iso(Some(epoch + add_secs as f64)).expect("iso ts")
}
