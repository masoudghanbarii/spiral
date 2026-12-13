//! spiral_core::ci — the CI pipeline optimizer (issue #118): the diff
//! classifier and CI job selector that sit between the daemon's
//! pull-request creation step and its CI-wait step.
//!
//! The daemon passes the pull request's changed file paths to [`plan`];
//! the plan's classification names the diff's character and `selected`
//! / `skipped` name the CI jobs. Configuration-only changes keep the
//! build verification and the security scans but lose the integration
//! and end-to-end tests; workspace-manifest changes keep every
//! verification job and add the post-merge manifest validation; code
//! changes and everything mixed keep full CI (ADR-0001 D14/D16: the
//! CI-wait behaviour of a code-only diff is exactly what it was).
//!
//!   - The path rules live in `factory.toml`'s `[ci]` table
//!     ([`crate::factory::Ci`]) — versioned and auditable with the rest
//!     of the definition (ADR-0001 D9). A path matching no rule is
//!     unclassified, and an unclassified path folds its diff to
//!     `mixed`: full CI (fail closed).
//!   - The `[ci]` `security_paths` list is the security allowlist
//!     (issue #118 pitfall 1): security scan configs, secret detection
//!     rules and compliance check definitions often live beside other
//!     config files, and the diff that touches any of them folds to
//!     `mixed` — full CI — whatever the rest of the diff looks like.
//!     [`classify`] enforces that fold; [`classify_raw`] reports the
//!     pre-fold classification (`security_sensitive_config`) for the
//!     audit trail.
//!   - Every decision is a D4 span ([`decision_spans`],
//!     [`postmerge_span`]) with the `ci_classified` / `ci_jobs_selected`
//!     kinds, recorded by the calling edge so the dashboard can display
//!     the optimization decisions.
//!   - [`unresolved_identifiers`] is the post-merge half (issue #118
//!     pitfall 3): after a manifest-only pull request merges, the
//!     merged tree's declared check identifiers are resolved against
//!     the files that exist, and an identifier that resolves to
//!     nothing is the failed verdict the daemon acts on.
//!
//! The `[modes]` `optimize` ladder ([`Mode::Off`]/`Shadow`/`On`)
//! gates the daemon's acting, not this module: `off` runs no
//! optimizer at all, `shadow` selects and records but the daemon still
//! runs full CI, `on` is where the selection is dispatched. The
//! optimizer's rule changes never reach the promotion gate logic
//! (issue #118 pitfall 2): the `[promotion]` and `[[target]]` tables,
//! and every other mode's ladder, are untouched fields of the same
//! definition file, and `factory`'s `validate` keeps treating them
//! exactly as it did.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2); the changed paths and the merge-tree file lists are
//! the caller's.

use crate::factory::Ci;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};

// ------------------------------------------------------------------ globs

/// Whether `path` matches a factory glob such as `.github/workflows/**`,
/// `rust/crates/*/Cargo.toml` or `factory/invariants.toml`. The pattern
/// and the path split on `/`; `**` spans the path segments it stands
/// between (any count, including zero at the tail after a `/`), `*` and
/// `?` stay inside one segment, and a plain pattern is an exact match.
/// This is the matcher `factory.toml`'s `[frozen]` and `[ci]` globs share
/// by convention (ADR-0001 D9/D11).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    glob_segments(&pattern, &path)
}

fn glob_segments(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        // Out of pattern: the path must be out of segments too.
        None => path.is_empty(),
        Some((&"**", rest)) => {
            // `**` at the tail matches everything that is left,
            // including nothing.
            for skip in 0..=path.len() {
                if glob_segments(rest, &path[skip..]) {
                    return true;
                }
            }
            false
        }
        Some((seg, rest)) => {
            let (head, tail) = match path.split_first() {
                Some(parts) => parts,
                None => return false,
            };
            segment_match(seg, head) && glob_segments(rest, tail)
        }
    }
}

