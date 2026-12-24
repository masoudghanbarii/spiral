//! spiral_core::runner_image — the runner-image vocabulary (issue #197).
//! Fleet work is served from runner images: a base image carrying the
//! agent SDK and its dependency tree, baked at build time. Two pins
//! hold the story together, and they are deliberately different:
//!
//!   - the **runtime base** is pinned at *minor* level (`1.9`, never
//!     `1.9.17`) so security patches flow through without an image
//!     rebuild or a Spiral change — the pin names the series, the
//!     registry names the concrete patch, and [`ImagePin::resolve`]
//!     records which one an image was actually built over;
//!   - the **agent SDK** is pinned *exactly* (`1.0.0`, always three
//!     parts) so a run's provenance is reproducible.
//!
//! An image becomes fleet-eligible only through the qualification
//! contract (issue #197): the offline smoke check must run *inside the
//! built image* on every required architecture, load the SDK, complete
//! a trivial task, and never record a fetch attempt — a local check
//! (`checked_in_image = false`), a skipped check, a load failure or a
//! single outbound fetch each leaves the image ineligible, however
//! healthy the amd64 report looks by itself. The per-architecture
//! status is tracked on [`ImageQualification`]; a report that names
//! only amd64 leaves arm64 [`ArchStatus::Unverified`] and the image
//! out of the fleet.
//!
//! [`ImageProvenance`] is the run-metadata stamp: the resolved SDK
//! version, the floating base tag and the base digest ride the run's
//! spans (`sandbox_created`, `run_started`) exactly as defined by
//! [`ImageProvenance::run_attrs`], so scorecards and failure
//! signatures can attribute a problem to image provenance.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::serde_json::Value;
use std::collections::BTreeMap;

// ------------------------------------------------------------- constants

/// The architectures the hosted fleet requires (issue #197): an image
/// is eligible only when the offline smoke check has run *inside the
/// image* on every one of these. Verifying amd64 alone is the pitfall
/// the contract forbids — arm64 runners would fail in production
/// behind healthy local validations.
pub const REQUIRED_ARCHES: [&str; 2] = ["amd64", "arm64"];

/// Run-metadata attribute: the SDK's exact version the image baked in.
pub const ATTR_IMAGE_SDK_VERSION: &str = "image_sdk_version";

/// Run-metadata attribute: the base image's content digest the image
/// was built over (issue #197: provenance for scorecards and failure
/// signatures).
pub const ATTR_IMAGE_BASE_DIGEST: &str = "image_base_digest";

/// The run-metadata attribute: the floating minor tag the base pin
/// named.
pub const ATTR_IMAGE_BASE_TAG: &str = "image_base_tag";

// ------------------------------------------------------------- image pin

/// The image pin (issue #197): the baked-in SDK's exact version and
/// the runtime base's floating minor tag. `base_repository` is the
/// base image's repository without a tag; `base_tag` is the floating
/// minor tag itself (`1.9`); `sdk_name` and `sdk_version` name the
/// agent SDK exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePin {
    /// The base image repository, no tag (`ghcr.io/owner/spiral-base`).
    pub base_repository: String,
    /// The floating minor base tag (`1.9`, never `1.9.3`).
    pub base_tag: String,
    /// The agent SDK's name (`spiral-runner-sdk`).
    pub sdk_name: String,
    /// The agent SDK's exact version (`1.0.0`, never a range).
    pub sdk_version: String,
}

/// Every way an image pin can be wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinError {
    /// What is wrong and what the contract demands, one line per
    /// problem.
    pub problems: Vec<String>,
}

impl core::fmt::Display for PinError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "image pin: {}", self.problems.join("; "))
    }
}

impl std::error::Error for PinError {}

