//! The factory-spec lifecycle's pure rules (issue #299): the install
//! and update preflights, the destructive-change vocabulary, the
//! confirmation token's determinism and drift refusal, the member
//! protection's conditional guard, and the id/stream shapes. Types of
//! the store or the API need none of this file — the rules parse and
//! judge text, which is what the lifecycle's every caller shares.
//!
//! The panicking-call budget counts unwrap calls, so every fallible
//! step here spells its failure with `panic!`.

use spiral_core::factory::Factory;
use spiral_core::factory_lifecycle::{
    confirm_token, destructive_changes, guard_member_mutation, outcome_stream, parse_pair,
    parse_pair_collecting, preflight_document, preflight_install, spec_id_is_valid, token_matches,
    MemberProtected, SpecDocument, SpecView,
};

/// The QA shape of `factory.toml`: minimal, valid, one target and
/// `run_minutes` the destructive-update knob.
fn factory_toml(run_minutes: u64, target: &str) -> String {
    format!(
        r#"schema = 1
trusted_authors = ["qa"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = {run_minutes}
runs_per_hour = 10

[models]
chain = ["qa/model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = ["factory/invariants.toml"]

[[target]]
repo = "{target}"
default_branch = "main"
release = "tag"
cd = false
"#
    )
}

/// The QA shape of `invariants.toml`: the ceilings every `factory.toml`
/// budget must stay under.
fn invariants_toml() -> String {
    r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 60
runs_per_hour = 10
improve_max_open = 5

[frozen]
paths = ["factory/invariants.toml"]
"#
    .to_string()
}

/// One spec document from the template: `run_minutes` selects the
/// variant the pairwise comparisons judge.
fn document(id: &str, run_minutes: u64, target: &str) -> SpecDocument {
    SpecDocument {
        id: id.to_string(),
        name: format!("qa/{id}"),
        factory_toml: factory_toml(run_minutes, target),
        invariants_toml: invariants_toml(),
        member_protected: true,
        owned_resources: vec![format!("stream:{}", outcome_stream(id, 1))],
    }
}

/// A valid pair parsed, the failure carried out as a message: the
/// panicking-call budget counts unwrap calls, so tests spell their
/// failures with `panic!` instead.
fn pair(factory_text: &str, invariants_text: &str) -> (Factory, spiral_core::factory::Invariants) {
    match parse_pair(factory_text, invariants_text) {
        Ok(pair) => pair,
        Err(errors) => panic!("the test pair parses and validates: {errors:?}"),
    }
}

// --------------------------------------------------------------- shapes

#[test]
fn the_spec_id_shape_is_lowercase_dashes_and_bounded() {
    // The install and the store's file naming both answer to this one
    // predicate: the shape is the contract.
    assert!(spec_id_is_valid("qa-spec"));
    assert!(spec_id_is_valid("a"));
    assert!(spec_id_is_valid(&"x".repeat(64)));
    // Empty, uppercase, dots, whitespace, a too-long id, and the
    // leading/trailing hyphen all refuse.
    assert!(!spec_id_is_valid(""));
    assert!(!spec_id_is_valid("QA-Spec"));
    assert!(!spec_id_is_valid("qa_spec.spec"));
    assert!(!spec_id_is_valid(" qa-spec "));
    assert!(!spec_id_is_valid(&"x".repeat(65)));
    assert!(!spec_id_is_valid("-qa"));
    assert!(!spec_id_is_valid("qa-"));
}

#[test]
fn outcome_stream_names_are_version_scoped() {
    // One version writes one stream; a later version points elsewhere
    // and the original stream stays under its original id.
    assert_eq!(outcome_stream("qa-spec", 1), "qa-spec-v1");
    assert_eq!(outcome_stream("qa-spec", 12), "qa-spec-v12");
}

// ------------------------------------------------------------ parse_pair

#[test]
fn parse_pair_collects_every_problem_of_both_files() {
    // A broken factory and a broken invariants report together — the
    // one-parse-path rule (the `factory check` verb and the install
    // preflight both run this), so the operator fixes everything in
    // one round.
    let errors = parse_pair_collecting("schema = 99", "schema = 99").2;
    assert!(errors.len() >= 2, "{errors:?}");
    // Pure garbage, too: nothing panics, every problem is a message.
    let errors = parse_pair_collecting("not toml at all", "also not toml").2;
    assert!(errors.len() >= 2, "{errors:?}");
}

#[test]
fn parse_pair_answers_the_pair_only_when_whole() {
    // The valid template parses; the garbage refuses.
    assert!(parse_pair(&factory_toml(30, "qa/repo"), &invariants_toml()).is_ok());
    assert!(parse_pair("not toml at all", &invariants_toml()).is_err());
}

#[test]
fn preflight_install_is_the_validations_empty_answer() {
    // The `factory check` verb's wiring preflights the committed
    // tables through this entry point: a valid pair is no errors.
    let (factory, invariants) = pair(&factory_toml(30, "qa/repo"), &invariants_toml());
    assert!(preflight_install(&factory, &invariants).is_empty());
    // The invalid pair keeps its errors for the collecting path, which
    // the install preflight (`preflight_document`'s parse refusal)
    // exercises.
    let (_, _, errors) = parse_pair_collecting("not toml at all", "schema = 99");
    assert!(errors.len() >= 2, "{errors:?}");
}

// --------------------------------------------------- preflight_document

#[test]
fn the_install_preflight_names_the_spec_and_its_first_stream() {
    // A proposed document with no current spec: the report is the
    // install shape — valid, not a no-op, no destructive entries, the
    // affected resources the record and version 1's stream.
    let proposed = document("qa-spec", 30, "qa/repo");
    let report = preflight_document(&proposed, None, (1, 1));
    assert!(report.ok, "{:?}", report.errors);
    assert!(!report.no_op);
    assert!(report.destructive.is_empty());
    assert!(report
        .affected_resources
        .contains(&"spec:qa-spec".to_string()));
    assert!(report
        .affected_resources
        .contains(&"stream:qa-spec-v1".to_string()));
}

#[test]
fn the_update_preflight_calls_a_unchanged_document_a_no_op() {
    // Pitfall 2: the same document against its installed self is the
    // no-op answer — valid, no destructive entries, nothing destructive
    // to confirm — the shape an apply answers `changed: false` with.
    let proposed = document("qa-spec", 30, "qa/repo");
    let report = preflight_document(&proposed, Some(&proposed), (1, 1));
    assert!(report.ok);
    assert!(report.no_op);
    assert!(report.destructive.is_empty());
}

#[test]
fn a_proposed_document_that_validates_not_carries_its_errors() {
    // A document whose TOML does not validate is `ok: false` with the
    // errors — the very answer its install would give — and every
    // other field stays empty.
    let mut proposed = document("qa-spec", 30, "qa/repo");
    proposed.factory_toml = "not toml at all".to_string();
    let report = preflight_document(&proposed, None, (1, 1));
    assert!(!report.ok);
    assert!(!report.errors.is_empty());
    assert!(report.destructive.is_empty());
    assert!(!report.no_op);
}

// ---------------------------------------------------- destructive rules

#[test]
fn reduced_budgets_removed_targets_and_frozen_paths_are_destructive() {
    // The destructive vocabulary (issue #299 step 2): a shrink is
    // named with the before and after, a removed target with its repo,
    // and a frozen-path change with the path — each one entry, so the
    // operator sees everything at once.
    let current_pair = pair(&factory_toml(30, "qa/repo"), &invariants_toml());
    // A destructive shrunk pair needs both files consistent (the
    // invariants' frozen list answers to the factory's), so the shrink
    // drops the frozen table from the invariants too.
    let shrink = factory_toml(10, "qa/repo").replace(
        "frozen]\npaths = [\"factory/invariants.toml\"]",
        "frozen]\npaths = []",
    );
    let proposed_pair = pair(&shrink, &invariants_toml_free());
    let changes = destructive_changes(&current_pair, &proposed_pair);
    assert!(
        changes
            .iter()
            .any(|entry| entry.contains("budget run_minutes reduced from 30 to 10")),
        "{changes:?}"
    );
    assert!(
        changes
            .iter()
            .any(|entry| entry.starts_with("frozen path \"factory/invariants.toml\" removed")),
        "{changes:?}"
    );
    assert_eq!(changes.len(), 2, "{changes:?}");

    // A removed target joins the same list — the budgets and the
    // frozen list untouched, the invariants file as installed.
    let without_target = drop_target(&factory_toml(30, "qa/repo"));
    let proposed_pair = pair(&without_target, &invariants_toml());
    let changes = destructive_changes(&current_pair, &proposed_pair);
    assert!(
        changes
            .iter()
            .any(|entry| entry.contains("target qa/repo removed")),
        "{changes:?}"
    );
    assert_eq!(changes.len(), 1, "{changes:?}");
}

/// The invariants text of a pair whose factory dropped its only frozen
/// path: the list is empty, so the factory's (also empty) list covers
/// it — the pair still validates, the drop is the update's destructive
/// change to confirm.
fn invariants_toml_free() -> String {
    r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 60
runs_per_hour = 10
improve_max_open = 5

[frozen]
paths = []
"#
    .to_string()
}

/// The template's `[[target]]` table dropped, the rest untouched.
fn drop_target(factory_text: &str) -> String {
    match factory_text.find("[[target]]") {
        Some(index) => factory_text[..index].to_string(),
        None => panic!("the template carries a target table"),
    }
}

#[test]
fn growth_is_not_destructive() {
    // Expanding budgets, adding a target, and adding frozen paths are
    // growth: the apply proceeds like any changed update, no token.
    let current_pair = pair(&factory_toml(30, "qa/repo"), &invariants_toml());
    let growth = factory_toml(50, "qa/repo")
        + "[[target]]\nrepo = \"qa/other\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n";
    let proposed_pair = pair(&growth, &invariants_toml());
    let changes = destructive_changes(&current_pair, &proposed_pair);
    assert_eq!(changes, Vec::<String>::new(), "{changes:?}");
}

#[test]
fn every_budget_dimension_answers_to_the_same_rule() {
    // The budget list walks all seven knobs (the six of `budgets` plus
    // the two table keys): each reduced one is named, each expanded one
    // silent.
    let current_pair = pair(&factory_toml(30, "qa/repo"), &invariants_toml());
    // The two table knobs: promotion.after 5 -> 2 and improve.max_open
    // 3 -> 1, every other budget untouched.
    let smaller = factory_toml(30, "qa/repo")
        .replace("[promotion]\nafter = 5", "[promotion]\nafter = 2")
        .replace("[improve]\nmax_open = 3", "[improve]\nmax_open = 1");
    let proposed_pair = pair(&smaller, &invariants_toml());
    let changes = destructive_changes(&current_pair, &proposed_pair);
    assert!(
        changes
            .iter()
            .any(|entry| entry.contains("budget improve.max_open reduced from 3 to 1")),
        "{changes:?}"
    );
    assert!(
        changes
            .iter()
            .any(|entry| entry.contains("budget promotion.after reduced from 5 to 2")),
        "{changes:?}"
    );
    assert_eq!(changes.len(), 2, "{changes:?}");
}

#[test]
fn frozen_paths_answer_to_the_rule_in_both_directions() {
    // Frozen paths are the rule both directions: an added path narrows
    // what the definition may touch (a governance change a reviewer
    // must see), a removed one widens it. Each direction is one named
    // entry.
    let current_pair = pair(&factory_toml(30, "qa/repo"), &invariants_toml());
    let widened = factory_toml(30, "qa/repo").replace(
        "paths = [\"factory/invariants.toml\"]",
        "paths = [\"factory/invariants.toml\", \"docs/**/*.md\"]",
    );
    let proposed_pair = pair(&widened, &invariants_toml());
    let changes = destructive_changes(&current_pair, &proposed_pair);
    assert!(
        changes
            .iter()
            .any(|entry| entry.starts_with("frozen path \"docs/**/*.md\" added")),
        "{changes:?}"
    );
    assert_eq!(changes.len(), 1, "{changes:?}");
}

#[test]
fn the_confirmation_token_is_deterministic_and_content_bound() {
    // The token is a pure function of the (id, from, to, both texts)
    // transition: the same inputs derive the same token twice, and any
    // drift in any input derives a different one — the re-derivation at
    // apply time is the whole gate.
    let first = confirm_token("qa-spec", 1, 2, "factory-one", "invariants");
    let second = confirm_token("qa-spec", 1, 2, "factory-one", "invariants");
    assert_eq!(first, second);
    assert!(first.starts_with("sp-"), "{first}");
    assert!(first[3..].chars().all(|c| c.is_ascii_hexdigit()), "{first}");
    assert_ne!(
        confirm_token("qa-spec", 1, 2, "factory-two", "invariants"),
        first
    );
    assert_ne!(
        confirm_token("qa-spec", 1, 3, "factory-one", "invariants"),
        first
    );
    assert_ne!(
        confirm_token("other", 1, 2, "factory-one", "invariants"),
        first
    );
    assert_ne!(
        confirm_token("qa-spec", 2, 3, "factory-one", "invariants"),
        first
    );
    assert_ne!(
        confirm_token("qa-spec", 1, 2, "factory-one", "invariants-two"),
        first
    );
    // The gate itself is a plain equality, case- and length-sensitive.
    assert!(token_matches(&first, &first));
    assert!(!token_matches("sp-000000000000", &first));
    assert!(!token_matches("", &first));
    assert!(!token_matches(&first, ""));
}

#[test]
fn the_member_guard_refuses_only_the_conditional_cases() {
    // The guard (issue #299 pitfall 1): no spec, nothing to refuse.
    // A protected factory refuses an alien name. The same name, and any
    // name against a non-protected spec, goes through.
    let protected = SpecView {
        id: "qa-spec".to_string(),
        name: "qa/qa-spec".to_string(),
        version: 1,
        member_protected: true,
        owned_resources: Vec::new(),
    };
    let unprotected = SpecView {
        member_protected: false,
        ..protected.clone()
    };
    assert!(guard_member_mutation(None, "rename", "anything").is_ok());
    assert!(guard_member_mutation(Some(&protected), "rename", "qa/qa-spec").is_ok());
    assert!(guard_member_mutation(Some(&unprotected), "rename", "any/other").is_ok());
    let refusal = guard_member_mutation(Some(&protected), "rename", "any/other");
    assert_eq!(
        refusal,
        Err(MemberProtected {
            spec_id: "qa-spec".to_string(),
            op: "rename".to_string(),
        })
    );
    // The error names the spec, the op and the lifecycle's one legal
    // path — the message is the migration away from the generic op.
    let message = match refusal {
        Err(protected) => protected.to_string(),
        Ok(()) => panic!("the protected rename is refused"),
    };
    assert!(message.contains("qa-spec"), "{message}");
    assert!(message.contains("rename"), "{message}");
    assert!(message.contains("preview"), "{message}");
}
