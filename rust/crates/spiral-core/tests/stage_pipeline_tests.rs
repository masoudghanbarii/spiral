//! Regression tests for the user-defined stage pipelines (issue #200).
//! One test per agent-handoff step, in the handoff's own order: the
//! migration's legacy pool, the reversible identity change, the
//! step-scoped retry, live-definition admission with snapshot
//! fallback, the feature-flag gate, the deadlock-free dual locks, the
//! transactional removal, the plan/apply identity unification, the
//! strict auto-advance booleans, the hard stage maximum, and the
//! queue snapshot's per-step stage metadata.

use spiral_core::span::ItemRef;
use spiral_core::stage_pipeline::{
    acquire_both, admit_row, advance, apply_stage_rename, backfill, capacity_at, expand_legacy,
    identities, PipelineConfig, PipelineError, RowState, StageAdmit, StageDef, StageEditor,
    StageIdentity, StagePipeline, StagePlacement, StepRow, LEGACY_SHARED_CAPACITY, MAX_STAGES,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn item(number: u64) -> ItemRef {
    ItemRef {
        owner: "o".into(),
        repo: "r".into(),
        issue: number,
    }
}

fn pipeline(stages: &[(&str, &[&str], Option<u64>, bool)]) -> StagePipeline {
    StagePipeline::from_defs(
        stages
            .iter()
            .map(|(key, steps, capacity, auto)| StageDef {
                key: key.to_string(),
                steps: steps.iter().map(|s| s.to_string()).collect(),
                capacity: *capacity,
                auto_advance: *auto,
            })
            .collect(),
    )
    .unwrap_or_else(|errors| panic!("the test pipeline is valid: {errors:?}"))
}

fn row(
    number: u64,
    delivery: &str,
    stage: &str,
    step: &str,
    capacity: u64,
    state: RowState,
) -> StepRow {
    StepRow {
        item: item(number),
        delivery: delivery.into(),
        stage: stage.into(),
        step: step.into(),
        capacity,
        state,
    }
}

fn id(row: &StepRow) -> String {
    row.row_id()
}

// ------------------------------------------------------------------------
// Handoff step 1: the backfill migration; legacy rows with an empty
// stage key draw from the conservative shared pool, never a bypass.
// ------------------------------------------------------------------------

/// A legacy record (no stage on it at all) backfills key-empty, and
/// its admission capacity is the shared pool — not the default stage
/// capacity, not a bypass.
#[test]
fn migration_backfills_legacy_rows_onto_the_shared_pool() {
    let legacy = spiral_core::stage_pipeline::LegacyDispatch {
        item: item(1),
        delivery: "d1".into(),
        stage: String::new(),
        step: String::new(),
        capacity: 0,
    };
    let (rows, report) = backfill(&[legacy]);
    assert_eq!(report.dispatches, 1);
    assert_eq!(report.rows, 1);
    assert_eq!(report.legacy_pool, 1);
    assert_eq!(rows[0].stage, "");
    assert_eq!(rows[0].step, "");

    // The pool is the conservative limit, whatever pipelines exist.
    let live = pipeline(&[("build", &[], None, false)]);
    assert_eq!(capacity_at(Some(&live), &rows[0]), LEGACY_SHARED_CAPACITY);

    // The pool is SHARED and FINITE: rows fill it together, and the
    // next legacy record finds it full — never a bypass of the limit.
    let mut legacy_rows = backfill(
        &(0..LEGACY_SHARED_CAPACITY)
            .map(|i| spiral_core::stage_pipeline::LegacyDispatch {
                item: item(10 + i),
                delivery: format!("legacy{i}"),
                stage: String::new(),
                step: String::new(),
                capacity: 0,
            })
            .collect::<Vec<_>>(),
    )
    .0;
    let next = StepRow::legacy(item(2), "d2".into());
    assert_eq!(
        admit_row(Some(&live), &legacy_rows, &next),
        StageAdmit::Full {
            limit: LEGACY_SHARED_CAPACITY
        }
    );
    // A finished legacy row holds nothing: the pool frees up.
    legacy_rows[0].state = RowState::Done;
    let (_, report) = backfill(&[]);
    assert_eq!(report.rows, 0);
    assert_eq!(
        admit_row(Some(&live), &legacy_rows, &next),
        StageAdmit::Admit
    );
}

/// A record WITH a stage key backfills stamped as it stands: its
/// stage, its step (the implicit step when the record names none) and
/// its captured capacity ride on.
#[test]
fn migration_backfills_stamped_rows_verbatim() {
    let stamped = spiral_core::stage_pipeline::LegacyDispatch {
        item: item(3),
        delivery: "d3".into(),
        stage: "soak".into(),
        step: String::new(),
        capacity: 2,
    };
    let (rows, report) = backfill(&[stamped]);
    assert_eq!(report.legacy_pool, 0);
    assert_eq!(rows[0].stage, "soak");
    assert_eq!(rows[0].step, "main");
    assert_eq!(rows[0].capacity, 2);
    // The snapshot capacity survives: capacity_at prefers the LIVE
    // stage when it exists, and falls back to the stamped 2 when not.
    assert_eq!(capacity_at(None, &rows[0]), 2);
}

// ------------------------------------------------------------------------
// Handoff step 2: the one-row-per-step identity with the reversible
// drain-and-restore migration.
// ------------------------------------------------------------------------

/// A fan-out record expands to ONE ROW PER STEP, every sibling
/// distinct; the drain → restore round trip returns the ledger
/// unchanged and a pre-existing dispatch identity survives it; the
/// re-key stamps a legacy row into the entry stage without dropping
/// anything.
#[test]
fn drain_rekey_restore_is_reversible_and_identity_survives() {
    // Expand one legacy dispatch of a fan-out stage: three siblings,
    // distinct identities, one shared delivery.
    let legacy = spiral_core::stage_pipeline::LegacyDispatch {
        item: item(4),
        delivery: "d4".into(),
        stage: "build".into(),
        step: String::new(),
        capacity: 2,
    };
    let expanded = expand_legacy(
        &legacy,
        &["lint".to_string(), "unit".to_string(), "docs".to_string()],
    );
    assert_eq!(expanded.len(), 3);
    let ids: Vec<String> = expanded.iter().map(|r| r.row_id()).collect();
    assert_eq!(ids.len(), 3);
    for (i, a) in ids.iter().enumerate() {
        for b in ids.iter().skip(i + 1) {
            assert_ne!(a, b, "sibling rows carry distinct identities");
        }
    }
    assert!(ids.iter().all(|id| id.contains("d4")));

    // The round trip: drain → (no rekey needed) → restore returns
    // exactly the drained ledger.
    let ledger = vec![expanded[0].clone(), expanded[2].clone()];
    let restored = spiral_core::stage_pipeline::PipelineRows::drain(&ledger).restore();
    assert_eq!(restored, ledger);

    // The re-key: a legacy (stage-less) row in a drained ledger gets
    // the entry stage and its snapshot stamped; the staged row
    // beside it survives untouched; the restore keeps everything.
    let entry_pipeline = pipeline(&[
        ("review", &["triage"], Some(3), true),
        ("soak", &[], None, false),
    ]);
    let mixed = vec![
        StepRow::legacy(item(5), "d5".into()),
        row(6, "d6", "soak", "main", 2, RowState::Running),
    ];
    let drained = spiral_core::stage_pipeline::PipelineRows::drain(&mixed);
    let rekeyed = drained.rekey(Some(&entry_pipeline));
    assert_eq!(rekeyed.len(), 2, "no row is stranded by the rekey");
    assert_eq!(rekeyed[0].stage, "review");
    assert_eq!(rekeyed[0].step, "main");
    assert_eq!(rekeyed[0].capacity, 3);
    assert_eq!(rekeyed[1], mixed[1], "the staged row's identity survives");
    let back = spiral_core::stage_pipeline::PipelineRows { drained: rekeyed }.restore();
    assert_eq!(back.len(), 2);
}

// ------------------------------------------------------------------------
// Handoff step 3: the step-scoped retry.
// ------------------------------------------------------------------------

/// One step of a parallel stage fails; the retry re-opens exactly that
/// step, settles its later stages, and the sibling steps of the same
/// stage are untouched.
#[test]
fn retry_is_scoped_to_the_failed_step_and_later_stages() {
    let def = pipeline(&[
        ("build", &["lint", "unit"], Some(4), true),
        ("soak", &[], Some(2), false),
    ]);
    let mut rows = vec![
        row(1, "d", "build", "lint", 4, RowState::Failed),
        row(1, "d", "build", "unit", 4, RowState::Running),
        row(1, "d", "build", "docs", 4, RowState::Done),
        row(1, "d", "soak", "main", 2, RowState::Waiting),
        // Another dispatch entirely: never touched.
        row(2, "e", "build", "lint", 4, RowState::Failed),
    ];
    let before_siblings: Vec<(String, RowState)> = rows
        .iter()
        .filter(|r| r.delivery == "d" && r.stage == "build" && r.step != "lint")
        .map(|r| (r.row_id(), r.state))
        .collect();

    let soak_row_id = id(&rows[3]);
    let target = rows[0].row_id();
    let report = spiral_core::stage_pipeline::retry_step(Some(&def), &mut rows, &target, true)
        .unwrap_or_else(|e| panic!("the retry succeeds: {e}"));

    // The failed step re-opened.
    assert_eq!(report.reopened, rows[0].row_id());
    assert_eq!(rows[0].state, RowState::Waiting);
    // The same stage's siblings are named and untouched.
    assert_eq!(report.siblings.len(), 2);
    for (sibling_id, sibling_state) in &before_siblings {
        assert!(report.siblings.contains(sibling_id));
        let found = rows.iter().find(|r| r.row_id() == *sibling_id).unwrap();
        assert_eq!(found.state, *sibling_state, "the sibling runs on untouched");
    }
    // The later stage of the same dispatch is named as settled — and
    // the other dispatch's rows are never in the report.
    assert_eq!(report.settled, vec![soak_row_id]);
    assert!(!report
        .settled
        .iter()
        .any(|settled| settled.contains("e\u{1f}")));
    assert!(!report
        .siblings
        .iter()
        .any(|sibling| sibling.contains("e\u{1f}")));
}

/// The retry's SETTLED list names the later-stage rows; with
/// `settle_later` they leave the ledger, and a stage the definition no
/// longer names re-opens only its own step.
#[test]
fn retry_settles_exactly_the_later_stages() {
    let def = pipeline(&[
        ("build", &["lint", "unit"], Some(4), true),
        ("soak", &[], Some(2), false),
    ]);
    let mut rows = vec![
        row(1, "d", "build", "lint", 4, RowState::Failed),
        row(1, "d", "build", "unit", 4, RowState::Running),
        row(1, "d", "soak", "main", 2, RowState::Done),
    ];
    let report = spiral_core::stage_pipeline::retry_step(
        Some(&def),
        &mut rows,
        "d\u{1f}build\u{1f}lint",
        false,
    )
    .unwrap();
    assert_eq!(report.settled, vec!["d\u{1f}soak\u{1f}main".to_string()]);
    assert_eq!(report.siblings, vec!["d\u{1f}build\u{1f}unit".to_string()]);
    // Not settled yet (settle_later false): the later row is still on
    // the report only.
    assert_eq!(rows.len(), 3);

    let report = spiral_core::stage_pipeline::retry_step(
        Some(&def),
        &mut rows,
        "d\u{1f}build\u{1f}lint",
        true,
    )
    .unwrap();
    assert_eq!(report.settled, vec!["d\u{1f}soak\u{1f}main".to_string()]);
    assert_eq!(rows.len(), 2, "the settled later stage left the ledger");
    assert!(rows.iter().all(|r| r.stage != "soak"));

    // A custom (no-longer-declared) stage: only its own step
    // re-opens; nothing downstream is guessed at.
    let mut custom = vec![
        row(3, "f", "ghost", "gate", 1, RowState::Failed),
        row(3, "f", "soak", "main", 2, RowState::Waiting),
    ];
    let report = spiral_core::stage_pipeline::retry_step(
        Some(&def),
        &mut custom,
        "f\u{1f}ghost\u{1f}gate",
        true,
    )
    .unwrap();
    assert!(
        report.settled.is_empty(),
        "an unknown position settles nothing"
    );
    assert!(report.siblings.is_empty());
    assert_eq!(custom[0].state, RowState::Waiting);
    assert_eq!(custom.len(), 2);

    // An unknown row identity is an error, named.
    let mut empty: Vec<StepRow> = Vec::new();
    assert_eq!(
        spiral_core::stage_pipeline::retry_step(Some(&def), &mut empty, "x", false),
        Err(PipelineError::UnknownRow("x".into()))
    );
}

// ------------------------------------------------------------------------
// Handoff step 4: live-definition admission with snapshot fallback.
// ------------------------------------------------------------------------

/// The live definition SHRANK a stage's capacity: admission honors the
/// live limit, whatever the dispatch's older snapshot says.
#[test]
fn admission_honors_a_shrinking_live_definition() {
    // The dispatch captured capacity 8; the live definition now says 2.
    let live = pipeline(&[("soak", &[], Some(2), false)]);
    let mut rows = vec![
        row(1, "a", "soak", "main", 8, RowState::Running),
        row(2, "b", "soak", "main", 8, RowState::Running),
    ];
    let candidate = row(3, "c", "soak", "main", 8, RowState::Waiting);
    assert_eq!(
        admit_row(Some(&live), &rows, &candidate),
        StageAdmit::Full { limit: 2 },
        "the LIVE limit decides, not the dispatch's snapshot"
    );
    rows.pop();
    assert_eq!(admit_row(Some(&live), &rows, &candidate), StageAdmit::Admit);
}

/// A CUSTOM stage the live definition no longer names: the dispatch's
/// snapshot is the limit that rules.
#[test]
fn admission_falls_back_to_the_snapshot_for_custom_stages() {
    // Live knows only "build"; the dispatch sits on a custom "soak"
    // whose snapshot says 2.
    let live = pipeline(&[("build", &[], None, false)]);
    let rows = vec![
        row(1, "a", "soak", "main", 2, RowState::Running),
        row(2, "b", "soak", "main", 2, RowState::Done),
    ];
    let candidate = row(3, "c", "soak", "main", 2, RowState::Waiting);
    // Done steps hold nothing: one open row, limit 2 → room.
    assert_eq!(admit_row(Some(&live), &rows, &candidate), StageAdmit::Admit);
    let mut rows = rows;
    rows[1].state = RowState::Running;
    assert_eq!(
        admit_row(Some(&live), &rows, &candidate),
        StageAdmit::Full { limit: 2 }
    );

    // A snapshot of 0 (unset) falls to the default stage capacity.
    let unstamped = row(4, "d", "orphan", "main", 0, RowState::Waiting);
    assert_eq!(
        capacity_at(Some(&live), &unstamped),
        spiral_core::stage_pipeline::DEFAULT_STAGE_CAPACITY
    );
}

// ------------------------------------------------------------------------
// Handoff step 5: the stage-editing feature flag.
// ------------------------------------------------------------------------

/// Stage-mutation requests are refused while the flag is off — the
/// editor cannot even be minted — and admitted only after the flag is
/// deliberately flipped.
#[test]
fn stage_editing_is_gated_behind_the_feature_flag() {
    let off = PipelineConfig {
        stages: Vec::new(),
        stage_editing: false,
    };
    assert!(matches!(
        spiral_core::stage_pipeline::StageEditor::open(&off),
        Err(spiral_core::stage_pipeline::EditError::FeatureDisabled)
    ));

    let on = PipelineConfig {
        stages: Vec::new(),
        stage_editing: true,
    };
    let editor = spiral_core::stage_pipeline::StageEditor::open(&on)
        .unwrap_or_else(|e| panic!("the flag is on: {e}"));

    // Behind the flag, the edits work: add, rename, and the removal
    // plan.
    let mut def = pipeline(&[("build", &[], None, false)]);
    editor
        .add_stage(
            &mut def,
            StageDef {
                key: "soak".into(),
                steps: Vec::new(),
                capacity: Some(2),
                auto_advance: false,
            },
        )
        .unwrap_or_else(|e| panic!("the add succeeds: {e}"));
    editor
        .rename_stage(&mut def, "soak", "burn")
        .unwrap_or_else(|e| panic!("the rename succeeds: {e}"));
    assert!(def.stage_of("burn").is_some());
    editor
        .remove_stage_plan(&def, "burn", &[], &[], &[])
        .unwrap_or_else(|e| panic!("the removal plan succeeds: {e}"));
}

// ------------------------------------------------------------------------
// Handoff step 6: the fail-fast, retriable dual-lock acquisition.
// ------------------------------------------------------------------------

/// A contender holding the child lock does NOT deadlock the
/// acquisition: the acquisition fails fast with the contention error
/// (bounded), and succeeds once the contender releases.
#[test]
fn dual_lock_acquisition_fails_fast_and_retries_the_conflict() {
    let parent = Arc::new(Mutex::new(()));
    let child = Arc::new(Mutex::new(()));

    // A contender holds the CHILD lock and will release it shortly.
    let contender_child = child.clone();
    let contender_running = Arc::new(Mutex::new(false));
    let running = contender_running.clone();
    let contender = std::thread::spawn(move || {
        let _guard = contender_child.lock().unwrap();
        *running.lock().unwrap() = true;
        // Do not release promptly: the acquirer's first rounds contend.
        std::thread::sleep(Duration::from_millis(150));
    });

    // Wait until the contender provably holds the child lock, so the
    // acquisition below provably contends.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while !*contender_running.lock().unwrap() {
        assert!(
            std::time::Instant::now() < deadline,
            "the contender started"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // Fail fast: bounded attempts, the contention is reported, never a
    // blocking wait on a held lock.
    let verdict = acquire_both(&parent, &child).unwrap_err();
    assert_eq!(
        verdict,
        PipelineError::LockContention {
            attempts: spiral_core::stage_pipeline::LOCK_ATTEMPTS
        }
    );

    // The contender releases; a later acquisition (the retry) succeeds.
    contender.join().expect("the contender finishes");
    let guard =
        acquire_both(&parent, &child).unwrap_or_else(|e| panic!("the released pair acquires: {e}"));
    drop(guard);
}

/// Two REVERSED-order contenders (one takes parent→child, the other
/// child→parent) both complete in bounded time: dropping whichever
/// half is held before the next round resolves the pair.
#[test]
fn reversed_orders_resolve_without_deadlock() {
    let parent = Arc::new(Mutex::new(()));
    let child = Arc::new(Mutex::new(()));
    let mut handles = Vec::new();
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    for _ in 0..2 {
        let parent = parent.clone();
        let child = child.clone();
        let ack_tx = ack_tx.clone();
        handles.push(std::thread::spawn(move || {
            // Each thread alternates its own order across attempts.
            for attempt in 0..64 {
                let outcome = if attempt % 2 == 0 {
                    acquire_both(&parent, &child)
                } else {
                    acquire_both(&child, &parent)
                };
                match outcome {
                    Ok(guard) => {
                        drop(guard);
                        let _ = ack_tx.send(attempt.to_string());
                        return;
                    }
                    Err(PipelineError::LockContention { .. }) => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(other) => {
                        let _ = ack_tx.send(format!("unexpected: {other}"));
                        return;
                    }
                }
            }
            let _ = ack_tx.send("starved".to_string());
        }));
    }
    drop(ack_tx);
    // Bounded-time completion: BOTH threads answer, in order.
    let first = ack_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the first contender completes in bounded time");
    let second = ack_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the second contender completes in bounded time");
    for handle in handles {
        handle.join().expect("the thread finishes");
    }
    assert!(
        !format!("{first}{second}").contains("unexpected"),
        "{first} {second}"
    );
}

// ------------------------------------------------------------------------
// Handoff steps 6-7: the transactional removal.
// ------------------------------------------------------------------------

/// Removing a stage cancels its queued rows and deletes its automations
/// transactionally, PRESERVES the records of explicit manual moves, and
/// clears the display-only placements that referenced the stage.
#[test]
fn stage_removal_is_transactional_and_preserves_manual_moves() {
    let def = pipeline(&[("build", &[], None, false), ("soak", &[], None, false)]);
    let rows = vec![
        row(1, "a", "build", "main", 12, RowState::Running),
        row(2, "b", "soak", "main", 12, RowState::Waiting),
        row(3, "c", "soak", "main", 12, RowState::Waiting),
    ];
    let automations = vec![
        ("soaker".to_string(), "soak".to_string()),
        ("builder".to_string(), "build".to_string()),
        ("unbound".to_string(), "review".to_string()),
    ];
    let placements = vec![
        StagePlacement {
            item: item(2),
            delivery: "b".into(),
            stage: "soak".into(),
            display_only: true,
            manual: false,
        },
        StagePlacement {
            item: item(3),
            delivery: "c".into(),
            stage: "soak".into(),
            display_only: false,
            manual: true,
        },
        StagePlacement {
            item: item(1),
            delivery: "a".into(),
            stage: "build".into(),
            display_only: true,
            manual: false,
        },
    ];

    let plan = spiral_core::stage_pipeline::remove_stage_plan(
        &def,
        "soak",
        &rows,
        &automations,
        &placements,
    )
    .unwrap_or_else(|e| panic!("the removal plans: {e}"));

    // The rows on the stage — and only those — are cancelled.
    assert_eq!(
        plan.cancelled_rows,
        vec![rows[1].row_id(), rows[2].row_id()]
    );
    // The stage-bound automations, exactly those.
    assert_eq!(plan.deleted_automations, vec!["soaker".to_string()]);
    // The explicit manual move survives the plan by name.
    assert_eq!(plan.preserved_manual_moves.len(), 1);
    assert!(plan.preserved_manual_moves[0].contains("o/r#3"));
    // The display-only placements on the stage are cleared; the one
    // on the OTHER stage is untouched.
    assert_eq!(plan.cleared_placements.len(), 1);
    assert!(plan.cleared_placements[0].contains("o/r#2"));

    // The apply is the transactional half: exactly the planned rows
    // leave the ledger; everything else stays.
    let mut ledger = rows;
    let cancelled = spiral_core::stage_pipeline::apply_removal(&mut ledger, &plan);
    assert_eq!(cancelled, 2);
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].stage, "build");

    // A removal of a stage the pipeline does not declare is an error,
    // never a guess.
    assert_eq!(
        spiral_core::stage_pipeline::remove_stage_plan(&def, "ghost", &ledger, &[], &[]),
        Err(PipelineError::UnknownStage("ghost".into()))
    );
}

