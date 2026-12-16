//! Tests for `spiral_core::action_catalog` (issue #207): the shared
//! table's completeness and one-time construction, the mode/budget/
//! scope/gate dispatch matrix, the merge-gate token, and the naming.
//! Everything runs in memory — no store, no clock, no network (ADR-0001
//! D2, D7).

use spiral_core::action_catalog::{
    dispatch_name, target_of, ActionCatalog, ActionClass, Denial, InvocationPath, RunContext,
    ATTR_ACTION, ATTR_ACTION_CLASS, ATTR_DENIAL, CATALOG_SCHEMA,
};
use spiral_core::decide::{Action, Capability, StatusState};
use spiral_core::factory::Mode;
use spiral_core::span::ItemRef;

/// The repo the scoped contexts declare: the factory's one target.
const REPO: &str = "masoudghanbarii/spiral";

fn item() -> ItemRef {
    "masoudghanbarii/spiral#26".parse().expect("a item ref")
}

/// A `set_status` whose target is `repo` — the Mutation prober of the
/// matrix tests.
fn set_status(repo: &str) -> Action {
    Action::SetStatus {
        item: item(),
        repo: repo.to_string(),
        sha: "abc".into(),
        context: "spiral/verify".into(),
        state: StatusState::Pending,
        description: "pending".into(),
    }
}

/// A `publish_release` — the one merge-class action.
fn publish_release(repo: &str) -> Action {
    Action::PublishRelease {
        repo: repo.to_string(),
        tag: "v0.1.0".into(),
        target_sha: "abc".into(),
        notes: String::new(),
        items: vec![item()],
    }
}

#[test]
fn the_table_declares_one_entry_per_runner_action() {
    let catalog = ActionCatalog::new();
    assert_eq!(catalog.entries().count(), 11, "one entry per variant");
    let by_name: Vec<(&str, ActionClass)> = catalog
        .entries()
        .map(|e| (e.name, e.class))
        .collect::<Vec<_>>();
    for (name, class) in [
        ("set_status", ActionClass::Mutation),
        ("run_verifier", ActionClass::ReadOnly),
        ("post_comment", ActionClass::Mutation),
        ("park", ActionClass::ReadOnly),
        ("merge_pr", ActionClass::Mutation),
        ("publish_release", ActionClass::Merge),
        ("probe", ActionClass::ReadOnly),
        ("rollback", ActionClass::Mutation),
        ("open_issue", ActionClass::Mutation),
        ("open_improvement_issue", ActionClass::Mutation),
        ("confirm_healthy", ActionClass::ReadOnly),
    ] {
        assert!(
            by_name.contains(&(name, class)),
            "{name} must be declared as {class:?}"
        );
    }
    // The names are the stable identities: no duplicates.
    let names: Vec<&str> = by_name.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names,
        [
            "confirm_healthy",
            "merge_pr",
            "open_improvement_issue",
            "open_issue",
            "park",
            "post_comment",
            "probe",
            "publish_release",
            "rollback",
            "run_verifier",
            "set_status",
        ],
        "the table is keyed by catalog name, once each"
    );
}

#[test]
fn the_naming_and_the_target_read_back() {
    assert_eq!(dispatch_name(&set_status(REPO)), "set_status");
    assert_eq!(dispatch_name(&publish_release(REPO)), "publish_release");
    assert_eq!(target_of(&set_status(REPO)).as_deref(), Some(REPO));
    assert_eq!(target_of(&publish_release(REPO)).as_deref(), Some(REPO));

    let catalog = ActionCatalog::new();
    let entry = catalog.entry_of(&publish_release(REPO));
    assert_eq!(entry.name, "publish_release");
    assert_eq!(entry.capability, Capability::Release);
    assert_eq!(entry.class, ActionClass::Merge);
    // The lookup is name-keyed too.
    assert_eq!(
        catalog.entry("publish_release").map(|e| e.name),
        Some("publish_release")
    );
    assert!(catalog.entry("no_such_action").is_none());
}

#[test]
fn the_shared_catalog_is_constructed_exactly_once() {
    let catalog = ActionCatalog::new();
    assert_eq!(
        catalog.constructions(),
        1,
        "a fresh table counts its one construction"
    );
    // The shared snapshot: repeated lookups never rebuild the table.
    let first = ActionCatalog::shared();
    for _ in 0..8 {
        let _ = ActionCatalog::shared().entry("set_status");
    }
    let second = ActionCatalog::shared();
    assert!(
        std::ptr::eq(first, second),
        "shared returns the same snapshot"
    );
    assert_eq!(
        second.constructions(),
        1,
        "the shared table is built once, never per request"
    );
}

