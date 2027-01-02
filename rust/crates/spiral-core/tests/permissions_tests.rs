//! spiral_core::permissions acceptance tests (issue #157): the pure
//! layer's contracts, fakes only - no I/O, no clock (ADR-0001 D2).
//!
//! The five regressions the issue's handoff names:
//!
//! 1. **Deny without opt-in.** A work item whose declared scope needs a
//!    capability the manifest carries with `opt_in = false` (or carries
//!    not at all) resolves to a denial.
//! 2. **Grant with opt-in.** An authorized capability resolves to a
//!    grant whose scopes are exactly the union of what the run
//!    required - no more, no less.
//! 3. **No auto-expansion.** Nothing in the layer broadens an
//!    authorization: a capability the run did not require provisions
//!    nothing, whatever the manifest carries beside it, and nothing
//!    here flips an `opt_in` that was not spelled `true`.
//! 4. **The diagnostic.** A denial names the capability, the scope and
//!    the configuration path that enables it.
//! 5. **The granted span.** A grant rides the `permission_granted`
//!    span with the capabilities and the exact scopes on it.
//!
//! And the inertness contract (issue #157's acceptance for a factory
//! with no `[permissions]` table at all): the parse keeps every
//! pre-#157 definition valid, the resolution is the inert grant, no
//! span is produced, and the behavior of every caller is unchanged.

use spiral_core::permissions::{
    canonical_scope, config_path, declared_paths, permission_denied_span, permission_granted_span,
    required, resolve, Capability, Decision, PermissionCapability, Permissions, ALL,
    DEPENDENCY_UPDATE, SECRET_READ, WORKFLOW_EDIT,
};
use spiral_core::serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

const REF: &str = "masoudghanbarii/spiral#157";

fn item() -> ItemRef {
    ItemRef::parse(REF).expect("the test item parses")
}

/// One capability's authorized entry: the scopes, the operator opted in.
fn authorized(scopes: &[&str]) -> PermissionCapability {
    PermissionCapability {
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        opt_in: true,
    }
}

/// One capability's refused entry: the operator did not opt in.
fn refused(scopes: &[&str]) -> PermissionCapability {
    PermissionCapability {
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        opt_in: false,
    }
}

// ------------------------------------------------------------- detection

#[test]
fn detection_reads_labels_that_carry_capability_ids() {
    // Only exact capability ids read: an ordinary label never asks.
    assert_eq!(
        required(&[WORKFLOW_EDIT.to_string()], &[]),
        vec![Capability::WorkflowEdit]
    );
    assert_eq!(required(&["workflowedit".to_string()], &[]), Vec::new());
    assert_eq!(required(&["write:workflows".to_string()], &[]), Vec::new());
    assert_eq!(required(&[], &[]), Vec::new());
    // All three, in their constant order - [`ALL`]'s decision order.
    assert_eq!(
        required(
            &[
                SECRET_READ.to_string(),
                WORKFLOW_EDIT.to_string(),
                DEPENDENCY_UPDATE.to_string(),
            ],
            &[]
        ),
        vec![
            Capability::WorkflowEdit,
            Capability::DependencyUpdate,
            Capability::SecretRead,
        ]
    );
}

#[test]
fn detection_reads_declared_change_paths_through_the_ci_globs() {
    // The CI-workflow glob is exactly what `workflow-edit` exists to
    // answer for; the manifest's entry is irrelevant to detection.
    assert_eq!(
        required(&[], &[".github/workflows/ci.yml".to_string()]),
        vec![Capability::WorkflowEdit]
    );
    assert_eq!(
        required(
            &[],
            &[
                "rust/crates/spiral-core/Cargo.toml".to_string(),
                "rust/Cargo.lock".to_string(),
            ]
        ),
        vec![Capability::DependencyUpdate]
    );
    assert_eq!(
        required(&[], &["security/vault/keys.sh".to_string()]),
        vec![Capability::SecretRead]
    );
    // A path no glob covers requires nothing.
    assert_eq!(
        required(&[], &["rust/crates/spiral-core/src/lib.rs".to_string()]),
        Vec::new()
    );
}

#[test]
fn the_declared_paths_read_the_payloads_changed_paths() {
    // The queued payload's `changed_paths`, string array only.
    let payload = json!({
        "changed_paths": [
            ".github/workflows/ci.yml",
            ".github/workflows/ci.yml",
            "   ",
            7,
            "rust/Cargo.lock",
        ]
    });
    assert_eq!(
        declared_paths(Some(&payload)),
        vec![
            ".github/workflows/ci.yml".to_string(),
            "rust/Cargo.lock".to_string(),
        ]
    );
    // Not an object, or not an array, or absent: nothing declared.
    assert!(declared_paths(Some(&json!(null))).is_empty());
    assert!(declared_paths(Some(&json!({ "changed_paths": "a" }))).is_empty());
    assert!(declared_paths(None).is_empty());
}

