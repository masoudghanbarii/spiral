//! spiral_core::factory - parse, validate and the factory version
//! (issue #15, ADR-0001 D9–D11). Pure tests over inline TOML; the
//! committed `factory/` files are read from the repo root (reading files
//! in tests is fine - the D2 purity gate covers `src/` only).

use spiral_core::capabilities::EffortLevel;
use spiral_core::factory::{
    factory_version, validate, warnings, Factory, Invariants, LoopGuardConfig, Mode, Models,
    SwitchManifest, SCHEMA_VERSION,
};
use std::fs;
use std::path::PathBuf;

/// The checkout root: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn committed_factory() -> Factory {
    let text = fs::read_to_string(repo_root().join("factory/factory.toml"))
        .expect("factory/factory.toml exists on the default branch");
    Factory::parse(&text).expect("the committed factory.toml parses")
}

fn committed_invariants() -> Invariants {
    let text = fs::read_to_string(repo_root().join("factory/invariants.toml"))
        .expect("factory/invariants.toml exists on the default branch");
    Invariants::parse(&text).expect("the committed invariants.toml parses")
}

#[test]
fn the_committed_factory_files_parse_and_validate() {
    let factory = committed_factory();
    let invariants = committed_invariants();
    // The schema range (issue #199): the reader accepts every stamp the
    // fleet's binaries may still hold - 1..=SCHEMA_VERSION - and the
    // committed definition is NOT required to carry the newest stamp the
    // moment the code ships it. Only the `[switch]` table demands the
    // newest (schema 2); a workspace that adds it must bump its own
    // stamp, and the switch-manifest tests prove exactly that.
    assert!((1..=SCHEMA_VERSION).contains(&factory.schema));
    assert!((1..=SCHEMA_VERSION).contains(&invariants.schema));
    assert!(
        validate(&factory, &invariants).is_ok(),
        "the committed pair validates"
    );

    // Spot checks against the committed values (ADR-0001 D10 modes).
    assert_eq!(factory.modes.verify, Mode::On);
    assert_eq!(factory.modes.release, Mode::Shadow);
    assert_eq!(factory.modes.intake, Mode::Off);
    assert_eq!(factory.modes.improve, Mode::Shadow);
    assert_eq!(factory.modes.rollback, Mode::Shadow);
    assert!(
        factory.target("masoudghanbarii/spiral").is_some(),
        "the committed target is found"
    );
    assert!(factory.target("someone/else").is_none());
}

// ---------------------------------------------------------------------------
// the feature-flag gate (issue #238)
// ---------------------------------------------------------------------------

#[test]
fn the_committed_flags_policy_is_the_issue_238_gate() {
    let flags = committed_factory()
        .flags
        .expect("the committed factory declares the [flags] gate");
    assert_eq!(flags.user_paths, vec!["rust/**", "factory/**"]);
    assert_eq!(flags.exempt_paths, vec!["docs/**", "rust/**/*.md"]);
    assert_eq!(flags.naming.as_deref(), Some("spiral.*"));
    assert!(flags.enabled.is_empty(), "the flip is deliberate: none yet");
    assert!(flags.require);
    assert!(flags.auto_flip.is_none(), "flips are never automatic");
}

#[test]
fn the_flags_table_parses_and_rejects_unknown_keys() {
    use spiral_core::flags::FlagPolicy;
    let parsed: FlagPolicy = toml::from_str(
        "user_paths = [\"rust/**\"]\nnaming = \"spiral.*\"\nenabled = []\nrequire = true\n",
    )
    .expect("the [flags] table parses");
    assert_eq!(parsed.user_paths, vec!["rust/**".to_string()]);
    assert!(parsed.require);
    // An entry of the table the policy does not know is a typo: the
    // schema refuses it (the same denial the top level carries).
    let parsed: Result<FlagPolicy, _> = toml::from_str("user_paths = []\nsurprise = true\n");
    assert!(parsed.is_err(), "an unknown [flags] key is rejected");
}

#[test]
fn a_flags_table_on_the_factory_round_trips_through_the_schema() {
    // The canonical minimal factory plus the gate's table.
    let text = format!(
        "{}\n# issue #238\n\n[flags]\nuser_paths = [\"rust/**\"]\n\
         exempt_paths = [\"docs/**\"]\nnaming = \"spiral.*\"\n\
         enabled = []\nrequire = true\n\n[flags.auto_flip]\n\
         after_release_minutes = 480\n",
        owned_factory(None)
    );
    let factory = Factory::parse(&text).expect("the factory parses");
    let flags = factory
        .flags
        .as_ref()
        .expect("the [flags] table lands on the factory");
    assert_eq!(flags.user_paths, vec!["rust/**".to_string()]);
    assert_eq!(
        flags.auto_flip.map(|rule| rule.after_release_minutes),
        Some(480)
    );
    // The export keeps the table: a factory round trip is lossless.
    let export = toml::to_string(&factory).expect("the factory exports");
    assert!(export.contains("[flags]"), "the table survives the export");
    assert!(
        export.contains("user_paths = [\"rust/**\"]"),
        "the policy survives the export"
    );
}

#[test]
fn the_flags_hygiene_errors_read_the_operators_way() {
    use spiral_core::flags::FlagPolicy;
    let factory = committed_factory();
    let invariants = committed_invariants();
    // require without user paths: a gate that can never name a
    // user-facing change is a misconfiguration.
    let mut bad = factory.clone();
    bad.flags = Some(FlagPolicy {
        user_paths: Vec::new(),
        ..bad.flags.clone().unwrap_or_default()
    });
    let errors = validate(&bad, &invariants).err();
    let errors = errors.as_deref().unwrap_or(&[]);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("flags.require is true while flags.user_paths is empty")),
        "the require-without-paths error is named: {errors:?}"
    );
    // `enabled` entries must satisfy the table's own naming convention.
    let mut bad = factory.clone();
    bad.flags = Some(FlagPolicy {
        enabled: vec!["ship_fast_lol".to_string()],
        ..bad.flags.clone().unwrap_or_default()
    });
    let errors = validate(&bad, &invariants).err();
    let errors = errors.as_deref().unwrap_or(&[]);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("does not satisfy")),
        "the naming error is named: {errors:?}"
    );
    // And the same name may not repeat.
    let mut bad = factory.clone();
    bad.flags = Some(FlagPolicy {
        enabled: vec!["spiral.a".to_string(), "spiral.a".to_string()],
        ..bad.flags.clone().unwrap_or_default()
    });
    let errors = validate(&bad, &invariants).err();
    let errors = errors.as_deref().unwrap_or(&[]);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("repeats the flag")),
        "the repeat error is named: {errors:?}"
    );
}

#[test]
fn an_unknown_key_in_either_file_is_rejected() {
    // A key the struct does not know, at top level and in a table.
    assert!(
        Factory::parse("schema = 1\ntrusted_authors = [\"a\"]\nsurprise = true\n").is_err(),
        "an unknown top-level key is rejected"
    );
    assert!(
        Factory::parse(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nsurprise = 1\n"
        )
        .is_err(),
        "an unknown key inside a table is rejected"
    );
    assert!(
        Invariants::parse("schema = 1\n[ceilings]\nsurprise = 1\n").is_err(),
        "an unknown key in invariants.toml is rejected"
    );

    // And a missing one, too - serde knows exactly what the file needs.
    assert!(
        Factory::parse("schema = 1\n").is_err(),
        "a missing table is rejected"
    );
    // `[[target]]` is optional at parse time (validate judges the rest).
    let no_target = factory_text("[\"a\"]", GOOD_BUDGETS, "");
    assert!(
        Factory::parse(&no_target).is_ok(),
        "a factory without targets parses: {:?}",
        Factory::parse(&no_target)
    );
}

#[test]
fn an_invalid_mode_string_is_rejected() {
    let err = Factory::parse(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"sideways\"\nrelease = \"shadow\"\nrollback = \"off\"\nimprove = \"on\"\nintake = \"off\"\n",
    )
    .expect_err("only off/shadow/on are modes");
    assert!(
        err.contains("sideways") || err.contains("unknown variant"),
        "the error names the bad mode: {err}"
    );
    // Every valid spelling passes.
    for mode in ["off", "shadow", "on"] {
        let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
            .replace("verify = \"on\"", &format!("verify = \"{mode}\""));
        let factory = Factory::parse(&text).expect("a valid mode string parses");
        let parsed = match mode {
            "off" => Mode::Off,
            "shadow" => Mode::Shadow,
            _ => Mode::On,
        };
        assert_eq!(factory.modes.verify, parsed);
    }
}

/// A valid factory body with the given overrides, as TOML text.
fn factory_text(trusted_authors: &str, budgets: &str, targets: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = {trusted_authors}\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\n{budgets}[models]\nchain = [\"m1\", \"m2\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n{targets}"
    )
}

