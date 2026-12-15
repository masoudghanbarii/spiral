//! The repository slug's two entry paths judged together (issue #225):
//! the configuration side (a `factory.toml` `[[target]]` through
//! `Factory::parse` + `validate`) and the event-ingestion side (a
//! webhook payload's `repository.full_name` through
//! `intake::admit`). One slug set walks both paths; the acceptance and
//! rejection verdicts must match for every slug — a partial fix that
//! lets one side accept what the other refuses is the failure mode the
//! issue names.

use spiral_core::factory::{validate, Factory, Invariants};
use spiral_core::intake::{admit, Admit, IntakeState, SkipReason, WebhookEvent};

/// A valid factory body with `targets` appended, as TOML text —
/// the shape `factory_tests.rs` builds, kept in step with it.
fn factory_text(targets: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = [\"masoudghanbarii\"]\n\
         [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
         improve = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n\
         [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
         [models]\nchain = [\"m1\", \"m2\"]\n[release]\nquiet_minutes = 60\n\
         [watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n\
         [frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n{targets}"
    )
}

fn invariants() -> Invariants {
    Invariants::parse(
        "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\n\
         runs_per_hour = 10\nimprove_max_open = 5\n[frozen]\n\
         paths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n",
    )
    .unwrap_or_else(|e| panic!("the invariants parse: {e}"))
}

/// The configuration path's verdict: `Ok(())` for a target the factory
/// accepts, `Err(errors)` naming the slug otherwise. Only the target
/// `repo` varies; the rest of the body is the always-valid one.
fn config_path_verdict(repo: &str) -> Result<(), Vec<String>> {
    let target = format!(
        "[[target]]\nrepo = \"{repo}\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
    );
    let factory =
        Factory::parse(&factory_text(&target)).unwrap_or_else(|e| panic!("the body parses: {e}"));
    validate(&factory, &invariants())
}

/// The ingestion path's verdict for one payload's `repository.full_name`:
/// queued when the slug passes the gates, the `bad_repo_slug` skip when
/// the slug validation refuses it.
fn ingestion_path_verdict(full_name: &str) -> Admit {
    let factory =
        Factory::parse(&factory_text(&format!("[[target]]\nrepo = \"{full_name}\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n")))
            .unwrap_or_else(|e| panic!("the body parses: {e}"));
    let event = WebhookEvent {
        event: "issues".into(),
        delivery: format!("del-{full_name}"),
        signature: None,
        body: Some(serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": full_name},
            "issue": {"number": 40},
        })),
    };
    admit(&event, &IntakeState::default(), &factory, 0.0)
}

#[test]
fn the_dot_prefixed_special_repositories_pass_both_paths() {
    for repo in ["octo/.github", "octo/.profile", "masoudghanbarii/.github"] {
        assert!(
            config_path_verdict(repo).is_ok(),
            "{repo} is a valid factory target"
        );
        assert!(
            matches!(ingestion_path_verdict(repo), Admit::Queue(_)),
            "an event from {repo} is queued"
        );
    }
}

#[test]
fn the_invalid_slugs_are_refused_by_both_paths() {
    for repo in [
        "octo/..",
        "octo/...",
        "octo/sp/../octo/sp",
        "octo/o r",
        "octo/",
        "/octo",
        "-octo/spiral",
        "octo-",
        "octo/sp ace",
        "octo/sp/extra",
        "no-slash-at-all",
        "",
    ] {
        let config = config_path_verdict(repo);
        assert!(
            config
                .as_ref()
                .is_err_and(|errors| errors.iter().any(|e| e.contains("is not owner/name"))),
            "the configuration path refuses {repo:?}: {config:?}"
        );
        assert_eq!(
            ingestion_path_verdict(repo),
            Admit::Skip(SkipReason::BadRepoSlug),
            "the ingestion path refuses {repo:?}"
        );
    }
}

#[test]
fn the_plain_and_underscored_names_pass_both_paths() {
    for repo in [
        "octo/spiral",
        "octo/hello_world",
        "octo/some_repo.name-2",
        "Octocat/Hello-World",
    ] {
        assert!(
            config_path_verdict(repo).is_ok(),
            "{repo} is a valid factory target"
        );
        assert!(
            matches!(ingestion_path_verdict(repo), Admit::Queue(_)),
            "an event from {repo} is queued"
        );
    }
}

#[test]
fn the_length_limits_refuse_both_paths() {
    // The owner one over GitHub's 39.
    let long_owner = format!("{}/spiral", "o".repeat(40));
    assert!(config_path_verdict(&long_owner)
        .as_ref()
        .is_err_and(|errors| errors.iter().any(|e| e.contains("is not owner/name"))));
    assert_eq!(
        ingestion_path_verdict(&long_owner),
        Admit::Skip(SkipReason::BadRepoSlug)
    );
    // The repository name one over GitHub's 100.
    let long_repo = format!("octo/{}", "a".repeat(101));
    assert!(config_path_verdict(&long_repo)
        .as_ref()
        .is_err_and(|errors| errors.iter().any(|e| e.contains("is not owner/name"))));
    assert_eq!(
        ingestion_path_verdict(&long_repo),
        Admit::Skip(SkipReason::BadRepoSlug)
    );
    // At the limits the verdict is acceptance, both sides.
    let at_limit = format!("octo/{}.z", "a".repeat(98));
    assert!(config_path_verdict(&at_limit).is_ok());
    assert!(matches!(ingestion_path_verdict(&at_limit), Admit::Queue(_)));
}

#[test]
fn the_bad_repo_slug_skip_names_itself_as_the_span_reason() {
    assert_eq!(SkipReason::BadRepoSlug.as_str(), "bad_repo_slug");
}