#[test]
fn off_grants_neither_effect_nor_record() {
    let catalog = ActionCatalog::new();
    let run = RunContext::new(Mode::Off);
    let granted = catalog
        .authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge)
        .expect("off is a quiet skip, not a denial");
    assert!(!granted.perform && !granted.record);
}

#[test]
fn shadow_records_the_rehearsal_and_performs_nothing() {
    let catalog = ActionCatalog::new();
    let run = RunContext::new(Mode::Shadow);
    // The mutation rehearses...
    let granted = catalog
        .authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge)
        .expect("shadow records");
    assert!(!granted.perform && granted.record);
    // ...and so does the merge-class action — the D10 promotion
    // evidence rides shadow records of every class.
    let granted = catalog
        .authorize(&publish_release(REPO), &run, InvocationPath::GuardedMerge)
        .expect("shadow records the merge rehearsal too");
    assert!(!granted.perform && granted.record);
}

#[test]
fn on_mode_performs_and_records() {
    let catalog = ActionCatalog::new();
    let run = RunContext::new(Mode::On);
    let granted = catalog
        .authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge)
        .expect("an unscoped On run performs");
    assert!(granted.perform && granted.record);
}

#[test]
fn a_cancelled_run_is_refused_before_any_effect() {
    let catalog = ActionCatalog::new();
    // The cancellation outranks the mode: even a read-only observation
    // of a cancelled run is refused.
    for mode in [Mode::Off, Mode::Shadow, Mode::On] {
        let run = RunContext::new(mode).cancelled();
        assert_eq!(
            catalog.authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge),
            Err(Denial::Cancelled),
            "none of the modes dispatches after the cancel"
        );
    }
}

#[test]
fn a_cancelling_or_finished_run_moves_nothing() {
    let catalog = ActionCatalog::new();
    // The closing gate (issue #202): a cancelling or finished run
    // performs no further mutations — a late-arriving item move (the
    // set_status here) and the merge-class actions refuse, before any
    // effect, in every mode.
    for mode in [Mode::Off, Mode::Shadow, Mode::On] {
        let run = RunContext::new(mode).closing();
        assert_eq!(
            catalog.authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge),
            Err(Denial::RunClosing {
                action: "set_status".to_string(),
            }),
            "none of the modes moves anything after the run closed"
        );
        assert_eq!(
            Denial::RunClosing { action: "x".into() }.reason(),
            "run_closing",
            "the stable reason name the denial spans carry"
        );
    }
    // A merge-class action from a closed run seals the same way — the
    // closing gate sits before the mode match, so the ordinary-path
    // seal never has to fire.
    let run = RunContext::new(Mode::On).closing();
    assert!(catalog
        .authorize(&publish_release(REPO), &run, InvocationPath::GuardedMerge)
        .is_err());

    // Read-only keeps observing (the budget's semantics): a finished
    // run's observation still records — nothing moves, the evidence
    // stays readable.
    let verifier = Action::RunVerifier {
        item: item(),
        repo: REPO.into(),
        pr: 5,
        sha: "abc".into(),
    };
    let shadow = catalog
        .authorize(
            &verifier,
            &RunContext::new(Mode::Shadow).closing(),
            InvocationPath::GuardedMerge,
        )
        .expect("shadow records the closing run's observation");
    assert!(!shadow.perform && shadow.record);
    let granted = catalog
        .authorize(&verifier, &run, InvocationPath::GuardedMerge)
        .expect("read-only observes a finished run");
    assert!(granted.perform && granted.record);
}

#[test]
fn the_cancelled_check_takes_the_run_out_before_the_closing_gate() {
    let catalog = ActionCatalog::new();
    let run = RunContext::new(Mode::On).cancelled().closing();
    assert_eq!(
        catalog.authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge),
        Err(Denial::Cancelled),
        "the run never got past cancelled — that reason names it"
    );
}

#[test]
fn an_out_of_scope_target_is_refused_before_any_effect() {
    let catalog = ActionCatalog::new();
    let run = RunContext::guarded(Mode::On, [REPO.to_string()]);
    assert_eq!(
        catalog.authorize(
            &set_status("other/repo"),
            &run,
            InvocationPath::GuardedMerge
        ),
        Err(Denial::OutOfScope {
            target: "other/repo".to_string(),
        }),
        "a tracker the run does not declare is refused outright"
    );
    // The declared target passes.
    assert!(catalog
        .authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge)
        .is_ok());
    // An unscoped run (the loopback console) is not restricted.
    assert!(catalog
        .authorize(
            &set_status("other/repo"),
            &RunContext::new(Mode::On),
            InvocationPath::GuardedMerge
        )
        .is_ok());
    // A scope check on a Read-only action too: an unscoped tracker
    // never sees the run's name.
    let verifier = Action::RunVerifier {
        item: item(),
        repo: "other/repo".into(),
        pr: 5,
        sha: "abc".into(),
    };
    assert_eq!(
        catalog.authorize(&verifier, &run, InvocationPath::GuardedMerge),
        Err(Denial::OutOfScope {
            target: "other/repo".to_string(),
        }),
    );
}