// ------------------------------------------------------------------------
// Handoff step 8: plan and apply resolve identical stage identities.
// ------------------------------------------------------------------------

/// Both paths parse the SAME definition through the ONE resolver: the
/// identities they report (order, keys, concurrency) are equal by
/// construction.
#[test]
fn plan_and_apply_resolve_identical_stage_identities() {
    let definition = r#"
stages:
  - key: review
    steps: [triage, gate]
    capacity: 4
    auto_advance: true
  - key: soak
    capacity: 2
  - key: release
"#;
    let planned = spiral_core::stage_pipeline::plan_stages(definition)
        .unwrap_or_else(|e| panic!("the plan resolves: {e}"));
    let (applied_pipeline, applied) = spiral_core::stage_pipeline::apply_stages(definition)
        .unwrap_or_else(|e| panic!("the apply resolves: {e}"));

    let expected = vec![
        StageIdentity {
            index: 0,
            key: "review".into(),
            concurrency: 4,
        },
        StageIdentity {
            index: 1,
            key: "soak".into(),
            concurrency: 2,
        },
        StageIdentity {
            index: 2,
            key: "release".into(),
            concurrency: spiral_core::stage_pipeline::DEFAULT_STAGE_CAPACITY,
        },
    ];
    assert_eq!(planned, expected);
    assert_eq!(applied, planned, "plan and apply never diverge");
    // The applied pipeline itself resolves to the same identities.
    assert_eq!(identities(&applied_pipeline), planned);
}

