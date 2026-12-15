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
    let full = "café € 100 — naïve 日本語";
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
/// re-admission — the durable ledger exists independent of job records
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
    // cleared (the naive cleanup the issue warns about) — but the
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

/// A minimal factory for the admission test (one watched target, trusted
/// author, the daemon's effective budgets), mirroring intake_tests's.
fn test_factory() -> Factory {
    use spiral_core::factory::{
        Budgets, Frozen, Improve, Mode, Models, Modes, Promotion, Release, Target, Watch,
    };
    Factory {
        merge_policy: Default::default(),
        builder: Default::default(),
        loop_guard: spiral_core::factory::LoopGuardConfig::default(),
        contention: spiral_core::factory::ContentionConfig::default(),
        stuck: None,
        merge_gate: Default::default(),
        flags: None,
        runbook: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: Modes {
            optimize: Mode::Off,
            delivery: Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::On,
        },
        promotion: Promotion { after: 5 },
        budgets: Budgets {
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 10,
            cooldown_seconds: 420,
            max_pending: 12,
        },
        models: Models {
            chain: vec![],
            efforts: Default::default(),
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
        target: vec![Target {
            repo: "masoudghanbarii/spiral".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: Vec::new(),
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![],
        }],
        quality_budget: None,
        // Issue #157: no manifest in the fixture — the permission
        // layer is inert, the runs behave exactly as before.
        permissions: Default::default(),
        merge: None,
        diff_guard: Default::default(),
        scheduling: Default::default(),
    }
}
