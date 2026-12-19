//! spiral_core::image_variant — container image variant management
//! (issue #341). Pure domain logic: version-constraint comparison,
//! variant resolution, and the shape of a build-environment check.
//!
//! The actual tool-presence probing (spawning `tool --version`) lives
//! in `spiral-cli` — this crate stays pure (ADR-0001 D2), so the check
//! takes a *checker callback* the caller supplies instead of spawning
//! anything itself.

use crate::factory::{Factory, ImageVariant, RequiredTool};

/// One problem found during image variant validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantError {
    /// The variant name this error refers to.
    pub variant_name: String,
    /// The tool name this error refers to (if applicable).
    pub tool_name: Option<String>,
    /// A description of the problem.
    pub message: String,
}

/// A build-environment check result for one variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantCheckResult {
    /// The variant name.
    pub variant_name: String,
    /// Whether the check passed.
    pub ok: bool,
    /// Problems found (empty when ok).
    pub errors: Vec<VariantError>,
}

/// Probe one tool in the build environment: `Ok(())` when the tool is
/// present and meets its constraint, `Err` with the description of the
/// problem otherwise. The caller supplies this (it spawns the process —
/// that lives in `spiral-cli`, not here).
pub fn probe_tool<F>(tool: &RequiredTool, probe: &F) -> Result<(), String>
where
    F: Fn(&RequiredTool) -> Result<(), String>,
{
    probe(tool)
}

