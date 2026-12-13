//! spiral_core::intake_registry — the single source of truth for intake
//! routing across pipeline definitions (issue #127): the event identity
//! the registry claims under, the routing match semantics, the
//! definition-level validation, the registry's first-record-wins
//! authority, and the load-time overlap warnings. Pure: no test spawns a
//! process, uses the network, or reads a file.

use spiral_core::factory::{Factory, IntakeRouting, Invariants};
use spiral_core::intake::WebhookEvent;
use spiral_core::intake_registry::{
    intake_event_key, overlap_warnings, routing_errors, routing_matches, ClaimOutcome, IntakeClaim,
    IntakeDefinition, IntakeRegistry,
};

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// An issue event of the watched repo, with the body per test.
fn event_of(event_name: &str, body: serde_json::Value) -> WebhookEvent {
    WebhookEvent {
        event: event_name.into(),
        delivery: "del-42".into(),
        signature: None,
        body: Some(body),
    }
}

/// The shape every test event starts from: `issues` `opened` #40 of the
/// watched repo, by the trusted author.
fn issue_event() -> WebhookEvent {
    event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    )
}

fn routing_of(repos: &[&str], labels: &[&str], patterns: &[&str]) -> IntakeRouting {
    IntakeRouting {
        repos: repos.iter().map(|r| r.to_string()).collect(),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        comment_patterns: patterns.iter().map(|p| p.to_string()).collect(),
    }
}

fn definition(id: &str, targets: &[&str], routing: IntakeRouting) -> IntakeDefinition {
    IntakeDefinition {
        id: id.to_string(),
        targets: targets.iter().map(|t| t.to_string()).collect(),
        routing,
    }
}

fn claim(key: &str, definition: &str, ts: &str) -> IntakeClaim {
    IntakeClaim {
        key: key.to_string(),
        definition: definition.to_string(),
        ts: ts.to_string(),
    }
}

/// A minimal parseable factory with one `[[target]]`, for the parse and
/// the validate round trips.
const FACTORY: &str = r#"schema = 1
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

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false
"#;

/// The committed factory text, parsed once per call, failing the test
/// on a parse error (the factory.toml quality budget counts panicking
/// calls, so the helper panics once instead of once per call site).
fn factory_of() -> Factory {
    match Factory::parse(FACTORY) {
        Ok(factory) => factory,
        Err(e) => panic!("the plain factory parses not: {e}"),
    }
}

fn invariants() -> Invariants {
    match Invariants::parse(
        r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 90
runs_per_hour = 20
improve_max_open = 10

[frozen]
paths = ["scripts/ci.sh"]
"#,
    ) {
        Ok(invariants) => invariants,
        Err(e) => panic!("the test invariants parse not: {e}"),
    }
}

// ---------------------------------------------------------------------------
// the event identity
// ---------------------------------------------------------------------------

#[test]
fn the_event_key_fixes_item_event_and_action() {
    // The issues event: item, event type, action.
    assert_eq!(
        intake_event_key(&issue_event()),
        Some("masoudghanbarii/spiral#40:issues:opened".into()),
    );
}

#[test]
fn a_comment_event_key_names_the_comment() {
    // With the comment's GitHub id, the id is the comment identity.
    let with_id = event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 41},
            "comment": {"id": 501, "body": "@spiral please"},
        }),
    );
    assert_eq!(
        intake_event_key(&with_id),
        Some("masoudghanbarii/spiral#41:issue_comment:created:comment:501".into()),
    );

    // Without an id (a plain comment field), the body hashes to the
    // same identity both ways: one body, one key, whatever the relay.
    let idless = event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 41},
            "comment": {"body": "same words"},
        }),
    );
    let again = event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 41},
            "comment": {"body": "same words"},
        }),
    );
    let key = intake_event_key(&idless);
    assert_eq!(key, intake_event_key(&again));
    let spelled = match key.clone() {
        Some(spelled) => spelled,
        None => panic!("an idless comment still holds a key"),
    };
    assert!(
        spelled.contains(":issue_comment:created:comment:"),
        "{spelled}"
    );
    assert_eq!(
        spelled.len(),
        "masoudghanbarii/spiral#41".len() + ":issue_comment:created:comment:".len() + 16
    );

    // A different body is a different comment, a different key.
    let other = event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 41},
            "comment": {"body": "other words"},
        }),
    );
    assert_ne!(intake_event_key(&other), key);
}