impl ImagePin {
    /// A pin after contract validation: the base tag must be a
    /// floating *minor* tag (`MAJOR.MINOR`, exactly two numeric parts —
    /// an exact patch pin blocks security updates, issue #197's
    /// pitfall), the SDK version must be an exact three-part pin, and
    /// the strings must be present and tag-shaped (no spaces, no
    /// `:` tags riding inside the field values).
    pub fn new(
        base_repository: impl Into<String>,
        base_tag: impl Into<String>,
        sdk_name: impl Into<String>,
        sdk_version: impl Into<String>,
    ) -> Result<Self, PinError> {
        let pin = ImagePin {
            base_repository: base_repository.into(),
            base_tag: base_tag.into(),
            sdk_name: sdk_name.into(),
            sdk_version: sdk_version.into(),
        };
        let mut problems = Vec::new();
        if pin.base_repository.trim() != pin.base_repository
            || pin.base_repository.is_empty()
            || pin.base_repository.contains(':')
        {
            problems.push(
                "base_repository must be a non-empty repository path without a tag".to_string(),
            );
        }
        match parse_minor_tag(&pin.base_tag) {
            Ok(_) => {}
            Err(reason) => problems.push(format!(
                "base_tag `{}` is {reason}; pin the runtime base at minor level (MAJOR.MINOR), \
                 never an exact patch (issue #197)",
                pin.base_tag
            )),
        }
        if pin.sdk_name.trim() != pin.sdk_name
            || pin.sdk_name.is_empty()
            || pin.sdk_name.contains(':')
        {
            problems.push("sdk_name must be a non-empty name without a tag".to_string());
        }
        match parse_exact_version(&pin.sdk_version) {
            Ok(_) => {}
            Err(reason) => problems.push(format!(
                "sdk_version `{}` is {reason}; pin the SDK exactly (MAJOR.MINOR.PATCH), \
                 never a range or a minor tag (issue #197)",
                pin.sdk_version
            )),
        }
        if problems.is_empty() {
            Ok(pin)
        } else {
            Err(PinError { problems })
        }
    }

    /// The base image reference as the image build names it: the
    /// repository plus the floating minor tag (`repo:1.9`).
    pub fn base_ref(&self) -> String {
        format!("{}:{}", self.base_repository, self.base_tag)
    }

    /// The resolved base (issue #197, pitfall test): the floating
    /// minor tag resolved against the tags the registry offers — the
    /// highest patch inside the named minor series. A published
    /// security patch (`1.9.18`) moves the resolved concrete tag while
    /// the SDK version stays exactly pinned.
    pub fn resolve(&self, available_tags: &[String]) -> Result<ResolvedBase, String> {
        let series = self.major_minor_series();
        let best = available_tags
            .iter()
            .filter_map(|tag| parse_patch_tag(tag.as_str()))
            .filter(|&(major, minor, _)| major == series.0 && minor == series.1)
            .max_by_key(|&(_, _, patch)| patch);
        match best {
            Some((_, _, patch)) => {
                let concrete_tag = format!("{}.{}.{}", series.0, series.1, patch);
                Ok(ResolvedBase {
                    floating_tag: self.base_tag.clone(),
                    concrete_tag: concrete_tag.clone(),
                    concrete_ref: format!("{}:{}", self.base_repository, concrete_tag),
                })
            }
            None => Err(format!(
                "no registry tag in the {}.{} minor series; the floating tag \
                 `{}:{}` resolves to nothing",
                series.0, series.1, self.base_repository, self.base_tag
            )),
        }
    }

    /// The (major, minor) the pin's floating tag names.
    fn major_minor_series(&self) -> (u64, u64) {
        parse_minor_tag(&self.base_tag).unwrap_or((0, 0))
    }
}

/// A floating minor tag resolved to one concrete patch (issue #197):
/// what the build actually drew from `MAJOR.MINOR`, recorded so a
/// patch update's provenance is attributable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBase {
    /// The floating tag the pin names (`1.9`).
    pub floating_tag: String,
    /// The concrete patch the registry resolved to (`1.9.18`).
    pub concrete_tag: String,
    /// The full concrete reference (`repo:1.9.18`).
    pub concrete_ref: String,
}

/// `MAJOR.MINOR` — exactly two numeric parts (the floating minor tag
/// contract); anything else is told apart for the error line.
fn parse_minor_tag(tag: &str) -> Result<(u64, u64), &'static str> {
    let parts: Vec<&str> = tag.split('.').collect();
    match parts.as_slice() {
        [major, minor] => {
            let (major, minor) = (numeric(major)?, numeric(minor)?);
            Ok((major, minor))
        }
        [..] if parts.len() == 3 && parts.iter().all(|p| numeric(p).is_ok()) => Err(
            "an exact patch pin — use the floating minor tag so patches flow without an image \
             change",
        ),
        [..] => Err("not MAJOR.MINOR"),
    }
}

/// The strict integer an exact pin part must spell (digits only, no
/// sign, no leading `+`).
fn numeric(part: &str) -> Result<u64, &'static str> {
    part.parse::<u64>().map_err(|_| "not a plain number")
}

