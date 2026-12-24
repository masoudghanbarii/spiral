//! spiral_core::version_registry — the runner image version registry
//! (issue #282), the pure half. The agent CLI version is pinned once
//! in a canonical [`VersionManifest`] and every runner image
//! definition (container images, cloud instance templates) carries the
//! same pinned version, so no deployment target can drift behind the
//! others — the drift that used to make model discovery silently
//! break when the CLI fell below a provider's minimum catalog
//! threshold. Names the runner image's baked artifact vocabulary the
//! companion of [`crate::runner_image`] (issue #197): there an image's
//! SDK pin and qualification; here the fleet-wide version pins,
//! the coordinated update walk over the deployment targets, and the
//! catalog-minimum startup checks.
//!
//! The pieces and their jobs:
//!
//!   - [`RunnerImage`] — one target's image definition with its own
//!     pinned CLI version;
//!   - [`VersionManifest`] — the canonical document: the pinned CLI
//!     version plus every image definition, parsed and validated from
//!     the manifest JSON the registry stores;
//!   - [`plan_coordinated_update`] / [`UpdateReport`] — the
//!     coordinated update walk: every target gets the new version, the
//!     report names exactly which targets updated and which failed
//!     (issue #282: never silently "succeed" past a missed target);
//!   - [`apply_update`] — the state fold that installs the report's
//!     outcome into the manifest;
//!   - [`catalog_check`] / [`CatalogCheck`] — the model catalog
//!     discovery check: the pinned CLI version below a provider's
//!     minimum for catalog availability is a warning at startup,
//!     before anything silently stops discovering models
//!     (`catalog_below_minimum`).
//!
//! Versions are `MAJOR.MINOR.PATCH` strings ordered numerically
//! component by component — never alphabetically (`0.10.0` > `0.9.0`).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The manifest file lives at
//! `<spiral home>/runner_images.json`, read by the CLI edge.

use serde::{Deserialize, Serialize};

// ------------------------------------------------------------- versions

/// Parse `MAJOR.MINOR.PATCH` into its components. Anything else — a
/// missing component, a non-numeric one, an empty string — is none.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut parts = text.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Numeric ordering of two `MAJOR.MINOR.PATCH` versions.
/// `(-1, 0, +1)` = `<`, `=`, `>`.
pub fn compare_versions(a: &str, b: &str) -> i32 {
    match (parse_version(a), parse_version(b)) {
        (Some(a), Some(b)) => match a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        },
        // Unparseable versions never claim an order.
        _ => 0,
    }
}

// ------------------------------------------------------------ manifest

/// One runner image definition (issue #282): a deployment target — a
/// container image, a cloud instance template — with the CLI version
/// it pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerImage {
    /// The image definition's identity (`linux-agent`, `macos-agent`).
    pub id: String,
    /// The target kind (`container`, `cloud-instance`).
    pub target: String,
    /// The image reference the runner launches (`registry/name:tag`).
    pub image: String,
    /// The CLI version this image definition pins.
    pub cli_version: String,
}

/// The canonical version manifest (issue #282): the pinned agent CLI
/// version plus every runner image definition. Serialised as the
/// `runner_images.json` JSON document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionManifest {
    /// The pinned CLI version for the whole registry.
    pub cli_version: String,
    /// Every runner image definition, each with its own pinned
    /// version. An empty list is a valid registry with no targets yet.
    #[serde(default)]
    pub images: Vec<RunnerImage>,
    /// The per-provider minimum CLI version for model catalog
    /// availability (`{"openai": "0.12.0"}`) — the discovery warning's
    /// thresholds.
    #[serde(default)]
    pub provider_minimums: std::collections::BTreeMap<String, String>,
}

/// Build a manifest programmatically (the tests' and the CLI's
/// constructor).
pub fn manifest(cli_version: &str, images: Vec<RunnerImage>) -> VersionManifest {
    VersionManifest {
        cli_version: cli_version.to_string(),
        images,
        provider_minimums: std::collections::BTreeMap::new(),
    }
}