#[test]
fn the_optional_improve_keys_default_and_overrides_parse() {
    // The test factories omit the optional `[improve]` keys: each
    // defaults (issue #37) - min_count 3, window_items 30, every_hours 24.
    let factory =
        Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)).expect("parses");
    assert_eq!(factory.improve.min_count, 3);
    assert_eq!(factory.improve.window_items, 30);
    assert_eq!(factory.improve.every_hours, 24);
    // Explicit values parse through.
    let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace("[improve]\nmax_open = 3\ntrial_items = 10", "[improve]\nmax_open = 3\ntrial_items = 10\nmin_count = 2\nwindow_items = 15\nevery_hours = 6");
    let factory = Factory::parse(&text).expect("parses");
    assert_eq!(factory.improve.min_count, 2);
    assert_eq!(factory.improve.window_items, 15);
    assert_eq!(factory.improve.every_hours, 6);
}

// -------------------------------------------------- the owner (issue #126)

/// A valid factory body with one target that carries `owner = <owner>`
/// when given; absent means the target names no owner.
fn owned_factory(owner: Option<&str>) -> String {
    let mut targets = ONE_TARGET.to_string();
    if let Some(owner) = owner {
        targets = targets.replace("cd = false", &format!("cd = false\nowner = \"{owner}\""));
    }
    factory_text("[\"a\"]", GOOD_BUDGETS, &targets)
}

#[test]
fn the_target_owner_parses_and_drops_out_when_absent() {
    let factory = Factory::parse(&owned_factory(Some("who@example.com"))).expect("parses");
    assert_eq!(factory.target[0].owner.as_deref(), Some("who@example.com"));
    let factory = Factory::parse(&owned_factory(None)).expect("parses");
    assert_eq!(factory.target[0].owner, None, "no owner, no field");
}

#[test]
fn the_export_round_trips_the_whole_definition() {
    // Parse → to_toml → parse: equality, not byte equality - the
    // serialisation is canonical, the definition is identical (issue
    // #126). The owner serialises as the email the factory carries.
    let factory = Factory::parse(&owned_factory(Some("who@example.com"))).expect("parses");
    let text = factory.to_toml().expect("the definition serialises");
    assert!(
        text.contains("owner = \"who@example.com\""),
        "the export carries the owner: {text:?}"
    );
    let reparsed = Factory::parse(&text).expect("the export parses");
    assert_eq!(reparsed, factory);
}

#[test]
fn the_export_of_an_ownerless_target_carries_no_owner_line() {
    let factory = Factory::parse(&owned_factory(None)).expect("parses");
    let text = factory.to_toml().expect("the definition serialises");
    assert!(
        !text.contains("\nowner ="),
        "no owner line anywhere in the export: {text:?}"
    );
    let reparsed = Factory::parse(&text).expect("the export parses");
    assert_eq!(reparsed, factory, "the round-trip is lossless");
}

#[test]
fn the_owner_must_be_an_email_and_the_opaque_id_is_named() {
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");

    // A shapeless value is refused.
    let factory = Factory::parse(&owned_factory(Some("octo-spiral-owner"))).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("not an email");
    assert!(
        errors.iter().any(|e| e.contains("target[0].owner")
            && e.contains("is not an email address")
            && e.contains("use an email address")),
        "the refusal is named: {errors:?}"
    );

    // An all-digits value names the opaque-id pitfall specifically.
    let factory = Factory::parse(&owned_factory(Some("424242"))).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("not an email");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("internal account id, not an email address")
                && e.contains("opaque ids are not portable")),
        "the opaque id is named: {errors:?}"
    );

    // An ownerless target is never checked.
    let factory = Factory::parse(&owned_factory(None)).expect("parses");
    assert!(validate(&factory, &invariants).is_ok(), "absent is fine");

    // The email itself never fails the pure check.
    let factory = Factory::parse(&owned_factory(Some("who@example.com"))).expect("parses");
    assert!(validate(&factory, &invariants).is_ok(), "an email passes");
}

#[test]
fn the_optional_improve_table_rejects_an_unknown_key() {
    // And an unknown key in the table is still rejected.
    let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
        "[improve]\nmax_open = 3",
        "[improve]\nmax_open = 3\nsample = \"no\"\n",
    );
    assert!(
        Factory::parse(&text).is_err(),
        "an unknown [improve] key is rejected"
    );
}

// -------------------------------------------------- the loop guard (issue #139)

/// A valid factory body whose `[loop_guard]` table carries `guard` when
/// given; absent means the body defines no loop_guard table at all (the
/// parse-time default must then hold).
fn guarded_factory(guard: &str) -> String {
    factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace("[[target]]", &format!("{guard}\n[[target]]"))
}

#[test]
fn the_loop_guard_defaults_when_absent_and_names_itself_when_explicit() {
    // Absent: the conservative defaults (issue #139) - no identity
    // named, `Bot`-typed senders rejected, three enqueues per item
    // inside an hour.
    let factory = Factory::parse(&guarded_factory("")).expect("parses");
    assert_eq!(factory.loop_guard, LoopGuardConfig::default());
    assert_eq!(factory.loop_guard.agent_account_id, None);
    assert!(factory.loop_guard.bot_account_ids.is_empty());
    assert!(factory.loop_guard.reject_bots);
    assert_eq!(factory.loop_guard.max_runs_per_item, 3);
    assert_eq!(factory.loop_guard.count_window_seconds, 3600);

    // Explicit values parse through, both the identities and the knobs.
    let text = guarded_factory(
        "[loop_guard]\nagent_account_id = 4242\nbot_account_ids = [111, 222]\nreject_bots = false\nmax_runs_per_item = 5\ncount_window_seconds = 900\n",
    );
    let factory = Factory::parse(&text).expect("parses");
    assert_eq!(factory.loop_guard.agent_account_id, Some(4242));
    assert_eq!(factory.loop_guard.bot_account_ids, vec![111, 222]);
    assert!(!factory.loop_guard.reject_bots);
    assert_eq!(factory.loop_guard.max_runs_per_item, 5);
    assert_eq!(factory.loop_guard.count_window_seconds, 900);
}

#[test]
fn the_loop_guard_table_rejects_an_unknown_key() {
    // An unknown key inside the table is refused: the identities are
    // exactly the fields the guard judges (issue #139).
    let text = guarded_factory("").replace(
        "[[target]]",
        "[loop_guard]\nagent_login = \"someone\"\n\n[[target]]",
    );
    assert!(
        Factory::parse(&text).is_err(),
        "an unknown [loop_guard] key is rejected"
    );
}

// -------------------------------------------------- the diff guard (issue #243)

/// A factory body with `[diff_guard]` inserted before `[[_target]]`
/// absent means no diff-guard table at all.
fn size_guarded_factory(guard: &str) -> String {
    factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace("[[target]]", &format!("{guard}\n[[target]]"))
}

#[test]
fn the_diff_guard_defaults_when_absent_and_parses_when_explicit() {
    // Absent: the module defaults - 2000 lines, the lock/snapshot
    // exclusions, no per-target overrides; the runs keep the
    // pre-#243 posture without an edit.
    let factory = Factory::parse(&size_guarded_factory("")).expect("parses");
    assert_eq!(factory.diff_guard.max_diff_lines, None);
    assert_eq!(factory.diff_guard.exclude_paths, None);

    // Explicit values parse through: a custom ceiling and a custom
    // exclusion list.
    let text = size_guarded_factory(
        "[diff_guard]\nmax_diff_lines = 800\nexclude_paths = [\"Cargo.lock\", \"**/generated/**\"]\n",
    );
    let factory = Factory::parse(&text).expect("parses");
    assert_eq!(factory.diff_guard.max_diff_lines, Some(800));
    assert_eq!(
        factory.diff_guard.exclude_paths,
        Some(vec![
            "Cargo.lock".to_string(),
            "**/generated/**".to_string()
        ])
    );

    // An empty exclusion list is the kill switch for exclusions -
    // every line counts.
    let text = size_guarded_factory("[diff_guard]\nexclude_paths = []\n");
    let factory = Factory::parse(&text).expect("parses");
    assert_eq!(factory.diff_guard.exclude_paths, Some(Vec::new()));
}

#[test]
fn the_diff_guard_table_rejects_an_unknown_key() {
    let text = size_guarded_factory("").replace(
        "[[target]]",
        "[diff_guard]\nmax_characters = 99999\n\n[[target]]",
    );
    assert!(
        Factory::parse(&text).is_err(),
        "an unknown [diff_guard] key is rejected"
    );
}

#[test]
fn the_target_override_parses_and_rejects_an_unknown_key() {
    // The per-target `max_diff_lines` override parses in a
    // `[[target]]` table (issue #243 handoff 1).
    let text = size_guarded_factory("").replace(
        "default_branch = \"main\"",
        "default_branch = \"main\"\nmax_diff_lines = 500",
    );
    let factory = Factory::parse(&text).expect("parses");
    assert_eq!(factory.target[0].max_diff_lines, Some(500));

    // An unknown key in the target table is still refused.
    let text = size_guarded_factory("").replace(
        "default_branch = \"main\"",
        "default_branch = \"main\"\nmax_chunks = 5",
    );
    assert!(
        Factory::parse(&text).is_err(),
        "an unknown [[target]] key is rejected"
    );
}