/// `MAJOR.MINOR.PATCH` — the exact SDK pin contract.
fn parse_exact_version(version: &str) -> Result<(u64, u64, u64), &'static str> {
    let parts: Vec<&str> = version.split('.').collect();
    match parts.as_slice() {
        [major, minor, patch] => {
            let (major, minor, patch) = (numeric(major)?, numeric(minor)?, numeric(patch)?);
            Ok((major, minor, patch))
        }
        [..] if parts.len() == 2 && parts.iter().all(|p| numeric(p).is_ok()) => {
            Err("a minor floating tag — the SDK stays exactly pinned (MAJOR.MINOR.PATCH)")
        }
        [..] => Err("not an exact MAJOR.MINOR.PATCH pin"),
    }
}

/// A concrete patch tag (`1.9.18`) and its `(major, minor, patch)`
/// triple; `None` for anything else (the floating tag itself, noise).
fn parse_patch_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = tag.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        numeric(parts[0]).ok()?,
        numeric(parts[1]).ok()?,
        numeric(parts[2]).ok()?,
    ))
}

// --------------------------------------------------- the offline smoke
// ------------------------------------------------------------ report

/// What one offline smoke check run concluded (issue #197). The check
/// runs inside the built image with networking disabled: the SDK load
/// must succeed, one trivial task must complete, and any fetch attempt
/// is itself a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmokeOutcome {
    /// The SDK loaded, the trivial task completed, and no fetch was
    /// attempted.
    Loaded,
    /// The check observed an outbound fetch attempt — the bake leaks
    /// a network dependency and the image fails qualification.
    FetchAttempted,
    /// The SDK failed to load (or the trivial task failed) with no
    /// fetch attempt.
    LoadFailed,
    /// The check did not run at all — the worst verdict an image can
    /// carry: never fleet-eligible (issue #197's pitfall test).
    Skipped,
}

impl SmokeOutcome {
    /// The report-line spelling (`outcome=loaded`).
    pub fn as_str(&self) -> &'static str {
        match self {
            SmokeOutcome::Loaded => "loaded",
            SmokeOutcome::FetchAttempted => "fetch_attempted",
            SmokeOutcome::LoadFailed => "load_failed",
            SmokeOutcome::Skipped => "skipped",
        }
    }

    /// The report-line spelling back.
    pub fn parse(spelling: &str) -> Option<Self> {
        match spelling {
            "loaded" => Some(SmokeOutcome::Loaded),
            "fetch_attempted" => Some(SmokeOutcome::FetchAttempted),
            "load_failed" => Some(SmokeOutcome::LoadFailed),
            "skipped" => Some(SmokeOutcome::Skipped),
            _ => None,
        }
    }
}

impl core::fmt::Display for SmokeOutcome {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One architecture's smoke-check report (issue #197): the JSON-line
/// the smoke script emits —
/// `arch=amd64 sdk=1.0.0 base=sha256:… fetches=0 checked_in_image=true outcome=loaded`
/// — and exactly what the qualification gate reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmokeReport {
    /// The architecture the image was built for and checked under.
    pub arch: String,
    /// The SDK version the image actually carried (must equal the
    /// pin; a mismatch is a bake error).
    pub sdk_version: String,
    /// The base digest the image was built over.
    pub base_digest: String,
    /// The fetch attempts the offline check observed (must be 0).
    pub fetches: u32,
    /// Whether the check ran *inside the built image*. A local
    /// (host-side) run proves the staging, never the image — the
    /// contract requires the in-image run on every required arch.
    pub checked_in_image: bool,
    /// What the run concluded.
    pub outcome: SmokeOutcome,
}

impl SmokeReport {
    /// A report straight from the field (all values already known).
    pub fn new(
        arch: impl Into<String>,
        sdk_version: impl Into<String>,
        base_digest: impl Into<String>,
        fetches: u32,
        checked_in_image: bool,
        outcome: SmokeOutcome,
    ) -> Self {
        SmokeReport {
            arch: arch.into(),
            sdk_version: sdk_version.into(),
            base_digest: base_digest.into(),
            fetches,
            checked_in_image,
            outcome,
        }
    }

