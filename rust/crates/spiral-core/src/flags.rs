//! spiral_core::flags — the feature-flag gate (issue #238): merge is not
//! release. A factory that declares `[flags]` holds every **user-facing**
//! pull request behind at least one named flag, and a flag with no
//! configuration anywhere evaluates **off** — dark. A merge can land,
//! pass CI and release while the feature it carries stays invisible until
//! the policy's `enabled` list (the auditable flip site) names it.
//!
//! The moving parts:
//!
//!   - the policy ([`FlagPolicy`], the `factory.toml` `[flags]` table):
//!     the globs that decide which changed paths user-facing behavior
//!     is (`user_paths`, minus `exempt_paths`), the naming convention a
//!     flag name must match (`naming`), the required-gate switch
//!     (`require`) and the flags already flipped on (`enabled` — the
//!     deliberate, auditable release action: one edit of `factory.toml`
//!     per flip). `auto_flip` declares when a merged dark flag becomes
//!     *due* for its flip; the due state is computed, never applied.
//!   - the runtime registry ([`FlagRegistry`]): the values one
//!     configuration source turned on, read from the policy, from
//!     `SPIRAL_FLAG_<NAME>` environment variables or from a `name =
//!     true` config file. [`FlagRegistry::evaluate`] is the one
//!     function agents import; absent means `false`.
//!   - the declaration contract ([`parse_declared_flags`]): the builder
//!     declares its gates in the pull-request body — one `Flags:`
//!     line per pull request, comma-separated names.
//!   - the verdict ([`gating_verdict`]): no user-facing paths means
//!     not gated-anything (the merge records as before); user-facing
//!     paths with a valid declaration name it `Gated` (`dark` when the
//!     registry has no `true` for it); user-facing paths with no
//!     declaration or an off-convention name are `Ungated` (the reason
//!     says which).
//!   - the spans: [`span_flag_gate_parked`] (the park the ingest appends
//!     when a merge or an open pull request fails the gate — the
//!     `pr_merged` fact does not follow until the pull request names a
//!     flag) and [`span_flag_evaluated`] (the merge-time audit: the
//!     flag, whether it is dark, and the auto-flip policy's number).
//!
//! Like the whole core: no I/O, no clock — time is a parameter.

use crate::ci::glob_match;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

// ------------------------------------------------------------- span kinds

/// The span kind the ingest appends when a pull request's user-facing
/// diff fails the gate: the merge is held out of the trace (no
/// `pr_merged` fact), the run is parked short of the merge, and the
/// issue stays open until the pull request declares a gate.
pub const FLAG_GATE_PARKED: &str = "flag_gate_parked";
/// The span kind the ingest appends with a gated merge (`pr_merged`
/// companion): the flag evaluated at merge time — the darkness record,
/// so a later flip reads as deliberate against it.
pub const FLAG_EVALUATED: &str = "flag_evaluated";

/// The span source every flag-gate span carries; the fold ignores flag
/// kinds from other sources, so an injected span never poses as one.
pub const SOURCE: &str = "spiral";

/// The declaration prefix: a pull-request body line that starts (after
/// optional whitespace, case-insensitively) with this spelling declares
/// its gates.
pub const DECLARATION_PREFIX: &str = "flags:";

// ------------------------------------------------------------------ policy

/// The `[flags]` table of `factory.toml` (issue #238): the feature-flag
/// gate's policy, versioned and auditable with the rest of the
/// definition (ADR-0001 D9). Absent means the gate is off — every merge
/// records exactly as before, the pre-#238 behavior for existing
/// factories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlagPolicy {
    /// Globs of user-facing paths: a pull request whose diff changes
    /// one is user-facing and must name a gate. An empty list names
    /// nothing — the gate would never fire, which `validate` refuses
    /// while `require` is on.
    #[serde(default)]
    pub user_paths: Vec<String>,
    /// Globs the gate never reads as user-facing, however `user_paths`
    /// matches them: tests, docs and CI-only changes (they are not
    /// user-visible capabilities).
    #[serde(default)]
    pub exempt_paths: Vec<String>,
    /// The naming convention: a glob a flag name must match to count as
    /// a valid declaration. `None` (or empty) accepts every name — the
    /// default for an existing factory adding `[flags]` without a
    /// convention yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub naming: Option<String>,
    /// The flags deliberately flipped on, the release action separated
    /// from the merge: the auditable edit `factory.toml` makes when a
    /// dark feature is activated. Every absent name is off.
    #[serde(default)]
    pub enabled: Vec<String>,
    /// When `true`, the gate bites: an ungated user-facing pull request
    /// parks the run. `false` keeps the gate observable (the verdicts
    /// still compute; nothing holds) — the promotion ladder the modes
    /// follow (ADR-0001 D10) in one switch.
    #[serde(default)]
    pub require: bool,
    /// The optional auto-flip rule tied to the release policy: when
    /// set, a merged dark flag is *due* for its deliberate flip this
    /// many minutes after its release lands. The due state is a
    /// computation ([`auto_flip_due`]), never an applied flip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_flip: Option<AutoFlip>,
}

