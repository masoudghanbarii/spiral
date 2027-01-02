//! Pure-core tests for operator holds (issue #5965): the fold arms for
//! hold set / snooze expiry / hold clear, the store-over-fold merge, the
//! count-cap eviction exemption, turn-end display refresh and re-open
//! run/tab reuse.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};
use spiral_core::app::{detail, summary, timeline, update, AppState, Effect, InspectorTab, Msg};
use spiral_core::operator_hold::{
    apply_hold_to_view, is_held_exempt, merge_holds_over_pairs, merge_holds_over_views,
    retain_within_cap, HoldKind, OperatorHold, HOLD_CLEARED_KIND, HOLD_SPAN_KIND,
    SNOOZE_EXPIRED_KIND,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_traced, ItemState, ItemView, Transition};
use spiral_core::supersession::Request;

fn item(text: &str) -> Result<ItemRef, Box<dyn std::error::Error>> {
    Ok(ItemRef::parse(text)?)
}

fn mk_span(item: &ItemRef, ts: &str, run: Option<u64>, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}:{ts}:{kind}:{}", attrs)),
        ts.to_string(),
        Some(item.clone()),
        run,
        if kind == "run_started" || kind == "run_finished" {
            Stage::Run
        } else {
            Stage::Intake
        },
        kind,
        "test",
        "fac0",
        attrs.as_object().cloned().unwrap_or_else(Map::new),
    )
}

fn set_span(it: &ItemRef, ts: &str, kind: HoldKind, set_ms: u64, exp_ms: Option<u64>) -> Span {
    let mut attrs = Map::new();
    attrs.insert("hold_kind".into(), json!(kind.as_str()));
    attrs.insert("set_at_ms".into(), json!(set_ms));
    if let Some(exp) = exp_ms {
        attrs.insert("expires_at_ms".into(), json!(exp));
    }
    attrs.insert("reason".into(), json!("operator chose to hold"));
    mk_span(it, ts, None, HOLD_SPAN_KIND, Value::Object(attrs))
}

fn hold_span_with_run(
    it: &ItemRef,
    ts: &str,
    run: Option<u64>,
    kind: HoldKind,
    set_ms: u64,
    exp_ms: Option<u64>,
) -> Span {
    let mut s = set_span(it, ts, kind, set_ms, exp_ms);
    s.run = run;
    s
}

#[test]
fn fold_and_timeline_surface_hold_set_and_snooze_expiry_transition(
) -> Result<(), Box<dyn std::error::Error>> {
    let it = item("o/r#1")?;
    let hold = hold_span_with_run(
        &it,
        "2026-12-10T21:00:01Z",
        Some(3),
        HoldKind::Snoozed,
        1_000_000,
        Some(1_060_000),
    );
    let mut spans = vec![
        mk_span(&it, "2026-12-10T21:00:00Z", None, "queued", json!({})),
        mk_span(
            &it,
            "2026-12-10T21:00:00Z",
            Some(3),
            "run_started",
            json!({}),
        ),
        hold,
    ];
    let parked = fold(&spans);
    assert_eq!(parked.state, Some(ItemState::Parked));
    assert_eq!(parked.hold_kind, Some(HoldKind::Snoozed));
    assert_eq!(parked.hold_expires_at_ms, Some(1_060_000));
    assert_eq!(parked.hold_set_at_ms, Some(1_000_000));
    assert_eq!(parked.park_note.as_deref(), Some("operator chose to hold"));
    assert_eq!(parked.runs, vec![3]);

    // Snooze expiry span (attached to the same existing run 3).
    let expired = mk_span(
        &it,
        "2026-12-10T21:01:01Z",
        Some(3),
        SNOOZE_EXPIRED_KIND,
        json!({"hold_kind": "snoozed", "set_at_ms": 1_000_000, "expires_at_ms": 1_060_000}),
    );
    spans.push(expired.clone());
    let mut trace: Vec<Transition> = Vec::new();
    let after = fold_traced(&spans, Some(&mut trace));
    assert_eq!(after.state, Some(ItemState::Queued));
    assert_eq!(after.hold_kind, None);
    assert_eq!(after.hold_expires_at_ms, None);
    assert_eq!(after.hold_set_at_ms, None);
    assert_eq!(after.runs, vec![3], "expiry attaches to run 3, adds no run");

    let tr = trace
        .iter()
        .find(|t| t.span_id == expired.id)
        .ok_or("fold_traced emits transition")?;
    assert_eq!(tr.from, Some(ItemState::Parked));
    assert_eq!(tr.to, Some(ItemState::Queued));

    // Timeline surfaces the transition with readable words.
    assert_eq!(summary(&expired), "snooze expired · back in queue");
    let groups = timeline(&spans);
    let found = groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .any(|row| row.id == expired.id && row.summary == "snooze expired · back in queue");
    assert!(found, "snooze_expired span appears in the item timeline");

    // A hold span also reads cleanly in the timeline and summary.
    assert!(summary(&set_span(
        &it,
        "2026-12-10T21:00:02Z",
        HoldKind::Parked,
        5,
        None
    ))
    .contains("parked by operator"));
    Ok(())
}

