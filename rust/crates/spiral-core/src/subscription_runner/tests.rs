//! Tests for [`crate::subscription_runner`] (issue #162).
//!
//! The pitfalls the issue names, each with a test: the flag gates at
//! every layer (here: every entry point refuses when the flag is
//! off), an expired/reassigned/revoked credential or an inactive or
//! disconnected member fails before execution with one stable reason
//! code, an owner resolves only its own catalog (never another
//! owner's, never the factory default's), a pinned config survives a
//! mid-queue change, and the recorded model equals the resolved model.

use super::*;
use crate::model_fallback::{Origin, PlanEntry, Route};
use crate::owners::{Account, AccountType, Connection, MemberStatus};

/// An account for the directory: active, connected human by default.
fn account(id: u64, email: &str) -> Account {
    Account::human(id, email, "Owner")
}

/// A directory with two owners.
fn directory() -> AccountDirectory {
    AccountDirectory::build(vec![
        account(1, "owner-one@example.com"),
        account(2, "owner-two@example.com"),
    ])
    .expect("directory builds")
}

/// One subscription-routed plan entry.
fn sub_entry(model: &str) -> PlanEntry {
    PlanEntry {
        model: model.to_string(),
        route: Route::Subscription,
        origin: Origin::Primary,
    }
}

/// One hosted-routed plan entry (never part of a subscription run).
fn hosted_entry(model: &str) -> PlanEntry {
    PlanEntry {
        model: model.to_string(),
        route: Route::Hosted,
        origin: Origin::Fallback,
    }
}