// ------------------------------------------------------------------------
// Handoff step 9: strict boolean parsing.
// ------------------------------------------------------------------------

/// An auto-advance scalar like `"yes"` is a CONFIGURATION ERROR —
/// never an implicit true — and every other non-boolean spelling is
/// refused with a named field; only `true` / `false` parse.
#[test]
fn auto_advance_accepts_only_real_booleans() {
    for (spelling, expected) in [
        ("\"yes\"", "a string"),
        ("\"1\"", "a string"),
        ("0", "an integer"),
        ("1.5", "a float"),
        ("null", "null"),
        ("[yes]", "a sequence"),
    ] {
        let text = format!("stages:\n  - key: soak\n    auto_advance: {spelling}\n");
        let error = spiral_core::stage_pipeline::plan_stages(&text)
            .expect_err(&format!("a {expected} auto_advance is refused"));
        assert!(
            error.message.contains("auto_advance") && error.message.contains("soak"),
            "the error names the field and stage: {}",
            error.message
        );
        // The apply path refuses it identically.
        assert!(spiral_core::stage_pipeline::apply_stages(&text).is_err());
    }

    let yes = "stages:\n  - key: soak\n    auto_advance: true\n";
    let (_, report) = spiral_core::stage_pipeline::apply_stages(yes).unwrap();
    assert_eq!(report[0].key, "soak");
    let off = "stages:\n  - key: soak\n    auto_advance: false\n";
    let def = spiral_core::stage_pipeline::apply_stages(off).unwrap().0;
    assert!(!def.stages[0].auto_advance);
    // The auto-advance semantics: false parks the dispatch.
    let def = pipeline(&[("soak", &[], None, false), ("done", &[], None, false)]);
    let mut rows = vec![row(1, "a", "soak", "main", 1, RowState::Done)];
    assert!(
        advance(&def, &mut rows, "a").unwrap().is_empty(),
        "no flag, no advance"
    );
}

