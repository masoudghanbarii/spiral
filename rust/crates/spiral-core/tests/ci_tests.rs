//! spiral_core::ci — the CI pipeline optimizer's regression tests
//! (issue #118): the glob matcher, the classifier, the security
//! allowlist fold (pitfall 1), the job selector, the independence of
//! the optimizer's rules from the promotion gate (pitfall 2), the
//! post-merge check-identifier validation (pitfall 3), and the
//! `ci_classified` / `ci_jobs_selected` / post-merge spans. Pure tests
//! over inline rules; the read of the committed `factory/factory.toml`
//! is a test-only read (the D2 purity gate covers `src/` only).

use spiral_core::ci::{
    allowlist_hits, classify, classify_raw, decision_spans, glob_match, manifest_touched, plan,
    postmerge_span, select_jobs, unresolved_identifiers, workspace_members, CiJob, Classification,
    PathCategory, FULL_CI_JOBS,
};
use spiral_core::factory::{validate, Ci, Factory, Invariants, Mode};
use spiral_core::span::Stage;

use std::fs;
use std::path::PathBuf;

/// The committed factory definition of this checkout — the `[ci]` rules
/// the optimizer actually ships with, asserted in sync with the code.
fn committed_factory() -> Factory {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let text = fs::read_to_string(root.join("factory/factory.toml"))
        .expect("factory/factory.toml exists on the default branch");
    Factory::parse(&text).expect("the committed factory parses")
}

/// The ruleset the tests classify against: the committed `[ci]` rules.
fn rules() -> Ci {
    committed_factory().ci
}

// -------------------------------------------------------------- the globs

#[test]
fn globs_match_exact_wildcards_and_globs() {
    assert!(glob_match("labels.yml", "labels.yml"));
    assert!(!glob_match("labels.yml", "design/labels.yml"));
    assert!(glob_match(
        "rust/**/*.rs",
        "rust/crates/spiral-core/src/ci.rs"
    ));
    // `**` at the tail matches anything below, and also the directory
    // prefix itself (a deleted-file diff names the parent path).
    assert!(glob_match("design/**", "design/tokens.json"));
    assert!(glob_match("design/**", "design"));
    assert!(!glob_match("design/**", "docs/design/tokens.json"));
    // `**` in the middle spans any number of segments, including zero.
    assert!(glob_match("rust/**/Cargo.toml", "rust/Cargo.toml"));
    assert!(glob_match(
        "rust/**/Cargo.toml",
        "rust/crates/spiral-core/Cargo.toml"
    ));
    // `*` stays inside one segment.
    assert!(glob_match(
        "rust/crates/*/Cargo.toml",
        "rust/crates/spiral-core/Cargo.toml"
    ));
    assert!(glob_match(
        "rust/crates/*/Cargo.toml",
        "rust/crates/spiral-cli/Cargo.toml"
    ));
    assert!(!glob_match(
        "rust/crates/*/Cargo.toml",
        "rust/crates/spiral-core/src/Cargo.toml"
    ));
    // `?` is one character.
    assert!(glob_match("v?.yml", "v1.yml"));
    assert!(!glob_match("v?.yml", "v.yml"));
    assert!(!glob_match("v?.yml", "v10.yml"));
}

// ------------------------------------------------- the committed ruleset

#[test]
fn committed_ci_rules_classify_the_paths_they_name() {
    let ci = rules();
    assert_eq!(
        spiral_core::ci::category_of(&ci, "rust/crates/spiral-core/src/ci.rs"),
        Some(PathCategory::Code)
    );
    assert_eq!(
        spiral_core::ci::category_of(&ci, "factory/prompts/build.toml"),
        Some(PathCategory::Config)
    );
    assert_eq!(
        spiral_core::ci::category_of(&ci, "rust/Cargo.toml"),
        Some(PathCategory::WorkspaceManifest)
    );
    assert_eq!(
        spiral_core::ci::category_of(&ci, ".github/workflows/ci.yml"),
        Some(PathCategory::SecuritySensitive)
    );
    // A path no rule names is unclassified — full CI by the fold.
    assert_eq!(spiral_core::ci::category_of(&ci, "assets/logo.svg"), None);
}

// ---------------------------------------------------- the classification

