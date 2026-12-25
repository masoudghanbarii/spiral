//! Regression tests for the image variant subsystem (issue #341).
//!
//! These tests cover:
//! - Schema validation: factory.toml parses with image_variants section,
//!   and `validate` rejects the malformed shapes
//! - Build-time checks: `validate_build_environment` / `check_all_variants`
//!   collect problems per variant through the caller-supplied probe
//!   (the probe itself — spawning `tool --version` — lives in spiral-cli,
//!   ADR-0001 D2)
//! - Variant resolution: `resolve_variant` finds variants by name from
//!   the factory definition (no hardcoded strings)
//! - Span metadata: `stamp_image_variant` adds the image attributes
//! - Version constraint parsing: `compare_versions` /
//!   `meets_version_constraint` edge cases, version-pinning and drift
//!   pitfalls

use spiral_core::factory::{Factory, ImageVariant, RequiredTool};
use spiral_core::image_variant::{
    check_all_variants, compare_versions, meets_version_constraint, resolve_variant,
    validate_build_environment, variant_names,
};
use spiral_core::runner::{run_started_span, stamp_image_variant};
use spiral_core::span::ItemRef;

/// Build a minimal factory for testing.
fn test_factory() -> Factory {
    let toml = r#"
schema = 1
trusted_authors = ["test-author"]

[modes]
verify = "on"
release = "shadow"
rollback = "shadow"
improve = "shadow"
intake = "off"
delivery = "shadow"
optimize = "shadow"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test-model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = []
"#;
    Factory::parse(toml).expect("test factory should parse")
}

/// Build minimal invariants for testing.
fn test_invariants() -> spiral_core::factory::Invariants {
    let toml = r#"
schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 60
runs_per_hour = 10
improve_max_open = 5

[frozen]
paths = []
"#;
    spiral_core::factory::Invariants::parse(toml).expect("test invariants should parse")
}

/// Build a factory with image variants.
fn factory_with_variants() -> Factory {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "slim".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![RequiredTool {
            name: "git".to_string(),
            min_version: Some(">=2.30".to_string()),
        }],
        deferred_tools: vec![RequiredTool {
            name: "cargo".to_string(),
            min_version: Some(">=1.70".to_string()),
        }],
    });
    factory
}

/// A probe that accepts every tool.
fn accept_all(_tool: &RequiredTool) -> Result<(), String> {
    Ok(())
}

/// A probe that rejects every tool, reporting the tool name.
fn reject_all(tool: &RequiredTool) -> Result<(), String> {
    Err(format!("tool '{}' not found", tool.name))
}

// ---------------------------------------------------------------------------
// Schema: parse + validation
// ---------------------------------------------------------------------------

#[test]
fn factory_without_image_variants_parses() {
    let factory = test_factory();
    assert!(factory.image_variants.is_empty());
}

#[test]
fn factory_with_image_variants_parses() {
    let toml = r#"
schema = 1
trusted_authors = ["test-author"]

[modes]
verify = "on"
release = "shadow"
rollback = "shadow"
improve = "shadow"
intake = "off"
delivery = "shadow"
optimize = "shadow"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test-model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = []

[[image_variants]]
name = "slim"
base_image = "ubuntu:22.04"

[[image_variants.required_tools]]
name = "git"
min_version = ">=2.30"

[[image_variants.deferred_tools]]
name = "cargo"
min_version = ">=1.70"
"#;
    let factory = Factory::parse(toml).expect("factory with image_variants should parse");
    assert_eq!(factory.image_variants.len(), 1);
    let variant = &factory.image_variants[0];
    assert_eq!(variant.name, "slim");
    assert_eq!(variant.base_image, "ubuntu:22.04");
    assert_eq!(variant.required_tools.len(), 1);
    assert_eq!(variant.required_tools[0].name, "git");
    assert_eq!(
        variant.required_tools[0].min_version.as_deref(),
        Some(">=2.30")
    );
    assert_eq!(variant.deferred_tools.len(), 1);
    assert_eq!(variant.deferred_tools[0].name, "cargo");
}

#[test]
fn factory_validation_accepts_valid_variants() {
    let factory = factory_with_variants();
    let result = spiral_core::factory::validate(&factory, &test_invariants());
    assert!(result.is_ok(), "unexpected errors: {:?}", result.err());
}

#[test]
fn factory_validation_rejects_empty_variant_name() {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![RequiredTool {
            name: "git".to_string(),
            min_version: None,
        }],
        deferred_tools: vec![],
    });

    let result = spiral_core::factory::validate(&factory, &test_invariants());
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("image_variants[0].name must not be empty")),
        "errors: {errors:?}"
    );
}