/// One segment of `*`, `?` and literal characters against one path
/// segment (no `/` inside a segment: the split already guaranteed that).
fn segment_match(pattern: &str, segment: &str) -> bool {
    if !pattern.chars().any(|c| c == '*' || c == '?') {
        return pattern == segment;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let segment: Vec<char> = segment.chars().collect();
    segment_chars(&pattern, &segment)
}

fn segment_chars(pattern: &[char], segment: &[char]) -> bool {
    match pattern.split_first() {
        None => segment.is_empty(),
        Some((&'*', rest)) => {
            for skip in 0..=segment.len() {
                if segment_chars(rest, &segment[skip..]) {
                    return true;
                }
            }
            false
        }
        Some((&'?', rest)) => !segment.is_empty() && segment_chars(rest, &segment[1..]),
        Some((ch, rest)) => {
            matches!(segment.split_first(), Some((head, tail)) if head == ch && segment_chars(rest, tail))
        }
    }
}

// ------------------------------------------------------------- categories

/// One path's touch category (issue #118), serialised in snake_case.
/// `SecuritySensitive` marks a path on the `[ci]` `security_paths`
/// allowlist — the diff that touches one always folds to full CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathCategory {
    /// Application code: the tests, the integration and e2e suites and
    /// every behavioural check apply.
    Code,
    /// Configuration: dependency pins, feature flags, tokens, prompts —
    /// build verification and security scans apply; the behavioural
    /// suites do not.
    Config,
    /// The workspace manifest: the files that declare check identifiers
    /// and build targets — every verification job applies, plus the
    /// post-merge manifest validation.
    WorkspaceManifest,
    /// A security-sensitive configuration path (the allowlist): full CI
    /// always, whatever else the diff touches.
    SecuritySensitive,
}

impl PathCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            PathCategory::Code => "code",
            PathCategory::Config => "config",
            PathCategory::WorkspaceManifest => "workspace_manifest",
            PathCategory::SecuritySensitive => "security_sensitive",
        }
    }
}

/// The category of one changed path: `Some` when a `[ci]` rule lists it,
/// `None` when it matches no rule — and an unclassified path folds its
/// diff to `mixed` (full CI; fail closed, ADR-0001 D14). Precedence is
/// security allowlist, then manifest, then code, then config, so a path
/// two lists share answers the stricter category.
pub fn category_of(rules: &Ci, path: &str) -> Option<PathCategory> {
    if rules.security_paths.iter().any(|g| glob_match(g, path)) {
        Some(PathCategory::SecuritySensitive)
    } else if rules.manifest_paths.iter().any(|g| glob_match(g, path)) {
        Some(PathCategory::WorkspaceManifest)
    } else if rules.code_paths.iter().any(|g| glob_match(g, path)) {
        Some(PathCategory::Code)
    } else if rules.config_paths.iter().any(|g| glob_match(g, path)) {
        Some(PathCategory::Config)
    } else {
        None
    }
}

/// The changed paths sitting on the security allowlist (issue #118
/// pitfall 1), in the order they came in — the audit trail's allowlist
/// hits. Empty means the diff touches no allowlisted path.
pub fn allowlist_hits(rules: &Ci, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| category_of(rules, path) == Some(PathCategory::SecuritySensitive))
        .cloned()
        .collect()
}

/// True when one of the changed paths declares a check identifier or a
/// build target — the workspace manifest, by `[ci]` `manifest_paths`.
/// This is what arms the post-merge manifest validation, for
/// manifest-only diffs and for mixed diffs that touch a manifest alike.
pub fn manifest_touched(rules: &Ci, paths: &[String]) -> bool {
    paths
        .iter()
        .any(|path| category_of(rules, path) == Some(PathCategory::WorkspaceManifest))
}

// --------------------------------------------------------- classification

/// The classification of one diff (issue #118), serialised in
/// snake_case:
///
///   - `code_only` — application code alone: full CI runs,
///   - `config_only` — configuration alone: build verification and
///     security scans run; integration and e2e tests are skipped,
///   - `workspace_manifest_only` — the workspace manifest alone: every
///     verification job runs, plus the post-merge manifest validation,
///   - `security_sensitive_config` — the pre-allowlist fold of a diff
///     whose paths are all allowlisted; [`classify`] never returns it,
///     [`classify_raw`] does — the enforced classification is `mixed`,
///   - `mixed` — everything else, including any diff that touches a
///     security allowlist path, an unclassified path, or two or more
///     categories: full CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    CodeOnly,
    ConfigOnly,
    WorkspaceManifestOnly,
    SecuritySensitiveConfig,
    Mixed,
}