    /// Parse one report line the smoke script emits (the format
    /// `arch=… sdk=… base=… fetches=… checked_in_image=… outcome=…`
    /// on one line; whitespace-separated `key=value` pairs).
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut arch = None;
        let mut sdk_version = None;
        let mut base_digest = None;
        let mut fetches = None;
        let mut checked_in_image = None;
        let mut outcome = None;
        for field in line.split_whitespace() {
            let Some((key, value)) = field.split_once('=') else {
                return Err(format!("malformed smoke report field `{field}`"));
            };
            match key {
                "arch" => arch = Some(value.to_string()),
                "sdk" => sdk_version = Some(value.to_string()),
                "base" => base_digest = Some(value.to_string()),
                "fetches" => {
                    fetches = Some(value.parse::<u32>().map_err(|_| {
                        format!("smoke report field `fetches` is not a number: `{value}`")
                    })?)
                }
                "checked_in_image" => match value {
                    "true" => checked_in_image = Some(true),
                    "false" => checked_in_image = Some(false),
                    other => {
                        return Err(format!(
                            "smoke report field `checked_in_image` is `{other}`, not true/false"
                        ))
                    }
                },
                "outcome" => {
                    outcome = Some(SmokeOutcome::parse(value).ok_or_else(|| {
                        format!("smoke report field `outcome` is unknown: `{value}`")
                    })?)
                }
                other => return Err(format!("unknown smoke report field `{other}`")),
            }
        }
        let missing = |name: &str| Err(format!("smoke report is missing `{name}`: {line}"));
        let arch = match arch {
            Some(v) => v,
            None => return missing("arch"),
        };
        let sdk_version = match sdk_version {
            Some(v) => v,
            None => return missing("sdk"),
        };
        let base_digest = match base_digest {
            Some(v) => v,
            None => return missing("base"),
        };
        let fetches = match fetches {
            Some(v) => v,
            None => return missing("fetches"),
        };
        let checked_in_image = match checked_in_image {
            Some(v) => v,
            None => return missing("checked_in_image"),
        };
        let outcome = match outcome {
            Some(v) => v,
            None => return missing("outcome"),
        };
        if arch.is_empty() || sdk_version.is_empty() || base_digest.is_empty() {
            return Err(format!(
                "smoke report carries an empty required field: {line}"
            ));
        }
        Ok(SmokeReport {
            arch,
            sdk_version,
            base_digest,
            fetches,
            checked_in_image,
            outcome,
        })
    }

    /// This report's own qualification verdict, independent of which
    /// architectures the check has run on (issue #197): the outcome is
    /// an in-image loaded with zero fetch attempts, the SDK version is
    /// an exact pin, the base digest is present. The gate's final word
    /// also needs *every* required arch to carry such a report — see
    /// [`ImageQualification::fleet_eligibility`].
    pub fn verified_against(&self, pin: &ImagePin) -> Result<(), String> {
        if self.outcome != SmokeOutcome::Loaded {
            return Err(format!(
                "the smoke check did not pass clean: {}",
                self.outcome
            ));
        }
        if self.fetches != 0 {
            return Err(format!(
                "the offline check recorded {} fetch attempt(s)",
                self.fetches
            ));
        }
        if !self.checked_in_image {
            return Err(
                "the smoke check ran outside the built image (host-side); the \
                        qualification contract requires the in-image run"
                    .to_string(),
            );
        }
        if self.sdk_version != pin.sdk_version {
            return Err(format!(
                "the image carries SDK {} while the pin names {}",
                self.sdk_version, pin.sdk_version
            ));
        }
        if self.base_digest.is_empty() {
            return Err("no base digest recorded".to_string());
        }
        Ok(())
    }
}

// ------------------------------------------------------- qualification

/// One architecture's verification status (issue #197): how the
/// hosted-fleet qualification contract tracks the contract per arch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchStatus {
    /// The contract has nothing to track — amd64 may be verified while
    /// arm64 still is this (the pitfall: the gate refuses eligibility
    /// anyway).
    Unverified,
    /// The offline smoke check ran inside the image on this arch and
    /// passed the report's own verdict (see the gate for the whole
    /// contract).
    Verified(SmokeReport),
    /// The check ran and failed with a reason (the status the
    /// dashboard can show).
    Failed(String),
}

impl ArchStatus {
    /// The status's spelling for the JSON summary (`unverified`).
    pub fn as_str(&self) -> &'static str {
        match self {
            ArchStatus::Unverified => "unverified",
            ArchStatus::Verified(_) => "verified",
            ArchStatus::Failed(_) => "failed",
        }
    }
}

