//! Unit tests of the runner-resolution vocabulary (issue #208): the
//! priority order, the logged fallback, the access check and the
//! memoizing selector.

use super::*;
use crate::factory::Factory;
use crate::factory::Invariants;
use crate::factory::SCHEMA_VERSION;

const GOOD_BUDGETS: &str = "retries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n";
const INVARIANTS_OK: &str = "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n";

/// The test factory body (the integration tests' shape), with the
/// targets block spliced in.
fn factory_text(targets: &str) -> String {
    format!(
        "schema = {SCHEMA_VERSION}\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\n{GOOD_BUDGETS}[models]\nchain = [\"m1\", \"m2\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n{targets}"
    )
}

fn factory(targets: &str) -> Factory {
    Factory::parse(&factory_text(targets)).expect("the fixture parses")
}

fn invariants_ok() -> Invariants {
    Invariants::parse(INVARIANTS_OK).expect("the invariants fixture parses")
}

fn validate(targets: &str) -> Result<(), Vec<String>> {
    crate::factory::validate(&factory(targets), &invariants_ok())
}

fn fleet(name: &str, members: &[&str]) -> std::collections::BTreeMap<String, RunnerFleet> {
    let mut map = std::collections::BTreeMap::new();
    map.insert(
        name.to_string(),
        RunnerFleet {
            max_concurrent: None,
            name: name.to_string(),
            members: members.iter().map(|m| m.to_string()).collect(),
            subscription: false,
        },
    );
    map
}

// The priority order (issue #208): the target's explicit selection
// first, then the workspace default, then the labeled fallback.
#[test]
fn priority_prefers_the_target_over_the_workspace_over_the_fallback() {
    let resolution = resolve_runner(Some("gpu"), Some("shared"), FALLBACK_FLEET);
    assert_eq!(resolution.runner, "gpu");
    assert_eq!(resolution.source, RunnerSource::Target);

    let resolution = resolve_runner(None, Some("shared"), FALLBACK_FLEET);
    assert_eq!(resolution.runner, "shared");
    assert_eq!(resolution.source, RunnerSource::Workspace);

    let resolution = resolve_runner(Some(""), Some("  "), FALLBACK_FLEET);
    assert_eq!(resolution.runner, FALLBACK_FLEET);
    assert_eq!(resolution.source, RunnerSource::Fallback);
}

// The labeled fallback is logged, never silently relabeled (issue
// #208): the resolution's log names it, and the source spells it for
// the spans' `runner_via`.
#[test]
fn the_fallback_lands_labeled_and_visible() {
    let resolution = resolve_runner(None, None, FALLBACK_FLEET);
    assert_eq!(resolution.runner, "default");
    assert_eq!(resolution.source.as_str(), "fallback");
    assert!(
        resolution.log.iter().any(|line| line.contains("fallback")),
        "the fallback resolution is logged: {:?}",
        resolution.log
    );
}

// The workspace's default (issue #208): the repo's own override first,
// the workspace-wide default second, `None` for neither — two
// workspaces with different configured agents sharing one automation
// each resolve their own runner.
#[test]
fn workspace_defaults_resolve_per_repo_or_flat() {
    let mut workspaces = std::collections::BTreeMap::new();
    workspaces.insert("acme/widgets".to_string(), "widgets-runner".to_string());
    workspaces.insert("acme/blank".to_string(), "   ".to_string());
    workspaces.insert("acme/self-named".to_string(), "acme/self-named".to_string());
    assert_eq!(
        workspace_default_for(&workspaces, "acme/widgets", "global").as_deref(),
        Some("widgets-runner")
    );
    // An override that spells nothing falls through to the
    // workspace's flat default (both spellings are the workspace's own
    // configuration); only when neither names one does the resolution
    // step past to the labeled fallback.
    assert_eq!(
        workspace_default_for(&workspaces, "acme/blank", "global").as_deref(),
        Some("global")
    );
    assert!(workspace_default_for(&workspaces, "acme/blank", "  ").is_none());
    assert_eq!(
        workspace_default_for(&workspaces, "acme/other", "global").as_deref(),
        Some("global")
    );
    assert!(workspace_default_for(&workspaces, "acme/other", "  ").is_none());
    // A repo names its own runner over the flat default, whatever the
    // workspace later renames its default to.
    assert_eq!(
        workspace_default_for(&workspaces, "acme/self-named", "other").as_deref(),
        Some("acme/self-named")
    );
}

