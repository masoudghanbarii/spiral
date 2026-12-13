//! `spiral_core::owners` — the owner identity resolution's regressions
//! (issue #126): the email shape (the portable spelling an `owner`
//! must carry), the opaque-id rejection with its "use an email"
//! guidance, the directory's five conditions resolved in order and
//! each failure named, the multi-target resolution collecting every
//! failure (one bad owner never blinds its neighbours), and the
//! first-carried owner read off a span slice.

use serde_json::{Map, Value};
use spiral_core::factory::Factory;
use spiral_core::owners::{
    first_in, is_email, owner_problem, Account, AccountDirectory, AccountType, Connection,
    MemberStatus, OwnerError, TargetOwners,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

/// One active, connected human. The everyday owner.
fn ok(id: u64, email: &str) -> Account {
    Account::human(id, email, "Masoud Ghanbari")
}

/// An inactive member of the same person.
fn inactive(id: u64, email: &str) -> Account {
    Account {
        member_status: MemberStatus::Inactive,
        ..Account::human(id, email, "Gone Member")
    }
}

/// An automation: bots and services never own work.
fn bot(id: u64, email: &str) -> Account {
    Account {
        account_type: AccountType::Bot,
        ..Account::human(id, email, "The Bot")
    }
}

/// An active human whose subscription is disconnected.
fn disconnected(id: u64, email: &str) -> Account {
    Account {
        connection: Connection::Disconnected,
        ..Account::human(id, email, "Disconnected Human")
    }
}

/// A directory with the four everyday accounts of the fixtures.
fn directory() -> AccountDirectory {
    AccountDirectory::build(vec![
        ok(1, "who@example.com"),
        inactive(2, "inactive@example.com"),
        bot(3, "bot@example.com"),
        disconnected(4, "closed@example.com"),
    ])
    .expect("the fixture directory builds")
}

// ------------------------------------------------------- the email shape

#[test]
fn the_email_shape_accepts_the_portable_spelling_only() {
    for good in ["who@example.com", "name+tag@sub.domain.co", "a@b.c"] {
        assert!(is_email(good), "{good:?} is an email");
        assert_eq!(owner_problem(good), None, "{good:?} carries no problem");
    }
    for bad in [
        "who",
        "@example.com",
        "who@",
        "who@example",
        "who@.example.com",
        "who@example.com.",
        "wh o@example.com",
        "who@example .com",
        "who@@example.com",
        "a@b@c.com",
    ] {
        assert!(!is_email(bad), "{bad:?} is not an email");
    }
}

#[test]
fn an_all_digits_owner_names_the_opaque_id_pitfall() {
    let problem = owner_problem("12345").expect("a problem is named");
    assert!(problem.contains("use an email address"), "got {problem:?}");
    assert!(
        problem.contains("opaque ids are not portable"),
        "got {problem:?}"
    );
}

#[test]
fn the_refusals_carry_the_use_an_email_guidance() {
    let error = OwnerError::NotEmail("12345".into());
    assert_eq!(error.code(), "not_email");
    assert_eq!(error.email(), "12345");
    assert!(error.to_string().contains("use an email address"));
    assert!(error.to_string().contains("12345"));
}

// ------------------------------------------------------- the resolution

#[test]
fn the_resolver_answers_every_condition_in_order() {
    let directory = directory();

    // The happy path: the identity carries the id and the email — and
    // the email is the spelling it keeps.
    let identity = directory.resolve("who@example.com").expect("who resolves");
    assert_eq!(identity.account_id, 1);
    assert_eq!(identity.email, "who@example.com");

    // Not even an email: it never reaches the directory.
    assert_eq!(
        directory.resolve("424242").unwrap_err(),
        OwnerError::NotEmail("424242".into())
    );
    // An email the directory does not carry.
    assert_eq!(
        directory.resolve("absent@example.com").unwrap_err(),
        OwnerError::UnknownEmail("absent@example.com".into())
    );
    // A known but gone member.
    assert_eq!(
        directory.resolve("inactive@example.com").unwrap_err(),
        OwnerError::InactiveMember("inactive@example.com".into())
    );
    // Bots and services never own work.
    assert_eq!(
        directory.resolve("bot@example.com").unwrap_err(),
        OwnerError::NotHuman("bot@example.com".into())
    );
    // A subscription the directory calls disconnected.
    assert_eq!(
        directory.resolve("closed@example.com").unwrap_err(),
        OwnerError::NotConnected("closed@example.com".into())
    );
}

/// A factory of `[[target]]`s from `(repo, owner)` pairs through the
/// real parser: the fixture spelling no hand-built struct can drift
/// from.
fn factory_of(targets: &[(&str, Option<&str>)]) -> Factory {
    let mut text = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "on"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]
"#
    .to_string();
    for (repo, owner) in targets {
        text.push_str(&format!(
            "\n[[target]]\nrepo = \"{repo}\"\ndefault_branch = \"master\"\nrelease = \"tag\"\ncd = false\n"
        ));
        if let Some(owner) = owner {
            text.push_str(&format!("owner = \"{owner}\"\n"));
        }
    }
    Factory::parse(&text).expect("the fixture factory parses")
}

