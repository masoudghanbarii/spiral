//! Stage-action catalog contract tests (issue #188) — the pure half:
//! the stage vocabulary and its fold mapping, the caller authority
//! (the active-run model, the superseded revocation, the scope cover),
//! the option-typed update fields (omitted = keep), the guarded merge
//! gate, the per-item admission cooldown, the whole `plan`'s refusals
//! and order, the shadow recording, the hook firing order, the catalog
//! built once and reused, and the raw merge absent from the catalog
//! that the MCP and CLI surfaces are generated from.

use spiral_core::factory::Mode;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::stage_action as sa;
use spiral_core::state::{self, ItemState};
use spiral_core::verify::Overall;

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

/// One ingested fact: the fold input a seeded item arrives by.
fn fact(id_text: &str, ts: &str, it: &ItemRef, run: u64, kind: &str) -> Span {
    Span::new(
        span_id("github", id_text),
        ts.to_string(),
        Some(it.clone()),
        Some(run),
        Stage::Intake,
        kind,
        "github",
        "stage-action-tests",
        serde_json::Map::new(),
    )
}

/// A stage_moved span as the executor would append (or the tests seed
/// for the fold reader's side).
fn moved(id_text: &str, ts: &str, to: &str) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert(sa::TO_ATTR.into(), serde_json::json!(to));
    Span::new(
        span_id("spiral", id_text),
        ts.to_string(),
        Some(item("masoudghanbarii/spiral#188")),
        Some(1),
        Stage::Intake,
        sa::STAGE_MOVED_KIND,
        "spiral",
        "stage-action-tests",
        attrs,
    )
}

// ------------------------------------------------------- stage vocabulary

/// The catalog stages round-trip their spellings, map to the fold
/// states, and classify the special stages: `closed` is the Done-like
/// closing stage, `backlog` the re-open one (issue #188's special
/// handling). The raw merge is spelled on no stage.
#[test]
fn the_stage_vocabulary_round_trips_and_classifies() {
    for stage in sa::TargetStage::ALL {
        assert_eq!(sa::TargetStage::parse(stage.as_str()), Some(stage));
    }
    assert_eq!(sa::TargetStage::parse("raw_merge"), None);
    assert_eq!(sa::TargetStage::parse("merged, please"), None);
    assert!(sa::TargetStage::Closed.closes_item());
    assert!(!sa::TargetStage::Closed.reopens_item());
    assert!(sa::TargetStage::Backlog.reopens_item());
    assert!(!sa::TargetStage::Backlog.closes_item());
    assert_eq!(sa::TargetStage::Closed.state(), ItemState::Closed);
    assert_eq!(sa::TargetStage::Backlog.state(), ItemState::Seen);
}