#[test]
fn an_event_without_a_work_item_has_no_key() {
    let itemless = event_of(
        "ping",
        serde_json::json!({"action": "opened", "repository": {"full_name": "masoudghanbarii/spiral"}}),
    );
    assert_eq!(intake_event_key(&itemless), None);
}

// ---------------------------------------------------------------------------
// the routing match
// ---------------------------------------------------------------------------

#[test]
fn an_absent_routing_matches_every_event() {
    let wildcard = IntakeRouting::default();
    assert!(routing_matches(&wildcard, &issue_event()));
}

#[test]
fn the_lists_narrow_conjunctively() {
    // Repos: in the list, matched; outside, not routed.
    let repos = routing_of(&["masoudghanbarii/spiral"], &[], &[]);
    assert!(routing_matches(&repos, &issue_event()));
    let other_repo = event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "repository": {"full_name": "masoudghanbarii/other"},
            "issue": {"number": 40},
        }),
    );
    assert!(!routing_matches(&repos, &other_repo));

    // Labels: an issue event whose issue carries the label matches.
    let labels = routing_of(&[], &["agent-run"], &[]);
    let labeled = event_of(
        "issues",
        serde_json::json!({
            "action": "labeled",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40, "labels": [{"name": "agent-run"}]},
        }),
    );
    assert!(routing_matches(&labels, &labeled));
    assert!(!routing_matches(&labels, &issue_event()));

    // Comment patterns: a comment carrying the pattern matches; an
    // issue event (no comment body to speak of) cannot satisfy the
    // declaration and is not routed.
    let patterns = routing_of(&[], &[], &["@spiral"]);
    let comment = event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
            "comment": {"id": 501, "body": "hey @spiral please look"},
        }),
    );
    assert!(routing_matches(&patterns, &comment));
    assert!(!routing_matches(&patterns, &issue_event()));
}

#[test]
fn every_declared_list_must_match() {
    // The AND: a repo-and-label routing drops an event outside either
    // list, and admits one inside both.
    let both = routing_of(&["masoudghanbarii/spiral"], &["agent-run"], &[]);
    let labeled = event_of(
        "issues",
        serde_json::json!({
            "action": "labeled",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40, "labels": [{"name": "agent-run"}]},
        }),
    );
    assert!(routing_matches(&both, &labeled));
    let unlabeled = event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert!(!routing_matches(&both, &unlabeled));
}

// ---------------------------------------------------------------------------
// the definition-level validation
// ---------------------------------------------------------------------------

#[test]
fn an_intake_routing_section_round_trips_through_parse() {
    let text = format!("{FACTORY}\n[intake_routing]\nrepos = [\"masoudghanbarii/spiral\"]\nlabels = [\"agent-run\"]\n");
    let factory = match Factory::parse(&text) {
        Ok(factory) => factory,
        Err(e) => panic!("the routing section parses not: {e}"),
    };
    assert_eq!(
        factory.intake_routing,
        routing_of(&["masoudghanbarii/spiral"], &["agent-run"], &[]),
    );
    // The section absent is the wildcard of the pre-routing factories:
    // every committed definition keeps its meaning.
    let plain = factory_of();
    assert_eq!(plain.intake_routing, IntakeRouting::default());
    let unknown_keys = format!("{FACTORY}\n[intake_routing]\nmistake = 1\n");
    assert!(Factory::parse(&unknown_keys).is_err());
}

#[test]
fn the_routing_only_claims_what_the_factory_watches() {
    let factory = factory_of();
    let invariants = invariants();
    let routed = Factory {
        intake_routing: routing_of(&["masoudghanbarii/spiral"], &["agent-run"], &[]),
        ..factory.clone()
    };
    assert!(validate_ok(&routed, &invariants));

    // A repo the factory does not watch is not the routing's to claim.
    let overreach = Factory {
        intake_routing: routing_of(&["masoudghanbarii/other"], &[], &[]),
        ..factory.clone()
    };
    let errors = validate_errors(&overreach, &invariants);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("masoudghanbarii/other") && error.contains("[[target]]")),
        "{errors:?}"
    );

    // No entry is empty, no list repeats itself.
    let repeats = Factory {
        intake_routing: routing_of(&["spiral", "spiral"], &["a", "a"], &[]),
        ..factory.clone()
    };
    let errors = validate_errors(&repeats, &invariants);
    assert!(errors.len() >= 2, "{errors:?}");
    assert!(errors.iter().any(|error| error.contains("repeats")));
}

/// A `validate` that answers only about the routing errors: the other
/// findings are the definition contract of issue #15, out of scope.
fn validate_errors(factory: &Factory, invariants: &Invariants) -> Vec<String> {
    match spiral_core::factory::validate(factory, invariants) {
        Ok(()) => Vec::new(),
        Err(errors) => errors,
    }
}