/// Parse and validate a manifest document from JSON text. The whole
/// document must parse, every image must carry its id/target/image and
/// both the manifest's and each image's CLI version must be
/// `MAJOR.MINOR.PATCH` — a malformed pin is refused at the boundary,
/// never stored.
pub fn parse_manifest(text: &str) -> Result<VersionManifest, String> {
    let manifest: VersionManifest = serde_json::from_str(text)
        .map_err(|error| format!("the runner-image manifest is not valid JSON: {error}"))?;
    validate(&manifest)?;
    Ok(manifest)
}

/// Validate the manifest's invariants.
pub fn validate(manifest: &VersionManifest) -> Result<(), String> {
    let version = manifest.cli_version.trim();
    if parse_version(version).is_none() {
        return Err(format!(
            "the manifest's cli_version `{version}` is not MAJOR.MINOR.PATCH"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for image in &manifest.images {
        if image.id.trim().is_empty() {
            return Err("a runner image definition is missing its id".to_string());
        }
        if image.image.trim().is_empty() {
            return Err(format!(
                "the runner image `{}` is missing its image",
                image.id
            ));
        }
        if image.target.trim().is_empty() {
            return Err(format!(
                "the runner image `{}` is missing its target",
                image.id
            ));
        }
        if parse_version(&image.cli_version).is_none() {
            return Err(format!(
                "the runner image `{}` pins cli_version `{}` which is not MAJOR.MINOR.PATCH",
                image.id, image.cli_version
            ));
        }
        if !seen.insert(image.id.clone()) {
            return Err(format!(
                "the runner image id `{}` is declared twice",
                image.id
            ));
        }
    }
    Ok(())
}

/// Serialize the manifest to its JSON document.
pub fn write_manifest(manifest: &VersionManifest) -> String {
    serde_json::to_string_pretty(manifest).unwrap_or_else(|_| "{}".to_string())
}

// ------------------------------------------------- coordinated update

/// One coordinated update's per-target outcome (issue #282): a target
/// either updated or failed with its reason — a missed target is
/// reported, never silently skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    /// The new version the update walked to.
    pub new_version: String,
    /// The image ids that accepted the new version.
    pub updated: Vec<String>,
    /// The image ids that refused or failed, with the reason each.
    pub failed: Vec<(String, String)>,
}

impl UpdateReport {
    /// Whether every target updated. Only then may the manifest's
    /// canonical version move.
    pub fn complete(&self) -> bool {
        self.failed.is_empty()
    }
}

/// Plan the coordinated update of `image_ids` (or every image when the
/// list is empty) in `manifest` to `new_version`. Targets whose image
/// id is unknown are failed, not invented (issue #282: the report
/// names exactly what did not update).
pub fn plan_coordinated_update(
    manifest: &VersionManifest,
    image_ids: &[&str],
    new_version: &str,
) -> UpdateReport {
    let want = |id: &str| -> bool { image_ids.is_empty() || image_ids.contains(&id) };
    let mut report = UpdateReport {
        new_version: new_version.to_string(),
        updated: Vec::new(),
        failed: Vec::new(),
    };
    if parse_version(new_version).is_none() {
        report.failed.push((
            "*".to_string(),
            format!("`{new_version}` is not MAJOR.MINOR.PATCH"),
        ));
        return report;
    }
    for image in &manifest.images {
        if !want(&image.id) {
            report.failed.push((
                image.id.clone(),
                "not selected for this coordinated update".into(),
            ));
            continue;
        }
        report.updated.push(image.id.clone());
    }
    for id in image_ids {
        if !manifest.images.iter().any(|image| &image.id == id) {
            report
                .failed
                .push(((*id).to_string(), "no such image definition".into()));
        }
    }
    report
}

/// Apply an update report to the manifest (the state fold): every
/// updated target's pin moves to the report's version, and the
/// manifest's canonical version moves only when the update was
/// complete (issue #282: partial results are reported, never merged
/// silently into the canonical version).
pub fn apply_update(manifest: &VersionManifest, report: &UpdateReport) -> VersionManifest {
    let mut next = manifest.clone();
    for image in &mut next.images {
        if report.updated.iter().any(|id| id == &image.id) {
            image.cli_version = report.new_version.clone();
        }
    }
    if report.complete() && !report.updated.is_empty() {
        next.cli_version = report.new_version.clone();
    }
    next
}

// -------------------------------------------------- catalog discovery

/// The model catalog discovery check's verdict (issue #282): the
/// catalog availability the pinned CLI version implies for one
/// provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogCheck {
    /// The provider the minimum applies to.
    pub provider: String,
    /// The pinned CLI version that was checked.
    pub pinned: String,
    /// The provider's minimum CLI version for catalog availability.
    pub minimum: String,
    /// Whether the pinned version is at or above the minimum.
    pub ok: bool,
}

/// The startup check (issue #282): compare the registry's pinned CLI
/// version against the provider's minimum for model catalog
/// availability. `None` = fine (at or above the minimum, or either
/// version is unparsable — the check never invents an order it cannot
/// measure); `Some(check)` with `ok == false` is the warning the
/// startup wiring prints.
pub fn catalog_check(pinned: &str, provider: &str, minimum: &str) -> Option<CatalogCheck> {
    if parse_version(pinned).is_none() || parse_version(minimum).is_none() {
        return None;
    }
    Some(CatalogCheck {
        provider: provider.to_string(),
        pinned: pinned.to_string(),
        minimum: minimum.to_string(),
        ok: compare_versions(pinned, minimum) >= 0,
    })
}

/// The warning message for a below-minimum check, in the exact shape
/// the startup wiring prints: names the provider, the pinned version
/// and the minimum, and says what breaks (model catalog discovery).
pub fn catalog_warning(check: &CatalogCheck) -> String {
    format!(
        "warning: the pinned runner CLI version {} is below provider {}'s minimum {} for model \
         catalog discovery — discovery may silently miss models; update the runner images",
        check.pinned, check.provider, check.minimum
    )
}

/// The startup walk (issue #282): every provider whose minimum the
/// pinned CLI version falls below, as the warning strings the edge
/// prints — the model-catalog discovery break surfaces at startup,
/// before anything silently stops discovering models.
pub fn catalog_warnings(manifest: &VersionManifest) -> Vec<String> {
    manifest
        .provider_minimums
        .iter()
        .filter_map(|(provider, minimum)| {
            catalog_check(&manifest.cli_version, provider, minimum)
                .filter(|check| !check.ok)
                .map(|check| catalog_warning(&check))
        })
        .collect()
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> VersionManifest {
        manifest(
            "0.12.4",
            vec![
                RunnerImage {
                    id: "linux-agent".into(),
                    target: "container".into(),
                    image: "registry.spiral/runner:20261208".into(),
                    cli_version: "0.12.4".into(),
                },
                RunnerImage {
                    id: "macos-agent".into(),
                    target: "cloud-instance".into(),
                    image: "runner-template-42".into(),
                    cli_version: "0.12.4".into(),
                },
            ],
        )
    }

    #[test]
    fn versions_order_numerically_never_alphabetically() {
        assert_eq!(compare_versions("0.10.0", "0.9.0"), 1);
        assert_eq!(compare_versions("0.9.0", "0.10.0"), -1);
        assert_eq!(compare_versions("1.0.0", "1.0.0"), 0);
        assert_eq!(compare_versions("1.0.1", "1.0.0"), 1);
        assert_eq!(compare_versions("0.1.2", "0.1.10"), -1);
        assert_eq!(parse_version("0.12.4"), Some((0, 12, 4)));
        for bad in ["", "0.12", "0.12.4.1", "x.y.z", "  "] {
            assert_eq!(parse_version(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_manifest_parses_validates_and_refuses_malformed_pins() {
        let manifest = sample();
        let text = write_manifest(&manifest);
        let back = parse_manifest(&text).expect("round-trips");
        assert_eq!(back, manifest);

        // A malformed canonical pin is refused.
        let bad = r#"{"cli_version":"0.12","images":[]}"#;
        assert!(parse_manifest(bad).is_err());
        // A malformed per-image pin is refused.
        let bad = r#"{"cli_version":"0.12.4","images":[{"id":"a","target":"container",
            "image":"registry/a:1","cli_version":"x.1.2"}]}"#;
        assert!(parse_manifest(bad).is_err());
        // A duplicate id is refused.
        let bad = r#"{"cli_version":"0.12.4","images":[
            {"id":"a","target":"container","image":"registry/a:1","cli_version":"0.1.0"},
            {"id":"a","target":"container","image":"registry/b:1","cli_version":"0.1.0"}]}"#;
        assert!(parse_manifest(bad).is_err());
        // A missing image reference is refused.
        let bad = r#"{"cli_version":"0.12.4","images":[{"id":"a","target":"container",
            "image":"","cli_version":"0.1.0"}]}"#;
        assert!(parse_manifest(bad).is_err());
    }

    #[test]
    fn a_coordinated_update_moves_every_target_or_reports_the_partial() {
        let manifest = sample();
        // All targets: complete, canonical version moves.
        let report = plan_coordinated_update(&manifest, &[], "0.13.0");
        assert!(report.complete(), "{report:?}");
        assert_eq!(report.updated, vec!["linux-agent", "macos-agent"]);
        let advanced = apply_update(&manifest, &report);
        assert_eq!(advanced.cli_version, "0.13.0");
        for image in &advanced.images {
            assert_eq!(image.cli_version, "0.13.0", "{} drifted", image.id);
        }
        // One target: partial — the other is reported as not updated
        // (issue #282: no silent "success" past a missed target).
        let report = plan_coordinated_update(&manifest, &["linux-agent"], "0.13.0");
        assert!(!report.complete());
        assert_eq!(report.updated, vec!["linux-agent"]);
        assert_eq!(
            report.failed,
            vec![(
                "macos-agent".to_string(),
                "not selected for this coordinated update".into()
            )]
        );
        let partial = apply_update(&manifest, &report);
        assert_eq!(partial.images[0].cli_version, "0.13.0");
        assert_eq!(
            partial.images[1].cli_version, "0.12.4",
            "the missed target kept its pin"
        );
        assert_eq!(
            partial.cli_version, "0.12.4",
            "the canonical version never moves on a partial"
        );
        // An unknown target and a malformed version are failures, not inventions.
        let report = plan_coordinated_update(&manifest, &["ghost"], "0.13.0");
        assert!(!report.complete());
        assert!(report.updated.is_empty());
        assert!(report
            .failed
            .iter()
            .any(|(id, reason)| id == "ghost" && reason.contains("no such image definition")));
        let report = plan_coordinated_update(&manifest, &[], "0.13");
        assert!(!report.complete());
        assert!(report.updated.is_empty());
    }

    #[test]
    fn the_catalog_check_warns_only_below_the_minimum() {
        let check = catalog_check("0.11.2", "openai", "0.12.0").expect("both parse");
        assert!(!check.ok);
        assert!(catalog_warning(&check).contains("0.11.2"));
        assert!(catalog_warning(&check).contains("openai"));
        assert!(catalog_warning(&check).contains("catalog"));
        let check = catalog_check("0.12.0", "openai", "0.12.0").expect("both parse");
        assert!(check.ok, "at the minimum is fine");
        assert!(
            catalog_check("0.13.4", "openai", "0.12.0")
                .expect("both parse")
                .ok
        );
        // Unparseable pins never invent an order.
        assert!(catalog_check("x.1.0", "openai", "0.12.0").is_none());
        assert!(catalog_check("0.12.0", "openai", "").is_none());
    }

    #[test]
    fn the_startup_walk_warns_for_every_provider_the_pin_falls_below() {
        let mut registry = sample();
        registry
            .provider_minimums
            .insert("openai".into(), "0.11.0".into());
        registry
            .provider_minimums
            .insert("anthropic".into(), "0.13.0".into());
        let warnings = catalog_warnings(&registry);
        assert_eq!(
            warnings.len(),
            1,
            "only the below provider warns: {warnings:?}"
        );
        assert!(warnings[0].contains("anthropic"));
        assert!(warnings[0].contains("0.12.4"));
        assert!(warnings[0].contains("0.13.0"));
        assert!(warnings[0].contains("catalog"));
        // At or above every minimum: no warnings.
        registry.cli_version = "0.13.1".into();
        assert!(catalog_warnings(&registry).is_empty());
        // An unparsable threshold is skipped, never guessed.
        registry.cli_version = "0.12.4".into();
        registry
            .provider_minimums
            .insert("weird".into(), "v1".into());
        assert_eq!(catalog_warnings(&registry).len(), 1);
    }
}