/// The fold reads a `stage_moved` span by its `attrs.to`: a move into
/// `closed` closes the item, a move back into `backlog` re-drafts it
/// (`reopened`), and a shadow one records without effect (the fold
/// ignores it, the trail keeps it).
#[test]
fn the_fold_moves_closes_and_reopens_and_ignores_shadow() {
    let it = item("masoudghanbarii/spiral#188");
    // Close: the Done-like stage ends the item.
    let spans = vec![
        fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"),
        moved("m1", "2026-12-16T10:05:00Z", "closed"),
    ];
    let view = state::fold(&spans);
    assert_eq!(view.state, Some(ItemState::Closed));
    // Reopen: the backlog move turns the `reopened` flag on, the state
    // back to seen.
    let reopen = {
        let mut attrs = serde_json::Map::new();
        attrs.insert(sa::TO_ATTR.into(), serde_json::json!("backlog"));
        Span::new(
            span_id("spiral", "m2"),
            "2026-12-16T10:10:00Z".to_string(),
            Some(it.clone()),
            Some(1),
            Stage::Intake,
            sa::STAGE_MOVED_KIND,
            "spiral",
            "stage-action-tests",
            attrs,
        )
    };
    let spans = vec![
        fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"),
        moved("m1", "2026-12-16T10:05:00Z", "closed"),
        reopen,
    ];
    let view = state::fold(&spans);
    assert_eq!(view.state, Some(ItemState::Seen));
    assert!(view.reopened, "a backlog move re-drafts the item");
    // Shadow: recorded, not folded.
    let mut shadow = moved("m3", "2026-12-16T10:15:00Z", "released");
    shadow
        .attrs
        .insert(sa::SHADOW_ATTR.into(), serde_json::json!(true));
    let spans = vec![fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"), shadow];
    let view = state::fold(&spans);
    assert_eq!(
        view.state,
        Some(ItemState::Queued),
        "a shadow move never folds"
    );
    // An unreadable `to` is skipped, never guessed.
    let mut bad = moved("m4", "2026-12-16T10:20:00Z", "not-a-stage");
    bad.attrs
        .insert(sa::TO_ATTR.into(), serde_json::json!("not-a-stage"));
    let spans = vec![fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"), bad];
    assert_eq!(state::fold(&spans).state, Some(ItemState::Queued));
}

// ------------------------------------------------------------- authority

/// The authority model: the item's newest run — its active run — is
/// the caller a move may act for; an older (superseded) caller's
/// authority is revoked, an unknown run is unknown, an item with no
/// run has no caller, and a scope-less credential is out of scope.
#[test]
fn the_authority_model_refuses_stale_unknown_and_scoped_callers() {
    let it = item("masoudghanbarii/spiral#188");
    let spans = vec![
        fact("r1", "2026-12-16T10:00:00Z", &it, 3, "queued"),
        fact("r2", "2026-12-16T10:05:00Z", &it, 7, "run_started"),
    ];
    let view = state::fold(&spans);
    assert_eq!(sa::active_run(&view), Some(7));
    // The active caller moves.
    assert_eq!(
        sa::authorize_scoped(&it, &view, 7, &["move:*".to_string()]),
        Ok(())
    );
    // The superseded caller is revoked — a retry's older run never
    // double-advances the item.
    assert_eq!(
        sa::authorize_scoped(&it, &view, 3, &["move:*".to_string()]),
        Err(sa::AuthorityRefusal::StaleRun {
            current_run: 7,
            caller_run: 3,
        })
    );
    // An unknown run is unknown.
    assert_eq!(
        sa::authorize_scoped(&it, &view, 12, &["move:*".to_string()]),
        Err(sa::AuthorityRefusal::UnknownRun { caller_run: 12 })
    );
    // Cross-scope: another repo's move scope does not cover this item.
    assert_eq!(
        sa::authorize_scoped(&it, &view, 7, &["move:other/repo".to_string()]),
        Err(sa::AuthorityRefusal::OutOfScope {
            item: "masoudghanbarii/spiral#188".to_string(),
        })
    );
    // A repo-scoped move scope covers.
    assert_eq!(
        sa::authorize_scoped(&it, &view, 7, &["move:masoudghanbarii/spiral".to_string()]),
        Ok(())
    );
    // An item with no run at all has no authoritative caller.
    let empty = vec![fact("r9", "2026-12-16T09:00:00Z", &it, 3, "queued")];
    let naked = vec![];
    let view = state::fold(&naked);
    assert_eq!(
        sa::authorize_scoped(&it, &view, 3, &["move:*".to_string()]),
        Err(sa::AuthorityRefusal::NoRun)
    );
    let _ = empty;
}

/// The request's top-level reason is its explicit named reason: it
/// records even when the update fields carry none, it counts as a real
/// change at the same-stage gate, and it wins over the carried-forward
/// reason (a named field beats the kept value).
#[test]
fn the_requests_reason_records_and_counts_as_a_change() {
    let it = item("masoudghanbarii/spiral#188");
    let spans = vec![fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued")];
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Verifying,
        expected_from: None,
        reason: Some("handoff note".into()),
        fields: sa::UpdateFields::default(),
    };
    let plan = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &request,
        Mode::On,
        10.0,
        0,
    )
    .expect("a reason names the change");
    assert_eq!(
        plan.attrs
            .get(sa::REASON_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("handoff note")
    );
    // The same-stage gate: the reason alone is a real change.
    let same_stage = sa::MoveRequest {
        to: sa::TargetStage::Queued,
        ..request.clone()
    };
    assert!(sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &same_stage,
        Mode::On,
        10.0,
        0
    )
    .is_ok());
    // And the fields' reason stands in when the top-level one is nil.
    let fielded = sa::MoveRequest {
        reason: None,
        fields: sa::UpdateFields {
            urgent: None,
            reason: Some("field note".into()),
        },
        ..request.clone()
    };
    let plan = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &fielded,
        Mode::On,
        10.0,
        0,
    )
    .unwrap();
    assert_eq!(
        plan.attrs
            .get(sa::REASON_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("field note")
    );
}

// ------------------------------------------------- option-typed updates

/// The update fields are Option-typed in, folded out: an omitted field
/// means *keep the current value*, never clear (the zero-value
/// pitfall); the current values read back off the newest move span.
#[test]
fn the_option_typed_updates_keep_what_they_do_not_name() {
    let it = item("masoudghanbarii/spiral#188");
    // The current fields read the newest move span's attrs.
    let first = moved("m1", "2026-12-16T10:05:00Z", "verifying");
    let current =
        sa::current_fields(&[fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"), first]);
    assert_eq!(
        current.urgent,
        Some(false),
        "a move without the flag records it off"
    );
    assert_eq!(current.reason, None);
    // An omitted urgent keeps the current value.
    let keep = sa::UpdateFields {
        urgent: None,
        reason: Some("carry".into()),
    };
    assert!(sa::resolve_urgent(true, &keep));
    assert!(!sa::resolve_urgent(false, &keep));
    // A named urgent sets it.
    let named = sa::UpdateFields {
        urgent: Some(true),
        reason: None,
    };
    assert!(sa::resolve_urgent(false, &named));
    // An omitted reason keeps the current reason; a named one wins.
    let current = sa::UpdateFields {
        urgent: None,
        reason: Some("old".into()),
    };
    assert_eq!(
        sa::resolve_reason(Some("older"), &current),
        Some("old".to_string())
    );
    let renamed = sa::UpdateFields {
        urgent: None,
        reason: Some("new".into()),
    };
    assert_eq!(
        sa::resolve_reason(Some("older"), &renamed),
        Some("new".to_string())
    );
}

/// A no-op move (same stage, no field, no reason) is refused and
/// nothing appends; a fielded update on the same stage is a real
/// change and moves, with the field recorded.
#[test]
fn a_no_op_move_is_refused_and_a_fielded_one_moves() {
    let it = item("masoudghanbarii/spiral#188");
    let spans = vec![fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued")];
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Queued,
        expected_from: None,
        reason: None,
        fields: sa::UpdateFields::default(),
    };
    assert_eq!(
        sa::plan(
            &spans,
            1,
            &["move:*".to_string()],
            &request,
            Mode::On,
            10.0,
            0
        ),
        Err(sa::Refusal::SameStage {
            state: ItemState::Queued
        })
    );
    // A fielded update on the same stage is a real change: it plans
    // the same move with the update recorded in the attrs.
    let update = sa::MoveRequest {
        fields: sa::UpdateFields {
            urgent: Some(true),
            reason: Some("escalated".into()),
        },
        ..request.clone()
    };
    let plan = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &update,
        Mode::On,
        10.0,
        0,
    )
    .expect("a fielded update plans");
    assert_eq!(
        plan.attrs
            .get(sa::URGENT_ATTR)
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    assert_eq!(
        plan.attrs
            .get(sa::REASON_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("escalated")
    );
}

// -------------------------------------------------------- guarded merge

/// The guarded merge gate (issue #188): no passing verdict, no merge —
/// and the raw merge is reachable by no action name at all.
#[test]
fn the_merge_gate_holds_without_a_passing_verdict() {
    let it = item("masoudghanbarii/spiral#188");
    // A verdict that failed: the gate holds.
    let mut fail_attrs = serde_json::Map::new();
    fail_attrs.insert("overall".into(), serde_json::json!("fail"));
    let fail_span = Span::new(
        span_id("verify", "v1"),
        "2026-12-16T10:01:00Z".to_string(),
        Some(it.clone()),
        Some(1),
        Stage::Verify,
        "verdict",
        "github",
        "stage-action-tests",
        fail_attrs,
    );
    let spans = vec![
        fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"),
        fail_span,
    ];
    let view = state::fold(&spans);
    assert_eq!(view.verdict, Some(Overall::Fail));
    assert!(!sa::gate_allows_merge(&view));
    // The plan refuses the merge with the gate's reason.
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Merged,
        expected_from: None,
        reason: None,
        fields: sa::UpdateFields::default(),
    };
    let refusal = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &request,
        Mode::On,
        10.0,
        0,
    )
    .expect_err("a failing item does not merge");
    assert_eq!(refusal.code(), "merge_gate");
    // The raw merge is named on no catalog action.
    assert_eq!(sa::catalog_action(sa::RAW_MERGE_NAME), None);
    assert!(!sa::catalog()
        .actions
        .iter()
        .any(|action| action.name == "raw_merge"));
}

/// Merging under a passing verdict passes the gate — the plan answers
/// with the append recipe, the fold answers merged.
#[test]
fn a_passing_verdict_merges_through_the_plan() {
    let it = item("masoudghanbarii/spiral#188");
    let mut pass_attrs = serde_json::Map::new();
    pass_attrs.insert("overall".into(), serde_json::json!("pass"));
    let pass_span = Span::new(
        span_id("verify", "v1"),
        "2026-12-16T10:01:00Z".to_string(),
        Some(it.clone()),
        Some(1),
        Stage::Verify,
        "verdict",
        "github",
        "stage-action-tests",
        pass_attrs,
    );
    let spans = vec![
        fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"),
        pass_span,
    ];
    let view = state::fold(&spans);
    assert_eq!(view.verdict, Some(Overall::Pass));
    assert!(sa::gate_allows_merge(&view));
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Merged,
        expected_from: None,
        reason: None,
        fields: sa::UpdateFields::default(),
    };
    let plan = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &request,
        Mode::On,
        10.0,
        0,
    )
    .expect("a passing item merges");
    assert_eq!(plan.to, sa::TargetStage::Merged);
    // The fold reads the appended move span back to merged.
    let appended = sa::span_of(&plan, &it, 1, "test", "2026-12-16T10:05:00Z".into());
    let moved = state::fold(&[spans.clone(), vec![appended]].concat());
    assert_eq!(moved.state, Some(ItemState::Merged));
}