#[test]
fn the_diff_guard_validates_the_glob_hygiene() {
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    // An empty glob in the exclusion list is refused.
    let text = size_guarded_factory("[diff_guard]\nexclude_paths = [\"Cargo.lock\", \"\"]\n");
    let err = validate(&Factory::parse(&text).expect("parses"), &invariants)
        .expect_err("an empty exclusion glob is refused");
    assert!(
        err.join("\n")
            .contains("diff_guard.exclude_paths holds an empty glob"),
        "the error names the list: {err:?}"
    );

    // A repeated glob is refused.
    let text =
        size_guarded_factory("[diff_guard]\nexclude_paths = [\"Cargo.lock\", \"Cargo.lock\"]\n");
    let err = validate(&Factory::parse(&text).expect("parses"), &invariants)
        .expect_err("a repeated exclusion glob is refused");
    assert!(
        err.join("\n").contains("repeats the glob"),
        "the error names the repetition: {err:?}"
    );

    // The absent table accepts - no hygiene to check.
    let factory = Factory::parse(&size_guarded_factory("")).expect("parses");
    validate(&factory, &invariants).expect("the absent table validates");
}

#[test]
fn the_loop_guard_exports_and_round_trips() {
    // The defaults stay out of the export: an id-less definition
    // serialises no identity line, and reparses equal.
    let factory = Factory::parse(&guarded_factory("")).expect("parses");
    let text = factory.to_toml().expect("the definition serialises");
    assert!(
        !text.contains("agent_account_id") && !text.contains("bot_account_ids"),
        "unconfigured identities serialise nowhere: {text:?}"
    );
    assert_eq!(
        Factory::parse(&text).expect("the export parses"),
        factory,
        "the round-trip is lossless"
    );
    // A configured identity round-trips through the export.
    let factory = Factory::parse(&guarded_factory(
        "[loop_guard]\nagent_account_id = 4242\nmax_runs_per_item = 7\n",
    ))
    .expect("parses");
    let text = factory.to_toml().expect("the definition serialises");
    assert!(
        text.contains("agent_account_id = 4242"),
        "the export carries the agent identity: {text:?}"
    );
    assert_eq!(
        Factory::parse(&text).expect("the export parses"),
        factory,
        "the round-trip is lossless"
    );
}

const GOOD_BUDGETS: &str = "retries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n";
const ONE_TARGET: &str =
    "[[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n";
const INVARIANTS_OK: &str = "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n";

#[test]
fn validate_collects_every_problem_at_once() {
    let text = factory_text(
        "[]",
        "retries_per_item = 9\nrun_minutes = 60\nruns_per_hour = 10\n",
        ONE_TARGET,
    );
    let factory = Factory::parse(&text).expect("parses");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("problems are collected");
    assert_eq!(
        errors.len(),
        2,
        "empty trusted_authors and a too-big budget, together: {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("trusted_authors")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("retries_per_item")),
        "{errors:?}"
    );

    // A duplicate target on top of the same two problems: three at once.
    let text = format!("{text}[[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n");
    let factory = Factory::parse(&text).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("problems are collected");
    assert_eq!(
        errors.len(),
        3,
        "all three problems in one report: {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("more than once")),
        "the duplicate is named: {errors:?}"
    );
}

#[test]
fn validate_rejects_a_wrong_schema_in_either_file() {
    // Both stamps past the reader's range: with the switch schema's
    // widening (issue #199) the reader accepts 1..=SCHEMA_VERSION, so
    // "wrong" means newer than the current reader will ever speak.
    let bad_factory = Factory {
        schema: SCHEMA_VERSION + 1,
        ..committed_factory()
    };
    let bad_invariants = Invariants {
        schema: SCHEMA_VERSION + 1,
        ..committed_invariants()
    };
    let errors =
        validate(&bad_factory, &bad_invariants).expect_err("both schema problems are collected");
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors.iter().any(|e| e.contains("factory.toml")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("invariants.toml")),
        "{errors:?}"
    );
}

#[test]
fn every_budget_is_checked_against_its_ceiling_and_zero() {
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");

    // Each of the four ceilings trips alone.
    for (budgets, name) in [
        (
            "retries_per_item = 6\nrun_minutes = 60\nruns_per_hour = 10\n",
            "retries_per_item",
        ),
        (
            "retries_per_item = 3\nrun_minutes = 61\nruns_per_hour = 10\n",
            "run_minutes",
        ),
        (
            "retries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 11\n",
            "runs_per_hour",
        ),
    ] {
        let text = factory_text("[\"a\"]", budgets, ONE_TARGET);
        let factory = Factory::parse(&text).expect("parses");
        let errors = validate(&factory, &invariants).expect_err("at the ceiling");
        assert!(
            errors
                .iter()
                .any(|e| e.contains(name) && e.contains("above the invariants.toml ceiling")),
            "{name} above its ceiling is named: {errors:?}"
        );
        assert_eq!(errors.len(), 1, "exactly that problem: {errors:?}");
    }

    // improve.max_open against improve_max_open.
    let text =
        factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace("max_open = 3", "max_open = 6");
    let factory = Factory::parse(&text).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("above the ceiling");
    assert!(
        errors.iter().any(|e| e.contains("improve.max_open")),
        "max_open above improve_max_open is named: {errors:?}"
    );

    // A zero budget is named too.
    let text = factory_text(
        "[\"a\"]",
        "retries_per_item = 0\nrun_minutes = 60\nruns_per_hour = 10\n",
        ONE_TARGET,
    );
    let factory = Factory::parse(&text).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("a zero budget");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("retries_per_item") && e.contains("greater than 0")),
        "{errors:?}"
    );
}

#[test]
fn every_target_repo_must_be_owner_slash_name_and_unique() {
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    for bad in ["foo", "a/b/c", "a/", "/name", ""] {
        let target = format!(
            "[[target]]\nrepo = \"{bad}\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
        );
        let text = factory_text("[\"a\"]", GOOD_BUDGETS, &target);
        let factory = Factory::parse(&text).expect("parses");
        let errors = validate(&factory, &invariants).expect_err("a bad repo shape");
        assert!(
            errors.iter().any(|e| e.contains("is not owner/name")),
            "{bad:?} is named: {errors:?}"
        );
    }

    // Two different repos are fine; the same repo twice is not.
    let two = format!("{ONE_TARGET}[[target]]\nrepo = \"owner/other\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n");
    let factory = Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, &two)).expect("parses");
    assert!(
        validate(&factory, &invariants).is_ok(),
        "two distinct targets pass"
    );

    let twice = format!("{ONE_TARGET}{ONE_TARGET}");
    let factory = Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, &twice)).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("a duplicate target");
    assert!(
        errors.iter().any(|e| e.contains("more than once")),
        "{errors:?}"
    );
}

#[test]
fn invariants_frozen_paths_must_be_covered_by_the_factory() {
    let factory = committed_factory();
    let mut invariants = committed_invariants();
    invariants.frozen.paths.push("scripts/extra.sh".to_string());
    let errors = validate(&factory, &invariants).expect_err("one uncovered path");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("scripts/extra.sh") && errors[0].contains("frozen"),
        "{errors:?}"
    );
}

#[test]
fn the_factory_version_is_12_lowercase_hex_characters() {
    let files = [
        ("factory.toml".to_string(), "schema = 1\n".to_string()),
        ("prompts/readme.md".to_string(), "hello\n".to_string()),
    ];
    let version = factory_version(&files);
    assert_eq!(version.len(), 12, "{version}");
    assert!(
        version
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{version}"
    );
}

#[test]
fn the_factory_version_is_independent_of_input_order() {
    let files = vec![
        ("b.toml".to_string(), "two".to_string()),
        ("a.toml".to_string(), "one".to_string()),
        ("sub/c.md".to_string(), "three\n".to_string()),
    ];
    let mut reversed = files.clone();
    reversed.reverse();
    assert_eq!(factory_version(&files), factory_version(&reversed));
}

#[test]
fn the_factory_version_changes_when_any_path_or_content_changes() {
    let files = vec![("a.toml".to_string(), "one".to_string())];
    let changed_path = vec![("b.toml".to_string(), "one".to_string())];
    let changed_content = vec![("a.toml".to_string(), "one!".to_string())];
    let extra_file = vec![
        ("a.toml".to_string(), "one".to_string()),
        ("b.toml".to_string(), "two".to_string()),
    ];
    let base = factory_version(&files);
    assert_ne!(
        base,
        factory_version(&changed_path),
        "a path change changes the version"
    );
    assert_ne!(
        base,
        factory_version(&changed_content),
        "a content change changes the version"
    );
    assert_ne!(
        base,
        factory_version(&extra_file),
        "an added file changes the version"
    );
}