// ----------------------------------------------------------- resolution

#[test]
fn a_denial_resolves_without_opt_in() {
    // The manifest declares the capability with `opt_in = false`.
    let manifest = Permissions {
        workflow_edit: Some(refused(&["write:workflows"])),
        ..Default::default()
    };
    assert_eq!(
        resolve(&manifest, &[WORKFLOW_EDIT.to_string()], &[]),
        Decision::Denied {
            capability: Capability::WorkflowEdit,
            scope: "write:workflows".to_string(),
            config_path: "permissions.workflow-edit.opt_in".to_string(),
            declared: true,
        }
    );
}

#[test]
fn a_denial_resolves_for_an_undeclared_capability() {
    // The manifest carries no entry at all for the capability the run
    // requires: the canonical scope is the one the diagnostic names,
    // the declared bit says so. (Arm the layer with one entry beside
    // the undeclared one - an entirely default table is the absent
    // table, the inert grant.)
    let manifest = Permissions {
        secret_read: Some(refused(&["read:secrets"])),
        ..Default::default()
    };
    assert_eq!(
        resolve(&manifest, &[WORKFLOW_EDIT.to_string()], &[]),
        Decision::Denied {
            capability: Capability::WorkflowEdit,
            scope: canonical_scope(Capability::WorkflowEdit).to_string(),
            config_path: "permissions.workflow-edit.opt_in".to_string(),
            declared: false,
        }
    );
}

#[test]
fn a_grant_resolves_with_opt_in_to_the_exact_union() {
    let manifest = Permissions {
        workflow_edit: Some(authorized(&["write:workflows", "read:workflows"])),
        dependency_update: Some(authorized(&["write:dependencies"])),
        ..Default::default()
    };
    // Both required capabilities, both authorized: the grant carries
    // the union, deduplicated, in capability order.
    assert_eq!(
        resolve(
            &manifest,
            &[],
            &[
                ".github/workflows/ci.yml".to_string(),
                "rust/Cargo.lock".to_string(),
            ]
        ),
        Decision::Granted {
            capabilities: vec![Capability::WorkflowEdit, Capability::DependencyUpdate,],
            scopes: vec![
                "write:workflows".to_string(),
                "read:workflows".to_string(),
                "write:dependencies".to_string(),
            ],
        }
    );
}

#[test]
fn nothing_expands_an_authorization_on_its_own() {
    let manifest = Permissions {
        workflow_edit: Some(authorized(&["write:workflows"])),
        secret_read: Some(authorized(&["read:secrets"])),
        ..Default::default()
    };
    // The run requires only `workflow-edit`: its scopes are the exact
    // ones provisioned - `secret-read`'s authorization rides nowhere.
    assert_eq!(
        resolve(
            &manifest,
            &[],
            &[".github/workflows/release.yml".to_string()]
        ),
        Decision::Granted {
            capabilities: vec![Capability::WorkflowEdit],
            scopes: vec!["write:workflows".to_string()],
        }
    );
}

#[test]
fn the_manifest_gates_but_labels_and_paths_drive_it() {
    // The layer is armed by the manifest's presence, not by the ask: a
    // declaration nothing requires changes nothing.
    let manifest = Permissions {
        workflow_edit: Some(refused(&["write:workflows"])),
        ..Default::default()
    };
    assert_eq!(
        resolve(&manifest, &[], &["README.md".to_string()]),
        Decision::Granted {
            capabilities: Vec::new(),
            scopes: Vec::new(),
        }
    );
}

#[test]
fn the_absent_table_is_inert() {
    // Acceptance (issue #157, #13): no `[permissions]` table - the runs
    // behave exactly as before. The resolution is the inert grant, no
    // capability, no scope, never a denial.
    let manifest = Permissions::default();
    assert_eq!(
        resolve(
            &manifest,
            &[WORKFLOW_EDIT.to_string()],
            &[
                ".github/workflows/ci.yml".to_string(),
                "security/x".to_string()
            ],
        ),
        Decision::Granted {
            capabilities: Vec::new(),
            scopes: Vec::new(),
        }
    );
    assert!(resolve(&manifest, &[], &[]).is_inert());
}

// ----------------------------------------------------------- diagnostic