// ------------------------------------------------------------- admission

/// The per-item admission cooldown (issue #40's budget on moves): a
/// move inside the cooldown refuses with the remaining seconds, a move
/// after it passes, and an item with no prior move never refuses.
#[test]
fn the_admission_cooldown_refuses_inside_and_passes_after() {
    // No prior move: never refused.
    assert_eq!(sa::admission(None, 1_000_000.0, 60), Ok(()));
    // A move 10 s ago under a 60 s cooldown: refused, ~50 s remaining.
    assert_eq!(
        sa::admission(
            Some("2026-12-16T10:00:10Z"),
            ts_to_s("2026-12-16T10:00:20Z"),
            60
        )
        .unwrap_err(),
        sa::AdmissionRefusal::CooldownActive { remaining_s: 50 }
    );
    // After the cooldown: passes.
    assert_eq!(
        sa::admission(
            Some("2026-12-16T10:00:10Z"),
            ts_to_s("2026-12-16T10:02:00Z"),
            60
        ),
        Ok(())
    );
    // An unparsable prior ts: never guessed, never refused.
    assert_eq!(sa::admission(Some("not-a-ts"), 1.0, 60), Ok(()));
    // A timestamp in the caller's future: at-most-now, never a
    // negative remaining.
    assert_eq!(
        sa::admission(
            Some("2099-01-01T00:00:00Z"),
            ts_to_s("2026-12-16T10:00:00Z"),
            60
        ),
        Ok(())
    );
}