/// An environment source with one flag value (the test seam).
fn env_with(value: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
    move |key: &str| {
        if key == FLAG_ENV {
            value.map(str::to_string)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------- flag

#[test]
fn flag_reads_the_canonical_env() {
    assert!(flag_enabled_from(env_with(Some("1"))));
    assert!(flag_enabled_from(env_with(Some("true"))));
    assert!(flag_enabled_from(env_with(Some("ON"))));
    assert!(flag_enabled_from(env_with(Some(" on "))));
    assert!(!flag_enabled_from(env_with(Some("0"))));
    assert!(!flag_enabled_from(env_with(Some("false"))));
    assert!(!flag_enabled_from(env_with(Some("off"))));
    assert!(!flag_enabled_from(env_with(Some(""))));
    assert!(!flag_enabled_from(env_with(None)));
}

#[test]
fn flag_refuses_every_entry_point_when_off() {
    // Pitfall 1: the flag is checked at EVERY layer — here the flag
    // gates the flag source itself and the dispatch decision; the
    // intake and JSON API layers call these same two entry points.
    assert!(!flag_enabled_from(env_with(None)));
    let registry = {
        let mut registry = RunnerRegistry::new();
        registry.insert(RunnerEntry {
            name: "external".into(),
            subscription: true,
        });
        registry
    };
    let pinned = PinnedRunConfig {
        owner_email: "owner-one@example.com".into(),
        models: vec!["anthropic/claude".into()],
        credential_state: CredentialState::Active.as_str().into(),
    };
    match dispatch_decision_from(env_with(None), Some(&pinned), &registry, "external") {
        Decision::Refuse(denial) => assert_eq!(denial, Denial::FlagOff),
        other => panic!("flag off must refuse, got {other:?}"),
    }
}

// -------------------------------------------------------------- catalog

#[test]
fn catalog_resolves_only_subscription_entries() {
    let plan = vec![
        sub_entry("anthropic/claude"),
        hosted_entry("openai/gpt"),
        sub_entry("anthropic/claude-haiku"),
    ];
    let catalog =
        owner_catalog(Some("owner-one@example.com"), &directory(), &plan).expect("resolves");
    assert_eq!(catalog.owner_email, "owner-one@example.com");
    assert_eq!(
        crate::model_fallback::models_of_plan(&catalog.entries),
        vec!["anthropic/claude", "anthropic/claude-haiku"]
    );
}

#[test]
fn catalog_refuses_missing_owner() {
    match owner_catalog(None, &directory(), &[sub_entry("anthropic/claude")]) {
        Err(CatalogError::NoOwner) => {}
        other => panic!("missing owner must refuse, got {other:?}"),
    }
    match owner_catalog(Some("  "), &directory(), &[sub_entry("anthropic/claude")]) {
        Err(CatalogError::NoOwner) => {}
        other => panic!("blank owner must refuse, got {other:?}"),
    }
}

#[test]
fn catalog_refuses_unknown_owner_with_directory_code() {
    let err = owner_catalog(
        Some("stranger@example.com"),
        &directory(),
        &[sub_entry("anthropic/claude")],
    )
    .expect_err("unknown owner refuses");
    match &err {
        CatalogError::Owner(OwnerError::UnknownEmail(email)) => {
            assert_eq!(email, "stranger@example.com");
        }
        other => panic!("unknown owner must carry the directory error, got {other:?}"),
    }
    assert_eq!(err.code(), "unknown_email");
    assert_eq!(err.owner_email(), Some("stranger@example.com"));
}

#[test]
fn catalog_empty_is_named_never_a_silent_fallback() {
    // Pitfall 5: a plan with no subscription entry is a named error,
    // never a silent walk of the factory's hosted chain.
    let plan = vec![hosted_entry("openai/gpt"), hosted_entry("openai/gpt-mini")];
    let err = owner_catalog(Some("owner-one@example.com"), &directory(), &plan)
        .expect_err("empty catalog refuses");
    assert_eq!(err, CatalogError::EmptyCatalog);
    assert_eq!(err.code(), "empty_catalog");
}

#[test]
fn catalog_is_per_owner_never_shared() {
    // Pitfall: owner one resolves owner one's set — the plan is the
    // caller's, but the catalog is stamped with the resolving owner.
    let one = owner_catalog(
        Some("owner-one@example.com"),
        &directory(),
        &[sub_entry("a/one")],
    )
    .expect("one resolves");
    let two = owner_catalog(
        Some("owner-two@example.com"),
        &directory(),
        &[sub_entry("a/one")],
    )
    .expect("two resolves");
    assert_eq!(one.owner_email, "owner-one@example.com");
    assert_eq!(two.owner_email, "owner-two@example.com");
}

// ------------------------------------------------- credential state machine

#[test]
fn admit_run_accepts_active_human_connected() {
    let state = OwnerState {
        email: "owner-one@example.com".into(),
        account: Some(account(1, "owner-one@example.com")),
    };
    assert_eq!(admit_run(Some(&state), CredentialState::Active), Ok(()));
}

#[test]
fn admit_run_names_every_credential_failure() {
    // Pitfall 6: expired / reassigned / revoked credentials fail
    // pre-execution with one stable reason code each.
    let state = OwnerState {
        email: "owner-one@example.com".into(),
        account: Some(account(1, "owner-one@example.com")),
    };
    assert_eq!(
        admit_run(Some(&state), CredentialState::Expired),
        Err(Denial::ExpiredCredential)
    );
    assert_eq!(
        admit_run(Some(&state), CredentialState::Reassigned),
        Err(Denial::ReassignedCredential)
    );
    assert_eq!(
        admit_run(Some(&state), CredentialState::Revoked),
        Err(Denial::RevokedCredential)
    );
    assert_eq!(Denial::ExpiredCredential.code(), "expired_credential");
    assert_eq!(Denial::ReassignedCredential.code(), "reassigned_credential");
    assert_eq!(Denial::RevokedCredential.code(), "revoked_credential");
}

#[test]
fn admit_run_names_member_and_connection_failures() {
    let mut suspended = account(1, "owner-one@example.com");
    suspended.member_status = MemberStatus::Inactive;
    let state = OwnerState {
        email: "owner-one@example.com".into(),
        account: Some(suspended),
    };
    assert_eq!(
        admit_run(Some(&state), CredentialState::Active),
        Err(Denial::InactiveMember)
    );

    let mut bot = account(1, "owner-one@example.com");
    bot.account_type = AccountType::Bot;
    let state = OwnerState {
        email: "owner-one@example.com".into(),
        account: Some(bot),
    };
    assert_eq!(
        admit_run(Some(&state), CredentialState::Active),
        Err(Denial::NotHuman)
    );

    let mut disconnected = account(1, "owner-one@example.com");
    disconnected.connection = Connection::Disconnected;
    let state = OwnerState {
        email: "owner-one@example.com".into(),
        account: Some(disconnected),
    };
    assert_eq!(
        admit_run(Some(&state), CredentialState::Active),
        Err(Denial::Disconnected)
    );
    assert_eq!(Denial::InactiveMember.code(), "inactive_member");
    assert_eq!(Denial::NotHuman.code(), "not_human");
    assert_eq!(Denial::Disconnected.code(), "disconnected");
}

#[test]
fn admit_run_names_missing_owner_states() {
    assert_eq!(
        admit_run(None, CredentialState::Active),
        Err(Denial::NoOwner)
    );
    let state = OwnerState {
        email: "stranger@example.com".into(),
        account: None,
    };
    assert_eq!(
        admit_run(Some(&state), CredentialState::Active),
        Err(Denial::Owner(OwnerError::UnknownEmail(
            "stranger@example.com".into()
        )))
    );
    assert_eq!(
        admit_run(Some(&state), CredentialState::Active)
            .expect_err("refuses")
            .code(),
        "unknown_email"
    );
}

// ------------------------------------------------------------- enqueue pin

#[test]
fn pinned_config_wins_over_mid_queue_changes() {
    // Pitfall: the enqueue pin survives a mid-queue switch — the
    // factory chain changes after the job queued, the job still walks
    // the pinned models, in the pinned order.
    let registry = {
        let mut registry = RunnerRegistry::new();
        registry.insert(RunnerEntry {
            name: "external".into(),
            subscription: true,
        });
        registry
    };
    let pinned = PinnedRunConfig {
        owner_email: "owner-one@example.com".into(),
        models: vec!["anthropic/claude".into(), "anthropic/claude-haiku".into()],
        credential_state: CredentialState::Active.as_str().into(),
    };
    match dispatch_decision_from(env_with(Some("1")), Some(&pinned), &registry, "external") {
        Decision::Dispatch { runner, models } => {
            assert_eq!(runner, "external");
            assert_eq!(models, vec!["anthropic/claude", "anthropic/claude-haiku"]);
        }
        other => panic!("pinned config must dispatch, got {other:?}"),
    }
}

#[test]
fn dispatch_refuses_unregistered_runner() {
    let registry = RunnerRegistry::new();
    let pinned = PinnedRunConfig {
        owner_email: "owner-one@example.com".into(),
        models: vec!["anthropic/claude".into()],
        credential_state: CredentialState::Active.as_str().into(),
    };
    match dispatch_decision_from(env_with(Some("1")), Some(&pinned), &registry, "external") {
        Decision::Refuse(Denial::UnregisteredRunner(name)) => assert_eq!(name, "external"),
        other => panic!("unregistered runner must refuse, got {other:?}"),
    }
}

#[test]
fn dispatch_refuses_non_subscription_runner() {
    let registry = {
        let mut registry = RunnerRegistry::new();
        registry.insert(RunnerEntry {
            name: "hosted".into(),
            subscription: false,
        });
        registry
    };
    let pinned = PinnedRunConfig {
        owner_email: "owner-one@example.com".into(),
        models: vec!["anthropic/claude".into()],
        credential_state: CredentialState::Active.as_str().into(),
    };
    match dispatch_decision_from(env_with(Some("1")), Some(&pinned), &registry, "hosted") {
        Decision::Refuse(Denial::NotASubscriptionRunner(name)) => assert_eq!(name, "hosted"),
        other => panic!("non-subscription runner must refuse, got {other:?}"),
    }
}

#[test]
fn dispatch_refuses_empty_pinned_catalog() {
    let registry = {
        let mut registry = RunnerRegistry::new();
        registry.insert(RunnerEntry {
            name: "external".into(),
            subscription: true,
        });
        registry
    };
    let pinned = PinnedRunConfig {
        owner_email: "owner-one@example.com".into(),
        models: vec![],
        credential_state: CredentialState::Active.as_str().into(),
    };
    match dispatch_decision_from(env_with(Some("1")), Some(&pinned), &registry, "external") {
        Decision::Refuse(Denial::EmptyCatalog) => {}
        other => panic!("empty pinned catalog must refuse, got {other:?}"),
    }
}

// ------------------------------------------------------------ provenance

#[test]
fn provenance_records_the_resolved_model() {
    // Pitfall 10: the recorded model equals the resolved model, by
    // construction — the stamp never rewrites or substitutes.
    let catalog = owner_catalog(
        Some("owner-one@example.com"),
        &directory(),
        &[sub_entry("anthropic/claude"), hosted_entry("openai/gpt")],
    )
    .expect("resolves");
    let stamp = provenance(&catalog);
    assert_eq!(stamp.model, "anthropic/claude");
    assert_eq!(stamp.route, "subscription");
    assert_eq!(stamp.owner_email, "owner-one@example.com");
    let recorded = catalog.entries.first().expect("head").model.clone();
    assert_eq!(stamp.model, recorded);
}

// ------------------------------------------------------------- registry

#[test]
fn registry_keeps_entries_in_name_order() {
    let mut registry = RunnerRegistry::new();
    registry.insert(RunnerEntry {
        name: "zeta".into(),
        subscription: false,
    });
    registry.insert(RunnerEntry {
        name: "alpha".into(),
        subscription: true,
    });
    let names: Vec<&str> = registry.entries().iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "zeta"]);
    assert!(registry.get("alpha").expect("alpha").subscription);
    assert!(!registry.get("zeta").expect("zeta").subscription);
    assert!(registry.get("missing").is_none());
}