#[test]
fn hold_fields_leave_view_when_item_leaves_parked_state() -> Result<(), Box<dyn std::error::Error>>
{
    let it = item("o/r#2")?;
    let spans = vec![
        hold_span_with_run(
            &it,
            "2026-12-10T21:00:01Z",
            Some(1),
            HoldKind::Parked,
            10,
            None,
        ),
        mk_span(
            &it,
            "2026-12-10T21:00:02Z",
            Some(1),
            "run_started",
            json!({}),
        ),
    ];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Building));
    assert_eq!(view.hold_kind, None);
    assert_eq!(view.hold_expires_at_ms, None);
    Ok(())
}

#[test]
fn hold_cleared_span_reopens_to_queue_and_clears_hold() -> Result<(), Box<dyn std::error::Error>> {
    let it = item("o/r#3")?;
    let spans = vec![
        mk_span(
            &it,
            "2026-12-10T21:00:00Z",
            Some(4),
            "run_started",
            json!({}),
        ),
        hold_span_with_run(
            &it,
            "2026-12-10T21:00:01Z",
            Some(4),
            HoldKind::Parked,
            10,
            None,
        ),
        mk_span(
            &it,
            "2026-12-10T21:00:05Z",
            Some(4),
            HOLD_CLEARED_KIND,
            json!({"hold_kind": "parked", "set_at_ms": 10}),
        ),
    ];
    let mut trace = Vec::new();
    let view = fold_traced(&spans, Some(&mut trace));
    assert_eq!(view.state, Some(ItemState::Queued));
    assert_eq!(view.hold_kind, None);
    assert_eq!(view.runs, vec![4]);
    assert!(trace
        .iter()
        .any(|t| t.from == Some(ItemState::Parked) && t.to == Some(ItemState::Queued)));
    Ok(())
}