/// The `[flags.auto_flip]` rule: the number of minutes a merged dark
/// flag sits until its flip is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoFlip {
    /// The minutes from the release that carried the flag's change to
    /// the flag being due for its (still deliberate, still auditable)
    /// flip.
    #[serde(default)]
    pub after_release_minutes: u64,
}

/// Whether a merged flag is due for its flip (issue #238): `released`
/// and `now` are RFC 3339 UTC stamps (a `due` verdict consumes both —
/// the caller reads the release's fact timestamp and the pass's time).
/// `true` no earlier than `after_release_minutes` past the release, and
/// never before it.
pub fn auto_flip_due(rule: &AutoFlip, released: &str, now: &str) -> bool {
    let Some(released_epoch) = epoch_of(released) else {
        return false;
    };
    let Some(now_epoch) = epoch_of(now) else {
        return false;
    };
    now_epoch - released_epoch >= (rule.after_release_minutes as f64) * 60.0
}

/// One RFC 3339 stamp as an epoch (the store's ISO reader; a stamp it
/// cannot parse reads `None`, so the due verdict reads off honestly).
fn epoch_of(ts: &str) -> Option<f64> {
    crate::lifecycle::to_epoch(&Value::String(ts.to_string()))
}

// ---------------------------------------------------------------- registry

/// The runtime registry (issue #238): the flag values one configuration
/// source carries. The evaluation contract is strict — **absent means
/// off** — so an empty registry (no configuration at all: the default)
/// keeps every feature dark, and a feature shipped with no registry
/// entry anywhere can never be user-visible from its merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlagRegistry {
    enabled: std::collections::BTreeMap<String, bool>,
}

impl FlagRegistry {
    /// An empty registry: every flag off.
    pub fn new() -> Self {
        Self::default()
    }

    /// The policy's [`FlagPolicy::enabled`] list, read as the factory
    /// definition's auditable flip site: every named flag evaluates on.
    pub fn from_policy(policy: &FlagPolicy) -> Self {
        let mut registry = Self::new();
        for name in &policy.enabled {
            registry.set(name, true);
        }
        registry
    }

    /// The environment source: `SPIRAL_FLAG_<NAME>` — the flag name
    /// upper-cased (a key of the spelling the environment wants, the
    /// flag name itself lower-cased back) — with a truthy value
    /// (`true`, `1`, `on`, `yes`) turning it on. A variable of another
    /// spelling never enters.
    pub fn from_env(vars: &[(String, String)]) -> Self {
        let mut registry = Self::new();
        for (key, value) in vars {
            let Some(name) = key.strip_prefix("SPIRAL_FLAG_").map(env_key_to_flag_name) else {
                continue;
            };
            registry.set(name, truthy(value));
        }
        registry
    }

    /// The file source: `name = true` lines (TOML's `[flags].enabled`
    /// spelled out one per line); `#` comment lines and blanks skip, a
    /// name without a truthy value stays off.
    pub fn from_config(text: &str) -> Self {
        let mut registry = Self::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            registry.set(name.trim().to_string(), truthy(value.trim()));
        }
        registry
    }

    /// One flag's value in the registry.
    pub fn set(&mut self, name: impl Into<String>, enabled: bool) {
        self.enabled.insert(name.into(), enabled);
    }

    /// The runtime evaluation (issue #238, the one function agents
    /// and the daemon import): `true` only when this configuration
    /// source explicitly carries `on` for `name` — absent means off,
    /// always.
    pub fn evaluate(&self, name: &str) -> bool {
        self.enabled.get(name).copied().unwrap_or(false)
    }

    /// The currently-enabled names, sorted (the audit view).
    pub fn enabled_names(&self) -> Vec<String> {
        self.enabled
            .iter()
            .filter(|(_, &on)| on)
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// A truthy configuration value: `true`, `1`, `on` or `yes` in any
/// case. Nothing else (including the empty string) is off.
fn truthy(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "true" | "1" | "on" | "yes"
    )
}