impl Classification {
    pub fn as_str(self) -> &'static str {
        match self {
            Classification::CodeOnly => "code_only",
            Classification::ConfigOnly => "config_only",
            Classification::WorkspaceManifestOnly => "workspace_manifest_only",
            Classification::SecuritySensitiveConfig => "security_sensitive_config",
            Classification::Mixed => "mixed",
        }
    }
}

/// The classification the fold would give before the security allowlist
/// is enforced (issue #118's raw fold). A diff of only allowlisted
/// paths classifies `security_sensitive_config` here; [`classify`] is
/// the enforced version that folds it, and any diff touching an
/// allowlisted path, to `mixed`.
pub fn classify_raw(rules: &Ci, paths: &[String]) -> Classification {
    if paths.is_empty() {
        // No diff is no proof of anything: full CI.
        return Classification::Mixed;
    }
    let mut categories: Vec<Option<PathCategory>> = Vec::with_capacity(paths.len());
    for path in paths {
        categories.push(category_of(rules, path));
    }
    if categories.iter().any(|c| c.is_none()) {
        // A path no rule knows is a risk no rule measured: full CI.
        return Classification::Mixed;
    }
    let first = categories[0].unwrap();
    if categories.iter().all(|c| *c == Some(first)) {
        match first {
            PathCategory::Code => Classification::CodeOnly,
            PathCategory::Config => Classification::ConfigOnly,
            PathCategory::WorkspaceManifest => Classification::WorkspaceManifestOnly,
            PathCategory::SecuritySensitive => Classification::SecuritySensitiveConfig,
        }
    } else {
        Classification::Mixed
    }
}

/// The enforced classification (issue #118): the raw fold with the
/// security allowlist applied — every diff touching an allowlisted path
/// is `mixed`, so the optimizer can never narrow a security-sensitive
/// change's CI. An empty path list and any diff with an unclassified
/// path are `mixed` too. This is what [`plan`] uses.
pub fn classify(rules: &Ci, paths: &[String]) -> Classification {
    if !allowlist_hits(rules, paths).is_empty() {
        Classification::Mixed
    } else {
        classify_raw(rules, paths)
    }
}

// ------------------------------------------------------------------- jobs

/// One CI job identifier (issue #118), serialised in snake_case. The
/// vocabulary the daemon's CI system dispatches on; the plans are maps
/// from classifications to these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiJob {
    /// Build verification: the compile-and-unit-check pass (the fast
    /// checks of `scripts/ci.sh`).
    Build,
    /// The security scans: secret detection, dependency audit — the
    /// checks that must never be skipped by a config-only path filter
    /// (issue #118 pitfall 1).
    SecurityScan,
    /// The integration test suite.
    IntegrationTests,
    /// The end-to-end test suite.
    E2eTests,
    /// The post-merge manifest validation: the lightweight pass that
    /// checks the merged tree's declared check identifiers resolve and
    /// the verification pipeline completes (issue #118 pitfall 3).
    PostMergeManifestValidation,
}

impl CiJob {
    pub fn as_str(self) -> &'static str {
        match self {
            CiJob::Build => "build",
            CiJob::SecurityScan => "security_scan",
            CiJob::IntegrationTests => "integration_tests",
            CiJob::E2eTests => "e2e_tests",
            CiJob::PostMergeManifestValidation => "post_merge_manifest_validation",
        }
    }
}

/// The full CI job set — the jobs of a code-only change today, and the
/// set every classification must degrade to when in doubt (ADR-0001
/// D14: full on the pull request). The post-merge manifest validation
/// is not part of it: it arms only on a manifest change.
pub const FULL_CI_JOBS: [CiJob; 4] = [
    CiJob::Build,
    CiJob::SecurityScan,
    CiJob::IntegrationTests,
    CiJob::E2eTests,
];

/// The plan the daemon dispatches: which jobs run, which it skips, and
/// whether a post-merge manifest validation follows the merge. The
/// skipped list names exactly the jobs a code-only change would have
/// run but this classification does not — the audit trail of the CI
/// minutes saved (issue #118).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiPlan {
    /// The classification the plan is the shape of.
    pub classification: Classification,
    /// The jobs to run, in [`FULL_CI_JOBS`] order.
    pub selected: Vec<CiJob>,
    /// The jobs a code-only change would have run and this plan skips.
    pub skipped: Vec<CiJob>,
    /// Whether the post-merge manifest validation follows the merge
    /// (true whenever the diff touched a workspace manifest).
    pub post_merge_manifest_validation: bool,
}