#[test]
fn code_only_diff_classifies_and_stays_full_ci() {
    let ci = rules();
    let paths = ["rust/crates/spiral-core/src/ci.rs".to_string()];
    assert_eq!(classify(&ci, &paths), Classification::CodeOnly);
    let ci_plan = plan(&ci, &paths);
    assert!(ci_plan.is_full_ci(), "code-only keeps full CI: {ci_plan:?}");
    assert!(ci_plan.skipped.is_empty());
    assert!(!ci_plan.post_merge_manifest_validation);
}

#[test]
fn config_only_diff_keeps_build_and_scans_and_skips_the_suites() {
    let ci = rules();
    let paths = [
        "design/tokens.json".to_string(),
        "docs/adr/0001.md".to_string(),
    ];
    assert_eq!(classify(&ci, &paths), Classification::ConfigOnly);
    let ci_plan = plan(&ci, &paths);
    assert_eq!(
        ci_plan.selected,
        vec![CiJob::Build, CiJob::SecurityScan],
        "a config-only change keeps build verification and security scans"
    );
    assert_eq!(
        ci_plan.skipped,
        vec![CiJob::IntegrationTests, CiJob::E2eTests]
    );
    assert!(!ci_plan.is_full_ci());
    assert!(!ci_plan.post_merge_manifest_validation);
}

#[test]
fn manifest_only_diff_runs_everything_and_arms_the_postmerge_check() {
    let ci = rules();
    let paths = ["rust/crates/spiral-core/Cargo.toml".to_string()];
    assert_eq!(classify(&ci, &paths), Classification::WorkspaceManifestOnly);
    let ci_plan = plan(&ci, &paths);
    assert!(
        ci_plan.is_full_ci(),
        "a manifest change verifies everything"
    );
    assert!(
        ci_plan.post_merge_manifest_validation,
        "and arms the post-merge manifest validation"
    );
    assert!(ci_plan.skipped.is_empty());
}

#[test]
fn a_path_no_rule_names_folds_the_diff_to_mixed() {
    let ci = rules();
    // An unclassified path is a risk no rule measured: full CI.
    let mixed_paths = [
        "rust/crates/spiral-core/src/lib.rs".to_string(),
        "assets/logo.svg".to_string(),
    ];
    assert_eq!(classify(&ci, &mixed_paths), Classification::Mixed);
    assert!(plan(&ci, &mixed_paths).is_full_ci());
    // Even a lone unknown path.
    let lone = ["new/unknown/path.yml".to_string()];
    assert_eq!(classify(&ci, &lone), Classification::Mixed);
    assert!(plan(&ci, &lone).is_full_ci());
    // And an empty diff is no proof of anything either.
    let empty: [String; 0] = [];
    assert_eq!(classify(&ci, &empty), Classification::Mixed);
    assert!(plan(&ci, &empty).is_full_ci());
}

#[test]
fn code_plus_config_diff_is_mixed_and_runs_full_ci() {
    let ci = rules();
    let paths = [
        "rust/crates/spiral-core/src/ci.rs".to_string(),
        "labels.yml".to_string(),
    ];
    assert_eq!(classify(&ci, &paths), Classification::Mixed);
    assert!(plan(&ci, &paths).is_full_ci());
}

// --------------------------------- pitfall 1: the security allowlist fold

#[test]
fn security_config_only_change_classifies_mixed_and_runs_full_ci() {
    let ci = rules();
    // The security-sensitive config of the frozen paths: a diff that
    // only touches the workflow definition.
    let paths = [".github/workflows/release.yml".to_string()];
    // The raw fold names the character of the diff for the audit trail.
    assert_eq!(
        classify_raw(&ci, &paths),
        Classification::SecuritySensitiveConfig
    );
    // The enforced classification is mixed: full CI, whatever it would
    // otherwise have skipped (issue #118, test 7).
    assert_eq!(classify(&ci, &paths), Classification::Mixed);
    let ci_plan = plan(&ci, &paths);
    assert!(ci_plan.is_full_ci(), "security-only change plans full CI");
    assert!(ci_plan.skipped.is_empty());
    // The allowlist hits are reportable for the record.
    assert_eq!(
        allowlist_hits(&ci, &paths),
        vec![".github/workflows/release.yml".to_string()]
    );
    // A diff touching an allowlisted path beside config folds to mixed
    // too — the allowlist wins over the config-only narrowing.
    let paths = [
        ".github/workflows/ci.yml".to_string(),
        "docs/adr/0002.md".to_string(),
    ];
    assert_eq!(classify(&ci, &paths), Classification::Mixed);
    assert!(plan(&ci, &paths).is_full_ci());
}