/// `SPIRAL_FLAG_<KEY>`'s answer as the flag name: the key lower-cased,
/// nothing folded — `SPIRAL_FLAG_ONBOARDING_V2_TEST` names
/// `onboarding_v2_test`, and the declaration contract reads the flag
/// name exactly as it is spelled in the pull request.
fn env_key_to_flag_name(key: &str) -> String {
    key.to_ascii_lowercase()
}

// ------------------------------------------------------- the declaration

/// The gates a pull request declares, read off its body (issue #238):
/// every line whose trimmed-and-lowercased start is `flags:` contributes
/// the rest of the line split on commas, trimmed, empties dropped, in
/// first-appearance order without repeats. No line (or an empty value)
/// declares nothing.
pub fn parse_declared_flags(body: &str) -> Vec<String> {
    let mut declared: Vec<String> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if !trimmed.to_ascii_lowercase().starts_with(DECLARATION_PREFIX) {
            continue;
        }
        // The first ASCII colon of the prefix (the declaration's own);
        // the value is what follows the case-insensitive prefix.
        let value = &trimmed[DECLARATION_PREFIX.len()..];
        for name in value.split(',') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if !declared.iter().any(|seen| seen == name) {
                declared.push(name.to_string());
            }
        }
    }
    declared
}

// -------------------------------------------------------------- the gate

/// The changed paths of a diff input (the verifier's `gh pr diff`
/// material, the [`crate::merge_gate::parse_unified`] shape): the paths
/// the diff leaves changed, in diff order, one per file. A path the
/// unified side never names (`/dev/null` and binary preambles) never
/// enters.
pub fn paths_from_diff(unified: &str) -> Vec<String> {
    crate::merge_gate::parse_unified(unified)
        .into_iter()
        .map(|file| file.path)
        .filter(|path| !path.is_empty())
        .collect()
}

/// The user-facing paths of a change list, per the policy: every path
/// `user_paths` names (glob semantics, [`crate::ci::glob_match`]) that
/// `exempt_paths` does not exempt, in input order without repeats.
pub fn user_facing_paths(policy: &FlagPolicy, paths: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for path in paths {
        let user_facing = policy.user_paths.iter().any(|glob| glob_match(glob, path))
            && !policy
                .exempt_paths
                .iter()
                .any(|glob| glob_match(glob, path));
        if user_facing && !seen.iter().any(|seen_path| seen_path == path) {
            seen.push(path.clone());
        }
    }
    seen
}

/// Whether `name` satisfies the policy's naming convention: any name is
/// valid with no convention set; a glob set means [`glob_match`]'s
/// verdict (`spiral.`-prefixed, `feature.*`, whatever the factory
/// writes).
pub fn name_matches_convention(policy: &FlagPolicy, name: &str) -> bool {
    match &policy.naming {
        Some(pattern) if !pattern.is_empty() => glob_match(pattern, name),
        _ => true,
    }
}

/// Why a user-facing change failed the gate. `MissingFlag`: the pull
/// request declared no flag at all. `NamingViolation`: it declared at
/// least one, but none of the names satisfies the convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UngatedReason {
    MissingFlag,
    NamingViolation,
}

impl UngatedReason {
    /// The stable reason string the spans and comments carry.
    pub fn as_str(self) -> &'static str {
        match self {
            UngatedReason::MissingFlag => "missing_flag",
            UngatedReason::NamingViolation => "naming_violation",
        }
    }
}

/// The gate's verdict over one change (issue #238): `NoUserFacingChange`
/// records the merge exactly as before (the gate is short-circuited);
/// `Gated` carries the flag name and its darkness at merge time; `Ungated`
/// names the why and the user-facing paths that tripped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The diff touches no user-facing path: no gate applies.
    NoUserFacingChange,
    /// The change is gated: `flag` names the first declaration that
    /// satisfies the convention, `dark` is its runtime state (a flag
    /// the registry has no `true` for is dark — the merge released the
    /// change invisible until the flip).
    Gated {
        /// The flag the change gates behind.
        flag: String,
        /// `true` when the flag evaluates off (the merge-as-merge
        /// outcome the gate protects).
        dark: bool,
    },
    /// The change is user-facing and fails the gate.
    Ungated {
        /// Which check failed.
        reason: UngatedReason,
        /// The user-facing paths that demand a gate (the park span
        /// carries this list).
        paths: Vec<String>,
    },
}