impl CiPlan {
    /// Whether the plan is full CI: every job of [`FULL_CI_JOBS`] runs
    /// (the post-merge validation may still be added on top). A
    /// code-only change plans full CI from any ruleset — the behaviour
    /// the CI-wait step knows today.
    pub fn is_full_ci(&self) -> bool {
        FULL_CI_JOBS.iter().all(|job| self.selected.contains(job))
    }
}

/// Map one classification to its job plan (issue #118 handoff 3):
///
///   - config-only: build verification and security scans; the
///     integration and e2e suites are skipped,
///   - workspace-manifest-only: every verification job, plus the
///     post-merge manifest validation,
///   - everything else (code-only, security-sensitive, mixed): full CI.
///
/// `manifest_touched` arms the post-merge validation for mixed diffs
/// that carry a manifest change too — a manifest may hide inside a
/// code-heavy diff, and the validation still has to confirm the new
/// identifiers resolve post-merge.
pub fn select_jobs(classification: Classification, manifest_touched: bool) -> CiPlan {
    match classification {
        Classification::ConfigOnly => CiPlan {
            classification,
            selected: vec![CiJob::Build, CiJob::SecurityScan],
            skipped: vec![CiJob::IntegrationTests, CiJob::E2eTests],
            post_merge_manifest_validation: manifest_touched,
        },
        Classification::WorkspaceManifestOnly => CiPlan {
            classification,
            selected: FULL_CI_JOBS.to_vec(),
            skipped: Vec::new(),
            post_merge_manifest_validation: true,
        },
        Classification::CodeOnly
        | Classification::SecuritySensitiveConfig
        | Classification::Mixed => CiPlan {
            classification,
            selected: FULL_CI_JOBS.to_vec(),
            skipped: Vec::new(),
            post_merge_manifest_validation: manifest_touched,
        },
    }
}

/// The classifier and the selector in one step (issue #118 handoff 1/3):
/// the changed file paths in, the job plan out — classification,
/// selected and skipped jobs, and the post-merge arm. The enforced
/// classification ([`classify`]) decides, so a diff touching a security
/// allowlist path plans full CI whatever else it touched.
pub fn plan(rules: &Ci, paths: &[String]) -> CiPlan {
    let classification = classify(rules, paths);
    let manifest = manifest_touched(rules, paths);
    select_jobs(classification, manifest)
}

// ------------------------------------------------------ post-merge checks

/// The workspace members declared in a `Cargo.toml` text (issue #118):
/// the build targets the `[workspace]` table names, in file order. A
/// member may be a glob (`crates/*`), and the matcher resolves it like
/// any other declared identifier. Unparsable text declares nothing —
/// the caller reads that as a failed resolution against a broken
/// manifest, which is exactly what the post-merge validation is for.
pub fn workspace_members(manifest_text: &str) -> Vec<String> {
    match toml::from_str::<toml::Value>(manifest_text) {
        Err(_) => Vec::new(),
        Ok(parsed) => parsed
            .get("workspace")
            .and_then(|workspace| workspace.get("members"))
            .and_then(|members| members.as_array())
            .into_iter()
            .flatten()
            .filter_map(|member| member.as_str().map(str::to_string))
            .collect(),
    }
}

/// The declared check identifiers that resolve to nothing on the merged
/// tree (issue #118 pitfall 3). An identifier resolves when the glob it
/// carries matches one of the resolvable paths exactly, or when it
/// matches one of the resolvable paths' directories — so
/// `crates/spiral-core` (a workspace member, a build target)
/// resolves through the files it holds, and `crates/*` resolves
/// through the member directories — while a typo'd member or a renamed
/// rule path matches nothing. Empty means every declared identifier
/// resolved: the post-merge verification passes.
pub fn unresolved_identifiers(declared: &[String], resolvable: &[String]) -> Vec<String> {
    let mut unresolved: Vec<String> = Vec::new();
    for identifier in declared {
        let resolved = resolvable.iter().any(|path| {
            let directory = match path.rsplit_once('/') {
                Some((dir, _)) => dir,
                None => path,
            };
            glob_match(identifier, path) || glob_match(identifier, directory)
        });
        if !resolved {
            unresolved.push(identifier.clone());
        }
    }
    unresolved
}