// ------------------------------------------------------------------------
// Handoff step 10: the hard stage maximum.
// ------------------------------------------------------------------------

/// A definition exceeding the hard maximum fails validation at BOTH
/// the plan and the apply path.
#[test]
fn the_stage_count_has_a_hard_maximum() {
    let mut text = String::from("stages:\n");
    for i in 0..=MAX_STAGES {
        text.push_str(&format!("  - key: stage{i}\n"));
    }
    for (name, run) in [
        (
            "plan",
            (|t: &str| {
                let _ = spiral_core::stage_pipeline::plan_stages(t)?;
                Ok::<(), spiral_core::stage_pipeline::ConfigError>(())
            }) as fn(&str) -> Result<(), spiral_core::stage_pipeline::ConfigError>,
        ),
        ("apply", |t: &str| {
            let _ = spiral_core::stage_pipeline::apply_stages(t)?;
            Ok(())
        }),
    ] {
        let error = run(&text).expect_err("one stage over the maximum is an error");
        assert!(
            error.message.contains(&format!("{MAX_STAGES}")),
            "{name} names the maximum: {}",
            error.message
        );
    }

    // Exactly the maximum is legal.
    let mut exactly = String::from("stages:\n");
    for i in 0..MAX_STAGES {
        exactly.push_str(&format!("  - key: stage{i}\n"));
    }
    assert_eq!(
        spiral_core::stage_pipeline::plan_stages(&exactly)
            .unwrap()
            .len(),
        MAX_STAGES
    );
    // The editing surface enforces the same maximum on an edit.
    let config = PipelineConfig {
        stages: Vec::new(),
        stage_editing: true,
    };
    let editor = spiral_core::stage_pipeline::StageEditor::open(&config).unwrap();
    let mut def = pipeline(&[("build", &[], None, false)]);
    for i in 0..MAX_STAGES.saturating_sub(1) {
        editor
            .add_stage(
                &mut def,
                StageDef {
                    key: format!("stage{i}"),
                    steps: Vec::new(),
                    capacity: None,
                    auto_advance: false,
                },
            )
            .unwrap_or_else(|e| panic!("the add up to the maximum succeeds: {e}"));
    }
    let over = editor.add_stage(
        &mut def,
        StageDef {
            key: "one_over".into(),
            steps: Vec::new(),
            capacity: None,
            auto_advance: false,
        },
    );
    assert!(matches!(over, Err(PipelineError::InvalidStage(_))));

    // The definition-level validator refuses the same list.
    assert!(!spiral_core::stage_pipeline::validate_stage_defs(
        &(0..=MAX_STAGES)
            .map(|i| StageDef {
                key: format!("stage{i}"),
                steps: Vec::new(),
                capacity: None,
                auto_advance: false,
            })
            .collect::<Vec<_>>()
    )
    .is_empty());
}