#[test]
fn the_target_owner_parses_and_stays_absent_by_default() {
    let with = factory_of(&[("octo/spiral", Some("who@example.com"))]);
    assert_eq!(
        with.target[0].owner.as_deref(),
        Some("who@example.com"),
        "the owner parses"
    );
    let without = factory_of(&[("octo/spiral", None)]);
    assert_eq!(without.target[0].owner, None, "an owner-less target");
}

#[test]
fn the_resolution_collects_every_failure_and_never_short_circuits() {
    let factory = factory_of(&[
        ("octo/spiral", Some("absent@example.com")),
        ("octo/edge", None),
        ("octo/other", Some("inactive@example.com")),
        ("octo/fine", Some("who@example.com")),
    ]);
    let resolutions = directory().resolve_targets(&factory);

    // Both sides kept, in target order.
    let failed: Vec<&str> = resolutions
        .failures
        .iter()
        .map(|(target, _)| target.as_str())
        .collect();
    assert_eq!(failed, vec!["octo/spiral", "octo/other"]);
    let resolved: Vec<&str> = resolutions
        .resolved
        .iter()
        .map(|(target, _)| target.as_str())
        .collect();
    assert_eq!(resolved, vec!["octo/fine"]);

    // Each failure names its reason by code.
    assert_eq!(
        resolutions
            .failure_for("octo/spiral")
            .map(|e| e.code().to_string()),
        Some("unknown_email".to_string())
    );
    assert_eq!(
        resolutions
            .failure_for("octo/other")
            .map(|e| e.code().to_string()),
        Some("inactive_member".to_string())
    );
    assert_eq!(
        resolutions
            .identity_for("octo/fine")
            .map(|i| i.email.clone()),
        Some("who@example.com".to_string())
    );
    // An ownerless target takes no part in either side.
    assert_eq!(resolutions.identity_for("octo/edge"), None);
    assert_eq!(resolutions.failure_for("octo/edge"), None);
}

#[test]
fn an_ownerless_factory_resolves_to_nothing_without_a_directory() {
    let factory = factory_of(&[("octo/spiral", None), ("octo/edge", None)]);
    let resolutions = AccountDirectory::default().resolve_targets(&factory);
    assert_eq!(resolutions, TargetOwners::default());
}

#[test]
fn a_duplicate_directory_is_never_silently_picked() {
    let email = AccountDirectory::build(vec![ok(1, "who@example.com"), ok(2, "who@example.com")])
        .unwrap_err();
    assert!(email.contains("appears more than once"), "got {email:?}");
    assert!(email.contains("who@example.com"), "the email is named");

    let id =
        AccountDirectory::build(vec![ok(3, "a@example.com"), ok(3, "b@example.com")]).unwrap_err();
    assert!(id.contains("appears more than once"), "got {id:?}");
    assert!(id.contains('3'), "the id is named");
}

// ------------------------------------------------------- the first read

/// One span of `kind` with an optional `owner` attribute, of the
/// fixture item.
fn sp(kind: &str, owner: Option<&str>) -> Span {
    let mut attrs = Map::new();
    if let Some(owner) = owner {
        attrs.insert("owner".to_string(), Value::String(owner.to_string()));
    }
    Span::new(
        span_id("daemon", kind),
        "2026-12-13T00:00:00Z".to_string(),
        Some(
            "masoudghanbarii/spiral#126"
                .parse::<ItemRef>()
                .expect("the item ref parses"),
        ),
        None,
        Stage::Intake,
        kind,
        "daemon",
        "test-factory",
        attrs,
    )
}

#[test]
fn the_first_carried_owner_is_what_the_fold_surfaces() {
    let spans = vec![
        sp("queued", Some("who@example.com")),
        sp("event_seen", Some("later@example.com")),
    ];
    assert_eq!(
        first_in(&spans),
        Some("who@example.com".to_string()),
        "first-carried, like every first_in read"
    );
}

#[test]
fn an_empty_owner_is_skipped_and_no_owner_anywhere_is_none() {
    // An empty owner (never spelled) is skipped.
    let with_empty = vec![
        sp("queued", Some("")),
        sp("event_seen", Some("real@example.com")),
    ];
    assert_eq!(
        first_in(&with_empty),
        Some("real@example.com".to_string()),
        "the empty first is not the item's owner"
    );
    let ownerless = vec![sp("queued", None)];
    assert_eq!(first_in(&ownerless), None);
    assert_eq!(first_in(&[]), None, "no spans at all");
}