#[test]
fn factory_validation_rejects_duplicate_variant_names() {
    let mut factory = test_factory();
    for name in ["slim", "slim"] {
        factory.image_variants.push(ImageVariant {
            name: name.to_string(),
            base_image: "ubuntu:22.04".to_string(),
            required_tools: vec![RequiredTool {
                name: "git".to_string(),
                min_version: None,
            }],
            deferred_tools: vec![],
        });
    }

    let result = spiral_core::factory::validate(&factory, &test_invariants());
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors.iter().any(|e| e.contains("appears more than once")),
        "errors: {errors:?}"
    );
}

#[test]
fn factory_validation_rejects_empty_required_tools() {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "slim".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![],
        deferred_tools: vec![],
    });

    let result = spiral_core::factory::validate(&factory, &test_invariants());
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("must have at least one required_tool")),
        "errors: {errors:?}"
    );
}

#[test]
fn factory_validation_rejects_empty_base_image() {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "slim".to_string(),
        base_image: "".to_string(),
        required_tools: vec![RequiredTool {
            name: "git".to_string(),
            min_version: None,
        }],
        deferred_tools: vec![],
    });

    let result = spiral_core::factory::validate(&factory, &test_invariants());
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("base_image must not be empty")),
        "errors: {errors:?}"
    );
}

#[test]
fn factory_validation_rejects_empty_tool_name() {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "slim".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![RequiredTool {
            name: "  ".to_string(),
            min_version: None,
        }],
        deferred_tools: vec![RequiredTool {
            name: "".to_string(),
            min_version: None,
        }],
    });

    let result = spiral_core::factory::validate(&factory, &test_invariants());
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("required_tools[0] name must not be empty")),
        "errors: {errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("deferred_tools[0] name must not be empty")),
        "errors: {errors:?}"
    );
}

// ---------------------------------------------------------------------------
// Variant resolution (from the factory definition — no hardcoded names)
// ---------------------------------------------------------------------------

#[test]
fn resolve_variant_found() {
    let factory = factory_with_variants();
    let variant = resolve_variant(&factory, "slim").expect("slim should resolve");
    assert_eq!(variant.name, "slim");
    assert_eq!(variant.base_image, "ubuntu:22.04");
    assert_eq!(variant.required_tools.len(), 1);
}

#[test]
fn resolve_variant_not_found_lists_available() {
    let factory = factory_with_variants();
    let error = resolve_variant(&factory, "nonexistent").expect_err("must not resolve");
    assert!(error.contains("not found"), "error: {error}");
    assert!(error.contains("slim"), "error lists variants: {error}");
}

#[test]
fn variant_names_lists_every_declaration() {
    let mut factory = test_factory();
    for name in ["slim", "full"] {
        factory.image_variants.push(ImageVariant {
            name: name.to_string(),
            base_image: "ubuntu:22.04".to_string(),
            required_tools: vec![],
            deferred_tools: vec![],
        });
    }

    assert_eq!(variant_names(&factory), vec!["slim", "full"]);
}

// ---------------------------------------------------------------------------
// Build-time checks (through the caller-supplied probe)
// ---------------------------------------------------------------------------

#[test]
fn validate_build_environment_passes_when_every_tool_is_probed_ok() {
    let factory = factory_with_variants();
    let result = validate_build_environment(&factory, accept_all);
    assert!(result.is_ok());
}

#[test]
fn validate_build_environment_collects_every_problem() {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "slim".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![
            RequiredTool {
                name: "git".to_string(),
                min_version: None,
            },
            RequiredTool {
                name: "node".to_string(),
                min_version: None,
            },
        ],
        deferred_tools: vec![],
    });
    factory.image_variants.push(ImageVariant {
        name: "full".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![RequiredTool {
            name: "docker".to_string(),
            min_version: None,
        }],
        deferred_tools: vec![],
    });

    let errors = validate_build_environment(&factory, reject_all).expect_err("must fail");
    assert_eq!(errors.len(), 3, "every required tool reported: {errors:?}");
    // Deferred tools are never probed — only required ones.
    assert!(errors
        .iter()
        .all(|e| e.tool_name.as_deref() != Some("cargo")));
}

#[test]
fn check_all_variants_groups_problems_by_variant() {
    let mut factory = test_factory();
    factory.image_variants.push(ImageVariant {
        name: "slim".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![RequiredTool {
            name: "git".to_string(),
            min_version: None,
        }],
        deferred_tools: vec![],
    });
    factory.image_variants.push(ImageVariant {
        name: "full".to_string(),
        base_image: "ubuntu:22.04".to_string(),
        required_tools: vec![RequiredTool {
            name: "node".to_string(),
            min_version: None,
        }],
        deferred_tools: vec![],
    });

    let results = check_all_variants(&factory, reject_all);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].variant_name, "slim");
    assert!(!results[0].ok);
    assert_eq!(results[0].errors.len(), 1);
    assert_eq!(results[1].variant_name, "full");
    assert!(!results[1].ok);
}