fn ts_to_s(ts: &str) -> f64 {
    sa::ts_epoch_s(ts).unwrap()
}

// ----------------------------------------------------------------- hooks

/// The enter/leave automation hooks fire in order — leave first, then
/// enter — and a non-stage current state fires leave hooks for none.
#[test]
fn the_hooks_fire_leave_then_enter_in_order() {
    let fires = sa::hook_firing(sa::TargetStage::Merged, Some(ItemState::Verifying));
    let names: Vec<String> = fires
        .iter()
        .map(|hook| {
            format!(
                "{}:{}",
                if hook.leave { "leave" } else { "enter" },
                hook.name
            )
        })
        .collect();
    assert_eq!(
        names,
        vec!["leave:verify_requested", "enter:merge_recorded"]
    );
    // Same stage: only the enter hooks (leaving a stage you stay in is
    // not a leave).
    let fires = sa::hook_firing(sa::TargetStage::Verifying, Some(ItemState::Verifying));
    assert_eq!(fires.len(), 1);
    assert!(!fires[0].leave);
    // A non-stage (or unknown) current state fires only the enters.
    let fires = sa::hook_firing(sa::TargetStage::Verifying, None);
    assert_eq!(fires.len(), 1);
    assert!(!fires[0].leave);
}

// ---------------------------------------------------------------- shadow

