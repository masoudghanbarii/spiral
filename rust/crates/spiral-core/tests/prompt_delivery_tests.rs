//! Regression tests for the pure prompt delivery-confirmation gate
//! (issue #6119): holding-store states, `(item, attempt)` dedupe, factory
//! capability modes, span schema and the work-item state fold.

use spiral_core::factory::Mode;
use spiral_core::prompt_delivery::{
    HoldOutcome, HoldingStore, PromptGate, PromptState, RestoreCause, RestoreReason, SpanContext,
    TransitionOutcome, PROMPT_DELIVERED, PROMPT_HELD, PROMPT_RESTORED,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::{app, state};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn item(issue: u64) -> ItemRef {
    ItemRef {
        owner: "masoudghanbarii".into(),
        repo: "spiral".into(),
        issue,
    }
}

fn ts(second: u64) -> String {
    format!("2027-01-02T10:00:{second:02}Z")
}

fn meta(ts: &str) -> SpanContext<'_> {
    SpanContext {
        run: Some(9),
        ts,
        factory: "0123456789ab",
    }
}

#[test]
fn holding_store_persists_pending_until_delivery_and_restores_with_reason() -> TestResult {
    let who = item(6119);
    let mut store = HoldingStore::default();

    assert_eq!(
        store.hold(&who, 1, "review note: tighten retry budget", &ts(1)),
        HoldOutcome::Held
    );
    let held = store.held(&who, 1).ok_or("note held")?;
    assert_eq!(held.state, PromptState::Pending);
    assert_eq!(held.note, "review note: tighten retry budget");
    assert_eq!(store.held_notes().len(), 1);

    assert_eq!(
        store.hold(&who, 1, "tampered replacement", &ts(2)),
        HoldOutcome::Duplicate
    );
    let still = store.held(&who, 1).ok_or("note still held")?;
    assert_eq!(still.note, "review note: tighten retry budget");

    assert_eq!(
        store.confirm(&who, 1, 4242, &ts(3)),
        TransitionOutcome::Applied
    );
    assert!(store.held(&who, 1).is_none());
    let receipt = store.record(&who, 1).ok_or("receipt kept")?;
    assert_eq!(receipt.state, PromptState::Delivered);
    assert_eq!(receipt.pid, Some(4242));
    assert!(store.contains_attempt(&who, 1));

    assert_eq!(
        store.restore(&who, 1, RestoreReason::EarlyExit, "late exit", &ts(4)),
        TransitionOutcome::Rejected
    );
    assert_eq!(
        store.confirm(&who, 1, 4242, &ts(5)),
        TransitionOutcome::Duplicate
    );

    store.hold(&who, 2, "second note", &ts(7));
    assert_eq!(
        store.restore(
            &who,
            2,
            RestoreReason::SignInFailure,
            "please sign in",
            &ts(8)
        ),
        TransitionOutcome::Applied
    );
    let restored = store.held(&who, 2).ok_or("restored to holding area")?;
    assert_eq!(restored.state, PromptState::Restored);
    assert_eq!(restored.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(restored.detail.as_deref(), Some("please sign in"));
    assert!(restored.attempt_failed);
    assert_eq!(restored.note, "second note");

    assert_eq!(
        store.restore(&who, 2, RestoreReason::EarlyExit, "again", &ts(9)),
        TransitionOutcome::Duplicate
    );
    assert_eq!(
        store.confirm(&who, 2, 9999, &ts(10)),
        TransitionOutcome::Rejected
    );

    assert_eq!(store.next_attempt(&who), 3);
    store.hold(&who, 3, "third note", &ts(11));
    assert_eq!(store.held_notes().len(), 2);

    let json = serde_json::to_string(&store)?;
    let back: HoldingStore = serde_json::from_str(&json)?;
    assert_eq!(back, store);
    Ok(())
}

#[test]
fn factory_modes_off_shadow_on_gate_behavior_and_spans() -> TestResult {
    let who = item(6119);
    let mut off = PromptGate::new(Mode::Off, HoldingStore::default());
    assert!(off.hold(&who, 1, "note", meta(&ts(1))).is_empty());
    assert!(off.deliver(&who, 1, 77, meta(&ts(2))).is_empty());
    assert!(off
        .restore(
            &who,
            1,
            RestoreCause {
                reason: RestoreReason::EarlyExit,
                detail: "exit",
                exit_code: Some(1),
            },
            meta(&ts(3)),
        )
        .is_empty());
    assert!(off.live.records.is_empty() && off.shadow.records.is_empty());

    let mut shadow = PromptGate::new(Mode::Shadow, HoldingStore::default());
    let shadow_meta = SpanContext {
        run: Some(3),
        ts: &ts(4),
        factory: "0123456789ab",
    };
    let held_spans = shadow.hold(&who, 1, "shadow note", shadow_meta);
    assert_eq!(held_spans.len(), 1);
    assert_eq!(held_spans[0].kind, PROMPT_HELD);
    assert_eq!(held_spans[0].attrs["state"], "pending");
    assert_eq!(held_spans[0].attrs["mode"], "shadow");
    assert_eq!(held_spans[0].attrs["shadow"], true);
    assert!(shadow.live.records.is_empty());
    let shadow_held = shadow.shadow.held(&who, 1).ok_or("shadow held")?;
    assert_eq!(shadow_held.state, PromptState::Pending);

    let shadow_ts2 = ts(5);
    let restored_spans = shadow.restore(
        &who,
        1,
        RestoreCause {
            reason: RestoreReason::BadConfig,
            detail: "invalid configuration",
            exit_code: Some(2),
        },
        SpanContext {
            run: Some(3),
            ts: &shadow_ts2,
            factory: "0123456789ab",
        },
    );
    assert_eq!(restored_spans.len(), 1);
    assert_eq!(restored_spans[0].kind, PROMPT_RESTORED);
    assert_eq!(restored_spans[0].attrs["reason"], "bad_config");
    assert_eq!(restored_spans[0].attrs["exit_code"], 2);
    assert_eq!(restored_spans[0].attrs["state"], "restored");
    assert_eq!(restored_spans[0].attrs["attempt_failed"], true);
    assert!(shadow.live.records.is_empty());

    let mut live = PromptGate::new(Mode::On, HoldingStore::default());
    let spans1 = live.hold(&who, 1, "live note", meta(&ts(6)));
    assert_eq!(spans1.len(), 1);
    assert_eq!(spans1[0].kind, PROMPT_HELD);
    assert_eq!(spans1[0].attrs["mode"], "on");
    assert_eq!(spans1[0].attrs["shadow"], false);
    assert!(live.hold(&who, 1, "live note", meta(&ts(7))).is_empty());

    let spans2 = live.deliver(&who, 1, 321, meta(&ts(8)));
    assert_eq!(spans2.len(), 1);
    assert_eq!(spans2[0].kind, PROMPT_DELIVERED);
    assert_eq!(spans2[0].attrs["pid"], 321);
    assert!(live.hold(&who, 1, "live note", meta(&ts(9))).is_empty());
    assert!(live.deliver(&who, 1, 321, meta(&ts(10))).is_empty());
    assert!(live.live.held(&who, 1).is_none());

    for span in [&spans1[0], &spans2[0], &restored_spans[0]] {
        span.validate()?;
        assert_eq!(span.id.len(), 16);
        assert_eq!(span.source, "spiral");
    }
    assert_eq!(spans1[0].run, Some(9));
    assert_eq!(restored_spans[0].run, Some(3));
    Ok(())
}

fn raw_span(kind: &str, who: &ItemRef, run: u64, ts: String) -> Span {
    Span::new(
        span_id("test", &format!("{kind}:{who}:{run}:{ts}")),
        ts,
        Some(who.clone()),
        Some(run),
        Stage::Run,
        kind,
        "spiral",
        "0123456789ab",
        serde_json::Map::new(),
    )
}

#[test]
fn state_fold_distinguishes_held_delivered_restored_and_surfaces_run_view() -> TestResult {
    let a = item(6119);
    let b = item(6120);
    let c = item(6121);

    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());
    let mut a_spans = vec![raw_span("run_started", &a, 7, ts(1))];
    a_spans.extend(gate.hold(
        &a,
        1,
        "note a",
        SpanContext {
            run: Some(7),
            ts: &ts(2),
            factory: "0123456789ab",
        },
    ));
    a_spans.extend(gate.restore(
        &a,
        1,
        RestoreCause {
            reason: RestoreReason::SignInFailure,
            detail: "not logged in",
            exit_code: Some(1),
        },
        SpanContext {
            run: Some(7),
            ts: &ts(3),
            factory: "0123456789ab",
        },
    ));

    let folded_a = state::fold(&a_spans);
    assert_eq!(folded_a.state, Some(state::ItemState::Building));
    let pv = folded_a
        .prompt_delivery
        .as_ref()
        .ok_or("prompt state folded")?;
    assert_eq!(pv.state, PromptState::Restored);
    assert_eq!(pv.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(pv.attempt, 1);
    assert!(pv.attempt_failed);
    assert!(
        folded_a.preview.contains("prompt restored"),
        "preview: {}",
        folded_a.preview
    );
    assert_eq!(app::summary(&a_spans[1]), "prompt held (attempt 1)");
    assert_eq!(
        app::summary(&a_spans[2]),
        "prompt restored: sign_in_failure (attempt 1)"
    );
    assert!(app::failure(&a_spans[2]));

    let detail_a = app::detail(&a, &a_spans);
    assert_eq!(detail_a.view.prompt_delivery, folded_a.prompt_delivery);
    assert!(detail_a.groups.iter().any(|g| g.run == Some(7)));

    let mut gate_b = PromptGate::new(Mode::On, HoldingStore::default());
    let mut b_spans = gate_b.hold(
        &b,
        4,
        "note b",
        SpanContext {
            run: Some(8),
            ts: &ts(4),
            factory: "0123456789ab",
        },
    );
    b_spans.extend(gate_b.deliver(
        &b,
        4,
        555,
        SpanContext {
            run: Some(8),
            ts: &ts(5),
            factory: "0123456789ab",
        },
    ));
    let folded_b = state::fold(&b_spans);
    let pb = folded_b.prompt_delivery.ok_or("delivered folded")?;
    assert_eq!(pb.state, PromptState::Delivered);
    assert_eq!(pb.pid, Some(555));
    assert_eq!(pb.reason, None);
    assert_eq!(
        app::summary(&b_spans[1]),
        "prompt delivered, agent alive (attempt 4)"
    );

    let mut gate_c = PromptGate::new(Mode::Shadow, HoldingStore::default());
    let mut c_spans = vec![raw_span("run_started", &c, 2, ts(1))];
    c_spans.extend(gate_c.hold(
        &c,
        1,
        "shadow note",
        SpanContext {
            run: Some(2),
            ts: &ts(6),
            factory: "0123456789ab",
        },
    ));
    c_spans.extend(gate_c.restore(
        &c,
        1,
        RestoreCause {
            reason: RestoreReason::EarlyExit,
            detail: "exited fast",
            exit_code: Some(1),
        },
        SpanContext {
            run: Some(2),
            ts: &ts(7),
            factory: "0123456789ab",
        },
    ));
    let folded_c = state::fold(&c_spans);
    assert!(folded_c.prompt_delivery.is_none());
    let pc = folded_c.prompt_delivery_shadow.ok_or("shadow visible")?;
    assert_eq!(pc.state, PromptState::Restored);
    assert_eq!(pc.mode, "shadow");
    assert_eq!(
        app::summary(&c_spans[2]),
        "prompt restored: early_exit (attempt 1) · shadow"
    );
    assert!(!app::failure(&c_spans[2]));
    Ok(())
}
