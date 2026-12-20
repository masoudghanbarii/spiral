//! spiral_core::factory_lifecycle — the pure half of the factory-spec
//! lifecycle (issue #299): the spec document model, the preflight
//! validation (valid / no-op / destructive / affected resources), the
//! deterministic confirmation token of destructive applies, and the
//! member-protection guard every generic mutation path shares.
//!
//! Takes data and returns data: no I/O, no clock; the pure layer of
//! ADR-0001 D2. The persistence half lives in `spiral_store::factory_specs`,
//! the API half in `spiral_cli::factory_spec` — all of them validate
//! through exactly this preflight, so `spiral factory check`, the JSON
//! API and the QA runner cannot drift apart.

use crate::factory::{validate, Factory, Invariants};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The FNV-1a 64-bit offset basis (the same family `factory` hashes with).
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// The FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// The proposed content of one factory spec (issue #299): the factory
/// definition the spec would govern (both TOML texts), the unique spec
/// id, the factory name it governs, the resources it owns and the
/// member-protection flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecDocument {
    /// The unique spec identifier — lowercase letters, digits and `-`.
    pub id: String,
    /// The factory name the spec governs (unique across installed specs).
    pub name: String,
    /// The `factory.toml` text.
    pub factory_toml: String,
    /// The `invariants.toml` text.
    pub invariants_toml: String,
    /// Whether the factory is member-protected once installed: generic
    /// mutation paths (rename, bulk patch) are refused for it. Absent is
    /// `true` — one installed spec installs protected (issue #299,
    /// pitfall 1: a generic rename must never bypass the protection).
    #[serde(default = "default_protected")]
    pub member_protected: bool,
    /// The resource references the spec owns (its records, its streams);
    /// delete removes exactly these and nothing else.
    #[serde(default)]
    pub owned_resources: Vec<String>,
}

/// The default of `member_protected` (issue #299): one installed spec is
/// protected unless the document explicitly declines.
fn default_protected() -> bool {
    true
}

/// One spec's read-only view, so the guards need no persistence types
/// (ADR-0001 D2) and the API answer serialises without leaking the
/// TOML bodies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecView {
    pub id: String,
    pub name: String,
    pub version: u64,
    pub member_protected: bool,
    pub owned_resources: Vec<String>,
}

impl SpecView {
    pub fn of(id: &str, name: &str, version: u64, member_protected: bool) -> SpecView {
        SpecView {
            id: id.to_string(),
            name: name.to_string(),
            version,
            member_protected,
            owned_resources: Vec::new(),
        }
    }

    /// The projection an API answer carries (issue #299): versions,
    /// protection and resources, never the TOML bodies.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "version": self.version,
            "member_protected": self.member_protected,
            "owned_resources": self.owned_resources,
            "stream": outcome_stream(&self.id, self.version),
        })
    }
}

/// The preflight verdict of one proposed spec against the current state
/// (issue #299, handoff step 2): whether it parses and validates,
/// whether it would change nothing, what would be destroyed, and what
/// would be affected. Collected in full — never first-fail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreflightReport {
    /// `true` when the proposed pair parses and validates.
    pub ok: bool,
    /// Every parse/validation problem of the proposed pair.
    pub errors: Vec<String>,
    /// `true` when the proposed document equals the current document.
    pub no_op: bool,
    /// One entry per destructive change (targets removed, budgets
    /// reduced, frozen paths changed). Empty for an install.
    pub destructive: Vec<String>,
    /// The resource references this operation would touch: the union of
    /// the spec's records and streams.
    pub affected_resources: Vec<String>,
}

/// The member-protection guard's refusal (issue #299 pitfall 1): a
/// rename or structural change requested through a generic path for a
/// spec-managed factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberProtected {
    /// The spec identifier that governs the factory.
    pub spec_id: String,
    /// The refused operation's name.
    pub op: String,
}

impl fmt::Display for MemberProtected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "factory is member-protected: governed by spec {:?}; {} through a generic path is refused — use the spec lifecycle (preview, then apply)",
            self.spec_id, self.op
        )
    }
}

/// `spiral_core::factory::Mode`-free spec-id shape: lowercase letters,
/// digits and `-`, non-empty, at most 64 characters — the shape the
/// store's file names and stream ids carry.
pub fn spec_id_is_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