#[test]
fn the_factory_version_matches_the_fnv1a_reference() {
    // The reference algorithm, straight from ADR-0001 D9: sort by path,
    // feed path, 0x00, content, 0x00 into FNV-1a 64-bit; first 12 hex.
    fn reference(files: &[(String, String)]) -> String {
        let mut sorted: Vec<&(String, String)> = files.iter().collect();
        sorted.sort();
        let mut hash: u64 = 0xcbf29ce484222325;
        for (path, content) in sorted {
            for byte in path.as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= 0;
            hash = hash.wrapping_mul(0x100000001b3);
            for byte in content.as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= 0;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        format!("{hash:016x}")[..12].to_string()
    }

    // An empty input hashes the offset basis alone.
    assert_eq!(factory_version(&[]), "cbf29ce48422");

    let files = vec![
        ("invariants.toml".to_string(), "schema = 1\n".to_string()),
        (
            "factory.toml".to_string(),
            "schema = 1\ntrusted_authors = [\"a\"]\n".to_string(),
        ),
        ("prompts/p.md".to_string(), "\u{e9}non-ascii\n".to_string()),
    ];
    assert_eq!(factory_version(&files), reference(&files));
}

// ------------------------------------------- the cross-field warnings (#155)

/// A dead pair (issue #155): a sub-table set while the mode that would
/// ever read it sits off. Diagnostics - named once each on the path
/// style of `validate`'s messages, with a concrete alternative - never
/// errors: an operator whose factory works today keeps it working.
#[test]
fn a_dead_ci_table_says_its_name_but_parses() {
    let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace("[models]", "[ci]\ncode_paths = [\"src/**\"]\n[models]");
    let factory = Factory::parse(&text).expect("the dead pair is valid TOML and a valid factory");
    let warnings = warnings(&factory);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("factory.toml: the [ci] table is set while modes.optimize is off"),
        "the message names the table and the mode: {warnings:?}"
    );
    assert!(
        warnings[0].contains("e.g."),
        "the message carries a concrete alternative: {warnings:?}"
    );
}

#[test]
fn a_dead_intake_routing_table_warns_under_shadow_too() {
    // The routing set while the intake mode sits in shadow - shadow
    // never reads it either; only `on` would.
    let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
        "[improve]",
        "[intake_routing]\nrepos = [\"masoudghanbarii/spiral\"]\n[improve]",
    );
    let factory = Factory::parse(&text).expect("parses");
    let warnings = warnings(&factory);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .starts_with("factory.toml: the [intake_routing] table is set while modes.intake"),
        "the message names the table and the current mode: {warnings:?}"
    );
}

#[test]
fn a_dead_quality_budget_warns_when_delivery_sits_off() {
    let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace("[models]", "[quality_budget]\nmetrics = []\n[models]");
    let factory = Factory::parse(&text).expect("parses");
    let warnings = warnings(&factory);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("factory.toml: the [quality_budget] table"),
        "the message names the table and the mode: {warnings:?}"
    );
}

#[test]
fn a_factory_that_uses_its_tables_warns_not() {
    // The same tables, with the modes that read them turned up: no
    // dead pair, no warning.
    let text = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace(
            "[models]",
            "[ci]\ncode_paths = [\"src/**\"]\n[quality_budget]\nmetrics = []\n[models]",
        )
        .replace(
            "[improve]",
            "[intake_routing]\nrepos = [\"masoudghanbarii/spiral\"]\n[improve]",
        )
        .replace(
            "intake = \"off\"",
            "intake = \"on\"\noptimize = \"shadow\"\ndelivery = \"shadow\"",
        );
    let factory = Factory::parse(&text).expect("parses");
    assert!(
        warnings(&factory).is_empty(),
        "every table has its mode on: {:?}",
        warnings(&factory)
    );
}

/// A definition parsed, the failure carried out as a message: the
/// panicking-call budget counts expect calls, so tests spell their
/// failures with `panic!` instead.
fn parse_factory(text: &str) -> Factory {
    match Factory::parse(text) {
        Ok(factory) => factory,
        Err(e) => panic!("the test factory parses: {e}"),
    }
}

/// The export text of a definition.
fn export(factory: &Factory) -> String {
    match factory.to_toml() {
        Ok(text) => text,
        Err(e) => panic!("the export serialises: {e}"),
    }
}

/// The tables pass validation.
fn no_errors(factory: &Factory, invariants: &Invariants) {
    match validate(factory, invariants) {
        Ok(()) => {}
        Err(errors) => panic!("the valid tables pass: {errors:?}"),
    }
}

/// Validation catches the problem and names it.
fn one_error_matching(invariants: &Invariants, text: &str, needle: &str) {
    let factory = parse_factory(text);
    match validate(&factory, invariants) {
        Ok(()) => panic!("the problem is caught, not passed: {needle}"),
        Err(errors) if errors.iter().any(|e| e.contains(needle)) => {}
        Err(errors) => panic!("the named problem is absent: {needle:?}: {errors:?}"),
    }
}

/// A factory definition with a ref-chain and one routes line.
fn routes_factory(routes: &str) -> String {
    factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
        "[models]\nchain = [\"m1\", \"m2\"]",
        &format!("[models]\nchain = [\"prov/a\", \"prov/b\"]{routes}"),
    )
}

/// The committed invariants, parsed.
fn invariants_ok() -> Invariants {
    match Invariants::parse(INVARIANTS_OK) {
        Ok(invariants) => invariants,
        Err(e) => panic!("the invariants parse: {e}"),
    }
}

#[test]
fn the_models_routes_table_validates() {
    // Valid routes: a provider every chain entry carries, route names
    // case-insensitive (issue #254).
    let invariants = invariants_ok();
    let factory = parse_factory(&routes_factory("\nroutes = { prov = \"Subscription\" }"));
    no_errors(&factory, &invariants);

    // A key no chain entry carries (a typo) is one error, not a silent
    // no-op.
    let factory = parse_factory(&routes_factory("\nroutes = { typo = \"subscription\" }"));
    match validate(&factory, &invariants) {
        Err(errors) => assert!(
            errors
                .iter()
                .any(|e| e.contains("models.routes key \"typo\"")),
            "the typo is named: {errors:?}"
        ),
        Ok(()) => panic!("the typo is caught, not passed"),
    }

    // An unknown route value names the provider and the text.
    let factory = parse_factory(&routes_factory("\nroutes = { prov = \"byo-key\" }"));
    match validate(&factory, &invariants) {
        Err(errors) => assert!(
            errors
                .iter()
                .any(|e| e.contains("models.routes for \"prov\" is \"byo-key\"")),
            "the route is named: {errors:?}"
        ),
        Ok(()) => panic!("the route is caught, not passed"),
    }
}

#[test]
fn the_models_aliases_table_validates() {
    let invariants = invariants_ok();

    // Valid aliases: a bare key, a value another alias or a chain entry
    // carries; the chain still dispatches (issue #254).
    let ok = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
        "[models]\nchain = [\"m1\", \"m2\"]",
        "[models]\nchain = [\"prov/a\", \"q\"]\naliases = { q = \"prov/b\" }",
    );
    no_errors(&parse_factory(&ok), &invariants);

    // A key with a provider line is not a bare legacy name.
    one_error_matching(
        &invariants,
        &factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
            "[models]\nchain = [\"m1\", \"m2\"]",
            "[models]\nchain = [\"prov/a\"]\naliases = { \"prov/q\" = \"prov/a\" }",
        ),
        "models.aliases key \"prov/q\" is not a bare legacy model name",
    );

    // An empty value resolves to nothing.
    one_error_matching(
        &invariants,
        &factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
            "[models]\nchain = [\"m1\", \"m2\"]",
            "[models]\nchain = [\"prov/a\", \"q\"]\naliases = { q = \"\" }",
        ),
        "models.aliases for \"q\" is empty",
    );

    // A bare value no alias or chain entry carries is a dead end.
    one_error_matching(
        &invariants,
        &factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
            "[models]\nchain = [\"m1\", \"m2\"]",
            "[models]\nchain = [\"prov/a\"]\naliases = { q = \"ghost\" }",
        ),
        "models.aliases for \"q\" is \"ghost\"",
    );
}

#[test]
fn the_models_chain_must_resolve_into_a_dispatch_plan() {
    // An alias cycle keeps the definition from passing validation: the
    // problem is named before any run walks the chain (issue #254).
    one_error_matching(
        &invariants_ok(),
        &factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
            "[models]\nchain = [\"m1\", \"m2\"]",
            "[models]\nchain = [\"q\", \"r\"]\naliases = { q = \"r\", r = \"q\" }",
        ),
        "models.chain does not dispatch",
    );
}