/// Validate the image variants declared in a factory definition against
/// the current build environment. For each declared variant every
/// required tool is handed to `probe`; the first problem per tool is
/// collected and reported. Deferred tools are never probed — they are
/// installed on demand at runtime, not required at build time.
///
/// Returns `Ok(())` when every required tool passed, or `Err` with all
/// problems found (one report, not fail-fast).
pub fn validate_build_environment<F>(
    factory: &Factory,
    probe: F,
) -> Result<(), Vec<VariantError>>
where
    F: Fn(&RequiredTool) -> Result<(), String>,
{
    let mut errors = Vec::new();

    for variant in &factory.image_variants {
        for tool in &variant.required_tools {
            if let Err(e) = probe(tool) {
                errors.push(VariantError {
                    variant_name: variant.name.clone(),
                    tool_name: Some(tool.name.clone()),
                    message: e,
                });
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Check all image variants and return per-variant results — the same
/// problems `validate_build_environment` reports, grouped by the
/// variant they belong to.
pub fn check_all_variants<F>(factory: &Factory, probe: F) -> Vec<VariantCheckResult>
where
    F: Fn(&RequiredTool) -> Result<(), String>,
{
    let all_errors = validate_build_environment(factory, probe).err().unwrap_or_default();

    factory
        .image_variants
        .iter()
        .map(|variant| {
            let errors: Vec<VariantError> = all_errors
                .iter()
                .filter(|e| e.variant_name == variant.name)
                .cloned()
                .collect();

            VariantCheckResult {
                variant_name: variant.name.clone(),
                ok: errors.is_empty(),
                errors,
            }
        })
        .collect()
}

/// Resolve an image variant by name from the factory definition.
/// Returns the variant if found, or an error listing available variants.
pub fn resolve_variant<'a>(factory: &'a Factory, name: &str) -> Result<&'a ImageVariant, String> {
    factory.resolve_image_variant(name)
}

/// Get the names of all declared image variants.
pub fn variant_names(factory: &Factory) -> Vec<&str> {
    factory.image_variant_names()
}

/// Check if an actual version meets a minimum version constraint.
/// The constraint format is ">=X.Y.Z" or just "X.Y.Z" (meaning >=X.Y.Z).
pub fn meets_version_constraint(actual: &str, constraint: &str) -> bool {
    let constraint_version = constraint.strip_prefix(">=").unwrap_or(constraint);
    compare_versions(actual, constraint_version) >= 0
}

/// Compare two version strings (e.g., "1.2.3" vs "1.2.4").
/// Returns -1 if a < b, 0 if a == b, 1 if a > b.
/// Missing components are treated as 0, so "1.2" == "1.2.0".
pub fn compare_versions(a: &str, b: &str) -> i32 {
    let a_parts: Vec<u32> = a
        .split('.')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let b_parts: Vec<u32> = b
        .split('.')
        .filter_map(|s| s.trim().parse().ok())
        .collect();

    let max_len = a_parts.len().max(b_parts.len());

    for i in 0..max_len {
        let a_val = a_parts.get(i).copied().unwrap_or(0);
        let b_val = b_parts.get(i).copied().unwrap_or(0);

        if a_val < b_val {
            return -1;
        }
        if a_val > b_val {
            return 1;
        }
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::ImageVariant;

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

    /// A probe that accepts everything.
    fn accept_all<'a>(_tool: &'a RequiredTool) -> Result<(), String> {
        Ok(())
    }

    /// A probe that rejects everything.
    fn reject_all<'a>(tool: &'a RequiredTool) -> Result<(), String> {
        Err(format!("tool '{}' not found", tool.name))
    }

    #[test]
    fn test_compare_versions() {
        assert_eq!(compare_versions("1.2.3", "1.2.3"), 0);
        assert_eq!(compare_versions("1.2.3", "1.2.4"), -1);
        assert_eq!(compare_versions("1.2.4", "1.2.3"), 1);
        assert_eq!(compare_versions("2.0.0", "1.9.9"), 1);
        assert_eq!(compare_versions("1.10.0", "1.9.0"), 1);
    }

    #[test]
    fn test_compare_versions_different_lengths() {
        // Missing components are treated as 0.
        assert_eq!(compare_versions("1.2", "1.2.0"), 0);
        assert_eq!(compare_versions("1.2.0", "1.2"), 0);
        assert_eq!(compare_versions("1.2.3", "1.2"), 1);
        assert_eq!(compare_versions("1.2", "1.2.3"), -1);
    }

    #[test]
    fn test_meets_version_constraint() {
        assert!(meets_version_constraint("1.2.3", ">=1.2.3"));
        assert!(meets_version_constraint("1.2.4", ">=1.2.3"));
        assert!(!meets_version_constraint("1.2.2", ">=1.2.3"));
        assert!(meets_version_constraint("2.0.0", ">=1.9.9"));
    }

    #[test]
    fn test_resolve_variant() {
        let mut factory = test_factory();
        factory.image_variants.push(ImageVariant {
            name: "slim".to_string(),
            base_image: "ubuntu:22.04".to_string(),
            required_tools: vec![RequiredTool {
                name: "git".to_string(),
                min_version: Some(">=2.30".to_string()),
            }],
            deferred_tools: vec![],
        });

        assert!(resolve_variant(&factory, "slim").is_ok());
        assert!(resolve_variant(&factory, "nonexistent").is_err());
    }

    #[test]
    fn test_variant_names() {
        let mut factory = test_factory();
        factory.image_variants.push(ImageVariant {
            name: "slim".to_string(),
            base_image: "ubuntu:22.04".to_string(),
            required_tools: vec![],
            deferred_tools: vec![],
        });
        factory.image_variants.push(ImageVariant {
            name: "full".to_string(),
            base_image: "ubuntu:22.04".to_string(),
            required_tools: vec![],
            deferred_tools: vec![],
        });

        let names = variant_names(&factory);
        assert_eq!(names, vec!["slim", "full"]);
    }

    #[test]
    fn test_validate_build_environment_all_pass() {
        let factory = test_factory();
        let result = validate_build_environment(&factory, accept_all);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_build_environment_all_fail() {
        let mut factory = test_factory();
        factory.image_variants.push(ImageVariant {
            name: "slim".to_string(),
            base_image: "ubuntu:22.04".to_string(),
            required_tools: vec![RequiredTool {
                name: "git".to_string(),
                min_version: Some(">=2.30".to_string()),
            }],
            deferred_tools: vec![],
        });

        let result = validate_build_environment(&factory, reject_all);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].variant_name, "slim");
        assert_eq!(errors[0].tool_name.as_deref(), Some("git"));
    }

    #[test]
    fn test_check_all_variants_groups_by_variant() {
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
}
