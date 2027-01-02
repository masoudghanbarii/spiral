//! Per-profile secret scoping in the factory definition and span format
//! (issue #470). Pure tests — no store, no daemon, no process spawns.

trait TestMust {
    type Out;
    fn tmust(self) -> Self::Out;
}

impl<T, E: std::fmt::Debug> TestMust for Result<T, E> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Ok(value) => value,
            Err(err) => panic!("expected Ok, got Err: {err:?}"),
        }
    }
}

impl<T> TestMust for Option<T> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Some(value) => value,
            None => panic!("expected Some, got None"),
        }
    }
}

use spiral_core::factory::{agent_block_errors, validate, Factory, Invariants};
use spiral_core::secret_scope::{
    self, is_valid_secret_identifier, parse_with_known_secrets, secret_env_var, SECRET_ENV_PREFIX,
};
use spiral_core::span::{to_line, ItemRef, Span, Stage};
use std::collections::BTreeSet;

fn base_toml() -> &'static str {
    include_str!("../../../../factory/factory.toml")
}

fn invariants() -> Invariants {
    Invariants::parse(include_str!("../../../../factory/invariants.toml")).tmust()
}

fn parse_ok(extra: &str) -> Factory {
    Factory::parse(&format!("{}\n{extra}\n", base_toml())).tmust()
}