#[test]
fn the_models_export_omits_absent_tables_and_round_trips() {
    // The committed definition carries routes now; the export keeps
    // them and `parse(to_toml())` still equals the loaded value
    // (issue #126). A definition without the optional tables exports
    // exactly the old shape.
    let committed = committed_factory();
    assert!(
        !committed.models.routes.is_empty(),
        "the committed factory carries the routes table (issue #254)"
    );
    let text = export(&committed);
    let reparsed = parse_factory(&text);
    assert_eq!(reparsed, committed, "the round-trip is lossless");
    assert!(text.contains("[models.routes]"), "{text}");

    let plain = parse_factory(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET));
    let text = export(&plain);
    assert!(
        !text.contains("routes") && !text.contains("aliases"),
        "the old shape is kept when the tables are absent: {text}"
    );
    let reparsed = parse_factory(&text);
    assert_eq!(reparsed, plain, "the round-trip is lossless");
}

#[test]
fn a_factory_without_runbook_sections_loads_and_validates() {
    // Runbooks are optional (issue #231): a definition without any
    // `[runbook]` table parses, validates and exports with no
    // `runbook` key - every factory from before #231 behaves exactly
    // as before.
    let factory = parse_factory(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET));
    assert!(factory.runbook.is_none(), "{factory:?}");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    assert!(validate(&factory, &invariants).is_ok());
    let text = export(&factory);
    assert!(
        !text.contains("runbook"),
        "the export names no runbook table: {text}"
    );
}

#[test]
fn the_runbook_table_round_trips_through_the_factory_export() {
    // The `[runbook]` table the factory carries rides the export's
    // round-trip: `parse(to_toml(f))` equals `f` with the runbook
    // present, and the exported text keeps all three tables (issue
    // #231).
    let mut factory = committed_factory();
    factory.runbook = Some(spiral_core::runbook::Runbook {
        delivery: Some(spiral_core::runbook::DeliveryPlaybook {
            steps: vec![
                spiral_core::runbook::PlaybookStep {
                    step_type: spiral_core::runbook::StepType::IndependentReview,
                    context: spiral_core::runbook::StepContext::Fresh,
                    gate: spiral_core::runbook::GatePolicy::Block,
                    reviewer: None,
                },
                spiral_core::runbook::PlaybookStep {
                    step_type: spiral_core::runbook::StepType::FormatCheck,
                    context: spiral_core::runbook::StepContext::Same,
                    gate: spiral_core::runbook::GatePolicy::Block,
                    reviewer: None,
                },
            ],
        }),
        rsi: Some(spiral_core::runbook::RsIRunbook {
            circuit_breakers: Some(spiral_core::runbook::CircuitBreakers {
                max_consecutive_failures: 2,
                budget_cap_minutes: 60,
                cooldown_minutes: Some(30),
            }),
            distinct_reviewer: true,
        }),
        scheduled: Some(spiral_core::runbook::ScheduledRecipe {
            schedule: "0 6 * * *".into(),
            merge_authority: "merge-bot".into(),
            deploy_authority: "deploy-bot".into(),
            circuit_breakers: Some(spiral_core::runbook::CircuitBreakers {
                max_consecutive_failures: 3,
                budget_cap_minutes: 45,
                cooldown_minutes: None,
            }),
        }),
    });
    let text = export(&factory);
    assert!(
        text.contains("[[runbook.delivery.steps]]") && text.contains("[runbook.rsi]"),
        "the export keeps the runbook tables: {text}"
    );
    let reparsed = parse_factory(&text);
    assert_eq!(reparsed, factory, "the round-trip is lossless");
}

// -------------------------------------------------- the merge policy (#229)

/// The factory text with the whole `[merge_policy]` table dropped in
/// before `[frozen]` (the anchor is stable: it is inside factory_text).
fn merge_policy_factory_text(table: &str) -> String {
    factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET)
        .replace("[frozen]", &format!("[merge_policy]\n{table}\n[frozen]"))
}

#[test]
fn the_merge_policy_table_defaults_off_and_parses() {
    // The absent table: the standing authorization is off, the pin is
    // on, no modes ride - exactly the pre-#229 behaviour.
    let factory = parse_factory(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET));
    assert!(!factory.merge_policy.enabled, "absent means off");
    assert!(
        factory.merge_policy.require_pinned_commit,
        "absent means pinned"
    );
    assert!(factory.merge_policy.allowed_capability_modes.is_empty());

    // The armed table parses; the explicit pin parses away as true.
    let factory = parse_factory(&merge_policy_factory_text(
        "enabled = true\nrequire_pinned_commit = true\nallowed_capability_modes = [\"verify\"]",
    ));
    assert!(factory.merge_policy.enabled);
    assert!(factory.merge_policy.require_pinned_commit);
    assert_eq!(
        factory.merge_policy.allowed_capability_modes,
        vec!["verify"]
    );
}

#[test]
fn the_merge_method_preference_round_trips_and_a_bare_fallback_is_refused() {
    let factory = parse_factory(&merge_policy_factory_text(
        "method = \"rebase\"\nfallback = [\"squash\"]",
    ));
    assert_eq!(parse_factory(&export(&factory)), factory);
    let bare = parse_factory(&merge_policy_factory_text("fallback = [\"squash\"]"));
    assert!(
        validate(&bare, &committed_invariants()).is_err_and(|errors| errors
            .iter()
            .any(|error| error.contains("needs merge_policy.method")))
    );
}

#[test]
fn the_merge_policy_table_rejects_unknown_keys_and_missing_modes() {
    // deny_unknown_fields: a typo'd key is a definition error, the
    // factory's every-table rule (ADR-0001 D9).
    if Factory::parse(&merge_policy_factory_text(
        "enabled = true\nsurrprise = true",
    ))
    .is_ok()
    {
        panic!("an unknown key is caught, not passed");
    }
}

#[test]
fn the_merge_policy_export_round_trips() {
    let factory = parse_factory(&merge_policy_factory_text(
        "enabled = true\nallowed_capability_modes = [\"verify\"]",
    ));
    let text = export(&factory);
    // The pin default (true) serializes away; the armed policy says
    // `enabled` explicitly.
    assert!(
        text.contains("[merge_policy]\nenabled = true")
            && text.contains("allowed_capability_modes = [\"verify\"]")
            && !text.contains("require_pinned_commit"),
        "the armed policy exports without the defaulted pin: {text}"
    );
    let reparsed = parse_factory(&text);
    assert_eq!(reparsed.merge_policy, factory.merge_policy, "lossless");
    // The disarmed default serializes too (an explicit `enabled = false`
    // keeps the file honest about the switch's position).
    let factory = parse_factory(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET));
    let text = export(&factory);
    let reparsed = parse_factory(&text);
    assert_eq!(
        reparsed, factory,
        "the full-definition round-trip is lossless"
    );
}

#[test]
fn the_standing_merge_policy_validates() {
    let invariants = invariants_ok();

    // The armed, pinned, named-modes policy passes.
    let factory = parse_factory(&merge_policy_factory_text(
        "enabled = true\nallowed_capability_modes = [\"verify\"]",
    ));
    no_errors(&factory, &invariants);

    // Enabled without the pin is refused (issue #229): an auto-merge
    // that does not pin the reviewed commit merges unreviewed code.
    one_error_matching(
        &invariants,
        &merge_policy_factory_text(
            "enabled = true\nrequire_pinned_commit = false\nallowed_capability_modes = [\"verify\"]",
        ),
        "require_pinned_commit",
    );

    // Enabled with no modes: the authorization rides nothing.
    one_error_matching(
        &invariants,
        &merge_policy_factory_text("enabled = true"),
        "allowed_capability_modes",
    );

    // A mode name outside the capability vocabulary is caught - armed
    // or not (a typo cannot pass silently, on or off).
    one_error_matching(
        &invariants,
        &merge_policy_factory_text("allowed_capability_modes = [\"verifyit\"]"),
        "verifyit",
    );

    // All four acting capabilities are accepted names.
    let factory = parse_factory(&merge_policy_factory_text(
        "enabled = true\nallowed_capability_modes = [\"verify\", \"release\", \"rollback\", \"improve\"]",
    ));
    no_errors(&factory, &invariants);
}