// ------------------------------------------------------------------------
// Handoff step 11: the auto-advance walk and the queue snapshot's
// per-step stage metadata.
// ------------------------------------------------------------------------

/// A multi-stage line's finished stage hands its dispatch to the next
/// stage — one row per next-stage step, admitted against the next
/// stage's live capacity — and a full next stage defers.
#[test]
fn auto_advance_walks_the_stages_one_row_per_step() {
    let def = pipeline(&[
        ("review", &["triage"], Some(2), true),
        ("soak", &["burn", "load"], Some(2), false),
        ("release", &[], None, true),
    ]);
    let mut rows = vec![
        row(1, "a", "review", "triage", 2, RowState::Done),
        // A sibling dispatch mid-review: unaffected by the advance of "a".
        row(2, "b", "review", "triage", 2, RowState::Running),
    ];
    let created = advance(&def, &mut rows, "a").unwrap();
    assert_eq!(created.len(), 2, "one row per soak step");
    assert_eq!(created[0].stage, "soak");
    assert_eq!(created[0].step, "burn");
    assert_eq!(created[1].step, "load");
    assert!(rows.iter().any(|r| r.delivery == "a" && r.stage == "soak"));

    // A full next stage DEFERS: with two "a"-family rows open, "b" is
    // refused until one completes.
    rows[0].state = RowState::Done;
    let verdict = advance(&def, &mut rows, "b").unwrap();
    assert!(verdict.is_empty(), "the dispatch parks behind capacity");

    // The last stage never advances off the end.
    let def = pipeline(&[("release", &[], None, true)]);
    let mut done = vec![row(9, "z", "release", "main", 1, RowState::Done)];
    assert!(advance(&def, &mut done, "z").unwrap().is_empty());
}