/// The pure verdict (issue #238): the policy over the changed paths,
/// the declared names and the registry's values. The first declared
/// name that satisfies the convention is the gate (`Gated`); darkness
/// is the registry's honest `false` default.
pub fn gating_verdict(
    policy: &FlagPolicy,
    registry: &FlagRegistry,
    changed_paths: &[String],
    declared: &[String],
) -> Verdict {
    let user_facing = user_facing_paths(policy, changed_paths);
    if user_facing.is_empty() {
        return Verdict::NoUserFacingChange;
    }
    match declared
        .iter()
        .find(|name| name_matches_convention(policy, name))
    {
        Some(flag) => Verdict::Gated {
            flag: flag.clone(),
            dark: !registry.evaluate(flag),
        },
        None => Verdict::Ungated {
            reason: if declared.is_empty() {
                UngatedReason::MissingFlag
            } else {
                UngatedReason::NamingViolation
            },
            paths: user_facing,
        },
    }
}

// ------------------------------------------------------------- the spans

/// The `flag_gate_parked` span (issue #238): the ingest appends it when
/// a pull request with a user-facing diff fails the gate. The id is
/// seeded from the item, the PR number and the reason — the ts is not
/// in it, so a re-parked pass appends no second span (the store drops
/// the repeat). `paths` is the comma-joined user-facing list the
/// verdict carried.
pub fn span_flag_gate_parked(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    pr: u64,
    sha: &str,
    reason: UngatedReason,
    paths: &[String],
) -> Span {
    let path_list = paths.join(",");
    let id_seed = format!("flag_gate_parked:{item}:{pr}:{}", reason.as_str());
    Span::new(
        span_id(SOURCE, &id_seed),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Merge,
        FLAG_GATE_PARKED,
        SOURCE,
        factory_version,
        attrs(&[
            ("pr", json!(pr)),
            ("sha", json!(sha)),
            ("reason", json!(reason.as_str())),
            ("paths", json!(path_list)),
        ]),
    )
}

/// The audit payload of one gated merge (issue #238): everything the
/// `flag_evaluated` span names, gathered so the builder stays under the
/// seven-argument ceiling the workspace's lints hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagAudit {
    /// The merged pull request's number.
    pub pr: u64,
    /// The merged head.
    pub sha: String,
    /// The flag the change gates behind.
    pub flag: String,
    /// `true` when the flag evaluated off at merge time (the merge
    /// released the change invisible until the flip).
    pub dark: bool,
    /// The auto-flip policy's minutes, when one is declared.
    pub auto_flip_minutes: Option<u64>,
}

/// The `flag_evaluated` span (issue #238): the gated merge's audit —
/// the flag the change gates behind, whether it is dark (off) at merge
/// time, and the auto-flip policy's number when one is declared. The
/// release stays separate from the merge: a dark span documents the
/// merge that shipped invisible behavior, and the later flip is the
/// `factory.toml` edit the policy names.
pub fn span_flag_evaluated(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    audit: &FlagAudit,
) -> Span {
    let id_seed = format!("flag_evaluated:{item}:{}", audit.pr);
    let mut attrs = attrs(&[
        ("pr", json!(audit.pr)),
        ("sha", json!(audit.sha)),
        ("flag", json!(audit.flag)),
        ("dark", json!(audit.dark)),
        ("enabled", json!(!audit.dark)),
    ]);
    if let Some(minutes) = audit.auto_flip_minutes {
        attrs.insert("auto_flip_minutes".to_string(), json!(minutes));
    }
    Span::new(
        span_id(SOURCE, &id_seed),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Merge,
        FLAG_EVALUATED,
        SOURCE,
        factory_version,
        attrs,
    )
}

/// Whether a span is the flag gate's at all — the ingest fold's and the
/// app's filter.
pub fn is_flag_span(span: &Span) -> bool {
    span.source == SOURCE && matches!(span.kind.as_str(), FLAG_GATE_PARKED | FLAG_EVALUATED)
}