#[test]
fn the_resolved_ladder_wins_the_step_fills_the_default_steps_none() {
    // The definition: chain a/one, a/two - a/one tuned per-step, a/two
    // riding the pipeline defaults, a/three naming neither (it names
    // nothing and is not on the chain, resolved as the defaults say).
    let models = Models {
        paused: Vec::new(),
        verify: Vec::new(),
        chain: vec!["a/one".into(), "a/two".into()],
        efforts: [("a/one".to_string(), "high".to_string())].into(),
        effort: Some("low".into()),
        advisor: Some("advisor/base".into()),
        advisors: [("a/one".to_string(), "advisor/special".to_string())].into(),
        routes: Default::default(),
        aliases: Default::default(),
    };

    // The step override wins both ladders.
    assert_eq!(models.resolved_effort("a/one"), Some(EffortLevel::High));
    assert_eq!(models.resolved_advisor("a/one"), Some("advisor/special"));

    // The pipeline default fills the gap; it applies to every chain
    // entry (the runner consults it per dispatched step).
    assert_eq!(models.resolved_effort("a/two"), Some(EffortLevel::Low));
    assert_eq!(models.resolved_advisor("a/two"), Some("advisor/base"));

    // Both ladders resolve case-insensitively (the EffortLevel parse is
    // the single speller).
    let models = Models {
        efforts: [("a/one".to_string(), "HIGH".to_string())].into(),
        ..models.clone()
    };
    assert_eq!(models.resolved_effort("a/one"), Some(EffortLevel::High));

    // An unparseable value resolves to None - never a silently invented
    // level (validate catches it already; this is belt and braces).
    let models = Models {
        effort: Some("urgent".into()),
        ..models.clone()
    };
    assert_eq!(models.resolved_effort("a/two"), None);

    // The empty definition: no tuning fields at all is the harness
    // default and no advisor company.
    let bare = Models {
        paused: Vec::new(),
        verify: Vec::new(),
        chain: vec!["a/one".into()],
        efforts: Default::default(),
        effort: None,
        advisor: None,
        advisors: Default::default(),
        routes: Default::default(),
        aliases: Default::default(),
    };
    assert_eq!(bare.resolved_effort("a/one"), None);
    assert_eq!(bare.resolved_advisor("a/one"), None);
}

// The `[pipeline]` stages (issue #200): the factories stage section,
// its hard rules at the TOML surface, and validate()'s enforcement.

/// A valid factory body (the shared `factory_text` helper) plus a
/// `[pipeline]` section appended.
fn pipeline_factory(pipeline: &str) -> String {
    factory_text("[\"masoudghanbarii\"]", GOOD_BUDGETS, ONE_TARGET) + "\n" + pipeline
}

#[test]
fn the_pipeline_section_parses_strictly() {
    // A declared pipeline parses: the stages in file order, the
    // declared capacity and the auto-advance flag; an absent flag is
    // false; the editing flag defaults off.
    let factory = Factory::parse(&pipeline_factory(
        "[pipeline]\n\
         stage_editing = true\n\
         [[pipeline.stages]]\n\
         key = \"review\"\n\
         steps = [\"triage\", \"gate\"]\n\
         capacity = 4\n\
         auto_advance = true\n\
         [[pipeline.stages]]\n\
         key = \"soak\"\n",
    ))
    .expect("the pipeline factory parses");
    assert_eq!(factory.pipeline.stages.len(), 2);
    assert_eq!(factory.pipeline.stages[0].key, "review");
    assert_eq!(factory.pipeline.stages[0].steps, vec!["triage", "gate"]);
    assert_eq!(factory.pipeline.stages[0].capacity, Some(4));
    assert!(factory.pipeline.stages[0].auto_advance);
    assert_eq!(factory.pipeline.stages[1].capacity, None);
    assert!(!factory.pipeline.stages[1].auto_advance);
    assert!(factory.pipeline.stage_editing);

    // A non-boolean auto-advance is a parse error at the TOML surface,
    // never an implicit true.
    let error = Factory::parse(&pipeline_factory(
        "[[pipeline.stages]]\nkey = \"review\"\nauto_advance = \"yes\"\n",
    ))
    .expect_err("a string auto_advance is an error");
    assert!(
        error.to_string().contains("auto_advance"),
        "the error names the field: {error}"
    );

    // An unknown field on a stage (an operator's typo) is an error.
    let error = Factory::parse(&pipeline_factory(
        "[[pipeline.stages]]\nkey = \"review\"\ncapacity = 4\ntypo = true\n",
    ))
    .expect_err("an unknown stage field is an error");
    assert!(error.to_string().contains("typo"), "{error}");

    // A flat factory (the helper's own text, no [pipeline] section)
    // reads exactly as before: no stages, editing off.
    let flat = Factory::parse(&factory_text(
        "[\"masoudghanbarii\"]",
        GOOD_BUDGETS,
        ONE_TARGET,
    ))
    .expect("the flat factory parses");
    assert!(flat.pipeline.stages.is_empty());
    assert!(!flat.pipeline.stage_editing);
}

#[test]
fn validate_refuses_a_pipeline_over_the_hard_maximum() {
    let max_stages = spiral_core::stage_pipeline::MAX_STAGES;
    let mut pipeline = String::from("[[pipeline.stages]]\nkey = \"s0\"\n");
    for i in 0..max_stages {
        pipeline.push_str(&format!("[[pipeline.stages]]\nkey = \"stage{i}\"\n"));
    }
    let factory = Factory::parse(&pipeline_factory(&pipeline))
        .expect("the over-the-maximum factory parses (validate is the gate)");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    let errors = validate(&factory, &invariants)
        .expect_err("stages over the maximum are refused by the factory check");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("pipeline.stages") && e.contains(&format!("{max_stages}"))),
        "the errors name the stage maximum: {errors:?}"
    );

    // Exactly the maximum is legal.
    let mut exactly = String::new();
    for i in 0..max_stages {
        exactly.push_str(&format!("[[pipeline.stages]]\nkey = \"stage{i}\"\n"));
    }
    let factory = Factory::parse(&pipeline_factory(&exactly)).expect("the maximum factory parses");
    let errors = validate(&factory, &invariants).err().unwrap_or_default();
    assert!(
        !errors.iter().any(|e| e.contains("pipeline.stages")),
        "a maximum-sized pipeline is not a stage error: {errors:?}"
    );
}

// ------------------------------------------------- the [switch] table (#199)

/// The committed factory with the `[switch]` table armed and the schema
/// stamp the tests control.
fn switch_factory(schema: u64, enrolled: bool, source: Option<&str>) -> Factory {
    Factory {
        schema,
        switch: SwitchManifest {
            enrolled,
            source: source.map(str::to_string),
        },
        ..committed_factory()
    }
}

#[test]
fn a_switch_table_under_schema_1_is_told_to_bump_its_stamp() {
    // The version stamp always names what the file really uses: the
    // table is a schema-2 feature, so a schema-1 file carrying it is
    // refused until it bumps - never silently accepted.
    let factory = switch_factory(1, true, Some("ollama-cloud/glm-5.3-flash:cloud"));
    let errors = validate(&factory, &committed_invariants()).expect_err("the stamp is stale");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("the [switch] table requires schema = 2")
                && e.contains("declares schema 1")),
        "{errors:?}"
    );

    // The same table under the newest stamp: the bump is the only thing
    // the message asked for.
    let bumped = Factory {
        schema: 2,
        ..factory
    };
    let errors = validate(&bumped, &committed_invariants())
        .err()
        .unwrap_or_default();
    assert!(
        !errors.iter().any(|e| e.contains("switch")),
        "the bumped file validates its switch manifest: {errors:?}"
    );
}

#[test]
fn the_switch_table_refuses_a_source_the_definition_cannot_run() {
    let committed_chain = committed_factory().models.chain;

    // Enrolled with no declared source is legal: the switch starts at
    // the factory chain head.
    let factory = switch_factory(2, true, None);
    let errors = validate(&factory, &committed_invariants())
        .err()
        .unwrap_or_default();
    assert!(!errors.iter().any(|e| e.contains("switch")), "{errors:?}");

    // The empty field names nothing - a real error, not an absence.
    let factory = switch_factory(2, true, Some("  "));
    let errors = validate(&factory, &committed_invariants()).expect_err("empty source");
    assert!(
        errors.iter().any(|e| e.contains("switch.source is empty")),
        "{errors:?}"
    );

    // Not the provider/model shape - the same judgement the model
    // catalog's chain entries pass.
    let factory = switch_factory(2, true, Some("just-a-model"));
    let errors = validate(&factory, &committed_invariants()).expect_err("unparsable source");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("is not a provider/model reference")),
        "{errors:?}"
    );

    // The right shape, but no `models.chain` entry: a source the chain
    // cannot run is a configuration error.
    let factory = switch_factory(2, true, Some("prov/other:cloud"));
    let errors = validate(&factory, &committed_invariants()).expect_err("off-chain source");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("is not a models.chain entry")),
        "{errors:?}"
    );

    // And the committed chain's own entry is exactly right.
    let entry = committed_chain[0].clone();
    let factory = switch_factory(2, true, Some(&entry));
    let errors = validate(&factory, &committed_invariants())
        .err()
        .unwrap_or_default();
    assert!(
        !errors.iter().any(|e| e.contains("switch.source")),
        "{errors:?}"
    );

    // The full file face: the table parses from TOML with its source.
    let text = format!(
        "{}\n[switch]\nenrolled = true\nsource = \"{}\"\n",
        fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed file"),
        entry
    );
    let parsed = Factory::parse(&text).expect("the armed definition parses");
    assert_eq!(parsed.schema, 1); // the committed stamp - the table is absent-inert there
    assert!(parsed.switch.enrolled);
    assert_eq!(parsed.switch.source.as_deref(), Some(entry.as_str()));
}