#[test]
fn merge_puts_held_items_in_listing_and_drops_expired_snoozes(
) -> Result<(), Box<dyn std::error::Error>> {
    let now_ms = 2_000_000;
    let held_parked = OperatorHold::new("o/r#10", HoldKind::Parked, now_ms - 500, None)?;
    let held_snooze = OperatorHold::new(
        "o/r#11",
        HoldKind::Snoozed,
        now_ms - 500,
        Some(now_ms + 60_000),
    )?;
    let expired_snooze = OperatorHold::new(
        "o/r#12",
        HoldKind::Snoozed,
        now_ms - 60_000,
        Some(now_ms - 1),
    )?;
    let mut holds = BTreeMap::new();
    for h in [&held_parked, &held_snooze, &expired_snooze] {
        holds.insert(h.item.clone(), h.clone());
    }

    // Only one item has a folded view (and its cached fold says Queued).
    let mut views = vec![ItemView {
        item: Some(item("o/r#10")?),
        state: Some(ItemState::Queued),
        ..ItemView::default()
    }];
    merge_holds_over_views(&mut views, &holds, now_ms);
    assert_eq!(
        views.len(),
        2,
        "both active held items listed; expired one not inserted"
    );
    let v10 = views
        .iter()
        .find(|v| v.item.as_ref().is_some_and(|i| i.to_string() == "o/r#10"))
        .ok_or("held item listed")?;
    assert_eq!(v10.state, Some(ItemState::Parked));
    assert_eq!(v10.hold_kind, Some(HoldKind::Parked));

    // Pairs variant behaves identically.
    let mut pairs: Vec<(ItemRef, ItemView)> = Vec::new();
    merge_holds_over_pairs(&mut pairs, &holds, now_ms);
    assert_eq!(pairs.len(), 2);
    assert!(pairs
        .iter()
        .all(|(_, v)| v.state == Some(ItemState::Parked)));

    // An expired hold never overlays a folded view either.
    let mut expired_view = ItemView {
        item: Some(item("o/r#12")?),
        state: Some(ItemState::Queued),
        ..ItemView::default()
    };
    apply_hold_to_view(&mut expired_view, &expired_snooze, now_ms);
    assert_eq!(expired_view.state, Some(ItemState::Queued));
    assert_eq!(expired_view.hold_kind, None);
    Ok(())
}

#[test]
fn count_cap_never_evicts_held_items_until_hold_clears_or_expires(
) -> Result<(), Box<dyn std::error::Error>> {
    let now_ms = 5_000_000;
    let mut holds = BTreeMap::new();
    for n in 0..5u32 {
        let kind = if n % 2 == 0 {
            HoldKind::Parked
        } else {
            HoldKind::Snoozed
        };
        let exp = (kind == HoldKind::Snoozed).then_some(now_ms + 1_000);
        let h = OperatorHold::new(&format!("o/r#{}", 100 + n), kind, now_ms, exp)?;
        holds.insert(h.item.clone(), h);
    }

    // Cap 20, filled with 50 non-held + 5 held: cap drops non-held only.
    let mut map: BTreeMap<String, u32> = BTreeMap::new();
    for n in 0..50u32 {
        map.insert(format!("o/r#{n}"), n);
    }
    for key in holds.keys() {
        map.insert(key.clone(), 999);
    }
    retain_within_cap(&mut map, 20, &holds, now_ms, |k| Some(k.clone()));
    assert_eq!(map.len(), 20);
    for key in holds.keys() {
        assert!(map.contains_key(key), "held {key} survives count cap");
    }

    // Cap smaller than the held count: held items STILL all survive.
    let mut tiny_cap_map: BTreeMap<String, u32> = holds.keys().map(|k| (k.clone(), 1)).collect();
    for n in 0..10u32 {
        tiny_cap_map.insert(format!("o/r#{n}"), n);
    }
    retain_within_cap(&mut tiny_cap_map, 2, &holds, now_ms, |k| Some(k.clone()));
    assert_eq!(
        tiny_cap_map.len(),
        5,
        "all 5 held items exempt from cap of 2"
    );
    assert!(tiny_cap_map.values().all(|v| *v == 1));

    // Once a snooze expires, it is no longer exempt.
    let after_ms = now_ms + 5_000;
    assert!(!is_held_exempt(&holds, "o/r#101", after_ms));
    assert!(is_held_exempt(&holds, "o/r#100", after_ms));
    Ok(())
}