/// A `validate` judged only by the routing findings: `true` when the
/// validation holds no routing error.
fn validate_ok(factory: &Factory, invariants: &Invariants) -> bool {
    validate_errors(factory, invariants)
        .iter()
        .all(|error| !error.contains("intake_routing"))
}

#[test]
fn the_routing_validator_finds_bare_problems() {
    let factory = factory_of();
    let targets = factory.target.clone();
    // Not a target.
    let errors = routing_errors(&routing_of(&["masoudghanbarii/other"], &[], &[]), &targets);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("not a [[target]] repo"), "{errors:?}");
    // Empty and repeated entries, per list, in field order.
    let errors = routing_errors(
        &routing_of(
            &["", "masoudghanbarii/spiral", "masoudghanbarii/spiral"],
            &["", "a", "a"],
            &["", "b", "b"],
        ),
        &targets,
    );
    assert_eq!(errors.len(), 6, "{errors:?}");
    assert!(errors
        .iter()
        .any(|error| error.contains("intake_routing.repos holds an empty repo")));
    assert!(errors
        .iter()
        .any(|error| error.contains("intake_routing.labels holds an empty label")));
    assert!(errors
        .iter()
        .any(|error| error.contains("intake_routing.comment_patterns holds an empty")));
    // A clean routing.
    assert!(
        routing_errors(&routing_of(&["masoudghanbarii/spiral"], &[], &[]), &targets).is_empty()
    );
}

// ---------------------------------------------------------------------------
// the registry: the first record is the authority, forever
// ---------------------------------------------------------------------------

#[test]
fn the_first_record_for_a_key_is_the_authority() {
    let mut registry = IntakeRegistry::from_claims(vec![claim(
        "masoudghanbarii/spiral#40:issues:opened",
        "/checkouts/old-daemon",
        "2026-12-13T10:00:00Z",
    )]);
    // A claim by another definition is held.
    assert_eq!(
        registry.claim(
            "masoudghanbarii/spiral#40:issues:opened",
            "/checkouts/new-daemon",
            "2026-12-13T11:00:00Z"
        ),
        ClaimOutcome::Held {
            definition: "/checkouts/old-daemon".into()
        },
    );
    // And the losing claim appended nothing (no reassignment): the
    // registry holds exactly the authority's record.
    assert_eq!(
        registry.claims(),
        &[claim(
            "masoudghanbarii/spiral#40:issues:opened",
            "/checkouts/old-daemon",
            "2026-12-13T10:00:00Z"
        )],
    );
    // A second key is fresh.
    assert_eq!(
        registry.claim(
            "masoudghanbarii/spiral#40:issues:labeled",
            "/checkouts/new-daemon",
            "2026-12-13T11:00:00Z"
        ),
        ClaimOutcome::Won,
    );
    assert_eq!(
        registry.claimant("masoudghanbarii/spiral#40:issues:labeled"),
        Some("/checkouts/new-daemon"),
    );
}

#[test]
fn redeclaring_a_claim_bypasses_nothing() {
    // The issue's regression: a definition re-declares the claim (same
    // definition, any number of attempts) and the registry answers
    // held — nobody's run fires twice for one event.
    let mut registry = IntakeRegistry::from_claims(vec![claim("key", "/checkout/a", "t0")]);
    for _ in 0..3 {
        assert_eq!(
            registry.claim("key", "/checkout/a", "t1"),
            ClaimOutcome::Held {
                definition: "/checkout/a".into()
            },
        );
    }
    assert_eq!(registry.claims().len(), 1);
}

#[test]
fn removing_the_routing_does_not_reassign_the_claims() {
    // The issue's regression: the definition's [intake_routing] is
    // removed (or the definition retired). The claim record knows
    // nothing of routings — the authority stays where the file put it.
    let mut registry = IntakeRegistry::from_claims(vec![claim("key", "/checkout/a", "t0")]);
    let a_later_definition = definition(
        "/checkout/b",
        &["masoudghanbarii/spiral"],
        IntakeRouting::default(),
    );
    let _ = a_later_definition; // the routing is gone; the record is not.
    assert_eq!(
        registry.claimant("key"),
        Some("/checkout/a"),
        "a removed intake rule never restores or reassigns a claim"
    );
    assert_eq!(
        registry.claim("key", "/checkout/b", "t9"),
        ClaimOutcome::Held {
            definition: "/checkout/a".into()
        },
    );
}