// -------------------------------------------------- issue #196: the schema

/// The target may carry a parameterized `line_automation_id` template;
/// the field parses and validates, and absent stays absent.
#[test]
fn the_target_line_automation_id_parses_and_validates() {
    let targets = "[[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
                   line_automation_id = \"deploy-{{line}}-{{pr}}\"\n";
    let factory = Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, targets))
        .expect("the template parses");
    assert_eq!(
        factory.target[0].line_automation_id.as_deref(),
        Some("deploy-{{line}}-{{pr}}")
    );
    assert!(validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).is_ok());

    // Absent stays absent (the default) - a factory without stamps
    // imports nothing different from before.
    let factory = Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET))
        .expect("the plain factory parses");
    assert_eq!(factory.target[0].line_automation_id, None);

    // A literal id (no {{placeholder}}) is refused at validate: two
    // lines sharing the automation layout (pitfall a) would stamp the
    // same id onto both lines' work.
    for literal in ["deploy-line-1", ""] {
        let targets = format!(
            "[[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
             line_automation_id = \"{literal}\"\n"
        );
        let factory = Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, &targets))
            .expect("a literal id still parses");
        let errors = validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap())
            .expect_err("a literal id is refused");
        assert!(
            errors.iter().any(|e| e.contains("line_automation_id")),
            "the refusal names the field: {errors:?}"
        );
    }

    // An unclosed {{marker}} is refused too.
    let targets = "[[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
                   line_automation_id = \"deploy-{{line\"\n";
    let factory = Factory::parse(&factory_text("[\"a\"]", GOOD_BUDGETS, targets))
        .expect("an unclosed marker still parses");
    let errors = validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap())
        .expect_err("an unclosed marker is refused");
    assert!(
        errors.iter().any(|e| e.contains("line_automation_id")),
        "{errors:?}"
    );
}

/// The template renders through the published helper: the parameters
/// substitute, an unknown one errors, and the same template renders
/// differently per line (pitfall a's disambiguation).
#[test]
fn the_line_template_renders_per_line_parameters() {
    use spiral_core::factory::render_line_template;
    let params = std::collections::BTreeMap::from([
        ("line".to_string(), "octo/alpha".to_string()),
        ("pr".to_string(), "9".to_string()),
    ]);
    assert_eq!(
        render_line_template("build-{{line}}-{{pr}}", &params).expect("renders"),
        "build-octo/alpha-9"
    );
    let error = render_line_template("build-{{nope}}", &params).expect_err("unknown parameter");
    assert!(error.contains("nope"), "{error}");
}

/// `max_simultaneous_runs` parses optional; zero is refused (a
/// definition that runs nothing is a declaration mistake, not a wish).
#[test]
fn the_max_simultaneous_runs_field_validates() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let declared = format!("max_simultaneous_runs = 4\n{}", base);
    let factory = Factory::parse(&declared).expect("parses");
    assert_eq!(factory.max_simultaneous_runs, Some(4));
    assert!(validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).is_ok());

    let absent = Factory::parse(&base).expect("parses");
    assert_eq!(absent.max_simultaneous_runs, None, "optional by default");

    let zero = format!("max_simultaneous_runs = 0\n{}", base);
    let factory = Factory::parse(&zero).expect("0 parses at the surface");
    let errors =
        validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).expect_err("0 is refused");
    assert!(
        errors.iter().any(|e| e.contains("max_simultaneous_runs")),
        "{errors:?}"
    );
}

/// The `[review_thresholds]` table parses optional; an empty table and
/// zero values are both refused (an empty gate is a declaration
/// mistake, not a disabled gate).
#[test]
fn the_review_thresholds_table_validates() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let declared = format!(
        "{}\n[review_thresholds]\nmerge_approvals = 2\npark_rejections = 1\n",
        base
    );
    let factory = Factory::parse(&declared).expect("parses");
    let thresholds = factory.review_thresholds.as_ref().expect("the table");
    assert_eq!(thresholds.merge_approvals, Some(2));
    assert_eq!(thresholds.park_rejections, Some(1));
    assert!(validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).is_ok());

    // Half a table: each field is optional in its own right.
    let half = format!("{}\n[review_thresholds]\nmerge_approvals = 1\n", base);
    let factory = Factory::parse(&half).expect("parses");
    assert_eq!(
        factory.review_thresholds.as_ref().unwrap().merge_approvals,
        Some(1)
    );
    assert_eq!(
        factory.review_thresholds.as_ref().unwrap().park_rejections,
        None
    );

    // An empty table refuses: name at least one threshold or drop it.
    let empty = format!("{}\n[review_thresholds]\n", base);
    let factory = Factory::parse(&empty).expect("an empty table parses");
    let errors = validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap())
        .expect_err("an empty table is refused");
    assert!(
        errors.iter().any(|e| e.contains("review_thresholds")),
        "{errors:?}"
    );

    // Zero values refuse: a gate that passes everything is no gate.
    let zero = format!("{}\n[review_thresholds]\nmerge_approvals = 0\n", base);
    let factory = Factory::parse(&zero).expect("0 parses at the surface");
    let errors =
        validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).expect_err("0 is refused");
    assert!(
        errors.iter().any(|e| e.contains("merge_approvals is 0")),
        "{errors:?}"
    );
}

// ------------------------------------------- the [backend] table (#284)

/// The `[backend]` table parses: the selection and the two budget
/// fields as written; a table absent (or every field unset) is the
/// plain single backend, the pre-#284 shape exactly.
#[test]
fn the_backend_table_parses_and_defaults_to_the_plain_shape() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let absent = Factory::parse(&base).expect("parses");
    assert!(
        absent.backend.is_absent(),
        "no [backend] is the plain shape"
    );
    assert_eq!(absent.backend.name, None);
    assert_eq!(absent.backend.max_parallel_sessions, 0);
    assert_eq!(absent.backend.max_item_tokens, None);

    let text = format!(
        "{base}\n[backend]\nname = \"resumable\"\nmax_parallel_sessions = 2\nmax_item_tokens = 50000\n"
    );
    let factory = Factory::parse(&text).expect("the [backend] table parses");
    assert_eq!(factory.backend.name.as_deref(), Some("resumable"));
    assert_eq!(factory.backend.max_parallel_sessions, 2);
    assert_eq!(factory.backend.max_item_tokens, Some(50_000));

    // `single` is a valid name too: the wrapped one-shot path.
    let text = format!("{base}\n[backend]\nname = \"single\"\n");
    let factory = Factory::parse(&text).expect("the single selection parses");
    assert_eq!(factory.backend.name.as_deref(), Some("single"));
    assert!(validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).is_ok());
}

/// The backend selection validates strictly: an unknown name is a
/// startup error (never a silent fallback), a zero token ceiling is a
/// configuration error, and a ceiling on the single backend - which
/// keeps no usage accumulator - is an error, not a silently inert row.
#[test]
fn the_backend_table_validates_strictly() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);

    let text = format!("{base}\n[backend]\nname = \"swarm\"\n");
    let factory = Factory::parse(&text).expect("parses at the surface");
    let errors =
        validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).expect_err("unknown");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("backend.name") && e.contains("swarm")),
        "{errors:?}"
    );

    let text = format!("{base}\n[backend]\nname = \"resumable\"\nmax_item_tokens = 0\n");
    let factory = Factory::parse(&text).expect("0 parses at the surface");
    let errors = validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).expect_err("0");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("max_item_tokens must be greater than 0")),
        "{errors:?}"
    );

    let text = format!("{base}\n[backend]\nname = \"single\"\nmax_item_tokens = 500\n");
    let factory = Factory::parse(&text).expect("the ceiling parses");
    let errors = validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap())
        .expect_err("a ceiling on the single backend is inert");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("needs backend.name = \"resumable\"")),
        "{errors:?}"
    );

    // A ceiling on the resumable backend is the valid shape.
    let text = format!("{base}\n[backend]\nname = \"resumable\"\nmax_item_tokens = 500\n");
    let factory = Factory::parse(&text).expect("the valid ceiling parses");
    assert!(validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).is_ok());
}

/// The `[backend]` table's names and unknown keys are read strictly:
/// `deny_unknown_fields` holds (a typo'd field is never a silent off),
/// and the round-trip carries the configured fields.
#[test]
fn the_backend_table_round_trips_and_reads_unknown_keys_strictly() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let text = format!(
        "{base}\n[backend]\nname = \"resumable\"\nmax_parallel_sessions = 3\nmax_item_tokens = 9000\n"
    );
    let factory = Factory::parse(&text).expect("parses");
    let exported = factory.to_toml().expect("the definition serialises");
    let reparsed = Factory::parse(&exported).expect("the export parses");
    assert_eq!(reparsed, factory, "the round-trip is lossless");
    assert!(exported.contains("name = \"resumable\""), "{exported:?}");
    assert!(
        exported.contains("max_parallel_sessions = 3"),
        "{exported:?}"
    );
    assert!(exported.contains("max_item_tokens = 9000"), "{exported:?}");

    let text = format!("{base}\n[backend]\nmax_paralell = 3\n");
    let error = Factory::parse(&text).expect_err("the typo'd key is an unknown field");
    assert!(error.to_string().contains("unknown field"), "{error}");
}