/// The shadow mode records without folding: the plan marks the
/// decision, the span carries the `shadow` flag, the fold ignores it.
#[test]
fn the_shadow_mode_records_the_decision_without_an_effect() {
    let it = item("masoudghanbarii/spiral#188");
    let spans = vec![fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued")];
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Verifying,
        expected_from: None,
        reason: Some("rehearsal".into()),
        fields: sa::UpdateFields::default(),
    };
    let plan = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &request,
        Mode::Shadow,
        10.0,
        0,
    )
    .unwrap();
    assert!(plan.shadow);
    assert_eq!(
        plan.attrs
            .get(sa::SHADOW_ATTR)
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    let span = sa::span_of(&plan, &it, 1, "test", "2026-12-16T10:05:00Z".into());
    assert_eq!(
        span.attrs
            .get(sa::SHADOW_ATTR)
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    let view = state::fold(&[spans.clone(), vec![span]].concat());
    assert_eq!(
        view.state,
        Some(ItemState::Queued),
        "a shadow move never folds"
    );
}

// ------------------------------------------------------------------ plan

/// The plan's order: mode off refuses first, then authority, then the
/// optimistic from-stage, then admission — each refusal its own typed
/// reason (the API spells them).
#[test]
fn the_plan_refuses_in_its_check_order() {
    let it = item("masoudghanbarii/spiral#188");
    let spans = vec![
        fact("r1", "2026-12-16T10:00:00Z", &it, 1, "queued"),
        fact("r2", "2026-12-16T10:01:00Z", &it, 2, "run_started"),
    ];
    // Mode off first — even a good request is refused.
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Verifying,
        expected_from: None,
        reason: None,
        fields: sa::UpdateFields::default(),
    };
    assert_eq!(
        sa::plan(
            &spans,
            2,
            &["move:*".to_string()],
            &request,
            Mode::Off,
            10.0,
            0
        ),
        Err(sa::Refusal::ModeOff)
    );
    // Then authority: the stale run 1 is refused.
    assert_eq!(
        sa::plan(
            &spans,
            1,
            &["move:*".to_string()],
            &request,
            Mode::On,
            10.0,
            0
        ),
        Err(sa::Refusal::Authority(sa::AuthorityRefusal::StaleRun {
            current_run: 2,
            caller_run: 1,
        }))
    );
    // The active run 2 moves and plans the append recipe.
    let plan = sa::plan(
        &spans,
        2,
        &["move:*".to_string()],
        &request,
        Mode::On,
        10.0,
        0,
    )
    .unwrap();
    assert_eq!(plan.to, sa::TargetStage::Verifying);
    assert_eq!(
        plan.attrs
            .get(sa::TO_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("verifying")
    );
    assert_eq!(
        plan.attrs
            .get(sa::FROM_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("building")
    );
    // The optimistic from-stage: a stale expectation is refused (the
    // caller expected queued, the run_started moved it to building —
    // the item moved under the caller).
    let expected = sa::MoveRequest {
        expected_from: Some(sa::TargetStage::Queued),
        ..request.clone()
    };
    assert_eq!(
        sa::plan(
            &spans,
            2,
            &["move:*".to_string()],
            &expected,
            Mode::On,
            10.0,
            0
        )
        .unwrap_err()
        .code(),
        "from_changed"
    );
    // A matching expectation plans (the from-stage read is exact).
    let expected = sa::MoveRequest {
        expected_from: Some(sa::TargetStage::Building),
        ..request.clone()
    };
    assert!(sa::plan(
        &spans,
        2,
        &["move:*".to_string()],
        &expected,
        Mode::On,
        10.0,
        0
    )
    .is_ok());
    let _ = &request;
}

/// The cooldown rides the plan for real: a fresh move inside a
/// running cooldown refuses, one after it moves.
#[test]
fn the_plan_applies_the_cooldown() {
    let it = item("masoudghanbarii/spiral#188");
    let move_span = {
        let mut attrs = serde_json::Map::new();
        attrs.insert(sa::TO_ATTR.into(), serde_json::json!("queued"));
        Span::new(
            span_id("spiral", "m0"),
            "2026-12-16T10:00:00Z".to_string(),
            Some(it.clone()),
            Some(1),
            Stage::Intake,
            sa::STAGE_MOVED_KIND,
            "spiral",
            "stage-action-tests",
            attrs,
        )
    };
    let spans = vec![
        fact("r1", "2026-12-16T09:59:00Z", &it, 1, "queued"),
        move_span,
    ];
    let request = sa::MoveRequest {
        item: it.clone(),
        to: sa::TargetStage::Verifying,
        expected_from: None,
        reason: None,
        fields: sa::UpdateFields::default(),
    };
    // 30 s after the move, a 60 s cooldown: refused with the remaining.
    let now = sa::ts_epoch_s("2026-12-16T10:00:30Z").unwrap();
    assert_eq!(
        sa::plan(
            &spans,
            1,
            &["move:*".to_string()],
            &request,
            Mode::On,
            now,
            60
        ),
        Err(sa::Refusal::Admission(
            sa::AdmissionRefusal::CooldownActive { remaining_s: 30 }
        ))
    );
    // 900 s later: passes.
    let now = sa::ts_epoch_s("2026-12-16T10:15:00Z").unwrap();
    let plan = sa::plan(
        &spans,
        1,
        &["move:*".to_string()],
        &request,
        Mode::On,
        now,
        60,
    )
    .unwrap();
    assert_eq!(
        plan.attrs
            .get(sa::FROM_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("queued")
    );
}

// ---------------------------------------------------------------- catalog

/// The catalog is built once and reused: every call hands back the
/// same static — never a per-request rebuild (the hot-path pitfall).
#[test]
fn the_catalog_is_built_once_and_reused() {
    assert!(std::ptr::eq(sa::catalog(), sa::catalog()));
    let names: Vec<&str> = sa::catalog().actions.iter().map(|a| a.name).collect();
    assert_eq!(names, vec!["stage_move", sa::CATALOG_MERGE]);
    assert!(sa::catalog_action("stage_move").is_some());
    assert!(sa::catalog_action("merge").is_some());
    // The raw merge: absent by name and by content.
    assert!(sa::catalog_action("raw_merge").is_none());
    // The schemas are complete: required fields ride the schema.
    let def = sa::catalog_action("stage_move").unwrap();
    assert_eq!(
        def.input_schema["required"],
        serde_json::json!(["item", "to", "run"])
    );
    let merge = sa::catalog_action("merge").unwrap();
    assert_eq!(
        merge.input_schema["required"],
        serde_json::json!(["item", "run"])
    );
}

/// Every fold stage name the plan records round-trips through the
/// state parser (the API's state spellings).
#[test]
fn the_state_spellings_round_trip() {
    use spiral_core::state::ItemState;
    for (text, state) in [
        ("seen", ItemState::Seen),
        ("queued", ItemState::Queued),
        ("verifying", ItemState::Verifying),
        ("merged", ItemState::Merged),
        ("closed", ItemState::Closed),
    ] {
        assert_eq!(sa::state_parse(text), Some(state));
        assert_eq!(sa::state_spelling(state), text);
    }
    assert_eq!(sa::state_parse("nope"), None);
}