#[test]
fn an_exhausted_budget_denies_mutations_but_keeps_observations() {
    let catalog = ActionCatalog::new();
    let run = RunContext::new(Mode::On).exhausted();
    assert_eq!(
        catalog.authorize(&set_status(REPO), &run, InvocationPath::GuardedMerge),
        Err(Denial::BudgetExhausted {
            action: "set_status".to_string(),
        }),
        "a mutation cannot ride an exhausted budget"
    );
    let granted = catalog
        .authorize(
            &Action::RunVerifier {
                item: item(),
                repo: REPO.into(),
                pr: 5,
                sha: "abc".into(),
            },
            &run,
            InvocationPath::GuardedMerge,
        )
        .expect("read-only keeps observing");
    assert!(granted.perform && granted.record);
}

#[test]
fn the_merge_gate_seals_the_ship_action_from_every_path_but_one() {
    let catalog = ActionCatalog::new();
    // Ordinary path: sealed under every gate state — the loopback and
    // the ordinary run code cannot ship by accident.
    let open = RunContext::new(Mode::On).with_gate_open();
    assert_eq!(
        catalog.authorize(&publish_release(REPO), &open, InvocationPath::Ordinary),
        Err(Denial::GateSealed {
            action: "publish_release".to_string(),
            path: InvocationPath::Ordinary,
        }),
    );
    // Guarded path without the attestation: sealed.
    let run = RunContext::guarded(Mode::On, [REPO.to_string()]);
    assert_eq!(
        catalog.authorize(&publish_release(REPO), &run, InvocationPath::GuardedMerge),
        Err(Denial::GateSealed {
            action: "publish_release".to_string(),
            path: InvocationPath::GuardedMerge,
        }),
    );
    // Guarded path with the attestation: the dispatch grants.
    let attested = run.clone().with_gate_open();
    let granted = catalog
        .authorize(
            &publish_release(REPO),
            &attested,
            InvocationPath::GuardedMerge,
        )
        .expect("the attested guarded routine ships");
    assert!(granted.perform && granted.record);
}

#[test]
fn the_merge_token_requires_the_full_dispatch_grant() {
    let catalog = ActionCatalog::new();
    // The attested On dispatch: an opened token.
    let attested = RunContext::guarded(Mode::On, [REPO.to_string()]).with_gate_open();
    let gate = catalog
        .open_merge_gate(&publish_release(REPO), &attested)
        .expect("the attested dispatch earns the token");
    assert!(gate.opens(), "the guarded token opens the gate");
    // A sealed dispatch earns nothing.
    let run = RunContext::guarded(Mode::On, [REPO.to_string()]);
    assert!(catalog
        .open_merge_gate(&publish_release(REPO), &run)
        .is_err());
    // A non-performing mode earns nothing either — no token issues
    // from a dispatch that cannot perform.
    for mode in [Mode::Off, Mode::Shadow] {
        assert!(catalog
            .open_merge_gate(&publish_release(REPO), &RunContext::new(mode))
            .is_err());
    }
    // A non-merge action always carries the observation token.
    let observation = catalog
        .open_merge_gate(&set_status(REPO), &attested)
        .expect("no denial: the action needs no gate");
    assert!(!observation.opens());
}

#[test]
fn the_denial_reasons_and_the_schema_are_stable() {
    assert_eq!(Denial::Cancelled.reason(), "cancelled");
    assert_eq!(
        Denial::BudgetExhausted { action: "x".into() }.reason(),
        "budget_exhausted"
    );
    assert_eq!(
        Denial::OutOfScope { target: "t".into() }.reason(),
        "out_of_scope"
    );
    assert_eq!(
        Denial::GateSealed {
            action: "x".into(),
            path: InvocationPath::Ordinary,
        }
        .reason(),
        "gate_sealed"
    );
    // The span attribute names and the snapshot's schema version ride
    // the docs: they are API.
    assert_eq!(ATTR_ACTION, "action");
    assert_eq!(ATTR_ACTION_CLASS, "action_class");
    assert_eq!(ATTR_DENIAL, "denial");
    assert_eq!(CATALOG_SCHEMA, 1);
}