// ------------------------------------------------------------------ spans

fn attrs(pairs: &[(&str, serde_json::Value)]) -> Map<String, serde_json::Value> {
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert((*key).to_string(), value.clone());
    }
    map
}

fn jobs_json(jobs: &[CiJob]) -> serde_json::Value {
    json!(jobs.iter().map(|job| job.as_str()).collect::<Vec<_>>())
}

/// `ci_classified` — the diff classification decision (issue #118
/// handoff 6): the enforced classification, the changed paths, and the
/// security allowlist hits that folded it. Stage `verify`, source
/// `spiral` — the decisions the CI system is dispatched from.
pub fn classified_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    classification: Classification,
    paths: &[String],
    allowlist_hits: &[String],
) -> Span {
    let raw = match item {
        Some(ref item) => format!("{item}|ci_classified|{ts}|{}", classification.as_str()),
        None => format!("ci_classified|{ts}|{}", classification.as_str()),
    };
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        item,
        run,
        Stage::Verify,
        "ci_classified",
        "spiral",
        factory_version,
        attrs(&[
            ("classification", json!(classification.as_str())),
            ("paths", json!(paths.len())),
            ("changed_paths", json!(paths)),
            ("allowlist_hits", json!(allowlist_hits)),
        ]),
    )
}

/// `ci_jobs_selected` — the job selection the daemon dispatches (issue
/// #118 handoff 6): the selected and skipped jobs, whether the plan is
/// full CI, and whether the post-merge manifest validation is armed.
pub fn jobs_selected_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    plan: &CiPlan,
) -> Span {
    let raw = match item {
        Some(ref item) => format!(
            "{item}|ci_jobs_selected|{ts}|{}",
            plan.classification.as_str()
        ),
        None => format!("ci_jobs_selected|{ts}|{}", plan.classification.as_str()),
    };
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        item,
        run,
        Stage::Verify,
        "ci_jobs_selected",
        "spiral",
        factory_version,
        attrs(&[
            ("classification", json!(plan.classification.as_str())),
            ("selected", jobs_json(&plan.selected)),
            ("skipped", jobs_json(&plan.skipped)),
            (
                "post_merge_manifest_validation",
                json!(plan.post_merge_manifest_validation),
            ),
            ("full_ci", json!(plan.is_full_ci())),
        ]),
    )
}

/// Both decision spans in order — `ci_classified`, then
/// `ci_jobs_selected` (issue #118 handoff 6). The id of each carries the
/// item, the kind and the timestamp, so re-planning one pull request in
/// one second appends one pair and the store drops the duplicates the
/// second pass would write (ADR-0001 D4).
pub fn decision_spans(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    rules: &Ci,
    paths: &[String],
) -> Vec<Span> {
    let classification = classify(rules, paths);
    let hits = allowlist_hits(rules, paths);
    let plan = select_jobs(classification, manifest_touched(rules, paths));
    vec![
        classified_span(
            item.clone(),
            run,
            ts,
            factory_version,
            classification,
            paths,
            &hits,
        ),
        jobs_selected_span(item, run, ts, factory_version, &plan),
    ]
}

/// `ci_postmerge_verified` / `ci_postmerge_failed` — the post-merge
/// manifest validation's verdict (issue #118 handoff 5): verified when
/// every declared check identifier of the merged manifest resolves,
/// failed otherwise, with the unresolved identifiers named in `attrs`.
pub fn postmerge_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    unresolved: &[String],
) -> Span {
    let ok = unresolved.is_empty();
    let kind = if ok {
        "ci_postmerge_verified"
    } else {
        "ci_postmerge_failed"
    };
    let raw = match item {
        Some(ref item) => format!("{item}|{kind}|{ts}"),
        None => format!("{kind}|{ts}"),
    };
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        item,
        run,
        Stage::Verify,
        kind,
        "spiral",
        factory_version,
        attrs(&[
            ("unresolved", json!(unresolved)),
            ("unresolved_count", json!(unresolved.len())),
        ]),
    )
}