#[test]
fn the_allowlist_never_narrows_a_code_diff() {
    let ci = rules();
    // Code beside a security path is full CI (it always was), but the
    // fold is still checked: the classification is mixed, not code_only.
    let paths = [
        "rust/crates/spiral-cli/src/main.rs".to_string(),
        "scripts/ci.sh".to_string(),
    ];
    assert_eq!(classify(&ci, &paths), Classification::Mixed);
    let ci_plan = plan(&ci, &paths);
    assert!(ci_plan.is_full_ci());
}

// ------------------------- pitfall 2: independence from the promotion gate

/// A minimal definition in the `factory_text` house shape, with a `[ci]`
/// table appended, for the validate/independence tests.
fn definition_with(ci_table: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m1\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\".github/workflows/**\"]\n[ci]\n{ci_table}"
    )
}

const INVARIANTS_OK: &str = "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\"]\n";

#[test]
fn changing_the_ci_rules_promotes_nothing_and_validates() {
    // A definition with an empty `[ci]` table and one with rules: both
    // validate, and the promotion gate — `after = 5` on both — is the
    // same, as are every other table (issue #118 pitfall 2: the
    // optimizer's rules are independent of the promotion gate).
    let empty: Factory = Factory::parse(&definition_with("")).expect("parses");
    let ruleful: Factory = Factory::parse(&definition_with(
        "code_paths = [\"rust/**/*.rs\"]\nconfig_paths = [\"docs/**\"]\nmanifest_paths = [\"rust/Cargo.toml\"]\nsecurity_paths = [\".github/workflows/**\"]\n",
    ))
    .expect("parses");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    assert!(validate(&empty, &invariants).is_ok());
    assert!(validate(&ruleful, &invariants).is_ok());
    assert_eq!(empty.promotion, ruleful.promotion);
    assert_eq!(empty.modes.verify, Mode::On);
    assert_eq!(
        ruleful.modes.optimize,
        Mode::Off,
        "rule edits carry no mode; modes.optimize does, and it is untouched"
    );
    assert_eq!(empty.release, ruleful.release);
    assert_eq!(empty.budgets, ruleful.budgets);
    // And the classification differs only through the `[ci]` rules: the
    // same diff, the same promotion gate, two plans.
    let paths = ["docs/adr.md".to_string()];
    assert_eq!(
        plan(&empty.ci, &paths).classification,
        Classification::Mixed,
        "an empty `[ci]` table names no path: full CI"
    );
    assert_eq!(
        plan(&ruleful.ci, &paths).classification,
        Classification::ConfigOnly
    );
    assert_eq!(empty.promotion.after, 5);
    assert_eq!(ruleful.promotion.after, 5);
}

#[test]
fn a_broken_ci_table_is_a_validation_error_not_a_crash() {
    // An empty glob and a repeated glob are factory problems, caught by
    // validate like every other definition mistake (pitfall 2: the
    // optimizer adds no new failure mode to the gate).
    let text = definition_with("config_paths = [\"\", \"docs/**\", \"docs/**\"]\n");
    let factory: Factory = Factory::parse(&text).expect("parses");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("the broken table is a problem");
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(
        errors.iter().any(|e| e.contains("empty glob")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("repeats the glob \"docs/**\"")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("ci.security_paths (the security allowlist)")),
        "{errors:?} — a `[ci]` table without its allowlist is a problem too"
    );
}

// ------------------- pitfall 3: post-merge check-identifier validation

#[test]
fn a_broken_declared_identifier_is_caught_post_merge() {
    // The merged tree names check identifiers; one refers to a member
    // that no longer exists — the validation catches it (issue #118
    // pitfall 3).
    let declared = [
        "crates/spiral-core".to_string(),
        "crates/spiral-gone".to_string(),
        ".github/workflows/**".to_string(),
    ];
    let files = [
        "crates/spiral-core/Cargo.toml".to_string(),
        "crates/spiral-core/src/lib.rs".to_string(),
        ".github/workflows/ci.yml".to_string(),
    ];
    let unresolved = unresolved_identifiers(&declared, &files);
    assert_eq!(unresolved, vec!["crates/spiral-gone".to_string()]);
}