/// The queue snapshot of a multi-stage line reports the stage (and
/// step, when the record set one) per entry, and the pre-#200 entries
/// carry nulls — the flat queue serialises exactly as before.
#[test]
fn the_queue_snapshot_reports_stage_metadata() {
    let staged = serde_json::json!({
        "kind": "queued", "ts": "2026-01-01T00:00:00Z",
        "event": "issues", "repo": "o/r", "issue": 7,
        "action": "opened", "delivery": "d1",
        "stage": "review", "step": "triage",
        "queue_size": 0,
    });
    let flat = serde_json::json!({
        "kind": "queued", "ts": "2026-01-01T00:00:01Z",
        "event": "issues", "repo": "o/r", "issue": 8,
        "action": "opened", "delivery": "d2",
        "queue_size": 1,
    });
    let snapshot = spiral_core::lifecycle::queue_snapshot(&[staged, flat], 0, None);
    assert_eq!(snapshot.len(), 2);
    assert_eq!(snapshot[0]["stage"], serde_json::json!("review"));
    assert_eq!(snapshot[0]["step"], serde_json::json!("triage"));
    // The flat-queue entry: nulls, never empty strings.
    assert_eq!(snapshot[1]["stage"], serde_json::Value::Null);
    assert_eq!(snapshot[1]["step"], serde_json::Value::Null);
    // The entry order is FIFO with the position honored.
    assert_eq!(snapshot[0]["position"], serde_json::json!(0));
    assert_eq!(snapshot[1]["position"], serde_json::json!(1));
}