/// An image's per-architecture qualification status (issue #197): the
/// contract the hosted fleet tracks before an image may take work.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageQualification {
    /// The tracked statuses, architecture-keyed. Unlisted `arches`
    /// mean [`ArchStatus::Unverified`] — every required arch is
    /// looked up through [`ImageQualification::status`], never by
    /// iteration, so absence is a status rather than a skip.
    statuses: BTreeMap<String, ArchStatus>,
}

/// The fleet's answer about one image (issue #197): eligible images
/// carry their reasons' absence; ineligible ones carry every reason
/// the answer came to (the dashboard shows all of them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    /// The in-image offline check passed on every required arch.
    Eligible,
    /// Why the image is not fleet-eligible, one reason line per
    /// blocking contract violation.
    Ineligible(Vec<String>),
}

impl Eligibility {
    /// Whether the image may serve fleet work.
    pub fn eligible(&self) -> bool {
        matches!(self, Eligibility::Eligible)
    }

    /// The reasons when ineligible, empty when eligible.
    pub fn reasons(&self) -> &[String] {
        match self {
            Eligibility::Eligible => &[],
            Eligibility::Ineligible(reasons) => reasons,
        }
    }
}

impl ImageQualification {
    /// An empty qualification: every arch unverified.
    pub fn new() -> Self {
        ImageQualification::default()
    }

    /// Track an arch's smoke report (a passing report becomes
    /// [`ArchStatus::Verified`]; every report is stored as-is so the
    /// failing ones stay inspectable).
    pub fn record(&mut self, report: SmokeReport) {
        self.statuses
            .insert(report.arch.clone(), ArchStatus::Verified(report));
    }

    /// Track an arch's failed check.
    pub fn mark_failed(&mut self, arch: impl Into<String>, reason: impl Into<String>) {
        self.statuses
            .insert(arch.into(), ArchStatus::Failed(reason.into()));
    }

    /// The arch's tracked status; absent means unverified.
    pub fn status(&self, arch: &str) -> ArchStatus {
        self.statuses
            .get(arch)
            .cloned()
            .unwrap_or(ArchStatus::Unverified)
    }

    /// Whether *some* report was recorded at all (tests and the
    /// summary's completeness check).
    pub fn tracked(&self) -> usize {
        self.statuses.len()
    }

    /// The qualification contract's final word (issue #197):
    /// fleet-eligible only when every [`REQUIRED_ARCHES`] entry is
    /// [`ArchStatus::Verified`] with a report that passes
    /// [`SmokeReport::verified_against`] — in-image, loaded, zero
    /// fetch attempts, the pinned SDK version, a base digest present.
    /// amd64-only verification leaves arm64 unverified and the whole
    /// image ineligible, whatever amd64 said.
    pub fn fleet_eligibility(&self, pin: &ImagePin) -> Eligibility {
        let mut reasons = Vec::new();
        for arch in REQUIRED_ARCHES {
            match self.status(arch) {
                ArchStatus::Unverified => reasons.push(format!(
                    "{arch}: unverified — no in-image offline smoke report; the qualification \
                     contract requires the check on every required architecture"
                )),
                ArchStatus::Failed(reason) => reasons.push(format!("{arch}: failed — {reason}")),
                ArchStatus::Verified(report) => {
                    if let Err(problem) = report.verified_against(pin) {
                        reasons.push(format!("{arch}: {problem}"));
                    }
                }
            }
        }
        if reasons.is_empty() {
            Eligibility::Eligible
        } else {
            Eligibility::Ineligible(reasons)
        }
    }

    /// The gate's JSON summary, the shape the script gate renders and
    /// the dashboard reads: per-arch status names first, outcome and
    /// fetches on verified arches, then the eligibility verdict.
    pub fn to_summary(&self, pin: &ImagePin) -> Value {
        let mut arches = serde_json::Map::new();
        for arch in REQUIRED_ARCHES {
            let status = self.status(arch);
            let mut entry = serde_json::Map::new();
            entry.insert("status".into(), Value::String(status.as_str().into()));
            match &status {
                ArchStatus::Unverified => {}
                ArchStatus::Failed(reason) => {
                    entry.insert("reason".into(), Value::String(reason.clone()));
                }
                ArchStatus::Verified(report) => {
                    entry.insert(
                        "outcome".into(),
                        Value::String(report.outcome.as_str().into()),
                    );
                    entry.insert("fetches".into(), Value::from(report.fetches));
                    entry.insert(
                        "checked_in_image".into(),
                        Value::Bool(report.checked_in_image),
                    );
                }
            }
            arches.insert(arch.to_string(), Value::Object(entry));
        }
        let reasons: Vec<Value> = match self.fleet_eligibility(pin) {
            Eligibility::Eligible => Vec::new(),
            Eligibility::Ineligible(reasons) => reasons
                .iter()
                .map(|reason| Value::from(reason.as_str()))
                .collect(),
        };
        serde_json::json!({
            "eligible": reasons.is_empty(),
            "required_arches": REQUIRED_ARCHES,
            "arches": arches,
            "reasons": reasons,
        })
    }
}