// The access check (issue #208): a fleet that declares members admits
// only its members; a fleet without members (and an undeclared name)
// narrows nothing; a restricted fleet without any principal refuses
// deterministically.
#[test]
fn access_is_scoped_to_declared_members() {
    assert_eq!(authorize_fleet(&fleet("open", &[]), "open", None), Ok(()));
    assert_eq!(
        authorize_fleet(&fleet("secret", &["owner@example.com"]), "secret", None),
        Err(AccessError::NoPrincipal("secret".to_string()))
    );
    assert_eq!(
        authorize_fleet(
            &fleet("secret", &["owner@example.com"]),
            "secret",
            Some("  ")
        ),
        Err(AccessError::NoPrincipal("secret".to_string()))
    );
    assert_eq!(
        authorize_fleet(
            &fleet("secret", &["owner@example.com", "peer@example.com"]),
            "secret",
            Some("peer@example.com")
        ),
        Ok(())
    );
    assert_eq!(
        authorize_fleet(
            &fleet("secret", &["owner@example.com"]),
            "secret",
            Some("stranger@example.com")
        ),
        Err(AccessError::NotAMember {
            fleet: "secret".to_string(),
            principal: "stranger@example.com".to_string(),
        })
    );
    // An undeclared name never restricts — the pre-#208 automations'
    // fleets and the labeled fallback stay reachable.
    assert_eq!(
        authorize_fleet(&fleet("secret", &["owner@example.com"]), "other", None),
        Ok(())
    );
    // The stable codes: every unauthorized principal denies with the
    // same reason and signature, never a distinguishing fingerprint.
    assert_eq!(
        authorize_fleet(
            &fleet("secret", &["owner@example.com"]),
            "secret",
            Some("interloper@example.com")
        )
        .unwrap_err()
        .code(),
        "not_a_member"
    );
}

// The membership cache (issue #208): multiple automations sharing one
// fleet cost one underlying read per process, not one per dispatch.
#[test]
fn the_selector_memoizes_fleet_reads() {
    let factories = fleet("shared-fleet", &["member@example.com"]);
    let queried = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let trace = std::rc::Rc::clone(&queried);
    let mut selector = RunnerSelector::new(move |name: &str| {
        trace.borrow_mut().push(name.to_string());
        factories.get(name).cloned()
    });
    // Two automations on the same fleet: one underlying read.
    assert_eq!(
        selector.authorize("shared-fleet", Some("member@example.com")),
        Ok(())
    );
    assert_eq!(
        selector.authorize("shared-fleet", Some("member@example.com")),
        Ok(())
    );
    assert_eq!(selector.lookups, 1, "one read answers both automations");
    assert_eq!(*queried.borrow(), vec!["shared-fleet".to_string()]);

    // An undeclared name keeps its miss — memoized too.
    assert_eq!(selector.authorize("mystery", None), Ok(()));
    assert_eq!(selector.authorize("mystery", None), Ok(()));
    assert_eq!(selector.lookups, 2);

    // A refused dispatch resolves to nothing: the denial carries the
    // resolution it refused (the caller names the reason out of the
    // stable code), never a sibling member or another fleet.
    let refused = selector.resolve_and_authorize(
        Some("shared-fleet"),
        None,
        FALLBACK_FLEET,
        Some("stranger@example.com"),
    );
    match refused {
        Err((resolution, error)) => {
            assert_eq!(resolution.runner, "shared-fleet");
            assert_eq!(error.code(), "not_a_member");
        }
        Ok(resolution) => panic!("the unauthorized dispatch resolved: {resolution:?}"),
    }
}

// The factory selections (issue #208): targets with a `runner` or an
// `owner` ride in, the fleets as the declarations spell.
#[test]
fn the_selections_read_the_factory() {
    let selection = RunnerSelection::from_factory(&factory(
        "[[runner_fleets]]\nname = \"widgets-runner\"\nmembers = [\"owner@example.com\"]\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\nrunner = \"widgets-runner\"\nowner = \"owner@example.com\"\n",
    ));
    assert_eq!(
        selection.targets.get("acme/widgets").map(String::as_str),
        Some("widgets-runner")
    );
    assert_eq!(
        selection.owners.get("acme/widgets").map(String::as_str),
        Some("owner@example.com")
    );
    assert!(selection.fleets.contains_key("widgets-runner"));

    // Resolve: the target selection beats the workspace's default, and
    // the owner as the principal passes the declaration's membership.
    let fleets = selection.fleets.clone();
    let mut selector = RunnerSelector::new(move |name: &str| fleets.get(name).cloned());
    let mut workspaces = std::collections::BTreeMap::new();
    workspaces.insert("acme/widgets".to_string(), "other-fleet".to_string());
    let resolution = selection
        .resolve_and_authorize(&mut selector, &workspaces, "", "acme/widgets", None)
        .expect("authorized");
    assert_eq!(resolution.runner, "widgets-runner");
    assert_eq!(resolution.source, RunnerSource::Target);
}