fn known_five() -> BTreeSet<String> {
    ["alpha", "bravo", "charlie", "delta", "echo"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

#[test]
fn default_profile_policy_is_none_and_overridable() {
    // Omitted `secrets` on the default profile: documented `none` policy,
    // never silently all five known secrets.
    let omitted = parse_ok("");
    assert_eq!(omitted.agent.secrets, None);
    assert_eq!(omitted.secret_scope("octo/docs"), Vec::<String>::new());
    let report = secret_scope::report(&omitted, &known_five());
    assert_eq!(report.default_policy, "none");
    let default = &report.profiles[0];
    assert_eq!(default.profile, "default");
    assert!(!default.explicit);
    assert!(default.scoped_in.is_empty());
    assert_eq!(default.excluded, report.known_secrets);

    // Explicit `secrets` on the default profile overrides the default.
    let explicit = parse_ok("[agent]\nsecrets = [\"bravo\", \"alpha\"]");
    assert_eq!(explicit.secret_scope("octo/docs"), vec!["alpha", "bravo"]);
    let report = secret_scope::report(&explicit, &known_five());
    let default = &report.profiles[0];
    assert!(default.explicit);
    assert_eq!(default.scoped_in, vec!["alpha", "bravo"]);
    assert_eq!(default.excluded, vec!["charlie", "delta", "echo"]);
    assert!(default.scoped_down);

    // A target's explicit `secrets` overrides an omitted default profile
    // (no silent lock without override), and a target omitting `secrets`
    // inherits an explicit default list per `AgentSettings::resolve`.
    let mixed = parse_ok(
        "[[target]]\nrepo = \"octo/one\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = { secrets = [\"delta\"] }\n\
         [[target]]\nrepo = \"octo/two\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false",
    );
    assert_eq!(mixed.agent.secrets, None);
    assert_eq!(mixed.secret_scope("octo/one"), vec!["delta"]);
    assert!(mixed.secret_scope("octo/two").is_empty());

    let inherited = parse_ok(
        "[agent]\nsecrets = [\"alpha\"]\n\
         [[target]]\nrepo = \"octo/one\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = { secrets = [\"bravo\"] }\n\
         [[target]]\nrepo = \"octo/two\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false",
    );
    assert_eq!(inherited.secret_scope("octo/one"), vec!["bravo"]);
    assert_eq!(inherited.secret_scope("octo/two"), vec!["alpha"]);
}

#[test]
fn import_and_export_preserve_secret_identifiers_without_material() {
    let text = format!(
        "{}\n[agent]\nsecrets = [\"ci.token\", \"deploy.key\"]\npassword = \"hunter2\"\n",
        base_toml()
    );
    let imported = spiral_core::definition::import(&text).tmust();
    assert_eq!(
        imported.factory.agent.secrets,
        Some(vec!["ci.token".to_string(), "deploy.key".to_string()])
    );
    assert!(imported.hints.iter().any(|h| h.contains("`password`")));
    let exported = imported.factory.to_toml().tmust();
    assert!(exported.contains("secrets = [\"ci.token\", \"deploy.key\"]"));
    assert!(!exported.contains("hunter2"));
    let reparsed = Factory::parse(&exported).tmust();
    assert_eq!(reparsed.agent.secrets, imported.factory.agent.secrets);
}

#[test]
fn syntax_validation_rejects_bad_secret_lists_and_known_store_rejects_unknown() {
    for bad in [
        "secrets = [\"\"]",
        "secrets = [\"../escape\"]",
        "secrets = [\"a/b\"]",
        "secrets = [\" padded \"]",
        "secrets = [\"dup\", \"dup\"]",
        "secrets = [\"ci.token\", \"ci_token\"]",
    ] {
        let agent = parse_ok(&format!("[agent]\n{bad}")).agent;
        let errors = agent_block_errors("agent", &agent);
        assert!(!errors.is_empty(), "expected error for {bad}");
        let factory = parse_ok(&format!("[agent]\n{bad}"));
        let errs = validate(&factory, &invariants()).expect_err("validate rejects");
        assert!(!errs.is_empty(), "validate surfaces errors for {bad}");
    }

    assert!(!is_valid_secret_identifier(".."));
    assert!(is_valid_secret_identifier("ci.token"));
    assert_eq!(secret_env_var("ci.token"), "SPIRAL_SECRET_CI_TOKEN");
    assert_eq!(SECRET_ENV_PREFIX, "SPIRAL_SECRET_");

    let known: BTreeSet<String> = ["alpha", "bravo"].into_iter().map(str::to_string).collect();
    let ok = parse_with_known_secrets(
        &format!("{}\n[agent]\nsecrets = [\"alpha\"]\n", base_toml()),
        &known,
    )
    .tmust();
    assert_eq!(ok.secret_scope("octo/docs"), vec!["alpha"]);

    let err = parse_with_known_secrets(
        &format!("{}\n[agent]\nsecrets = [\"nope\"]\n", base_toml()),
        &known,
    )
    .expect_err("unknown identifier rejected at parse time");
    assert!(err.contains("unknown secret identifier \"nope\""), "{err}");
}

#[test]
fn report_reflects_exact_two_of_five_scope_and_scoped_down_indicator() {
    let factory = parse_ok(
        "[[target]]\nrepo = \"octo/docs\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = { secrets = [\"alpha\", \"bravo\"] }\n",
    );
    let report = secret_scope::report(&factory, &known_five());
    let target = report
        .profiles
        .iter()
        .find(|p| p.profile == "octo/docs")
        .tmust();
    assert_eq!(target.scoped_in, vec!["alpha", "bravo"]);
    assert_eq!(target.secrets, vec!["alpha", "bravo"]);
    assert_eq!(target.excluded, vec!["charlie", "delta", "echo"]);
    assert!(target.scoped_down && target.restricted);
    assert_eq!(target.indicator.as_deref(), Some("scoped_down"));
    assert_eq!(target.badge.as_deref(), Some("SCOPED DOWN"));

    // Explicitly listing every known secret is not narrower than known.
    let all = parse_ok(&format!(
        "[agent]\nsecrets = {:?}",
        known_five().into_iter().collect::<Vec<_>>()
    ));
    let all_report = secret_scope::report(&all, &known_five());
    assert!(!all_report.profiles[0].scoped_down);
    assert!(all_report.profiles[0].excluded.is_empty());
}

#[test]
fn span_secret_scope_round_trips_identifiers_only() {
    let item: ItemRef = "octo/docs#7".parse().tmust();
    let ids = vec!["alpha".to_string(), "bravo".to_string()];
    let mut span = Span::new(
        "0123456789abcdef".to_string(),
        "2027-01-02T00:00:00Z".to_string(),
        Some(item),
        Some(7),
        Stage::Build,
        "run_started",
        "daemon",
        "abcdef012345",
        serde_json::Map::new(),
    );
    span.set_secret_scope(&ids);
    assert_eq!(span.secret_scope(), Some(ids.clone()));
    let line = to_line(&span);
    let value: serde_json::Value = serde_json::from_str(&line).tmust();
    assert_eq!(value["secret_scope"], serde_json::json!(["alpha", "bravo"]));
    assert_eq!(
        value["attrs"]["secret_scope"],
        serde_json::json!(["alpha", "bravo"])
    );
    assert!(!line.contains("secret-value"));
    let reparsed = spiral_core::span::parse_line(&line).tmust();
    assert_eq!(reparsed, span);
    assert_eq!(reparsed.secret_scope(), Some(ids));
}