/// The outcome-stream id one spec version writes to (issue #299, step 7):
/// new entries of an updated spec go to the new version-scoped stream,
/// while the entries written before stay queryable under their original
/// id — history is never re-pointed.
pub fn outcome_stream(id: &str, version: u64) -> String {
    format!("{id}-v{version}")
}

/// The two TOML texts through the one parse path (the path both the spec
/// API and `spiral factory check` run through): every problem of either
/// file plus the pair's cross-validation, collected together.
pub fn parse_pair(
    factory_toml: &str,
    invariants_toml: &str,
) -> Result<(Factory, Invariants), Vec<String>> {
    match parse_pair_collecting(factory_toml, invariants_toml) {
        (Some(factory), Some(invariants), errors) if errors.is_empty() => Ok((factory, invariants)),
        (_, _, errors) => Err(errors),
    }
}

/// The collect-everything spelling of [`parse_pair`]: the pair, when it
/// parsed, plus every problem found.
pub fn parse_pair_collecting(
    factory_toml: &str,
    invariants_toml: &str,
) -> (Option<Factory>, Option<Invariants>, Vec<String>) {
    let mut errors = Vec::new();
    let factory = Factory::parse(factory_toml)
        .map_err(|e| errors.push(e))
        .ok();
    let invariants = Invariants::parse(invariants_toml)
        .map_err(|e| errors.push(e))
        .ok();
    if let (Some(factory), Some(invariants)) = (&factory, &invariants) {
        errors.extend(match validate(factory, invariants) {
            Ok(()) => Vec::new(),
            Err(problems) => problems,
        });
    }
    (factory, invariants, errors)
}

/// The preflight of a proposed spec with no current spec (the install
/// and `factory check` shape, issue #299 step 2): one validation pass
/// over the pair. Pure, so the CLI check and the lifecycle API reuse
/// the same entry point.
pub fn preflight_install(factory: &Factory, invariants: &Invariants) -> Vec<String> {
    match validate(factory, invariants) {
        Ok(()) => Vec::new(),
        Err(problems) => problems,
    }
}

/// The preflight of a proposed document (issue #299, step 2): with a
/// current document this is the update preflight — no-op detection,
/// the named destructive changes and the affected resources — without
/// one it is the install preflight (parse + validate only). A document
/// that does not parse or validate answers `ok: false` with its errors;
/// the other fields stay empty. Both the preview phase and the QA
/// runner read this same verdict.
pub fn preflight_document(
    proposed: &SpecDocument,
    current: Option<&SpecDocument>,
    spec_versions: (u64, u64),
) -> PreflightReport {
    let mut report = PreflightReport {
        ok: false,
        errors: Vec::new(),
        no_op: false,
        destructive: Vec::new(),
        affected_resources: Vec::new(),
    };
    let pair = match parse_pair(&proposed.factory_toml, &proposed.invariants_toml) {
        Ok(pair) => pair,
        Err(errors) => {
            report.errors = errors;
            return report;
        }
    };
    report.ok = true;

    match current {
        None => {
            report.no_op = false;
            report.affected_resources = install_affected_resources(proposed);
        }
        Some(current) => {
            report.no_op = proposed == current;
            if !report.no_op {
                let current_pair = parse_pair(&current.factory_toml, &current.invariants_toml)
                    .map_err(|errors| report.errors.extend(errors))
                    .ok();
                if let Some(current_pair) = current_pair {
                    report.destructive = destructive_changes(&current_pair, &pair);
                }
            }
            report.affected_resources = update_affected_resources(
                &current.id,
                spec_versions.0,
                &proposed.id,
                spec_versions.1,
                current,
                proposed,
            );
        }
    }

    report
}

/// The resources one install would touch (issue #299 step 2): the spec
/// record and the version 1 outcome stream.
fn install_affected_resources(document: &SpecDocument) -> Vec<String> {
    let mut resources = vec![format!("spec:{}", document.id)];
    resources.push(format!("stream:{}", outcome_stream(&document.id, 1)));
    for resource in &document.owned_resources {
        if !resources.iter().any(|have| have == resource) {
            resources.push(resource.clone());
        }
    }
    resources
}

/// The resources one update would touch (issue #299): the spec record,
/// both the current version's stream (its history stays, untouched) and
/// the next version's stream, plus the documents' declared resources.
fn update_affected_resources(
    current_id: &str,
    current_version: u64,
    proposed_id: &str,
    proposed_version: u64,
    current: &SpecDocument,
    proposed: &SpecDocument,
) -> Vec<String> {
    let mut resources = vec![
        format!("spec:{proposed_id}"),
        format!("stream:{}", outcome_stream(current_id, current_version)),
        format!("stream:{}", outcome_stream(proposed_id, proposed_version)),
    ];
    for resource in current
        .owned_resources
        .iter()
        .chain(proposed.owned_resources.iter())
    {
        if !resources.iter().any(|have| have == resource) {
            resources.push(resource.clone());
        }
    }
    resources
}