// The fallback resolution through the selections (issue #208): a
// factory with no fleets and no selections resolves every repo to the
// labeled fallback and restricts nothing — the pre-#208 factories
// dispatch exactly as before, only now visibly.
#[test]
fn an_undeclared_factory_still_resolves_and_never_restricts() {
    let factory = factory(
        "[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n",
    );
    let selection = RunnerSelection::from_factory(&factory);
    assert!(selection.targets.is_empty());
    assert!(selection.owners.is_empty());
    assert!(selection.fleets.is_empty());
    let mut selector = RunnerSelector::new(move |_: &str| None);
    let resolution = selection
        .resolve_and_authorize(
            &mut selector,
            &std::collections::BTreeMap::new(),
            "",
            "acme/widgets",
            None,
        )
        .expect("the fallback never restricts");
    assert_eq!(resolution.runner, FALLBACK_FLEET);
    assert_eq!(resolution.source, RunnerSource::Fallback);
}

// The compile-time guarantee (issue #208): a target that names a
// restricted fleet without an owner fails `validate` — the dispatch's
// principal must exist at the dispatch, not be discovered missing mid
// run.
#[test]
fn a_restricted_selection_needs_its_target_owner() {
    let errors = validate(
        "[[runner_fleets]]\nname = \"secret\"\nmembers = [\"owner@example.com\"]\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\nrunner = \"secret\"\n",
    )
    .unwrap_err();
    assert!(
        errors.iter().any(
            |error| error.contains("restricted to members") && error.contains("names no owner")
        ),
        "the restricted owner-less selection is an error: {errors:?}"
    );
}

// The typo guarantee (issue #208): a selection that names no declared
// fleet fails `validate` — a fleet typo is a configuration error,
// never a silent reassignment at dispatch.
#[test]
fn an_undeclared_selection_is_a_configuration_error() {
    let errors = validate(
        "[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\nrunner = \"no-such-fleet\"\n",
    )
    .unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("is not a declared")),
        "the undeclared selection is an error: {errors:?}"
    );
}

// The round-trip (issue #208): the new sections survive the export —
// `parse(to_toml(f))` equals `f`.
#[test]
fn the_runner_sections_survive_the_round_trip() {
    let factory = factory(
        "[[runner_fleets]]\nname = \"gpu\"\nmembers = [\"owner@example.com\"]\n[[runner_fleets]]\nname = \"open\"\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\nrunner = \"gpu\"\nowner = \"owner@example.com\"\n",
    );
    assert!(crate::factory::validate(&factory, &invariants_ok()).is_ok());
    let exported = factory.to_toml().expect("exports");
    let parsed = Factory::parse(&exported).expect("the export parses back");
    assert_eq!(parsed, factory);
}

// Fleet hygiene (issue #208): an empty name, a repeated name, an
// opaque member id — each named, never silently accepted.
#[test]
fn fleet_declarations_hygiene() {
    let errors = validate(
        "[[runner_fleets]]\nname = \"dup\"\n[[runner_fleets]]\nname = \"dup\"\n[[runner_fleets]]\nname = \"   \"\n[[runner_fleets]]\nname = \"opaque\"\nmembers = [\"not-an-email\"]\n",
    )
    .unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("appears more than once")),
        "the repeated name is named: {errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.contains("name is empty")),
        "the empty name is named: {errors:?}"
    );
    assert!(
        errors.iter().any(
            |error| error.contains("not-an-email") && error.contains("is not an email address")
        ),
        "the opaque member id is named: {errors:?}"
    );
}

// The fleet's concurrent-run ceiling (issue #184): the declaration
// parses, the clean cap validates through, and a zero cap is refused
// — an honest configuration error, never a silent dead fleet.
#[test]
fn the_fleet_declaration_reads_its_cap_and_validates() {
    let parsed = factory(
        "[[runner_fleets]]\nname = \"capped\"\nmax_concurrent = 2\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n",
    );
    assert_eq!(parsed.runner_fleets[0].max_concurrent, Some(2));
    assert!(validate(
        "[[runner_fleets]]\nname = \"capped\"\nmax_concurrent = 2\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
    )
    .is_ok());

    // The field is additive: a declaration without it reads None and
    // validates exactly as before.
    let plain = factory(
        "[[runner_fleets]]\nname = \"plain\"\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n",
    );
    assert_eq!(plain.runner_fleets[0].max_concurrent, None);
    assert!(validate("[[runner_fleets]]\nname = \"plain\"\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n").is_ok());

    // Zero can never run: named, not swallowed.
    let refused = validate(
        "[[runner_fleets]]\nname = \"zero\"\nmax_concurrent = 0\n[[target]]\nrepo = \"acme/widgets\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n",
    )
    .expect_err("a zero cap refuses");
    assert!(
        refused
            .iter()
            .any(|e| e.contains("max_concurrent") && e.contains("can never run")),
        "the zero cap is named: {refused:?}"
    );
}