#[test]
fn turn_end_refreshes_displayed_detail_instead_of_stale_saved_view(
) -> Result<(), Box<dyn std::error::Error>> {
    let it = item("o/r#20")?;
    let mut spans = vec![
        mk_span(&it, "2026-12-10T21:00:00Z", None, "queued", json!({})),
        mk_span(
            &it,
            "2026-12-10T21:00:01Z",
            Some(3),
            "run_started",
            json!({"model": "m"}),
        ),
    ];
    let view_before = fold(&spans);
    let detail_before = detail(&it, &spans);
    let mut state = AppState {
        selected: Some(it.clone()),
        tab: InspectorTab::Run,
        items: vec![view_before.clone()],
        detail: Some(detail_before),
        ..AppState::default()
    };

    // Same fold arriving again: nothing new to refresh (no redundant read).
    let tok1 = state.loads.items.begin();
    let same = update(
        &mut state,
        Msg::ItemsLoaded(Request::new(tok1, vec![view_before])),
    );
    assert!(
        !same.iter().any(|e| matches!(e, Effect::LoadDetail(..))),
        "unchanged item does not trigger a redundant detail read: {same:?}"
    );

    // The turn finishes (run_finished lands on the SAME run number): a
    // saved view keyed only on run list would stay stale. Turn/run-end
    // refresh must ask for the detail now.
    spans.push(mk_span(
        &it,
        "2026-12-10T21:05:00Z",
        Some(3),
        "run_finished",
        json!({"status": "success", "duration_s": 299}),
    ));
    let view_after = fold(&spans);
    assert_eq!(view_after.runs, vec![3]);
    let tok2 = state.loads.items.begin();
    let fx = update(
        &mut state,
        Msg::ItemsLoaded(Request::new(tok2, vec![view_after])),
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::LoadDetail(_, target) if target == &it)),
        "turn/run end refreshes displayed detail: {fx:?}"
    );
    Ok(())
}

#[test]
fn reopen_message_reuses_existing_run_and_tab_and_never_starts_run(
) -> Result<(), Box<dyn std::error::Error>> {
    let it = item("o/r#30")?;
    let mut live_panes = BTreeMap::new();
    live_panes.insert(it.clone(), "window-1".to_string());
    let mut run_view = spiral_core::app::RunView {
        run: Some(3),
        ..Default::default()
    };
    run_view.follow = true;
    let mut state = AppState {
        selected: Some(it.clone()),
        tab: InspectorTab::Run,
        run: run_view.clone(),
        live_panes: live_panes.clone(),
        items: vec![ItemView {
            item: Some(it.clone()),
            state: Some(ItemState::Parked),
            runs: vec![3],
            ..ItemView::default()
        }],
        ..AppState::default()
    };

    let fx = update(&mut state, Msg::ReopenHeld(it.clone()));
    assert_eq!(fx, vec![Effect::ReopenHeld { item: it.clone() }]);
    assert!(!fx.iter().any(|e| matches!(e, Effect::ForceStart { .. })));
    assert_eq!(
        state.run, run_view,
        "existing run view/tab is reused, not reset"
    );
    assert_eq!(state.live_panes, live_panes, "open pane reused");
    assert_eq!(state.tab, InspectorTab::Run);
    assert_eq!(state.selected.as_ref(), Some(&it));

    // Second re-open while already selected: still never starts a run.
    let fx2 = update(&mut state, Msg::ReopenHeld(it.clone()));
    assert_eq!(fx2, vec![Effect::ReopenHeld { item: it.clone() }]);
    assert_eq!(state.run, run_view);

    // Completion refreshes displayed state from store.
    let done = update(
        &mut state,
        Msg::ReopenHeldFinished {
            item: it.clone(),
            result: Ok("re-opened".to_string()),
        },
    );
    assert!(done.iter().any(|e| matches!(e, Effect::LoadItems(_))));
    assert!(done
        .iter()
        .any(|e| matches!(e, Effect::LoadDetail(_, target) if target == &it)));
    assert_eq!(state.toast.as_ref().map(|t| t.ok), Some(true));
    Ok(())
}