#[test]
fn check_all_variants_is_empty_without_declarations() {
    let factory = test_factory();
    assert!(check_all_variants(&factory, reject_all).is_empty());
}

// ---------------------------------------------------------------------------
// Version constraints (pinning + drift pitfalls)
// ---------------------------------------------------------------------------

#[test]
fn compare_versions_ordering() {
    assert_eq!(compare_versions("1.2.3", "1.2.3"), 0);
    assert_eq!(compare_versions("0.0.0", "0.0.0"), 0);
    assert_eq!(compare_versions("1.2.3", "1.2.4"), -1);
    assert_eq!(compare_versions("1.2.3", "1.3.0"), -1);
    assert_eq!(compare_versions("1.2.3", "2.0.0"), -1);
    assert_eq!(compare_versions("0.9.9", "1.0.0"), -1);
    assert_eq!(compare_versions("1.2.4", "1.2.3"), 1);
    assert_eq!(compare_versions("2.0.0", "1.9.9"), 1);
    assert_eq!(compare_versions("1.10.0", "1.9.0"), 1);
}

#[test]
fn compare_versions_missing_components_are_zero() {
    assert_eq!(compare_versions("1.2", "1.2.0"), 0);
    assert_eq!(compare_versions("1.2.0", "1.2"), 0);
    assert_eq!(compare_versions("1.2.3", "1.2"), 1);
    assert_eq!(compare_versions("1.2", "1.2.3"), -1);
}

#[test]
fn meets_version_constraint_requires_the_minimum() {
    assert!(meets_version_constraint("1.2.3", ">=1.2.3"));
    assert!(meets_version_constraint("1.2.4", ">=1.2.3"));
    assert!(meets_version_constraint("2.0.0", ">=1.2.3"));
    assert!(!meets_version_constraint("1.2.2", ">=1.2.3"));
    assert!(!meets_version_constraint("1.2.0", ">=1.2.3"));

    // No operator: still means >=.
    assert!(meets_version_constraint("1.2.3", "1.2.3"));
    assert!(!meets_version_constraint("1.2.2", "1.2.3"));
}

#[test]
fn version_pinning_pitfall() {
    // Pinning to a minimum that does not exist yet: the constraint
    // still parses and compares correctly — nothing is silently skipped.
    assert!(!meets_version_constraint("1.2.3", ">=2.0.0"));
    assert!(meets_version_constraint("2.0.0", ">=2.0.0"));
    assert!(meets_version_constraint("2.0.1", ">=2.0.0"));
}

#[test]
fn version_drift_pitfall() {
    // Pitfall: the declared minimum drifts from what's actually needed.
    // If git 2.30 is declared but 2.31 is required, the check fails.
    assert!(!meets_version_constraint("2.30.0", ">=2.31.0"));
    assert!(meets_version_constraint("2.31.0", ">=2.30.0"));
}

// ---------------------------------------------------------------------------
// Span metadata
// ---------------------------------------------------------------------------

fn test_item() -> ItemRef {
    ItemRef {
        owner: "test-owner".to_string(),
        repo: "test-repo".to_string(),
        issue: 123,
    }
}

fn test_span() -> spiral_core::span::Span {
    run_started_span(
        &test_item(),
        1,
        "test-event",
        "test-action",
        &["model1".to_string()],
        "test-log",
        "2024-01-01T00:00:00Z",
        "test-factory",
        None,
        None,
        None,
        None,
        None,
    )
}

#[test]
fn stamp_image_variant_writes_both_attributes() {
    let mut span = test_span();
    assert!(!span.attrs.contains_key("image_variant_name"));
    assert!(!span.attrs.contains_key("image_compressed_size_bytes"));

    stamp_image_variant(&mut span, "slim", Some(1024));

    assert_eq!(span.attrs["image_variant_name"], serde_json::json!("slim"));
    assert_eq!(
        span.attrs["image_compressed_size_bytes"],
        serde_json::json!(1024)
    );
}

#[test]
fn stamp_image_variant_without_size_writes_only_the_name() {
    let mut span = test_span();
    stamp_image_variant(&mut span, "full", None);

    assert!(span.attrs.contains_key("image_variant_name"));
    assert!(!span.attrs.contains_key("image_compressed_size_bytes"));
    assert_eq!(span.attrs["image_variant_name"], serde_json::json!("full"));
}

#[test]
fn stamped_span_still_validates() {
    let mut span = test_span();
    stamp_image_variant(&mut span, "slim", Some(4096));
    assert!(
        span.validate().is_ok(),
        "stamped span must stay valid: {:?}",
        span.validate().err()
    );
}