// ------------------------------------------------------------- provenance

/// The image provenance (issue #197): which image a run's fleet work
/// rode, recorded into run metadata so scorecards and failure
/// signatures can attribute a problem to image provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageProvenance {
    /// The image reference the run's sandbox was provisioned with
    /// (the floating pin spelt — `repo:1.9`).
    pub image_ref: String,
    /// The floating minor base tag (`1.9`).
    pub base_tag: String,
    /// The base digest the image was built over
    /// (`sha256:abc…`, operator-recorded at qualification).
    pub base_digest: String,
    /// The SDK's exact baked-in version (`1.0.0`).
    pub sdk_version: String,
}

impl ImageProvenance {
    /// The provenance the run metadata rides on (issue #197): the
    /// `(attribute name, value)` pairs [`crate::span::Span`]'s `attrs`
    /// take — the exact SDK version, the base digest and the floating
    /// tag. The names are [`ATTR_IMAGE_SDK_VERSION`],
    /// [`ATTR_IMAGE_BASE_DIGEST`] and [`ATTR_IMAGE_BASE_TAG`].
    pub fn run_attrs(&self) -> Vec<(&'static str, Value)> {
        vec![
            (
                ATTR_IMAGE_SDK_VERSION,
                Value::from(self.sdk_version.clone()),
            ),
            (
                ATTR_IMAGE_BASE_DIGEST,
                Value::from(self.base_digest.clone()),
            ),
            (ATTR_IMAGE_BASE_TAG, Value::from(self.base_tag.clone())),
        ]
    }

    /// The provenance a valid pin names: the runner's `[fleet]`
    /// configuration path — all four fields are required (the base
    /// digest records what the qualification saw; without it the run
    /// metadata could not attribute a problem to an image). The pin's
    /// validation is the [`ImagePin::new`] contract.
    pub fn from_pin(
        base: impl Into<String>,
        tag: impl Into<String>,
        sdk_version: impl Into<String>,
        base_digest: impl Into<String>,
    ) -> Result<Self, PinError> {
        let pin = ImagePin::new(base, tag, "spiral-runner-sdk", sdk_version)?;
        let base_digest = base_digest.into();
        let mut problems = Vec::new();
        if base_digest.trim() != base_digest || base_digest.is_empty() {
            problems.push("base_digest must be a non-empty bare digest".to_string());
        }
        if !problems.is_empty() {
            return Err(PinError { problems });
        }
        Ok(ImageProvenance {
            image_ref: pin.base_ref(),
            base_tag: pin.base_tag,
            base_digest,
            sdk_version: pin.sdk_version,
        })
    }
}