/// The queue snapshot carries the requested model (issue #190): the
/// queued span's own attr — read off the record, never recomputed
/// from live config on the fold. Null when the queue carried none
/// (the pre-#190 logs serialise exactly as before).
#[test]
fn the_queue_snapshot_reports_the_requested_model() {
    let with = serde_json::json!({
        "kind": "queued", "ts": "2026-01-01T00:00:00Z",
        "event": "issues", "repo": "o/r", "issue": 7,
        "action": "opened", "delivery": "d1",
        "model": "ollama-cloud/m",
        "queue_size": 0,
    });
    let without = serde_json::json!({
        "kind": "queued", "ts": "2026-01-01T00:00:01Z",
        "event": "issues", "repo": "o/r", "issue": 8,
        "action": "opened", "delivery": "d2",
        "queue_size": 1,
    });
    let snapshot = spiral_core::lifecycle::queue_snapshot(&[with, without], 0, None);
    assert_eq!(snapshot.len(), 2);
    assert_eq!(
        snapshot[0]["model"],
        serde_json::json!("ollama-cloud/m"),
        "the enqueue-time spelling, verbatim"
    );
    assert_eq!(snapshot[1]["model"], serde_json::Value::Null);
}

// ------------------------------------------------------------------------
// Issue #196, pitfall 3: the stage rename migrates the in-flight rows.
// ------------------------------------------------------------------------