#[test]
fn the_denial_diagnostic_names_the_three_fields() {
    let manifest = Permissions {
        workflow_edit: Some(refused(&["write:workflows"])),
        ..Default::default()
    };
    let decision = resolve(&manifest, &[], &[".github/workflows/ci.yml".to_string()]);
    let text = decision.diagnostic().expect("a denial has one");
    // The capability, the scope, the configuration path to enable, and
    // the nothing-attempted statement - all four, in words.
    assert!(text.contains("`workflow-edit`"));
    assert!(text.contains("`write:workflows`"));
    assert!(text.contains("permissions.workflow-edit.opt_in"));
    assert!(text.contains("nothing"));
    // A granted decision has none.
    assert_eq!(
        resolve(&manifest, &[], &[]).diagnostic(),
        None as Option<String>
    );
}

#[test]
fn the_undeclared_denial_names_the_missing_declaration() {
    let manifest = Permissions {
        secret_read: Some(authorized(&["read:secrets"])),
        ..Default::default()
    };
    let decision = resolve(&manifest, &[WORKFLOW_EDIT.to_string()], &[]);
    let text = decision.diagnostic().expect("a denial has one");
    assert!(text.contains("`workflow-edit`"));
    assert!(text.contains("permissions.workflow-edit"));
    let Decision::Denied { declared, .. } = decision else {
        panic!("a denial");
    };
    assert!(!declared);
}

// ----------------------------------------------------------------- parse

#[test]
fn the_manifest_parses_through_the_factory_schema() {
    // The capability ids are the entry keys, the kebab-case spells.
    // (`Permissions` IS the `[permissions]` table itself, so the
    // fragment's keys are the capability ids; the factory test below
    // parses the whole definition with its `[permissions.*]` tables.)
    let text = r#"
        [workflow-edit]
        scopes = ["write:workflows"]
        opt_in = true
    "#;
    let manifest: Permissions = toml::from_str(text).expect("the manifest parses");
    assert!(manifest.entry(Capability::WorkflowEdit).unwrap().opt_in);

    // Through the factory's own schema: the committed definition
    // carries the table and parses - an entry inside `[permissions]`
    // round-trips the parse and validates clean.
    let committed = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../factory/factory.toml"),
    )
    .expect("the committed factory.toml reads");
    let factory_text = format!(
        "{committed}\n[permissions.workflow-edit]\nscopes = [\"write:workflows\"]\nopt_in = true\n"
    );
    let factory = match spiral_core::factory::Factory::parse(&factory_text) {
        Ok(factory) => factory,
        Err(e) => panic!("the factory with a manifest parses: {e}"),
    };
    spiral_core::factory::validate(&factory, &invariants())
        .expect("the factory with a manifest validates");
    assert!(
        factory
            .permissions
            .entry(Capability::WorkflowEdit)
            .unwrap()
            .opt_in
    );
}

#[test]
fn an_implicit_opt_in_is_refused() {
    // The entry without its `opt_in` key: the parse refuses - an
    // authorization that arrived by a defaulted code path cannot
    // exist.
    let text = r#"
        [permissions.workflow-edit]
        scopes = ["write:workflows"]
    "#;
    assert!(toml::from_str::<Permissions>(text).is_err());
}

#[test]
fn an_unrecognized_capability_id_is_refused() {
    // The parse refuses an id outside the vocabulary - a misspelled
    // capability is a configuration error, never a silent no-op.
    let text = r#"
        [permissions.database-drop]
        scopes = ["write:everything"]
        opt_in = true
    "#;
    assert!(toml::from_str::<Permissions>(text).is_err());
}

// ------------------------------------------------------------ validation

/// The invariants the validate reads: schema-current ceilings above
/// the factory's budgets, no frozen paths beyond the factory's.
fn invariants() -> spiral_core::factory::Invariants {
    spiral_core::factory::Invariants {
        schema: 1,
        ceilings: spiral_core::factory::Ceilings {
            script_seconds: 0,
            script_operations: 0,
            retries_per_item: 10,
            run_minutes: 120,
            runs_per_hour: 60,
            improve_max_open: 10,
            max_desktops: 0,
            desktop_disk_bytes: 0,
            desktop_boot_seconds: 0,
        },
        frozen: spiral_core::factory::Frozen { paths: vec![] },
    }
}