/// The destructive changes of one update (issue #299): targets removed,
/// budgets reduced and frozen paths changed — each named as one entry,
/// so a destructive apply is never silently rejected; the apply asks for
/// its confirmation token instead (pitfall 3). Expanding budgets or
/// adding targets is growth, not destruction.
pub fn destructive_changes(
    current: &(Factory, Invariants),
    proposed: &(Factory, Invariants),
) -> Vec<String> {
    let mut changes = Vec::new();
    let (current_factory, proposed_factory) = (current.0.clone(), proposed.0.clone());

    for target in &current_factory.target {
        if !proposed_factory
            .target
            .iter()
            .any(|have| have.repo == target.repo)
        {
            changes.push(format!("target {} removed", target.repo));
        }
    }

    let budgets = [
        (
            "retries_per_item",
            current_factory.budgets.retries_per_item,
            proposed_factory.budgets.retries_per_item,
        ),
        (
            "run_minutes",
            current_factory.budgets.run_minutes,
            proposed_factory.budgets.run_minutes,
        ),
        (
            "runs_per_hour",
            current_factory.budgets.runs_per_hour,
            proposed_factory.budgets.runs_per_hour,
        ),
        (
            "cooldown_seconds",
            current_factory.budgets.cooldown_seconds,
            proposed_factory.budgets.cooldown_seconds,
        ),
        (
            "max_pending",
            current_factory.budgets.max_pending,
            proposed_factory.budgets.max_pending,
        ),
        (
            "improve.max_open",
            current_factory.improve.max_open,
            proposed_factory.improve.max_open,
        ),
        (
            "promotion.after",
            current_factory.promotion.after,
            proposed_factory.promotion.after,
        ),
    ];
    for (name, before, after) in budgets {
        if after < before {
            changes.push(format!("budget {name} reduced from {before} to {after}"));
        }
    }

    for path in &current_factory.frozen.paths {
        if !proposed_factory.frozen.paths.contains(path) {
            changes.push(format!("frozen path {path:?} removed"));
        }
    }
    for path in &proposed_factory.frozen.paths {
        if !current_factory.frozen.paths.contains(path) {
            changes.push(format!("frozen path {path:?} added"));
        }
    }

    changes
}

/// The deterministic confirmation token of one destructive apply
/// (issue #299 step 4): FNV-1a over the spec id, the version transition
/// and both TOML texts — re-derived at apply time, so any drift between
/// the preview that armed the token and the apply that presents it is
/// refused. Spelled `sp-` over a 12-hex digest.
pub fn confirm_token(
    spec_id: &str,
    from_version: u64,
    to_version: u64,
    factory_toml: &str,
    invariants_toml: &str,
) -> String {
    let mut hash = FNV1A_OFFSET;
    let mut step = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    };
    for part in [
        spec_id.as_bytes(),
        from_version.to_string().as_bytes(),
        to_version.to_string().as_bytes(),
        factory_toml.as_bytes(),
        invariants_toml.as_bytes(),
    ] {
        for byte in part {
            step(*byte);
        }
        step(0x1f);
    }
    format!("sp-{hash:012x}")
}

/// Whether a presented token is the expected one (issue #299): a plain
/// equality — the token is an opaque capability string, compared once at
/// the apply gate.
pub fn token_matches(token: &str, expected: &str) -> bool {
    token == expected
}

/// The member-protection guard (issue #299 step 6): every code path that
/// can mutate a factory's name or structural properties calls this
/// before mutating. A spec-managed (`member_protected`) factory rejects
/// a requested rename through a generic path with a clear error; the
/// authorized lifecycle path is exempt by construction — it never renames.
pub fn guard_member_mutation(
    spec: Option<&SpecView>,
    op: &str,
    requested_name: &str,
) -> Result<(), MemberProtected> {
    let Some(spec) = spec else {
        return Ok(());
    };
    if !spec.member_protected {
        return Ok(());
    }
    if requested_name == spec.name {
        return Ok(());
    }
    Err(MemberProtected {
        spec_id: spec.id.clone(),
        op: op.to_string(),
    })
}