#[test]
fn every_declared_identifier_resolving_passes_the_postmerge_check() {
    let declared = [
        "crates/*".to_string(), // a glob resolves through the matcher
        "scripts/ci.sh".to_string(),
    ];
    let files = [
        "crates/spiral-core/Cargo.toml".to_string(),
        "crates/spiral-store/Cargo.toml".to_string(),
        "scripts/ci.sh".to_string(),
    ];
    assert!(unresolved_identifiers(&declared, &files).is_empty());
}

#[test]
fn the_committed_check_identifiers_resolve_in_this_checkout() {
    // The shipped definition's frozen paths resolve: a `spiral ci
    // manifest` over the committed tree passes (this is the invariant
    // the post-merge validation upholds).
    let factory = committed_factory();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let manifest_text =
        fs::read_to_string(root.join("rust/Cargo.toml")).expect("rust/Cargo.toml reads");
    let members = workspace_members(&manifest_text);
    // Each member is a real crate directory of the `rust/` workspace
    // (eight since the activity crate joined for live tool-call visibility, issue #1857).
    assert_eq!(
        members.len(),
        8,
        "the workspace declares its eight members: {members:?}"
    );
    // Each member is a real crate directory of the `rust/` workspace.
    for member in &members {
        let path = root.join("rust").join(member);
        assert!(path.join("Cargo.toml").exists(), "{member} exists");
    }
    // And the frozen paths resolve against the committed tree: the
    // checkout's files (gathered the way `spiral ci manifest` does) name
    // every frozen path family.
    let mut files: Vec<String> = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if matches!(name.as_str(), ".git" | "target" | "dist" | "node_modules") {
                    continue;
                }
                stack.push(path);
            } else if let Ok(relative) = path.strip_prefix(&root) {
                files.push(relative.to_string_lossy().to_string());
            }
        }
    }
    assert!(
        unresolved_identifiers(&factory.frozen.paths, &files).is_empty(),
        "every frozen path of the committed definition resolves: {files:?}"
    );
}

#[test]
fn an_unparsable_manifest_declares_nothing_so_everything_fails() {
    assert!(workspace_members("not toml at all [[").is_empty());
    assert!(workspace_members("").is_empty());
}

// ------------------------------------------------------------------ spans

#[test]
fn the_decision_spans_carry_the_classification_and_the_selection() {
    let ci = rules();
    let paths = [
        ".github/workflows/release.yml".to_string(), // allowlisted
        "docs/adr/0001.md".to_string(),
    ];
    let spans = decision_spans(
        Some(spiral_core::span::ItemRef {
            owner: "masoudghanbarii".into(),
            repo: "spiral".into(),
            issue: 118,
        }),
        Some(7),
        "2026-12-13T00:00:00Z",
        "v-test",
        &ci,
        &paths,
    );
    assert_eq!(spans.len(), 2);
    let (classified, selected) = (&spans[0], &spans[1]);
    // `ci_classified`: stage verify, source spiral, full audit trail.
    assert_eq!(classified.kind, "ci_classified");
    assert_eq!(classified.stage, Stage::Verify);
    assert_eq!(classified.source, "spiral");
    assert_eq!(classified.factory, "v-test");
    assert_eq!(
        classified
            .attrs
            .get("classification")
            .and_then(|v| v.as_str()),
        Some("mixed"),
        "the enforced classification after the allowlist fold"
    );
    assert!(
        classified
            .attrs
            .get("allowlist_hits")
            .and_then(|v| v.as_array())
            .map(|hits| hits.len() == 1)
            .unwrap_or(false),
        "the allowlist hit is in the record: {:?}",
        classified.attrs
    );
    // `ci_jobs_selected`: full CI with no skips.
    assert_eq!(selected.kind, "ci_jobs_selected");
    assert_eq!(selected.stage, Stage::Verify);
    assert_eq!(
        selected.attrs.get("full_ci").and_then(|v| v.as_bool()),
        Some(true)
    );
    // The selected jobs, read back plainly.
    let selected_jobs: Vec<String> = selected
        .attrs
        .get("selected")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    assert_eq!(selected_jobs.len(), 4, "full CI is four jobs");
    assert_ne!(
        selected.id, classified.id,
        "the two kinds do not share an id"
    );
}

