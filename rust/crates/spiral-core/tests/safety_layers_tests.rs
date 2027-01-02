//! Safety-layer regressions (issue #234): stdout sanitization across
//! chunk boundaries, NUL stripping, and the durable admission ledger.

use spiral_core::factory::Factory;
use spiral_core::intake::{admit, IntakeState, WebhookEvent};
use spiral_core::stdout_sanitizer::{decode_field, decode_stream, encode_chunk, encode_stream};
use std::collections::VecDeque;

// ── layer 1: stdout sanitization ─────────────────────────────────────────

/// A multi-byte rune split across two chunks survives the encode→decode
/// round trip exactly (issue #234, handoff step 3).
#[test]
fn split_multibyte_rune_survives_chunk_boundary() {
    let full = "café € 100 - naïve 日本語";
    let bytes = full.as_bytes();
    let split_at = bytes.len() / 2;
    let (first, second) = bytes.split_at(split_at);
    let combined = encode_stream(&[first, second]);
    let decoded = decode_stream(&combined);
    assert_eq!(decoded.text, full, "byte-exact after decode");
    assert!(decoded.warning.is_none());
    assert!(!decoded.had_nul);
}

/// NUL bytes: the insert succeeds, the NULs are stripped, a warning is
/// carried, and no sibling content is lost (handoff step 4).
#[test]
fn nul_bytes_are_stripped_with_a_warning_and_no_content_loss() {
    let decoded = decode_stream(&encode_chunk(b"before\0after"));
    assert!(decoded.had_nul);
    assert!(decoded.warning.is_some());
    assert_eq!(decoded.text, "beforeafter", "NUL replaced, content kept");

    let legacy = decode_field("plain\0legacy");
    assert!(legacy.had_nul);
    assert_eq!(legacy.text, "plainlegacy", "the legacy path strips too");
}

// ── layer 2: the durable admission ledger ────────────────────────────────

/// An admitted event whose terminal job is deleted is STILL refused on
/// re-admission - the durable ledger exists independent of job records
/// (issue #234, handoff step 7).
#[test]
fn delete_then_readmit_is_refused_by_the_durable_ledger() {
    let event = WebhookEvent::parse(&spiral_core::intake::SseEvent {
        event: "issues".into(),
        delivery: "del-234".into(),
        signature: None,
        data: r#"{"action": "opened", "repository": {"full_name": "masoudghanbarii/spiral"}, "issue": {"number": 234, "title": "t"}, "sender": {"login": "masoudghanbarii"}}"#.into(),
    });
    let factory = test_factory();
    let mut state = IntakeState::default();

    // First admission: queued, and the durable entry recorded.
    let job = match admit(&event, &state, &factory, 100.0) {
        spiral_core::intake::Admit::Queue(job) => job,
        other => panic!("first admission should queue, got {other:?}"),
    };
    state.record_queued(job, 100.0);
    assert!(state.was_admitted("del-234"));

    // Terminal-job deletion: the queue empties AND the deliveries map is
    // cleared (the naive cleanup the issue warns about) - but the
    // ADMISSION ledger survives.
    state.queue = VecDeque::new();
    state.deliveries.clear();

    // Re-admission after deletion: refused by the durable ledger.
    assert!(state.was_admitted("del-234"));
    assert!(matches!(
        admit(&event, &state, &factory, 200.0),
        spiral_core::intake::Admit::Skip(_)
    ));
}