/// The attrs map of the span builders (the review gate's shape).
fn attrs(extra: &[(&str, Value)]) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in extra {
        map.insert((*key).to_string(), value.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A policy over the repo's user paths (the rust tree plus the
    /// factory), with docs and tests exempt.
    fn policy() -> FlagPolicy {
        FlagPolicy {
            user_paths: vec!["rust/**".into(), "factory/**".into()],
            exempt_paths: vec!["docs/**".into(), "tests/**".into()],
            naming: Some("spiral.*".into()),
            enabled: Vec::new(),
            require: true,
            auto_flip: None,
        }
    }

    /// A valid item the span builders take (constructed straight, so
    /// the test never carries a panicking call).
    fn test_item() -> ItemRef {
        ItemRef {
            owner: "octo".to_string(),
            repo: "sp".to_string(),
            issue: 238,
        }
    }

    #[test]
    fn a_registry_with_no_configuration_evaluates_every_flag_off() {
        // The pitfall the gate exists for: no configuration anywhere
        // means no feature is visible from its merge.
        assert!(!FlagRegistry::new().evaluate("spiral.onboarding"));
        assert!(!FlagRegistry::default().evaluate(""));
    }

    #[test]
    fn the_policy_reads_as_the_flip_site() {
        let mut p = policy();
        p.enabled = vec!["spiral.onboarding".into()];
        assert_eq!(
            FlagRegistry::from_policy(&p).enabled_names(),
            vec!["spiral.onboarding".to_string()]
        );
    }

    #[test]
    fn the_environment_source_reads_the_spiral_flag_keys() {
        let registry = FlagRegistry::from_env(&[
            (
                "SPIRAL_FLAG_ONBOARDING_V2_TEST".to_string(),
                "true".to_string(),
            ),
            ("SPIRAL_FLAG_OTHER".to_string(), "0".to_string()),
            ("UNRELATED".to_string(), "true".to_string()),
        ]);
        assert!(registry.evaluate("onboarding_v2_test"));
        assert!(!registry.evaluate("other"));
        assert!(!registry.evaluate("unrelated"));
    }

    #[test]
    fn the_file_source_reads_name_true_lines() {
        let registry =
            FlagRegistry::from_config("# the flip record\nspiral.a = true\nspiral.b = false\n");
        assert!(registry.evaluate("spiral.a"));
        assert!(!registry.evaluate("spiral.b"));
        assert!(!registry.evaluate("spiral.c"));
    }

    #[test]
    fn a_declaration_line_parses_comma_separated_names() {
        let declared = parse_declared_flags(
            "the change\n\nFlags: spiral.onboarding, spiral.search\nother text\nflags: spiral.second",
        );
        assert_eq!(
            declared,
            vec![
                "spiral.onboarding".to_string(),
                "spiral.search".to_string(),
                "spiral.second".to_string()
            ]
        );
    }

    #[test]
    fn a_body_without_a_declaration_declares_nothing() {
        assert!(parse_declared_flags("Refs #238\n\nno gates here").is_empty());
        assert!(parse_declared_flags("flags: , ,").is_empty());
    }

    #[test]
    fn the_diff_paths_parse_in_diff_order() {
        let paths = paths_from_diff(
            "diff --git a/rust/x.rs b/rust/x.rs\n--- a/rust/x.rs\n+++ b/rust/x.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        assert_eq!(paths, vec!["rust/x.rs".to_string()]);
    }

    #[test]
    fn the_user_paths_globs_deduct_the_exemptions() {
        let p = policy();
        let paths = vec![
            "rust/crates/spiral-core/src/flags.rs".to_string(),
            "docs/features/238-x.md".to_string(),
            "tests/smoke.rs".to_string(),
            "factory/factory.toml".to_string(),
        ];
        assert_eq!(
            user_facing_paths(&p, &paths),
            vec![
                "rust/crates/spiral-core/src/flags.rs".to_string(),
                "factory/factory.toml".to_string()
            ]
        );
    }

    #[test]
    fn the_convention_is_a_glob_over_the_flag_name() {
        let p = policy();
        assert!(name_matches_convention(&p, "spiral.onboarding"));
        assert!(!name_matches_convention(&p, "ship_now_lol"));
        let open = FlagPolicy {
            naming: None,
            ..Default::default()
        };
        assert!(name_matches_convention(&open, "anything at all"));
    }

    #[test]
    fn an_ungated_user_facing_change_names_the_missing_flag() {
        let p = policy();
        let registry = FlagRegistry::new();
        let verdict = gating_verdict(&p, &registry, &["rust/app.rs".to_string()], &[]);
        assert_eq!(
            verdict,
            Verdict::Ungated {
                reason: UngatedReason::MissingFlag,
                paths: vec!["rust/app.rs".to_string()]
            }
        );
        assert_eq!(UngatedReason::MissingFlag.as_str(), "missing_flag");
    }

    #[test]
    fn a_declaration_off_convention_names_the_violation() {
        let p = policy();
        let registry = FlagRegistry::new();
        let verdict = gating_verdict(
            &p,
            &registry,
            &["rust/app.rs".to_string()],
            &["ship_fast".to_string()],
        );
        assert_eq!(
            verdict,
            Verdict::Ungated {
                reason: UngatedReason::NamingViolation,
                paths: vec!["rust/app.rs".to_string()]
            },
        );
        assert_eq!(UngatedReason::NamingViolation.as_str(), "naming_violation");
    }

    #[test]
    fn a_gated_merge_is_dark_until_the_flip() {
        let p = policy();
        let verdict = gating_verdict(
            &p,
            &FlagRegistry::new(),
            &["rust/app.rs".to_string()],
            &["spiral.onboarding".to_string()],
        );
        assert_eq!(
            verdict,
            Verdict::Gated {
                flag: "spiral.onboarding".to_string(),
                dark: true
            }
        );
        // The flip (the policy's `enabled` list) is the release action:
        // the same merge evaluated after it is no longer dark.
        let mut flipped = p.clone();
        flipped.enabled = vec!["spiral.onboarding".into()];
        let lit = gating_verdict(
            &flipped,
            &FlagRegistry::from_policy(&flipped),
            &["rust/app.rs".to_string()],
            &["spiral.onboarding".to_string()],
        );
        assert_eq!(
            lit,
            Verdict::Gated {
                flag: "spiral.onboarding".to_string(),
                dark: false
            }
        );
    }

    #[test]
    fn a_non_user_facing_change_never_meets_the_gate() {
        let p = policy();
        let verdict = gating_verdict(
            &p,
            &FlagRegistry::new(),
            &[
                "docs/features/238-x.md".to_string(),
                "tests/x.rs".to_string(),
            ],
            &[],
        );
        assert_eq!(verdict, Verdict::NoUserFacingChange);
    }

    #[test]
    fn the_park_span_is_id_stable_and_names_everything() {
        let item = test_item();
        let first = span_flag_gate_parked(
            "2027-01-01T00:00:00Z",
            &item,
            "testfactory",
            9,
            "abc123",
            UngatedReason::MissingFlag,
            &["rust/app.rs".to_string()],
        );
        let again = span_flag_gate_parked(
            "2027-01-02T00:00:00Z",
            &item,
            "testfactory",
            9,
            "abc123",
            UngatedReason::MissingFlag,
            &["rust/app.rs".to_string()],
        );
        assert_eq!(first.id, again.id, "the ts rides out of the id");
        assert_eq!(first.ts, "2027-01-01T00:00:00Z");
        assert_eq!(first.kind, "flag_gate_parked");
        assert_eq!(first.stage, Stage::Merge);
        assert_eq!(first.source, "spiral");
        assert!(is_flag_span(&first));
    }

    #[test]
    fn the_evaluated_span_records_flag_and_darkness() {
        let item = test_item();
        let span = span_flag_evaluated(
            "2027-01-01T00:00:00Z",
            &item,
            "testfactory",
            &FlagAudit {
                pr: 9,
                sha: "abc123".to_string(),
                flag: "spiral.onboarding".to_string(),
                dark: true,
                auto_flip_minutes: Some(1440),
            },
        );
        assert_eq!(span.kind, "flag_evaluated");
        assert_eq!(span.attrs.get("flag"), Some(&json!("spiral.onboarding")));
        assert_eq!(span.attrs.get("dark"), Some(&json!(true)));
        assert_eq!(span.attrs.get("enabled"), Some(&json!(false)));
        assert_eq!(span.attrs.get("auto_flip_minutes"), Some(&json!(1440)));
        assert!(is_flag_span(&span));
    }

    #[test]
    fn an_auto_flip_becomes_due_at_its_minutes() {
        let rule = AutoFlip {
            after_release_minutes: 60,
        };
        let released = "2027-01-01T00:00:00Z";
        assert!(!auto_flip_due(&rule, released, "2027-01-01T00:59:00Z"));
        assert!(auto_flip_due(&rule, released, "2027-01-01T01:00:00Z"));
        // An unparseable stamp reads off honestly.
        assert!(!auto_flip_due(&rule, "garbage", "2027-01-01T01:00:00Z"));
        assert!(!auto_flip_due(&rule, released, "also garbage"));
    }
}