#[test]
fn the_validation_refuses_an_empty_or_unreadable_scopes_list() {
    let manifest = Permissions {
        workflow_edit: Some(PermissionCapability {
            scopes: Vec::new(),
            opt_in: true,
        }),
        secret_read: Some(PermissionCapability {
            scopes: vec!["read:".to_string(), "not a scope".to_string()],
            opt_in: true,
        }),
        ..Default::default()
    };
    let errors = spiral_core::permissions::validation_errors(&manifest);
    assert_eq!(errors.len(), 3);
    assert!(errors[0].contains("permissions.workflow-edit.scopes is empty"));
    assert!(errors
        .iter()
        .any(|e| e.contains("permissions.secret-read.scopes")));
    // The absent table validates clean.
    assert!(spiral_core::permissions::validation_errors(&Permissions::default()).is_empty());

    // The factory's validate wires it: a manifest with an empty entry
    // is a configuration error the loader refuses.
    let factory = factory_with(Permissions {
        workflow_edit: Some(PermissionCapability {
            scopes: Vec::new(),
            opt_in: true,
        }),
        ..Default::default()
    });
    let errors = spiral_core::factory::validate(&factory, &invariants())
        .expect_err("empty scopes is refused");
    assert!(errors
        .iter()
        .any(|e| e.contains("permissions.workflow-edit.scopes")));

    // And a well-formed manifest validates clean.
    let factory = factory_with(Permissions {
        workflow_edit: Some(authorized(&["write:workflows"])),
        ..Default::default()
    });
    assert!(spiral_core::factory::validate(&factory, &invariants()).is_ok());
}

/// A minimal factory (the schemas and trusted authors the validate
/// demands), mirroring `safety_layers_tests`'s fixture, with
/// `permissions` swapped in.
fn factory_with(permissions: Permissions) -> spiral_core::factory::Factory {
    use spiral_core::factory::{
        Budgets, Frozen, Improve, Mode, Models, Modes, Promotion, Release, Target, Watch,
    };
    spiral_core::factory::Factory {
        paused_senders: Vec::new(),
        dispatch_revalidate: true,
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
        contention: spiral_core::factory::ContentionConfig::default(),
        alerting: None,
        alert: Vec::new(),
        stuck: None,
        holds: Default::default(),
        relay: Default::default(),
        merge_gate: Default::default(),
        flags: None,
        runbook: None,
        confidence_gate: None,
        ci_feedback: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        image_variants: Vec::new(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".to_string()],
        modes: Modes {
            script: Mode::Off,
            optimize: Mode::Off,
            delivery: Mode::Off,
            scan: Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::On,
            stage: Mode::On,
            result_delivery: Mode::Off,
            agent_archive: Mode::Off,
            subagent: Mode::Off,
            outbox: Mode::Off,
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
            chain: vec!["claude/six".to_string()],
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
        outbox: None,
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
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        }],
        quality_budget: None,
        permissions,
        merge: None,
        diff_guard: Default::default(),
        scheduling: Default::default(),
        commit_attribution: None,
        credential_scopes: Default::default(),
        delivery_limits: Default::default(),
        governance_intake: None,
        runner_fleets: Vec::new(),
        max_simultaneous_runs: None,
        review_thresholds: None,
        backend: Default::default(),
        tracker: Default::default(),
    }
}

// ----------------------------------------------------------------- spans