// ------------------------------------------- the [tracker] table (#284)

/// The `[tracker]` table parses: the system's name and the explicit
/// state map; absent (or empty) is no tracker.
#[test]
fn the_tracker_table_parses_and_defaults_to_no_tracker() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let absent = Factory::parse(&base).expect("parses");
    assert!(absent.tracker.is_absent(), "no [tracker] is no tracker");

    let text = format!(
        "{base}\n[tracker]\nsystem = \"linear\"\n\n[tracker.states]\n\"In Review\" = \"verifying\"\n"
    );
    let factory = Factory::parse(&text).expect("the [tracker] table parses");
    assert_eq!(factory.tracker.system.as_deref(), Some("linear"));
    assert_eq!(
        factory.tracker.states.get("In Review").map(String::as_str),
        Some("verifying")
    );
    assert!(validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).is_ok());
}

/// The tracker's state map validates: every explicit value must name an
/// internal state the fold can apply - an unmappable custom word is a
/// configuration error at startup, never a silently dead mapping.
#[test]
fn the_tracker_state_map_validates_against_the_internal_states() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let text = format!(
        "{base}\n[tracker]\nsystem = \"linear\"\n\n[tracker.states]\n\"Blocked\" = \"banished\"\n"
    );
    let factory = Factory::parse(&text).expect("parses at the surface");
    let errors =
        validate(&factory, &Invariants::parse(INVARIANTS_OK).unwrap()).expect_err("unmappable");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("tracker") && e.contains("banished")),
        "{errors:?}"
    );
}

/// The tracker table round-trips losslessly, and the export omits the
/// default (absent) tables entirely - a factory without the section
/// stays byte-free of noise.
#[test]
fn the_tracker_table_round_trips_and_the_absent_one_exports_nothing() {
    let base = factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET);
    let text = format!(
        "{base}\n[tracker]\nsystem = \"linear\"\n\n[tracker.states]\n\"Done\" = \"merged\"\n"
    );
    let factory = Factory::parse(&text).expect("parses");
    let exported = factory.to_toml().expect("the definition serialises");
    let reparsed = Factory::parse(&exported).expect("the export parses");
    assert_eq!(reparsed, factory, "the round-trip is lossless");
    assert!(exported.contains("system = \"linear\""), "{exported:?}");

    let plain = Factory::parse(&base).expect("parses");
    let exported = plain.to_toml().expect("the definition serialises");
    assert!(
        !exported.contains("[backend]") && !exported.contains("[tracker]"),
        "the absent tables stay out of the export: {exported:?}"
    );
}

// -------------------------------------------- the discovery providers (#352)

/// A factory body with the `[[providers]]` table appended after
/// `[models]`.
fn providers_factory(providers: &str) -> String {
    factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET).replace(
        "[models]\nchain = [\"m1\", \"m2\"]",
        &format!("[models]\nchain = [\"m1\", \"m2\"]\n{providers}"),
    )
}

const PROVIDERS_OK: &str = "\
[[providers]]\nname = \"llamacpp\"\nurl = \"http://127.0.0.1:8080\"\nkind = \"local\"\n\
[[providers]]\nname = \"openai\"\nurl = \"https://api.openai.com/v1\"\nkind = \"remote\"\n\
[providers.auth]\ntype = \"bearer\"\nenv = \"OPENAI_API_KEY\"";

#[test]
fn the_providers_table_parses_and_round_trips() {
    let factory = parse_factory(&providers_factory(PROVIDERS_OK));
    assert_eq!(factory.providers.len(), 2);
    let local = &factory.providers[0];
    assert_eq!(local.name, "llamacpp");
    assert_eq!(local.url, "http://127.0.0.1:8080");
    assert!(matches!(
        local.kind,
        spiral_core::model_discovery::ProviderKind::Local
    ));
    assert_eq!(local.auth, spiral_core::model_discovery::ProviderAuth::None);
    let remote = &factory.providers[1];
    assert_eq!(remote.name, "openai");
    assert!(matches!(
        remote.kind,
        spiral_core::model_discovery::ProviderKind::Remote
    ));
    assert_eq!(
        remote.auth,
        spiral_core::model_discovery::ProviderAuth::Bearer {
            env: "OPENAI_API_KEY".into()
        }
    );
    // Round-trip: export and re-parse, the providers survive.
    let back = parse_factory(&export(&factory));
    assert_eq!(back.providers, factory.providers);
}

#[test]
fn providers_absent_means_an_empty_vec_and_validates() {
    let factory = parse_factory(&factory_text("[\"a\"]", GOOD_BUDGETS, ONE_TARGET));
    assert!(factory.providers.is_empty());
    no_errors(&factory, &invariants_ok());
}

#[test]
fn the_providers_validate_unique_names_and_urls() {
    let invariants = invariants_ok();
    let factory = parse_factory(&providers_factory(PROVIDERS_OK));
    no_errors(&factory, &invariants);

    // Duplicate names are caught.
    let dup = providers_factory(
        "\
[[providers]]\nname = \"llamacpp\"\nurl = \"http://127.0.0.1:8080\"\nkind = \"local\"\n\
[[providers]]\nname = \"llamacpp\"\nurl = \"http://127.0.0.1:9090\"\nkind = \"local\"",
    );
    one_error_matching(&invariants, &dup, "declared twice");

    // Empty URLs are caught.
    let blank = providers_factory(
        "\
[[providers]]\nname = \"llamacpp\"\nurl = \"\"\nkind = \"local\"",
    );
    one_error_matching(&invariants, &blank, "url is empty");

    // Empty names are caught.
    let blank_name = providers_factory(
        "\
[[providers]]\nname = \"\"\nurl = \"http://127.0.0.1:8080\"\nkind = \"local\"",
    );
    one_error_matching(&invariants, &blank_name, "name must not be empty");
}

/// The `[holds]` table (issue #4686): absent is `auto`, `confirm` reads,
/// and a value nobody defined is refused.
#[test]
fn the_holds_table_defaults_to_auto_and_refuses_strangers() {
    use spiral_core::quota_hold::{HoldResume, HoldsConfig};
    let read = |text: &str| toml::from_str::<HoldsConfig>(text);
    assert_eq!(read("").map(|holds| holds.resume), Ok(HoldResume::Auto));
    assert_eq!(
        read("resume = \"confirm\"").map(|holds| holds.resume),
        Ok(HoldResume::Confirm)
    );
    assert!(read("resume = \"maybe\"").is_err());
    assert!(read("rezume = \"auto\"").is_err());
}

#[test]
fn a_paused_entry_must_name_a_chain_entry_and_leave_one_to_dispatch() {
    let mut factory = committed_factory();
    factory.models.paused = vec!["nobody/model".into()];
    let errors = validate(&factory, &committed_invariants()).expect_err("off-chain pause");
    assert!(
        errors.iter().any(|e| e.contains("models.paused entry")),
        "{errors:?}"
    );
    factory.models.paused = factory.models.chain.clone();
    let errors = validate(&factory, &committed_invariants()).expect_err("all paused");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("models.chain does not dispatch")),
        "{errors:?}"
    );
}

#[test]
fn verifier_models_are_validated_at_load_and_kept_apart_from_the_chain() {
    let invariants = committed_invariants();
    let mut factory = committed_factory();
    let chain = factory.models.chain.clone();
    assert_eq!(
        factory.models.pinned_verifiers(),
        None,
        "unset pins nothing"
    );

    // A model the coding chain does not list, on a declared provider,
    // ahead of a chain entry.
    factory.models.verify = vec!["llamacpp/judge".into(), chain[0].clone()];
    assert!(validate(&factory, &invariants).is_ok());
    assert_eq!(
        factory.models.pinned_verifiers(),
        Some(factory.models.verify.clone())
    );
    assert_eq!(factory.models.chain, chain);

    let refused = |verify: &[&str], paused: &[&str], says: &str| {
        let mut bad = committed_factory();
        bad.models.verify = verify.iter().map(|m| m.to_string()).collect();
        bad.models.paused = paused.iter().map(|m| m.to_string()).collect();
        let errors = validate(&bad, &invariants).err().unwrap_or_default();
        assert!(
            errors.iter().any(|error| error.contains(says)),
            "{verify:?}: {errors:?}"
        );
    };
    for unpermitted in ["elsewhere/judge", "judge", ""] {
        refused(
            &[unpermitted],
            &[],
            &format!("models.verify entry {unpermitted:?} is not permitted here"),
        );
    }
    refused(
        &["llamacpp/judge"],
        &["llamacpp/judge"],
        "every models.verify entry is paused",
    );
}
