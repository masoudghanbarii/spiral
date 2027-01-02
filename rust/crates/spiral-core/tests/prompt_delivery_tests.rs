//! Regression tests for the pure prompt delivery-confirmation gate
//! (issue #6119): holding-store states, `(item, attempt)` dedupe, factory
//! capability modes, span schema and the work-item state fold.

use spiral_core::factory::Mode;
use spiral_core::prompt_delivery::{
    HoldingStore, PromptGate, PromptState, RestoreReason, TransitionOutcome, PROMPT_DELIVERED,
    PROMPT_HELD, PROMPT_RESTORED,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::{app, state};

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

#[test]
fn holding_store_persists_pending_until_delivery_and_restores_with_reason() {
    let who = item(6119);
    let mut store = HoldingStore::default();

    assert_eq!(
        store.hold(&who, 1, "review note: tighten retry budget", &ts(1)),
        spiral_core::prompt_delivery::HoldOutcome::Held
    );
    let held = store.held(&who, 1).expect("in holding area");
    assert_eq!(held.state, PromptState::Pending);
    assert_eq!(held.note, "review note: tighten retry budget");
    assert_eq!(store.held_notes().len(), 1);

    // Re-holding the same attempt never overwrites the note or resets it.
    assert_eq!(
        store.hold(&who, 1, "tampered replacement", &ts(2)),
        spiral_core::prompt_delivery::HoldOutcome::Duplicate
    );
    assert_eq!(
        store.held(&who, 1).unwrap().note,
        "review note: tighten retry budget"
    );

    // Confirm delivery removes from the active holding area, keeps a receipt.
    assert_eq!(
        store.confirm(&who, 1, 4242, &ts(3)),
        TransitionOutcome::Applied
    );
    assert!(
        store.held(&who, 1).is_none(),
        "removed from holding area only on delivery"
    );
    let receipt = store.record(&who, 1).expect("receipt kept for dedupe");
    assert_eq!(receipt.state, PromptState::Delivered);
    assert_eq!(receipt.pid, Some(4242));
    assert!(store.contains_attempt(&who, 1));

    // Delivered is terminal: never restored back, never re-confirmed differently.
    assert_eq!(
        store.restore(&who, 1, RestoreReason::EarlyExit, "late exit", &ts(4)),
        TransitionOutcome::Rejected
    );
    assert_eq!(
        store.confirm(&who, 1, 4242, &ts(5)),
        TransitionOutcome::Duplicate
    );
    assert_eq!(
        store.restore(&who, 1, RestoreReason::BadConfig, "x", &ts(6)),
        TransitionOutcome::Rejected
    );

    // Attempt 2 fails and is restored to the holding store with its reason.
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
    let restored = store.held(&who, 2).expect("restored to holding area");
    assert_eq!(restored.state, PromptState::Restored);
    assert_eq!(restored.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(restored.detail.as_deref(), Some("please sign in"));
    assert!(restored.attempt_failed);
    assert_eq!(restored.note, "second note");

    // Idempotent restore and no late flip after restore -> no duplicate send.
    assert_eq!(
        store.restore(&who, 2, RestoreReason::EarlyExit, "again", &ts(9)),
        TransitionOutcome::Duplicate
    );
    assert_eq!(
        store.confirm(&who, 2, 9999, &ts(10)),
        TransitionOutcome::Rejected
    );
    assert_eq!(
        store.held(&who, 2).unwrap().reason,
        Some(RestoreReason::SignInFailure)
    );

    // Redelivery uses a fresh attempt number; attempts are independent.
    assert_eq!(store.next_attempt(&who), 3);
    store.hold(&who, 3, "third note", &ts(11));
    assert!(store.contains_attempt(&who, 2));
    assert_eq!(store.held_notes().len(), 2);

    // Serde round-trip of the durable record set.
    let json = serde_json::to_string(&store).unwrap();
    let back: HoldingStore = serde_json::from_str(&json).unwrap();
    assert_eq!(back, store);
}

#[test]
fn factory_modes_off_shadow_on_gate_behavior_and_spans() {
    let who = item(6119);
    let mut off = PromptGate::new(Mode::Off, HoldingStore::default());
    assert!(off
        .hold(&who, 1, "note", Some(3), &ts(1), "0123456789ab")
        .is_empty());
    assert!(off
        .deliver(&who, 1, 77, Some(3), &ts(2), "0123456789ab")
        .is_empty());
    assert!(off
        .restore(
            &who,
            1,
            RestoreReason::EarlyExit,
            "exit",
            Some(1),
            Some(3),
            &ts(3),
            "0123456789ab"
        )
        .is_empty());
    assert!(off.live.records.is_empty() && off.shadow.records.is_empty());

    let mut shadow = PromptGate::new(Mode::Shadow, HoldingStore::default());
    let held_spans = shadow.hold(&who, 1, "shadow note", Some(3), &ts(4), "0123456789ab");
    assert_eq!(held_spans.len(), 1);
    assert_eq!(held_spans[0].kind, PROMPT_HELD);
    assert_eq!(held_spans[0].attrs["state"], "pending");
    assert_eq!(held_spans[0].attrs["mode"], "shadow");
    assert_eq!(held_spans[0].attrs["shadow"], true);
    assert!(
        shadow.live.records.is_empty(),
        "shadow never writes live holding store"
    );
    assert_eq!(
        shadow.shadow.held(&who, 1).unwrap().state,
        PromptState::Pending
    );
    let restored_spans = shadow.restore(
        &who,
        1,
        RestoreReason::BadConfig,
        "invalid configuration",
        Some(2),
        Some(3),
        &ts(5),
        "0123456789ab",
    );
    assert_eq!(restored_spans.len(), 1);
    assert_eq!(restored_spans[0].kind, PROMPT_RESTORED);
    assert_eq!(restored_spans[0].attrs["reason"], "bad_config");
    assert_eq!(restored_spans[0].attrs["exit_code"], 2);
    assert_eq!(restored_spans[0].attrs["state"], "restored");
    assert_eq!(restored_spans[0].attrs["attempt_failed"], true);
    assert!(shadow.live.records.is_empty());

    let mut live = PromptGate::new(Mode::On, HoldingStore::default());
    let spans1 = live.hold(&who, 1, "live note", Some(9), &ts(6), "0123456789ab");
    assert_eq!(spans1.len(), 1);
    assert_eq!(spans1[0].kind, PROMPT_HELD);
    assert_eq!(spans1[0].attrs["mode"], "on");
    assert_eq!(spans1[0].attrs["shadow"], false);
    assert!(live
        .hold(&who, 1, "live note", Some(9), &ts(7), "0123456789ab")
        .is_empty());

    let spans2 = live.deliver(&who, 1, 321, Some(9), &ts(8), "0123456789ab");
    assert_eq!(spans2.len(), 1);
    assert_eq!(spans2[0].kind, PROMPT_DELIVERED);
    assert_eq!(spans2[0].attrs["pid"], 321);
    assert!(live
        .hold(&who, 1, "live note", Some(9), &ts(9), "0123456789ab")
        .is_empty());
    assert!(live
        .deliver(&who, 1, 321, Some(9), &ts(10), "0123456789ab")
        .is_empty());
    assert!(live.live.held(&who, 1).is_none());

    for span in [&spans1[0], &spans2[0], &restored_spans[0]] {
        span.validate().expect("span passes schema validation");
        assert_eq!(span.id.len(), 16);
        assert_eq!(span.source, "spiral");
        assert_eq!(
            span.run,
            if span.kind == PROMPT_RESTORED {
                Some(3)
            } else {
                Some(9)
            }
        );
    }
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
fn state_fold_distinguishes_held_delivered_restored_and_surfaces_run_view() {
    let a = item(6119);
    let b = item(6120);
    let c = item(6121);

    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());
    let mut a_spans = vec![raw_span("run_started", &a, 7, ts(1))];
    a_spans.extend(gate.hold(&a, 1, "note a", Some(7), &ts(2), "0123456789ab"));
    a_spans.extend(gate.restore(
        &a,
        1,
        RestoreReason::SignInFailure,
        "not logged in",
        Some(1),
        Some(7),
        &ts(3),
        "0123456789ab",
    ));

    let folded_a = state::fold(&a_spans);
    assert_eq!(folded_a.state, Some(state::ItemState::Building));
    let pv = folded_a
        .prompt_delivery
        .as_ref()
        .expect("prompt state folded");
    assert_eq!(pv.state, PromptState::Restored);
    assert_eq!(pv.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(pv.attempt, 1);
    assert!(pv.attempt_failed);
    assert!(
        folded_a.preview.contains("prompt restored"),
        "preview: {}",
        folded_a.preview
    );
    assert!(a_spans[1].kind == PROMPT_HELD);
    assert_eq!(app::summary(&a_spans[1]), "prompt held (attempt 1)");
    assert_eq!(
        app::summary(&a_spans[2]),
        "prompt restored: sign_in_failure (attempt 1)"
    );
    assert!(
        app::failure(&a_spans[2]),
        "live restored prompt flags failure"
    );

    let detail_a = app::detail(&a, &a_spans);
    assert_eq!(detail_a.view.prompt_delivery, folded_a.prompt_delivery);
    assert!(detail_a.groups.iter().any(|g| g.run == Some(7)));

    // Held -> delivered per item.
    let mut gate_b = PromptGate::new(Mode::On, HoldingStore::default());
    let mut b_spans = gate_b.hold(&b, 4, "note b", Some(8), &ts(4), "0123456789ab");
    b_spans.extend(gate_b.deliver(&b, 4, 555, Some(8), &ts(5), "0123456789ab"));
    let folded_b = state::fold(&b_spans);
    let pb = folded_b.prompt_delivery.unwrap();
    assert_eq!(pb.state, PromptState::Delivered);
    assert_eq!(pb.pid, Some(555));
    assert_eq!(pb.reason, None);
    assert_eq!(
        app::summary(&b_spans[1]),
        "prompt delivered, agent alive (attempt 4)"
    );

    // Shadow transitions are visible per item in their own slot and do
    // not overwrite live state or trip failure flags.
    let mut gate_c = PromptGate::new(Mode::Shadow, HoldingStore::default());
    let mut c_spans = vec![raw_span("run_started", &c, 2, ts(1))];
    c_spans.extend(gate_c.hold(&c, 1, "shadow note", Some(2), &ts(6), "0123456789ab"));
    c_spans.extend(gate_c.restore(
        &c,
        1,
        RestoreReason::EarlyExit,
        "exited fast",
        Some(1),
        Some(2),
        &ts(7),
        "0123456789ab",
    ));
    let folded_c = state::fold(&c_spans);
    assert!(
        folded_c.prompt_delivery.is_none(),
        "shadow never overwrites live prompt state"
    );
    let pc = folded_c
        .prompt_delivery_shadow
        .expect("shadow visible on fold");
    assert_eq!(pc.state, PromptState::Restored);
    assert_eq!(pc.mode, "shadow");
    assert_eq!(
        app::summary(&c_spans[2]),
        "prompt restored: early_exit (attempt 1) · shadow"
    );
    assert!(
        !app::failure(&c_spans[2]),
        "shadow rehearsal never flags run failed"
    );
}