/// A building-state row (running on the renamed stage) rebinds to the
/// new key and so reaches verifying; a done row keeps its historical
/// key (the record, not routing); a row on a stage the new pipeline
/// still names stays put.
#[test]
fn a_rename_rebinds_the_building_state_task_so_it_reaches_the_next_stage() {
    let config = PipelineConfig {
        stages: vec![],
        stage_editing: true,
    };
    let editor = StageEditor::open(&config).expect("stage editing is on");
    let mut pipeline = pipeline(&[
        ("building", &["compile"], Some(2), true),
        ("verifying", &["check"], Some(3), false),
    ]);
    let rows = vec![
        row(1, "d1", "building", "compile", 2, RowState::Running),
        row(2, "d2", "building", "compile", 2, RowState::Done),
        row(3, "d3", "verifying", "check", 3, RowState::Waiting),
    ];

    // The plan: the definition edits, then the in-flight rows list.
    let plan = editor
        .rename_stage_with_migration(&mut pipeline, "building", "building_v2", &rows)
        .expect("the rename plans");
    assert_eq!(plan.from, "building");
    assert_eq!(plan.to, "building_v2");
    // Exactly the open row on the renamed key: the running (building
    // state) task. The done row is history; the unrelated row stays.
    assert_eq!(
        plan.rebindings,
        vec![(item(1), "d1".to_string(), "compile".to_string())]
    );
    assert!(pipeline.stage_of("building_v2").is_some());
    assert!(pipeline.stage_of("building").is_none());

    // The apply moves exactly the row that holds capacity, so the
    // building task continues under the new spelling and reaches
    // verifying; the done row's historical key survives.
    let mut ledger = rows;
    let moved = apply_stage_rename(&mut ledger, &plan);
    assert_eq!(moved, 1);
    assert_eq!(ledger[0].stage, "building_v2");
    assert_eq!(ledger[0].state, RowState::Running);
    assert_eq!(ledger[1].stage, "building", "a done row keeps its record");
    assert_eq!(ledger[1].state, RowState::Done);
    assert_eq!(ledger[2].stage, "verifying");

    // The landed rows read against the edited definition: the moved
    // row's stage is still a live key (admission keeps working), which
    // is what lets the task walk on to verifying.
    assert!(pipeline.stage_of(&ledger[0].stage).is_some());
}

/// A stranded row aborts the rename with a named error — and the
/// whole plan aborts, including the definition-side edit (the pipeline
/// reads exactly as it did before).
#[test]
fn an_aborted_rename_leaves_the_definition_untouched() {
    let config = PipelineConfig {
        stages: vec![],
        stage_editing: true,
    };
    let editor = StageEditor::open(&config).expect("stage editing is on");
    let mut pipeline = pipeline(&[
        ("building", &["compile"], Some(2), true),
        ("verifying", &["check"], Some(3), false),
    ]);
    // A row parked on `legacy_stage`, which neither the renamed key nor
    // the new pipeline names — the rename would strand it.
    let rows = vec![
        row(1, "d1", "building", "compile", 2, RowState::Running),
        row(9, "d9", "legacy_stage", "", 2, RowState::Waiting),
    ];
    let before = pipeline.stages.clone();

    let error = editor
        .rename_stage_with_migration(&mut pipeline, "building", "building_v2", &rows)
        .expect_err("a stranded row aborts");
    match &error {
        PipelineError::InvalidStage(message) => {
            assert!(
                message.contains("strand")
                    && message.contains("legacy_stage")
                    && message.contains("o/r#9"),
                "the abort names the stranded row: {message}"
            );
        }
        other => panic!("expected InvalidStage, got {other:?}"),
    }
    // The aborted plan rolls back the definition-side edit, whole.
    assert_eq!(pipeline.stages, before, "the definition is untouched");
}