/// The delivery-independent identity (issue #249, handoff step 1): the
/// same occurrence redelivered on a FRESH GUID - every GUID-keyed
/// ledger and delivery window wiped, history deleted - is still
/// refused, and every disposition refuses: a failed acknowledgement
/// re-admits nothing. A genuinely new occurrence admits again.
#[test]
fn a_fresh_guid_redelivery_is_refused_by_the_admission_key() {
    use spiral_core::admission::{admission_key, Disposition};
    use spiral_core::intake::SkipReason;

    let data = r#"{"action": "opened", "repository": {"full_name": "masoudghanbarii/spiral"}, "issue": {"number": 249, "title": "the ledger"}, "sender": {"login": "masoudghanbarii"}}"#;
    let parse = |delivery: &str| {
        WebhookEvent::parse(&spiral_core::intake::SseEvent {
            event: "issues".into(),
            delivery: delivery.into(),
            signature: None,
            data: data.into(),
        })
    };
    let first = parse("del-249-a");
    let redelivered = parse("del-249-b");
    let factory = test_factory();
    let mut state = IntakeState::default();

    // The two deliveries carry one identity: one body, one occurrence.
    let key = admission_key(&first).unwrap();
    assert_eq!(admission_key(&redelivered).as_ref(), Some(&key));

    // The first delivery admits and queues; the ledger learns the run
    // and the failed acknowledgement.
    let job = match admit(&first, &state, &factory, 100.0) {
        spiral_core::intake::Admit::Queue(job) => job,
        other => panic!("the first admission should queue, got {other:?}"),
    };
    state.record_queued(job, 100.0);
    state.record_durable_admission(
        &key,
        Some("del-249-a"),
        Some("masoudghanbarii/spiral#249"),
        100.0,
    );
    state.record_durable_run(&key, 7, 101.0);
    state.record_durable_disposition(&key, Disposition::FailedAcknowledgement, 102.0);

    // The naive cleanup the issue warns about: the queue empties, the
    // delivery window and the GUID ledger are cleared.
    state.queue = VecDeque::new();
    state.deliveries.clear();
    state.admissions.clear();

    // The redelivery: refused under its OWN reason, the entry's
    // disposition irrelevant - every disposition refuses.
    match admit(&redelivered, &state, &factory, 200.0) {
        spiral_core::intake::Admit::Skip(SkipReason::AlreadyAdmitted) => {}
        other => panic!("the redelivery should skip as already admitted, got {other:?}"),
    }

    // A genuinely new occurrence - different body - admits again once
    // the item's own cooldown has passed.
    let later = WebhookEvent::parse(&spiral_core::intake::SseEvent {
        event: "issues".into(),
        delivery: "del-249-c".into(),
        signature: None,
        data: r#"{"action": "opened", "repository": {"full_name": "masoudghanbarii/spiral"}, "issue": {"number": 249, "title": "the ledger, edited"}, "sender": {"login": "masoudghanbarii"}}"#.into(),
    });
    assert_ne!(
        admission_key(&later).as_ref(),
        Some(&key),
        "a new occurrence keys fresh"
    );
    match admit(&later, &state, &factory, 1100.0) {
        spiral_core::intake::Admit::Queue(_) => {}
        other => panic!("a new occurrence should queue, got {other:?}"),
    }
}

/// A minimal factory for the admission test (one watched target, trusted
/// author, the daemon's effective budgets), mirroring intake_tests's.
fn test_factory() -> Factory {
    use spiral_core::factory::{
        Budgets, Frozen, Improve, Mode, Models, Modes, Promotion, Release, Target, Watch,
    };
    Factory {
        instructions: Default::default(),
        identity: None,
        agent: spiral_core::factory::AgentSettings::default(),
        providers: Vec::new(),
        usage_windows: Vec::new(),
        merge_policy: Default::default(),
        pipeline: Default::default(),
        switch: Default::default(),
        builder: Default::default(),
        loop_guard: spiral_core::factory::LoopGuardConfig::default(),
        relay: Default::default(),
        contention: spiral_core::factory::ContentionConfig::default(),
        outbox: None,
        alerting: None,
        alert: Vec::new(),
        stuck: None,
        holds: Default::default(),
        merge_gate: Default::default(),
        flags: None,
        runbook: None,
        confidence_gate: None,
        ci_feedback: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: Modes {
            script: Mode::Off,
            optimize: Mode::Off,
            stage: Mode::Off,
            scan: Mode::Off,
            outbox: Mode::Off,
            delivery: Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::On,
            result_delivery: Mode::Off,
            agent_archive: Mode::Off,
            subagent: Mode::Off,
            desktop: Mode::Off,
        },
        promotion: Promotion { after: 5 },
        budgets: Budgets {
            continuation_window_seconds: 30,
            max_chained_continuations: 3,
            script_seconds: 30,
            script_operations: 200,
            command_deadline_seconds: 300,
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 10,
            cooldown_seconds: 420,
            max_pending: 12,
            max_artifact_inflated_bytes: 1_073_741_824,
            max_desktops: 2,
            desktop_disk_bytes: 21_474_836_480,
            desktop_boot_seconds: 120,
        },
        models: Models {
            paused: Vec::new(),
            verify: Vec::new(),
            chain: vec![],
            efforts: Default::default(),
            effort: None,
            advisor: None,
            advisors: Default::default(),
            routes: Default::default(),
            aliases: Default::default(),
        },
        release: Release { quiet_minutes: 60 },
        watch: Watch {
            minutes: 10,
            interval_seconds: 30,
            fail_threshold: 3,
            min_success_rate: 0.8,
        },
        improve: Improve {
            max_open: 3,
            trial_items: 10,
            min_count: 3,
            window_items: 30,
            every_hours: 24,
            guard_delta: 0.1,
        },
        frozen: Frozen { paths: vec![] },
        runner_fleets: Vec::new(),
        commit_attribution: None,
        credential_scopes: Default::default(),
        delivery_limits: Default::default(),
        governance_intake: None,
        target: vec![Target {
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: "masoudghanbarii/spiral".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: Vec::new(),
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            runner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            line_automation_id: None,
        }],
        quality_budget: None,
        paused_senders: Vec::new(),
        dispatch_revalidate: true,
        image_variants: vec![],
        // Issue #157: no manifest in the fixture - the permission
        // layer is inert, the runs behave exactly as before.
        permissions: Default::default(),
        merge: None,
        diff_guard: Default::default(),
        scheduling: Default::default(),
        max_simultaneous_runs: None,
        review_thresholds: None,
        backend: Default::default(),
        tracker: Default::default(),
    }
}