/// One build-stage span of [`REF`] and `run`, the runner's routing.
fn sp(ts: &str, kind: &str, run: u64, attrs: Value) -> Span {
    Span::new(
        span_id(kind, ts),
        ts.into(),
        Some(item()),
        Some(run),
        Stage::Build,
        kind,
        "spiral",
        "test-factory",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

#[test]
fn the_denied_span_carries_the_structured_diagnostic() {
    let run = 7;
    let span = permission_denied_span(
        &item(),
        run,
        Capability::WorkflowEdit,
        "write:workflows",
        "2026-12-01T09:00:00Z",
        "test-factory",
    );
    // The routing: the item and the run are not on attrs.
    assert_eq!(span.item, Some(item()));
    assert_eq!(span.run, Some(run));
    assert_eq!(span.kind, "permission_denied");
    assert_eq!(span.source, "spiral");
    // The attrs: the capability, the scope, the configuration path and
    // the failure-class signature.
    assert_eq!(span.attrs.get("capability"), Some(&json!(WORKFLOW_EDIT)));
    assert_eq!(span.attrs.get("scope"), Some(&json!("write:workflows")));
    assert_eq!(
        span.attrs.get("config_path"),
        Some(&json!("permissions.workflow-edit.opt_in"))
    );
    assert_eq!(
        span.attrs.get("reason"),
        Some(&json!(spiral_core::permissions::DENIED_REASON))
    );
}

#[test]
fn the_granted_span_carries_the_exact_scopes() {
    let run = 8;
    let span = permission_granted_span(
        &item(),
        run,
        &[Capability::WorkflowEdit, Capability::DependencyUpdate],
        &[
            "write:workflows".to_string(),
            "write:dependencies".to_string(),
        ],
        "2026-12-01T09:00:00Z",
        "test-factory",
    );
    // Handoff item 12: the granted span's content - the capabilities
    // and the scopes the token carries, exactly as provisioned.
    assert_eq!(span.kind, "permission_granted");
    assert_eq!(span.run, Some(run));
    assert_eq!(
        span.attrs.get("capabilities"),
        Some(&json!([WORKFLOW_EDIT, DEPENDENCY_UPDATE]))
    );
    assert_eq!(
        span.attrs.get("scopes"),
        Some(&json!(["write:workflows", "write:dependencies"]))
    );
    assert_eq!(
        config_path(Capability::WorkflowEdit),
        "permissions.workflow-edit.opt_in"
    );
}

// -------------------------------------------------------- state and score

#[test]
fn the_fold_counts_and_fails_a_denied_run() {
    // The trail of one denied run: started, denied, finished failed.
    let spans = vec![
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            7,
            json!({ "model": "claude-3" }),
        ),
        sp(
            "2026-12-01T09:01:00Z",
            "permission_denied",
            7,
            json!({ "capability": WORKFLOW_EDIT, "scope": "write:workflows",
                    "config_path": "permissions.workflow-edit.opt_in",
                    "reason": "permission-denied" }),
        ),
        sp(
            "2026-12-01T09:02:00Z",
            "run_finished",
            7,
            json!({ "status": "failed", "duration_s": 120.0 }),
        ),
    ];
    let view = spiral_core::state::fold(&spans);
    assert_eq!(view.permission_denials, 1);
    assert_eq!(view.state, Some(spiral_core::state::ItemState::Failed));
}

#[test]
fn the_scorecard_scores_a_denied_run_as_its_own_class() {
    let spans = vec![
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            7,
            json!({ "model": "claude-3" }),
        ),
        sp(
            "2026-12-01T09:01:00Z",
            "permission_denied",
            7,
            json!({ "capability": WORKFLOW_EDIT, "scope": "write:workflows" }),
        ),
        sp(
            "2026-12-01T09:02:00Z",
            "run_finished",
            7,
            json!({ "status": "failed", "duration_s": 120.0 }),
        ),
    ];
    let cards = spiral_core::scorecard::scorecards(&spans);
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].outcome,
        spiral_core::scorecard::Outcome::PermissionDenied
    );
}

// -------------------------------------------------------------- dashboard

#[test]
fn the_dashboard_renders_and_flags_the_two_verdicts() {
    let denied = sp(
        "2026-12-01T09:01:00Z",
        "permission_denied",
        7,
        json!({ "capability": WORKFLOW_EDIT, "scope": "write:workflows",
                "config_path": "permissions.workflow-edit.opt_in" }),
    );
    let granted = sp(
        "2026-12-01T09:01:00Z",
        "permission_granted",
        7,
        json!({ "capabilities": [WORKFLOW_EDIT, DEPENDENCY_UPDATE],
                "scopes": ["write:workflows", "write:dependencies"] }),
    );
    // The summary reads as words: the capability, the scope, the path.
    let denied_summary = spiral_core::app::summary(&denied);
    assert!(denied_summary.contains("permission denied"));
    assert!(denied_summary.contains("workflow-edit"));
    assert!(denied_summary.contains("write:workflows"));
    assert!(denied_summary.contains("permissions.workflow-edit.opt_in"));
    let granted_summary = spiral_core::app::summary(&granted);
    assert!(granted_summary.contains("permission granted"));
    assert!(granted_summary.contains("workflow-edit, dependency-update"));
    assert!(granted_summary.contains("write:workflows, write:dependencies"));
    // The failure flag: a denial is the failure class; a grant is not.
    assert!(spiral_core::app::failure(&denied));
    assert!(!spiral_core::app::failure(&granted));
}

// -------------------------------------------------------------- the ids

#[test]
fn the_capability_vocabulary_is_the_three_ids() {
    assert!(Capability::parse("workflow-edit").is_some());
    assert!(Capability::parse("dependency-update").is_some());
    assert!(Capability::parse("secret-read").is_some());
    // A misspelling is an ordinary label, never a capability.
    assert!(Capability::parse("workflowedit").is_none());
    assert!(Capability::parse("write:workflows").is_none());
    assert!(Capability::parse("").is_none());
    assert_eq!(ALL.len(), 3);
}