// ---------------------------------------------------------------------------
// the load-time overlap validation
// ---------------------------------------------------------------------------

#[test]
fn two_wildcard_definitions_of_one_repo_warn() {
    let warnings = overlap_warnings(&[
        definition(
            "/checkouts/a",
            &["masoudghanbarii/spiral"],
            IntakeRouting::default(),
        ),
        definition(
            "/checkouts/b",
            &["masoudghanbarii/spiral"],
            IntakeRouting::default(),
        ),
    ]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("/checkouts/a") && warnings[0].contains("/checkouts/b"));
    assert!(
        warnings[0].contains("masoudghanbarii/spiral"),
        "{warnings:?}"
    );
}

#[test]
fn disjoint_routings_of_shared_repos_do_not_warn() {
    // Two label narrowings of disjoint labels: two responsibilities.
    let warnings = overlap_warnings(&[
        definition(
            "/checkouts/a",
            &["masoudghanbarii/spiral"],
            routing_of(&[], &["bug"], &[]),
        ),
        definition(
            "/checkouts/b",
            &["masoudghanbarii/spiral"],
            routing_of(&[], &["documentation"], &[]),
        ),
    ]);
    assert!(warnings.is_empty(), "{warnings:?}");

    // Two comment narrowings of disjoint patterns: no body can match a
    // pattern of both sets when neither contains the other.
    let warnings = overlap_warnings(&[
        definition(
            "/checkouts/a",
            &["masoudghanbarii/spiral"],
            routing_of(&[], &[], &["@a-bot: "]),
        ),
        definition(
            "/checkouts/b",
            &["masoudghanbarii/spiral"],
            routing_of(&[], &[], &["completely different marker"]),
        ),
    ]);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn routing_repos_take_the_wildcard_off_the_shared_targets() {
    // Both factories watch two repos; each routing claims one: no
    // overlap, whatever the [[target]] tables say.
    let warnings = overlap_warnings(&[
        definition(
            "/checkouts/a",
            &["o/one", "o/two"],
            routing_of(&["o/one"], &[], &[]),
        ),
        definition(
            "/checkouts/b",
            &["o/one", "o/two"],
            routing_of(&["o/two"], &[], &[]),
        ),
    ]);
    assert!(warnings.is_empty(), "{warnings:?}");
    // The same two claims pointed at one repo: overlap, again.
    let warnings = overlap_warnings(&[
        definition(
            "/checkouts/a",
            &["o/one", "o/two"],
            routing_of(&["o/one"], &[], &[]),
        ),
        definition(
            "/checkouts/b",
            &["o/one", "o/two"],
            routing_of(&["o/one"], &[], &[]),
        ),
    ]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

#[test]
fn an_untouched_dimension_is_an_overlap() {
    // A declared narrow against anything else on the same repo: the
    // un-narrowed definition reaches the narrow's events too.
    let warnings = overlap_warnings(&[
        definition(
            "/checkouts/a",
            &["masoudghanbarii/spiral"],
            routing_of(&[], &["bug"], &[]),
        ),
        definition(
            "/checkouts/b",
            &["masoudghanbarii/spiral"],
            IntakeRouting::default(),
        ),
    ]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

#[test]
fn the_warnings_are_sorted_and_deterministic() {
    let definitions = [
        definition("/c/zulu", &["o/one"], IntakeRouting::default()),
        definition("/c/alpha", &["o/one"], IntakeRouting::default()),
    ];
    let once = overlap_warnings(&definitions);
    let twice = overlap_warnings(&definitions);
    assert_eq!(once, twice, "the same load, the same warnings");
    // Three definitions of one repo: three pairs, a warning each.
    let trio = overlap_warnings(&[
        definitions[0].clone(),
        definitions[1].clone(),
        definition("/c/mid", &["o/one"], IntakeRouting::default()),
    ]);
    assert_eq!(trio.len(), 3, "{trio:?}");
    // Sorted: pairs come out in (definition id, repo) order.
    let sorted = trio.clone();
    let mut expected = sorted.clone();
    expected.sort();
    assert_eq!(sorted, expected);
}

#[test]
fn a_definition_with_no_targets_and_no_routing_is_no_overlap() {
    let warnings = overlap_warnings(&[
        definition("/checkouts/solo", &[], IntakeRouting::default()),
        definition(
            "/checkouts/wide",
            &["masoudghanbarii/spiral"],
            IntakeRouting::default(),
        ),
    ]);
    assert!(warnings.is_empty(), "{warnings:?}");
}