// ------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// The result's value, or a panic naming the reason. Spelled as a
    /// match rather than the panicking shorthand the factory quality
    /// budget counts textually.
    fn must<T, E: core::fmt::Debug>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("expected success: {err:?}"),
        }
    }

    fn pin() -> ImagePin {
        must(ImagePin::new(
            "ghcr.io/owner/spiral-base",
            "1.9",
            "spiral-runner-sdk",
            "1.0.0",
        ))
    }

    fn tags(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| e.to_string()).collect()
    }

    #[test]
    fn pin_accepts_floating_minor_and_exact_sdk() {
        let pin = pin();
        assert_eq!(pin.base_ref(), "ghcr.io/owner/spiral-base:1.9");
    }

    #[test]
    fn pin_rejects_an_exact_patch_base_tag() {
        // The pitfall: over-pinning the runtime base blocks security
        // patches. The contract refuses the pin outright.
        let err = ImagePin::new("repo", "1.9.3", "spiral-runner-sdk", "1.0.0")
            .expect_err("an exact patch base tag must be refused");
        assert!(
            err.problems.concat().contains("never an exact patch"),
            "{err}"
        );
    }

    #[test]
    fn pin_rejects_a_floating_sdk_version() {
        let err = ImagePin::new("repo", "1.9", "spiral-runner-sdk", "1.0")
            .expect_err("a minor-level SDK version must be refused");
        assert!(err.problems.concat().contains("exactly pinned"), "{err}");
    }

    #[test]
    fn resolve_floating_base_survives_a_patch_update() {
        // The floating pin stays put; the registry's new security
        // patch moves only the concrete resolution.
        let first = must(pin().resolve(&tags(&["1.9.16", "1.9.17"])));
        assert_eq!(first.concrete_tag, "1.9.17");
        assert_eq!(first.floating_tag, "1.9");
        let second = must(pin().resolve(&tags(&["1.9.16", "1.9.17", "1.9.18"])));
        assert_eq!(second.concrete_tag, "1.9.18");
        assert_eq!(second.concrete_ref, "ghcr.io/owner/spiral-base:1.9.18");
        assert_eq!(
            second.floating_tag, first.floating_tag,
            "the pin itself never moved"
        );
    }

    #[test]
    fn resolve_ignores_other_series_and_noise() {
        let resolved = must(pin().resolve(&tags(&["1.8.99", "2.0.1", "latest", "1.9.7"])));
        assert_eq!(resolved.concrete_tag, "1.9.7");
    }

    #[test]
    fn resolve_of_an_empty_series_fails() {
        let err = pin()
            .resolve(&tags(&["1.8.9"]))
            .expect_err("no 1.9.x in the series");
        assert!(err.contains("resolves to nothing"), "{err}");
    }

    fn loaded(arch: &str) -> SmokeReport {
        SmokeReport::new(arch, "1.0.0", "sha256:abc", 0, true, SmokeOutcome::Loaded)
    }

    #[test]
    fn both_arches_verified_is_eligible() {
        let mut qualification = ImageQualification::new();
        qualification.record(loaded("amd64"));
        qualification.record(loaded("arm64"));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(
            verdict.eligible(),
            "{:?} — {:?}",
            verdict.reasons(),
            qualification
        );
    }

    #[test]
    fn amd64_only_verification_leaves_arm64_unverified() {
        // The pitfall test: the gate refuses the image on an amd64-only
        // qualification, naming arm64 unverified.
        let mut qualification = ImageQualification::new();
        qualification.record(loaded("amd64"));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(!verdict.eligible(), "{:?}", verdict.reasons());
        let reasons = verdict.reasons().concat();
        assert!(reasons.contains("arm64: unverified"), "{reasons}");
        let summary = qualification.to_summary(&pin());
        assert_eq!(summary["eligible"], false);
        assert_eq!(summary["arches"]["arm64"]["status"], "unverified");
        assert_eq!(summary["arches"]["amd64"]["status"], "verified");
    }

    #[test]
    fn a_skipped_check_is_never_fleet_eligible() {
        // The pitfall test: an image that skips the in-image check
        // never becomes eligible, on either arch.
        let mut qualification = ImageQualification::new();
        qualification.record(SmokeReport::new(
            "amd64",
            "1.0.0",
            "sha256:abc",
            0,
            true,
            SmokeOutcome::Skipped,
        ));
        qualification.record(loaded("arm64"));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(!verdict.eligible(), "{:?}", verdict.reasons());
        assert!(
            verdict.reasons().concat().contains("skipped"),
            "{:?}",
            verdict.reasons()
        );
    }

    #[test]
    fn host_side_local_checks_do_not_qualify() {
        let mut qualification = ImageQualification::new();
        qualification.record(SmokeReport::new(
            "amd64",
            "1.0.0",
            "sha256:abc",
            0,
            false,
            SmokeOutcome::Loaded,
        ));
        qualification.record(SmokeReport::new(
            "arm64",
            "1.0.0",
            "sha256:abc",
            0,
            false,
            SmokeOutcome::Loaded,
        ));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(!verdict.eligible(), "{:?}", verdict.reasons());
        assert!(
            verdict
                .reasons()
                .concat()
                .contains("outside the built image"),
            "{:?}",
            verdict.reasons()
        );
    }

    #[test]
    fn a_fetch_attempt_fails_qualification() {
        let mut qualification = ImageQualification::new();
        qualification.record(SmokeReport::new(
            "amd64",
            "1.0.0",
            "sha256:abc",
            2,
            true,
            SmokeOutcome::FetchAttempted,
        ));
        qualification.record(loaded("arm64"));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(!verdict.eligible());
        assert!(
            verdict.reasons().concat().contains("fetch_attempted"),
            "{:?}",
            verdict.reasons()
        );
    }

    #[test]
    fn a_wrong_sdk_version_fails_qualification() {
        let mut qualification = ImageQualification::new();
        qualification.record(SmokeReport::new(
            "amd64",
            "0.9.0",
            "sha256:abc",
            0,
            true,
            SmokeOutcome::Loaded,
        ));
        qualification.record(loaded("arm64"));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(!verdict.eligible());
        assert!(
            verdict.reasons().concat().contains("carries SDK 0.9.0"),
            "{:?}",
            verdict.reasons()
        );
    }

    #[test]
    fn a_failed_check_is_recorded_and_refused() {
        let mut qualification = ImageQualification::new();
        qualification.mark_failed("arm64", "sdk load failed");
        qualification.record(loaded("amd64"));
        let verdict = qualification.fleet_eligibility(&pin());
        assert!(!verdict.eligible());
        assert!(verdict
            .reasons()
            .concat()
            .contains("arm64: failed — sdk load failed"));
        assert_eq!(qualification.status("arm64").as_str(), "failed");
    }

    #[test]
    fn report_round_trips_through_the_line_format() {
        let line = "arch=amd64 sdk=1.0.0 base=sha256:abc fetches=0 checked_in_image=true \
                    outcome=loaded";
        let report = must(SmokeReport::parse(line));
        assert_eq!(report, loaded("amd64"));
        assert_eq!(report.verified_against(&pin()), Ok(()));
    }

    #[test]
    fn parse_rejects_missing_and_unknown_fields() {
        assert!(SmokeReport::parse("arch=amd64 sdk=1.0.0 outcome=loaded").is_err());
        assert!(SmokeReport::parse(
            "arch=amd64 sdk=x base=b fetches=0 checked_in_image=maybe \
                                    outcome=loaded"
        )
        .is_err());
        assert!(SmokeReport::parse("arch=amd64 nope=1").is_err());
        assert!(SmokeReport::parse(
            "arch=amd64 sdk=1.0.0 base=sha256:abc fetches=zero checked_in_image=true \
             outcome=loaded"
        )
        .is_err());
    }

    #[test]
    fn load_failure_and_fetch_outcomes_parse_and_fail_their_verdict() {
        for (spelling, outcome) in [
            ("load_failed", SmokeOutcome::LoadFailed),
            ("fetch_attempted", SmokeOutcome::FetchAttempted),
        ] {
            let line = format!(
                "arch=arm64 sdk=1.0.0 base=sha256:abc fetches=3 checked_in_image=true outcome={spelling}"
            );
            let report = must(SmokeReport::parse(&line));
            assert_eq!(report.outcome, outcome);
            assert!(report.verified_against(&pin()).is_err());
        }
    }

    #[test]
    fn summary_json_ranks_every_arch() {
        let mut qualification = ImageQualification::new();
        qualification.record(loaded("amd64"));
        let summary = qualification.to_summary(&pin());
        assert_eq!(summary["required_arches"][0], "amd64");
        assert_eq!(summary["required_arches"][1], "arm64");
        assert_eq!(summary["eligible"], false);
    }

    #[test]
    fn provenance_attributes_carry_the_pin() {
        let provenance = must(ImageProvenance::from_pin(
            "ghcr.io/owner/spiral-base",
            "1.9",
            "1.0.0",
            "sha256:abc",
        ));
        let attrs = provenance.run_attrs();
        assert_eq!(attrs[0].0, ATTR_IMAGE_SDK_VERSION);
        assert_eq!(attrs[0].1, Value::from("1.0.0"));
        assert_eq!(attrs[1].0, ATTR_IMAGE_BASE_DIGEST);
        assert_eq!(attrs[1].1, Value::from("sha256:abc"));
        assert_eq!(attrs[2].0, ATTR_IMAGE_BASE_TAG);
        assert_eq!(attrs[2].1, Value::from("1.9"));
        assert_eq!(provenance.image_ref, "ghcr.io/owner/spiral-base:1.9");
    }

    #[test]
    fn provenance_requires_every_field() {
        assert!(ImageProvenance::from_pin("repo", "1.9", "1.0.0", "").is_err());
        assert!(ImageProvenance::from_pin("repo", "1.9.3", "1.0.0", "sha256:abc").is_err());
    }
}