#[test]
fn the_decision_spans_are_idempotent_and_differ_across_kind() {
    let ci = rules();
    let paths = ["docs/adr.md".to_string()];
    let one = decision_spans(None, None, "2026-12-13T00:00:00Z", "v-test", &ci, &paths);
    let two = decision_spans(None, None, "2026-12-13T00:00:00Z", "v-test", &ci, &paths);
    assert_eq!(one.len(), two.len());
    for (a, b) in one.iter().zip(two.iter()) {
        assert_eq!(a.id, b.id, "re-planning the same second appends nothing");
    }
    assert_ne!(one[0].id, one[1].id, "the two kinds do not share an id");
}

#[test]
fn a_config_only_selection_skips_the_suites_in_the_span() {
    let ci = rules();
    let paths = ["docs/adr/0001.md".to_string()];
    let spans = decision_spans(None, None, "2026-12-13T00:00:00Z", "v-test", &ci, &paths);
    let selected = &spans[1];
    let skipped: Vec<String> = selected
        .attrs
        .get("skipped")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    assert_eq!(skipped, vec!["integration_tests", "e2e_tests"]);
    assert_eq!(
        selected
            .attrs
            .get("post_merge_manifest_validation")
            .and_then(|v| v.as_bool()),
        Some(false)
    );
}

#[test]
fn a_manifest_selection_records_the_postmerge_arm() {
    let ci = rules();
    let paths = ["rust/crates/spiral-store/Cargo.toml".to_string()];
    let spans = decision_spans(None, None, "2026-12-13T00:00:00Z", "v-test", &ci, &paths);
    let selected = &spans[1];
    let skipped: Vec<String> = selected
        .attrs
        .get("skipped")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    assert!(skipped.is_empty(), "manifest-only runs every job");
    assert_eq!(
        selected
            .attrs
            .get("post_merge_manifest_validation")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
}

#[test]
fn the_postmerge_span_carries_the_verdict() {
    let ok = postmerge_span(None, None, "2026-12-13T00:00:00Z", "v-test", &[]);
    assert_eq!(ok.kind, "ci_postmerge_verified");
    assert_eq!(ok.stage, Stage::Verify);
    assert_eq!(ok.source, "spiral");
    let failed = postmerge_span(
        None,
        None,
        "2026-12-13T00:00:00Z",
        "v-test",
        &["crates/spiral-gone".to_string()],
    );
    assert_eq!(failed.kind, "ci_postmerge_failed");
    // The two kinds do not share an id, but the same verdict at the same
    // timestamp does — re-running the check appends nothing (ADR-0001 D4).
    assert_ne!(failed.id, ok.id);
    assert_eq!(
        failed.id,
        postmerge_span(
            None,
            None,
            "2026-12-13T00:00:00Z",
            "v-test",
            &["crates/spiral-gone".to_string()],
        )
        .id
    );
    assert_eq!(
        failed
            .attrs
            .get("unresolved_count")
            .and_then(|v| v.as_u64()),
        Some(1)
    );
}

#[test]
fn the_selector_arms_the_postmerge_check_on_manifest_touched() {
    // A manifest hiding inside an otherwise code-heavy diff still arms
    // the post-merge validation.
    assert!(manifest_touched(
        &rules(),
        &[
            "rust/crates/spiral-cli/src/main.rs".to_string(),
            "rust/Cargo.toml".to_string(),
        ]
    ));
    let mixed = plan(
        &rules(),
        &[
            "rust/crates/spiral-cli/src/main.rs".to_string(),
            "rust/Cargo.toml".to_string(),
        ],
    );
    assert_eq!(mixed.classification, Classification::Mixed);
    assert!(mixed.is_full_ci());
    assert!(mixed.post_merge_manifest_validation);
    // An explicit manifest-only classification always arms it, whatever
    // the `manifest_touched` argument says.
    let only = select_jobs(Classification::WorkspaceManifestOnly, false);
    assert!(only.post_merge_manifest_validation);
    assert!(FULL_CI_JOBS.iter().all(|job| only.selected.contains(job)));
}

#[test]
fn the_classification_and_job_names_serialise_snake_case() {
    let classification = serde_json::to_value(Classification::WorkspaceManifestOnly).unwrap();
    assert_eq!(classification, serde_json::json!("workspace_manifest_only"));
    let job = serde_json::to_value(CiJob::PostMergeManifestValidation).unwrap();
    assert_eq!(job, serde_json::json!("post_merge_manifest_validation"));
}
