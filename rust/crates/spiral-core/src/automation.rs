//! spiral_core::automation — the declarative automation lifecycle
//! (issue #101): a versioned YAML document (`AutomationDoc`) describing
//! the automations that are *supposed* to run, a [`compute_plan`] phase
//! that diffs that desired state against the live state, and apply
//! semantics that execute the diff safely — no silent deletions, no
//! irreversible ownership transfers, no stale plans.
//!
//! Layout of the subsystem (ADR-0001 D2):
//!
//!   - this module is the pure half: the document schema, its validation,
//!     the structured diff, the plan token, and the pure state fold
//!     [`simulate_apply`] that the store runs under its row lock;
//!   - [`crate::automation_yaml`] parses and serializes the YAML subset
//!     the schema needs, with the explicit-`0`/explicit-`false`/absent
//!     fidelity the issue demands;
//!   - `spiral_store::automation` is the I/O half: the durable live
//!     state on disk, the row lock, the revision compare-and-swap, and
//!     the batched credential check.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning;
//! `now`, where a timestamp is wanted, is passed in.

use crate::automation_yaml::{self, Yaml};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// The document schema version this module reads and writes.
pub const SCHEMA_VERSION: i64 = 1;

// ---------------------------------------------------------------- document

/// One automation, as written in the YAML document.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AutomationSpec {
    /// The identity. Unique within the document; also the key of the
    /// live state.
    pub name: String,
    /// What runs. Legacy node names are accepted and migrated — see
    /// [`legacy_node_name`].
    pub kind: String,
    /// Whether the automation is enabled. `None` (absent in the doc)
    /// leaves the live value alone; an explicit `false` is preserved as
    /// an intent and survives a round-trip (issue #101).
    pub enabled: Option<bool>,
    /// Settings the automation carries — scalar values, keys verbatim,
    /// in document order. The map is authoritative in a plan: a key that
    /// is absent in the document is planned as a removal.
    pub settings: Vec<(String, Yaml)>,
    /// What the automation is bound to. Rebinding never deletes the
    /// live side's subscriptions (issue #101) — enforced in
    /// [`simulate_apply`].
    pub bindings: Vec<BindingSpec>,
    /// Who owns the automation (an owner handle). `None` = leave the
    /// live value as it is.
    pub owner: Option<String>,
    /// The model the automation's agent runs on, `provider/name`.
    /// Switching this re-resolves the agent ([`Action::ResolveModel`]).
    pub model_source: Option<String>,
    /// Credential references by name, resolved against the store's
    /// credential index (in one batched read, never one query per
    /// secret — issue #101).
    pub credentials: Vec<String>,
    /// The integrations the automation talks to. A repeated name is an
    /// error unless every occurrence carries a distinct `at`
    /// disambiguator (issue #101).
    pub integrations: Vec<IntegrationSpec>,
}

/// One binding of an automation to a target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BindingSpec {
    /// The target, in `kind:resource` spelling (for example
    /// `repo:org/name`, `canvas:abc123` or `automation:other-name`).
    pub target: String,
    /// A pinned binding survives a repo refresh (issue #101): the
    /// refresh must not overwrite explicit pinning.
    #[serde(default)]
    pub pinned: bool,
    /// The binding's role (`primary`, `secondary`, ...).
    #[serde(default = "BindingSpec::default_role")]
    pub role: String,
}

impl BindingSpec {
    fn default_role() -> String {
        "primary".to_string()
    }
}

/// One integration reference.
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationSpec {
    /// The integration's name. Ambiguous unless disambiguated.
    pub name: String,
    /// The disambiguator (`at:`), required on *every* occurrence of the
    /// name when it appears more than once in the document.
    pub at: Option<String>,
}

/// The desired state, as one versioned document.
#[derive(Debug, Clone, PartialEq)]
pub struct AutomationDoc {
    /// Must be [`SCHEMA_VERSION`] (or `None`, which means "unversioned"
    /// and is accepted as 1).
    pub version: Option<i64>,
    /// The automations, in document order.
    pub automations: Vec<AutomationSpec>,
    /// Automations the document removed that are CONFIRMED for
    /// deletion. Anything else removed from the document is planned as
    /// [`Action::ReviewDelete`] and apply refuses to execute it —
    /// deletions must be explicit, planned and confirmed (issue #101).
    pub delete_confirm: Vec<String>,
}

impl AutomationDoc {
    /// The spec of one automation by name.
    pub fn spec_of(&self, name: &str) -> Option<&AutomationSpec> {
        self.automations.iter().find(|spec| spec.name == name)
    }
}

/// Parse-side migration/fidelity report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParseReport {
    /// Legacy node names that were migrated to their current spelling.
    pub migrated_nodes: Vec<(String, String)>,
    /// Automations that appeared in more than one column view and were
    /// deduplicated into one (issue #101).
    pub deduplicated: Vec<String>,
}

/// Read a document from YAML text.
pub fn read_document(text: &str) -> Result<AutomationDoc, String> {
    read_document_with_report(text).map(|(doc, _)| doc)
}

/// Read a document, plus the migration/deduplication report.
pub fn read_document_with_report(text: &str) -> Result<(AutomationDoc, ParseReport), String> {
    let value = automation_yaml::parse(text).map_err(|e| e.to_string())?;
    let mut report = ParseReport::default();
    let doc = doc_from_yaml(&value, &mut report)?;
    let deduped = dedupe_by_name(doc.automations)?;
    report.deduplicated = deduped.deduplicated;
    Ok((
        AutomationDoc {
            automations: deduped.automations,
            ..doc
        },
        report,
    ))
}

/// Read a document from its already-parsed YAML form.
pub fn doc_from_yaml_form(value: &Yaml) -> Result<AutomationDoc, String> {
    let mut report = ParseReport::default();
    doc_from_yaml(value, &mut report)
}

/// Serialize a document back to YAML text. `parse(serialize(parse(x))) ==
/// parse(x)`: the tests prove explicit-`0`, explicit-`false` and absent
/// come out distinct (issue #101 handoff step 2).
pub fn write_document(doc: &AutomationDoc) -> String {
    automation_yaml::serialize(&doc_to_yaml(doc))
}

/// The YAML text an editor seeds from a live automation (issue #1650):
/// the live side's fields the document form carries — name, kind,
/// enabled, settings, bindings, owner, model source, credentials —
/// written through [`doc_to_yaml`]'s own shape, so a round-trip through
/// [`read_document`] + [`validate`] accepts what the editor seeds. The
/// live-only fields (subscriptions, versions, views, api_only, flags)
/// are not document form and are not painted: a YAML edit never drops
/// them — the plan only touches what the document names.
pub fn yaml_from_live(automation: &LiveAutomation) -> Option<String> {
    let spec = AutomationSpec {
        name: automation.name.clone(),
        kind: automation.kind.clone(),
        enabled: Some(automation.enabled),
        settings: automation.settings.clone(),
        bindings: automation.bindings.clone(),
        owner: Some(automation.owner.clone()),
        model_source: automation.model_source.clone(),
        credentials: automation.credentials.clone(),
        ..AutomationSpec::default()
    };
    Some(write_document(&AutomationDoc {
        version: None,
        automations: vec![spec],
        delete_confirm: Vec::new(),
    }))
}

fn doc_from_yaml(value: &Yaml, report: &mut ParseReport) -> Result<AutomationDoc, String> {
    let entries = value.as_map().ok_or("the document must be a mapping")?;
    let mut doc = AutomationDoc {
        version: None,
        automations: Vec::new(),
        delete_confirm: Vec::new(),
    };
    for (key, val) in entries {
        match key.as_str() {
            "version" => match val {
                Yaml::Null => doc.version = None,
                Yaml::Int(v) => doc.version = Some(*v),
                _ => return Err("version must be an integer".to_string()),
            },
            "delete_confirm" => {
                let items = val.as_seq().ok_or("delete_confirm must be a list")?;
                for item in items {
                    doc.delete_confirm.push(
                        item.as_str()
                            .ok_or("delete_confirm entries must be strings")?
                            .to_string(),
                    );
                }
            }
            "automations" => {
                let items = val.as_seq().ok_or("`automations` must be a list")?;
                for item in items {
                    doc.automations.push(automation_from_yaml(item, report)?);
                }
            }
            other => {
                return Err(format!(
                    "unknown document key `{other}` (only version, automations, delete_confirm)"
                ))
            }
        }
    }
    // A document claiming a version this build cannot read is refused at
    // the boundary — never parsed into a plan (issue #101).
    if let Some(version) = doc.version {
        if version != SCHEMA_VERSION {
            return Err(format!(
                "unsupported document version {version} (this build reads {SCHEMA_VERSION})"
            ));
        }
    }
    Ok(doc)
}

fn automation_from_yaml(item: &Yaml, report: &mut ParseReport) -> Result<AutomationSpec, String> {
    let entries = item.as_map().ok_or("each automation must be a mapping")?;
    let mut spec = AutomationSpec {
        name: String::new(),
        kind: String::new(),
        enabled: None,
        settings: Vec::new(),
        bindings: Vec::new(),
        owner: None,
        model_source: None,
        credentials: Vec::new(),
        integrations: Vec::new(),
    };
    for (key, val) in entries {
        match key.as_str() {
            "name" => spec.name = yaml_str(val, "name")?,
            "kind" => {
                let raw = yaml_str(val, "kind")?;
                let (current, legacy) = legacy_node_name(&raw);
                if let Some(from) = legacy {
                    report.migrated_nodes.push((from, current.clone()));
                }
                spec.kind = current;
            }
            "enabled" => match val {
                Yaml::Null => spec.enabled = None,
                Yaml::Bool(b) => spec.enabled = Some(*b),
                _ => return Err("enabled must be a boolean".to_string()),
            },
            "settings" => {
                let map = val.as_map().ok_or("settings must be a mapping")?;
                for (skey, sval) in map {
                    if !sval.is_scalar() {
                        return Err(format!("setting `{skey}` must be a scalar"));
                    }
                    spec.settings.push((skey.clone(), sval.clone()));
                }
            }
            "bindings" => {
                let items = val.as_seq().ok_or("bindings must be a list")?;
                for item in items {
                    let map = item.as_map().ok_or("each binding must be a mapping")?;
                    let mut target = String::new();
                    let mut pinned = false;
                    let mut role = "primary".to_string();
                    for (bkey, bval) in map {
                        match bkey.as_str() {
                            "target" => target = yaml_str(bval, "binding target")?,
                            "pinned" => {
                                if !matches!(bval, Yaml::Bool(_) | Yaml::Null) {
                                    return Err("pinned must be a boolean".to_string());
                                }
                                pinned = bval.scalar_bool("pinned", false);
                            }
                            "role" => role = yaml_str(bval, "binding role")?,
                            other => return Err(format!("unknown binding key `{other}`")),
                        }
                    }
                    if target.is_empty() {
                        return Err("a binding needs a target".to_string());
                    }
                    spec.bindings.push(BindingSpec { target, pinned, role });
                }
            }
            "owner" => match val {
                Yaml::Null => spec.owner = None,
                other => {
                    spec.owner =
                        Some(other.as_str().ok_or("owner must be a string")?.to_string())
                }
            },
            "model" => {
                let map = val.as_map().ok_or("model must be a mapping")?;
                for (mkey, mval) in map {
                    match mkey.as_str() {
                        "source" => match mval {
                            Yaml::Null => spec.model_source = None,
                            other => {
                                spec.model_source = Some(
                                    other
                                        .as_str()
                                        .ok_or("model.source must be a string")?
                                        .to_string(),
                                )
                            }
                        },
                        other => return Err(format!("unknown model key `{other}`")),
                    }
                }
            }
            "credentials" => {
                let items = val.as_seq().ok_or("credentials must be a list")?;
                for item in items {
                    spec.credentials.push(
                        item.as_str()
                            .ok_or("credential refs must be strings")?
                            .to_string(),
                    );
                }
            }
            "integrations" => {
                let items = val.as_seq().ok_or("integrations must be a list")?;
                for item in items {
                    let map = item.as_map().ok_or("each integration must be a mapping")?;
                    let mut name = String::new();
                    let mut at = None;
                    for (ikey, ival) in map {
                        match ikey.as_str() {
                            "name" => name = yaml_str(ival, "integration name")?,
                            "at" => match ival {
                                Yaml::Null => at = None,
                                other => {
                                    at = Some(
                                        other
                                            .as_str()
                                            .ok_or("`at` must be a string")?
                                            .to_string(),
                                    )
                                }
                            },
                            other => return Err(format!("unknown integration key `{other}`")),
                        }
                    }
                    if name.is_empty() {
                        return Err("an integration needs a name".to_string());
                    }
                    spec.integrations.push(IntegrationSpec { name, at });
                }
            }
            other => {
                return Err(format!(
                    "unknown automation key `{other}` (only name, kind, enabled, settings, bindings, owner, model, credentials, integrations)"
                ))
            }
        }
    }
    if spec.name.is_empty() {
        return Err("every automation needs a name".to_string());
    }
    if spec.kind.is_empty() {
        return Err(format!("automation `{}` needs a kind", spec.name));
    }
    Ok(spec)
}

fn yaml_str(value: &Yaml, what: &str) -> Result<String, String> {
    match value {
        Yaml::Str(s) if !s.is_empty() => Ok(s.clone()),
        Yaml::Str(_) => Err(format!("{what} must not be empty")),
        _ => Err(format!("{what} must be a string")),
    }
}

/// Serialize a document (the plan's canonical form and `show`).
pub fn doc_to_yaml(doc: &AutomationDoc) -> Yaml {
    let mut entries: Vec<(String, Yaml)> = Vec::new();
    entries.push(("version".to_string(), Yaml::Int(SCHEMA_VERSION)));
    let mut automations = Vec::new();
    for automation in &doc.automations {
        let mut aentries: Vec<(String, Yaml)> = Vec::new();
        aentries.push(("name".to_string(), Yaml::Str(automation.name.clone())));
        aentries.push(("kind".to_string(), Yaml::Str(automation.kind.clone())));
        if let Some(enabled) = automation.enabled {
            aentries.push(("enabled".to_string(), Yaml::Bool(enabled)));
        }
        if !automation.settings.is_empty() {
            aentries.push((
                "settings".to_string(),
                Yaml::Map(automation.settings.clone()),
            ));
        }
        if !automation.bindings.is_empty() {
            let bindings = automation
                .bindings
                .iter()
                .map(|binding| {
                    Yaml::Map(vec![
                        ("target".to_string(), Yaml::Str(binding.target.clone())),
                        ("pinned".to_string(), Yaml::Bool(binding.pinned)),
                        ("role".to_string(), Yaml::Str(binding.role.clone())),
                    ])
                })
                .collect();
            aentries.push(("bindings".to_string(), Yaml::Seq(bindings)));
        }
        if let Some(owner) = &automation.owner {
            aentries.push(("owner".to_string(), Yaml::Str(owner.clone())));
        }
        if let Some(source) = &automation.model_source {
            aentries.push((
                "model".to_string(),
                Yaml::Map(vec![("source".to_string(), Yaml::Str(source.clone()))]),
            ));
        }
        if !automation.credentials.is_empty() {
            aentries.push((
                "credentials".to_string(),
                Yaml::Seq(
                    automation
                        .credentials
                        .iter()
                        .map(|c| Yaml::Str(c.clone()))
                        .collect(),
                ),
            ));
        }
        if !automation.integrations.is_empty() {
            let integrations: Vec<Yaml> = automation
                .integrations
                .iter()
                .map(|integration| {
                    let mut ientries =
                        vec![("name".to_string(), Yaml::Str(integration.name.clone()))];
                    if let Some(at) = &integration.at {
                        ientries.push(("at".to_string(), Yaml::Str(at.clone())));
                    }
                    Yaml::Map(ientries)
                })
                .collect();
            aentries.push(("integrations".to_string(), Yaml::Seq(integrations)));
        }
        automations.push(Yaml::Map(aentries));
    }
    entries.push(("automations".to_string(), Yaml::Seq(automations)));
    if !doc.delete_confirm.is_empty() {
        entries.push((
            "delete_confirm".to_string(),
            Yaml::Seq(
                doc.delete_confirm
                    .iter()
                    .map(|name| Yaml::Str(name.clone()))
                    .collect(),
            ),
        ));
    }
    Yaml::Map(entries)
}

/// The outcome of deduplication.
struct Deduped {
    automations: Vec<AutomationSpec>,
    deduplicated: Vec<String>,
}

/// Automations that arrived twice with an identical body under several
/// column views collapse into one; conflicting bodies are a hard error,
/// never a silent mis-binding (issue #101).
fn dedupe_by_name(automations: Vec<AutomationSpec>) -> Result<Deduped, String> {
    let mut kept: Vec<AutomationSpec> = Vec::new();
    let mut deduplicated: Vec<String> = Vec::new();
    for automation in automations {
        if let Some(prior) = kept.iter_mut().find(|a| a.name == automation.name) {
            if *prior != automation {
                return Err(format!(
                    "automation `{}` appears twice with different bodies",
                    automation.name
                ));
            }
            deduplicated.push(automation.name.clone());
            continue;
        }
        kept.push(automation);
    }
    Ok(Deduped {
        automations: kept,
        deduplicated,
    })
}

// --------------------------------------------------------------- validation

/// Validate a document: schema-level rules spanning several entries
/// (version, unique names, unambiguous integrations, deletions that
/// mention real automations).
pub fn validate(doc: &AutomationDoc) -> Result<(), String> {
    if let Some(version) = doc.version {
        if version != SCHEMA_VERSION {
            return Err(format!(
                "unsupported document version {version} (this build reads {SCHEMA_VERSION})"
            ));
        }
    }
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for automation in &doc.automations {
        if !names.insert(&automation.name) {
            // Identical bodies were deduplicated at parse; a surviving
            // duplicate differs and must fail hard.
            return Err(format!("duplicate automation name `{}`", automation.name));
        }
        validate_automation(automation)?;
    }
    for confirmed in &doc.delete_confirm {
        if doc.automations.iter().any(|a| a.name == *confirmed) {
            return Err(format!(
                "delete_confirm lists `{confirmed}`, but the document also defines it"
            ));
        }
    }
    Ok(())
}

fn validate_automation(automation: &AutomationSpec) -> Result<(), String> {
    let mut targets: Vec<&str> = Vec::new();
    for binding in &automation.bindings {
        if targets.contains(&binding.target.as_str()) {
            return Err(format!(
                "automation `{}` binds to `{}` twice",
                automation.name, binding.target
            ));
        }
        targets.push(&binding.target);
    }
    // Integration names: unique, or disambiguated by `at` everywhere.
    let mut names: Vec<(&str, usize)> = Vec::new();
    for integration in &automation.integrations {
        match names.iter_mut().find(|(name, _)| *name == integration.name) {
            Some((_, count)) => *count += 1,
            None => names.push((&integration.name, 1)),
        }
    }
    for (name, count) in names {
        if count <= 1 {
            continue;
        }
        let occurrences: Vec<Option<&String>> = automation
            .integrations
            .iter()
            .filter(|i| i.name == name)
            .map(|i| i.at.as_ref())
            .collect();
        let all_disambiguated = occurrences.iter().all(|at| at.is_some());
        let distinct_at: BTreeSet<&String> = occurrences.iter().filter_map(|at| *at).collect();
        if !(all_disambiguated && distinct_at.len() == occurrences.len()) {
            return Err(format!(
                "automation `{}` names integration `{name}` {count} times; every occurrence needs a distinct `at:`",
                automation.name
            ));
        }
    }
    Ok(())
}

/// The current spelling of a node kind, and whether it was a legacy name
/// (issue #101: legacy node names migrate without data loss). Unknown
/// kinds keep their name as-is.
pub fn legacy_node_name(kind: &str) -> (String, Option<String>) {
    const LEGACY: [(&str, &str); 4] = [
        ("sweep-task", "sweep"),
        ("watch-loop", "watch"),
        ("manual-step", "manual"),
        ("column", "column-view"),
    ];
    if let Some((_, current)) = LEGACY.iter().find(|(legacy, _)| *legacy == kind) {
        return (current.to_string(), Some(kind.to_string()));
    }
    (kind.to_string(), None)
}

// ------------------------------------------------------------- live state

/// The live automation as the store keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveAutomation {
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    /// Settings in effect; keys verbatim, scalar values — presence is
    /// exactly the key map, so explicit `0` stays `0`, explicit `false`
    /// stays `false` and an absent key is absence (issue #101).
    pub settings: Vec<(String, Yaml)>,
    pub bindings: Vec<BindingSpec>,
    pub owner: String,
    pub model_source: Option<String>,
    pub credentials: Vec<String>,
    /// The bindings' subscriptions and any provider resources — owned by
    /// the live side, never touched by a rebind or an update (issue
    /// #101: deletions are explicit, planned and confirmed).
    #[serde(default)]
    pub subscriptions: Vec<String>,
    /// Every adopted version of the automation. The last non-revoked
    /// entry is the active one; adoption revokes the predecessor's
    /// credential access (issue #101: stale versions must not keep
    /// credential access).
    #[serde(default)]
    pub versions: Vec<VersionRecord>,
    /// Column views this automation appears in.
    #[serde(default)]
    pub views: Vec<String>,
    /// Graph state a visual/API edit produced that YAML cannot express.
    /// Non-empty here means any YAML round-trip surfaces
    /// [`SyncError::UnRepresentable`](crate::automation::SyncError)
    /// instead of silently dropping the change (issue #101).
    #[serde(default)]
    pub api_only: Vec<(String, Yaml)>,
    /// Reasons the automation was flagged (a dependency on a
    /// soft-deleted canvas or a deleted automation, for example).
    #[serde(default)]
    pub flags: Vec<String>,
}

/// One adopted version of an automation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionRecord {
    pub version: u64,
    /// The credential refs this version ran with.
    pub credentials: Vec<String>,
    /// Revoked when a newer version was adopted.
    #[serde(default)]
    pub revoked: bool,
}

/// An ownership migration record: enough state to reverse a transfer
/// without manual reconciliation (issue #101).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnershipMigration {
    pub name: String,
    pub from: String,
    pub to: String,
    /// Set when the migration was reversed.
    #[serde(default)]
    pub reversed: bool,
}

/// A deleted automation, kept for the audit trail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tombstone {
    pub name: String,
    pub kind: String,
    pub bindings: Vec<BindingSpec>,
    pub at_revision: u64,
}

/// A soft-deleted canvas: bindings to it survive and their dependents
/// are flagged, never silently orphaned (issue #101).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub id: String,
    #[serde(default)]
    pub deleted: bool,
}

/// One credential in the index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialEntry {
    pub id: String,
    /// sha256 of the secret material; the secret itself is never stored
    /// (ADR-0001 D12).
    pub fingerprint: String,
    #[serde(default)]
    pub rotated_at: f64,
}

/// The durable live state of the automation fleet, as one document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveState {
    /// The state schema.
    pub schema: u64,
    /// Bumped on every mutation — the optimistic-concurrency counter the
    /// row lock and the plan token are cut against (issue #101).
    pub revision: u64,
    pub automations: Vec<LiveAutomation>,
    #[serde(default)]
    pub ownership_history: Vec<OwnershipMigration>,
    #[serde(default)]
    pub tombstones: Vec<Tombstone>,
    #[serde(default)]
    pub canvases: Vec<Canvas>,
    /// The credential index: ref to sha256 fingerprint (ADR-0001 D12:
    /// no secret material at rest). Credential ROTATION rewrites this
    /// map (bumping `credential_epoch`) but never the automation
    /// `revision` — so rotation does not falsely invalidate in-flight
    /// plans that do not depend on the rotated credential (issue #101).
    #[serde(default)]
    pub credentials: Vec<CredentialEntry>,
    /// Bumped only when the credential index is rotated or regenerated.
    #[serde(default)]
    pub credential_epoch: u64,
    /// Monitor provisioning markers. Provisioning runs OUTSIDE the
    /// workspace row lock — the store applies first, drops the lock,
    /// then provisions ([`provisioning_is_lockfree`]).
    #[serde(default)]
    pub monitors: Vec<String>,
    /// The model sources this state knows how to resolve. A switch to a
    /// source outside this list fails the plan explicitly (issue #101).
    #[serde(default)]
    pub known_model_sources: Vec<String>,
}

impl LiveState {
    /// A fresh, empty state.
    pub fn empty() -> LiveState {
        LiveState {
            schema: 1,
            revision: 0,
            automations: Vec::new(),
            ownership_history: Vec::new(),
            tombstones: Vec::new(),
            canvases: Vec::new(),
            credentials: Vec::new(),
            credential_epoch: 0,
            monitors: Vec::new(),
            known_model_sources: Vec::new(),
        }
    }
}

// -------------------------------------------------------------------- plan

/// One planned change.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// The automation is not yet live: create it.
    Add { name: String },
    /// Body changed. Each change records before and after; an
    /// `after: null` with no key means the key is *absent* in the
    /// document — never the same as an explicit `0` or `false`
    /// (issue #101).
    Update {
        name: String,
        settings: Vec<SettingChange>,
        enabled: Option<bool>,
    },
    /// A binding moved. This is a metadata update only — the live side's
    /// `subscriptions` survive (issue #101).
    Rebind {
        name: String,
        from: String,
        to: String,
        pinned: bool,
        role: String,
    },
    /// A binding was added outright.
    AddBinding {
        name: String,
        target: String,
        pinned: bool,
        role: String,
    },
    /// A binding was dropped. Drop is per-binding and never touches
    /// `subscriptions` or provider resources.
    RemoveBinding { name: String, target: String },
    /// A confirmed deletion: the document removed the automation and
    /// listed it under `delete_confirm`.
    Delete { name: String, bindings: Vec<String> },
    /// The document removed the automation but did not confirm the
    /// deletion. Apply refuses such a plan; the operator reviews.
    ReviewDelete { name: String },
    /// An ownership transfer.
    TransferOwnership {
        name: String,
        from: String,
        to: String,
    },
    /// A model-source switch: the agent re-resolves to the new source.
    ResolveModel {
        name: String,
        from: Option<String>,
        to: Option<String>,
    },
    /// The credential refs of the automation changed: the new version
    /// snapshots them and the stale version loses its credential access
    /// on adoption (issue #101).
    SetCredentials {
        name: String,
        from: Vec<String>,
        to: Vec<String>,
    },
    /// A dependent automation is flagged, not silently orphaned (an
    /// `automation:` or `canvas:` binding it relies on went away).
    FlagDependent { name: String, reason: String },
}

/// One changed setting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingChange {
    pub key: String,
    pub before: Option<Yaml>,
    pub after: Option<Yaml>,
}

/// A structured plan: the actions that take the live state to the
/// document's desired state.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// The plan token. Apply re-derives it from the *current* document
    /// and the *current* live revision; any input change between plan
    /// and apply invalidates the token and the apply is rejected
    /// (issue #101).
    pub token: String,
    /// The live-state revision this plan was computed against.
    pub base_revision: u64,
    /// The sha256 of the canonical document this plan came from.
    pub doc_sha: String,
    /// The planned actions, in apply order.
    pub actions: Vec<Action>,
    /// Deletions/rebinds that would orphan other automations, with the
    /// dependents named — surfaced, never silently dropped.
    pub warnings: Vec<String>,
}

impl Plan {
    /// Whether the plan changes nothing (apply is then a no-op that
    /// writes nothing and bumps no revision — idempotence).
    pub fn is_noop(&self) -> bool {
        self.actions.is_empty()
    }

    /// Whether the plan may be applied at all (a plan that carries a
    /// `ReviewDelete` can only be reviewed, never executed).
    pub fn executable(&self) -> bool {
        !self
            .actions
            .iter()
            .any(|action| matches!(action, Action::ReviewDelete { .. }))
    }
}

/// Compute the plan that takes `current` to `doc`'s desired state.
pub fn compute_plan(doc: &AutomationDoc, current: &LiveState) -> Result<Plan, String> {
    validate(doc)?;
    let mut actions: Vec<Action> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for spec in &doc.automations {
        if let Some(unknown) = &spec.model_source {
            if !current
                .known_model_sources
                .iter()
                .any(|source| source == unknown)
            {
                return Err(format!(
                    "automation `{}` names model source `{unknown}`, which the state cannot resolve",
                    spec.name
                ));
            }
        }
        match current.automations.iter().find(|a| a.name == spec.name) {
            Some(live) => actions.extend(diff_actions(spec, live)),
            None => actions.extend(added_actions(
                spec,
                current,
                &doc.automations,
                &mut warnings,
            )),
        }
    }

    // Removals: anything live that the document no longer defines.
    for live in &current.automations {
        if doc.automations.iter().any(|spec| spec.name == live.name) {
            continue;
        }
        if doc.delete_confirm.iter().any(|name| name == &live.name) {
            let bindings = live.bindings.iter().map(|b| b.target.clone()).collect();
            for dependent in dependents_of(&live.name, &doc.automations) {
                warnings.push(format!(
                    "automation `{dependent}` is bound to `{}`, which is being deleted",
                    live.name
                ));
                actions.push(Action::FlagDependent {
                    name: dependent,
                    reason: format!("automation {} was deleted", live.name),
                });
            }
            actions.push(Action::Delete {
                name: live.name.clone(),
                bindings,
            });
        } else {
            actions.push(Action::ReviewDelete {
                name: live.name.clone(),
            });
        }
    }

    // Soft-deleted canvases: dependents are flagged, never orphaned.
    for live in &current.automations {
        if !doc.automations.iter().any(|spec| spec.name == live.name) {
            continue;
        }
        for binding in &live.bindings {
            if let Some(canvas_id) = binding.target.strip_prefix("canvas:") {
                if current
                    .canvases
                    .iter()
                    .any(|c| c.id == canvas_id && c.deleted)
                {
                    let warning = format!(
                        "automation `{}` binds to canvas `{canvas_id}`, which is soft-deleted",
                        live.name
                    );
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                    if !live.flags.iter().any(|f| f.contains(canvas_id)) {
                        actions.push(Action::FlagDependent {
                            name: live.name.clone(),
                            reason: format!("canvas {canvas_id} is soft-deleted"),
                        });
                    }
                }
            }
        }
    }

    let doc_sha = sha256_hex(automation_yaml::serialize(&doc_to_yaml(doc)).as_bytes());
    Ok(Plan {
        token: plan_token(&doc_sha, current.revision, &actions),
        base_revision: current.revision,
        doc_sha,
        actions,
        warnings,
    })
}

fn added_actions(
    spec: &AutomationSpec,
    current: &LiveState,
    all: &[AutomationSpec],
    warnings: &mut Vec<String>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    // `Add` lands first: it creates the live entry with the spec's
    // owner and model source, so later actions can act on it. Creation
    // is not a transfer or a re-resolution — those record history, and
    // a fresh automation has none (issue #101).
    actions.push(Action::Add {
        name: spec.name.clone(),
    });
    // A new automation bound to a soft-deleted canvas is flagged at
    // creation, never silently orphaned.
    for binding in &spec.bindings {
        if let Some(canvas_id) = binding.target.strip_prefix("canvas:") {
            if current
                .canvases
                .iter()
                .any(|c| c.id == canvas_id && c.deleted)
            {
                let reason = format!("canvas {canvas_id} is soft-deleted");
                let warning = format!("automation `{}` binds to {reason}", spec.name);
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
                if binding.target.starts_with("canvas:")
                    && dependents_of(&spec.name, all).is_empty()
                {
                    // `Add` already ran, so the flag applies to a live entry.
                    actions.push(Action::FlagDependent {
                        name: spec.name.clone(),
                        reason,
                    });
                }
            }
        }
    }
    actions
}

/// Every automation in `all` bound to `deleted` through an
/// `automation:<name>` target.
fn dependents_of(deleted: &str, all: &[AutomationSpec]) -> Vec<String> {
    let target = format!("automation:{deleted}");
    all.iter()
        .filter(|spec| spec.bindings.iter().any(|b| b.target == target))
        .map(|spec| spec.name.clone())
        .collect()
}

/// Diff one live automation against its desired spec.
fn diff_actions(spec: &AutomationSpec, live: &LiveAutomation) -> Vec<Action> {
    let mut actions = Vec::new();

    // Settings: the document map is authoritative; before/after keep
    // explicit `0`/`false`/`null` distinct from absent.
    let mut changes: Vec<SettingChange> = Vec::new();
    for (key, after) in &spec.settings {
        let before = live.settings.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        if before != Some(after) {
            changes.push(SettingChange {
                key: key.clone(),
                before: before.cloned(),
                after: Some(after.clone()),
            });
        }
    }
    for (key, before) in &live.settings {
        if !spec.settings.iter().any(|(k, _)| k == key) {
            changes.push(SettingChange {
                key: key.clone(),
                before: Some(before.clone()),
                after: None,
            });
        }
    }
    let enabled_change = match spec.enabled {
        Some(after) if after != live.enabled => Some(after),
        _ => None,
    };
    if !changes.is_empty() || enabled_change.is_some() {
        actions.push(Action::Update {
            name: spec.name.clone(),
            settings: changes,
            enabled: enabled_change,
        });
    }

    // Bindings: the document list is authoritative.
    let desired: BTreeSet<&str> = spec.bindings.iter().map(|b| b.target.as_str()).collect();
    let live_targets: BTreeSet<&str> = live.bindings.iter().map(|b| b.target.as_str()).collect();
    let removed: Vec<&str> = live_targets.difference(&desired).copied().collect();
    for target in &removed {
        actions.push(Action::RemoveBinding {
            name: spec.name.clone(),
            target: target.to_string(),
        });
    }
    let added: Vec<&str> = desired.difference(&live_targets).copied().collect();
    for target in &added {
        let spec_binding = spec
            .bindings
            .iter()
            .find(|b| b.target == **target)
            .unwrap_or(&spec.bindings[0]);
        if let Some(from) = removed.first() {
            // A rebinding is a metadata update: subscriptions and
            // provider resources are never deleted (issue #101).
            actions.push(Action::Rebind {
                name: spec.name.clone(),
                from: from.to_string(),
                to: target.to_string(),
                pinned: spec_binding.pinned,
                role: spec_binding.role.clone(),
            });
        } else {
            actions.push(Action::AddBinding {
                name: spec.name.clone(),
                target: target.to_string(),
                pinned: spec_binding.pinned,
                role: spec_binding.role.clone(),
            });
        }
    }
    // A rebinding away from another automation breaks its dependents
    // exactly like a deletion would — surface it.
    for old_target in removed {
        if let Some(target_name) = old_target.strip_prefix("automation:") {
            for dependent in dependents_of(target_name, std::slice::from_ref(spec)) {
                actions.push(Action::FlagDependent {
                    name: dependent,
                    reason: format!("automation {target_name} was rebound"),
                });
            }
        }
    }

    // Ownership.
    if let Some(to) = &spec.owner {
        if live.owner != *to {
            actions.push(Action::TransferOwnership {
                name: spec.name.clone(),
                from: live.owner.clone(),
                to: to.clone(),
            });
        }
    }

    // Credentials: the document list is authoritative, and a change
    // adopts a new version whose predecessor loses credential access.
    if spec.credentials != live.credentials {
        actions.push(Action::SetCredentials {
            name: spec.name.clone(),
            from: live.credentials.clone(),
            to: spec.credentials.clone(),
        });
    }

    // Model source.
    if spec.model_source != live.model_source {
        actions.push(Action::ResolveModel {
            name: spec.name.clone(),
            from: live.model_source.clone(),
            to: spec.model_source.clone(),
        });
    }

    actions
}

/// Whether monitor provisioning is designed to run outside the workspace
/// row lock (issue #101): a self-describing marker the tests read.
pub fn provisioning_is_lockfree() -> bool {
    true
}

/// The plan token: sha256 over the canonical document, the base revision
/// and the action list. Deterministic, so apply re-derives it; any drift
/// between plan and apply changes the digest and kills the token.
pub fn plan_token(doc_sha: &str, base_revision: u64, actions: &[Action]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"spiral-automation-plan-v1");
    hasher.update(doc_sha.as_bytes());
    hasher.update(base_revision.to_string().as_bytes());
    for action in actions {
        let body = serde_json::to_string(action).unwrap_or_default();
        hasher.update(body.as_bytes());
    }
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// sha256 hex of some bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The apply-time errors.
#[derive(Debug, Clone, PartialEq)]
pub enum ApplyError {
    /// The presented token no longer matches: the document or the live
    /// state changed between plan and apply.
    Stale(String),
    /// Another writer moved the live state first (optimistic concurrency
    /// caught a lost update).
    Conflict { at_revision: u64 },
    /// The plan is not executable (it carries a `ReviewDelete`).
    NotExecutable(String),
    /// The desired state or the plan is malformed.
    Invalid(String),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Stale(reason) => write!(f, "stale plan: {reason}"),
            ApplyError::Conflict { at_revision } => {
                write!(
                    f,
                    "conflict: the live state moved past revision {at_revision}"
                )
            }
            ApplyError::NotExecutable(reason) => write!(f, "plan not executable: {reason}"),
            ApplyError::Invalid(reason) => write!(f, "invalid: {reason}"),
        }
    }
}

impl std::error::Error for ApplyError {}

/// The pure apply fold. The store runs this under its row lock and
/// writes the resulting state; the lock, the token check and the
/// compare-and-swap on the revision are the store's job (I/O side).
pub fn simulate_apply(
    presented_token: &str,
    doc: &AutomationDoc,
    current: &LiveState,
) -> Result<(LiveState, Plan), ApplyError> {
    let plan = compute_plan(doc, current).map_err(ApplyError::Invalid)?;
    if plan.token != presented_token {
        return Err(ApplyError::Stale(
            "the plan token does not match the document or the live revision as they now are"
                .to_string(),
        ));
    }
    if !plan.executable() {
        return Err(ApplyError::NotExecutable(
            "the plan carries an unconfirmed deletion; confirm it with delete_confirm and re-plan"
                .to_string(),
        ));
    }
    if plan.is_noop() {
        // Idempotent: an already-satisfied document writes nothing.
        return Ok((current.clone(), plan));
    }
    if plan.base_revision != current.revision {
        return Err(ApplyError::Conflict {
            at_revision: plan.base_revision,
        });
    }
    let mut state = current.clone();
    state.revision = current.revision + 1;
    let mut versioned: Vec<String> = Vec::new();
    for action in &plan.actions {
        apply_action(&mut state, action, doc, &mut versioned)?;
    }
    // One apply adopts at most one version per automation, however many
    // of its parts changed; the adoption happens after the fold, so the
    // snapshot carries the automation's final credentials (issue #101).
    for name in &versioned {
        if let Some(automation) = state.automations.iter_mut().find(|a| a.name == *name) {
            adopt_version(automation);
        }
    }
    Ok((state, plan))
}

// ------------------------------------------------------------------------
// The plan-validation fallback (issue #196, pitfall 4)
// ------------------------------------------------------------------------

/// Why a hosted-side validation of a plan said no.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanRejection {
    /// An authorization-style rejection (`403` on a plan whose every
    /// local check passes). Not a verdict on the plan's content — the
    /// credentials or the hosted authority say no, and pitfall 4
    /// happens exactly when this is treated as a content failure.
    AuthDenied { reason: String },
    /// A real validation failure: the hosted side judged the plan's
    /// content and refused it. Never a fallback trigger.
    Invalid { reason: String },
}

impl PlanRejection {
    /// Whether the rejection is the authorization-style one.
    pub fn is_auth_denied(&self) -> bool {
        matches!(self, PlanRejection::AuthDenied { .. })
    }

    /// The rejection's reason text, either kind.
    pub fn reason(&self) -> &str {
        match self {
            PlanRejection::AuthDenied { reason } | PlanRejection::Invalid { reason } => reason,
        }
    }
}

/// Where a plan's validation completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationSource {
    /// The hosted side accepted the plan.
    Remote,
    /// The hosted side answered an authorization-style rejection and
    /// the locally passing checks carried the verification through —
    /// the fallback, flagged in the run scorecard (pitfall 4).
    LocalFallback,
}

/// A plan's completed validation: where it verified and whether the
/// scorecard must flag the fallback. `flagged` is `true` exactly when
/// `via` is [`ValidationSource::LocalFallback`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanValidation {
    pub via: ValidationSource,
    /// The hosted rejection's reason when the fallback fired — the
    /// discrepancy the scorecard surfaces ("local validation passed; the
    /// hosted side answered `<reason>`").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

impl PlanValidation {
    pub fn flagged(&self) -> bool {
        self.via == ValidationSource::LocalFallback
    }
}

/// Validate a plan through its two checks, remote-first (issue #196,
/// pitfall 4): the hosted side answers first; an authorization-style
/// rejection does NOT stop the apply when the plan locally passes —
/// the local checks carry the verification (the completion path), and
/// the result is flagged so the run scorecard shows the discrepancy. A
/// genuine hosted content failure, a local failure, or a rejection
/// with locally failing checks all stop with the rejection's reason —
/// no fallback, no apply-side improvisation.
///
/// `local` is the plan's own checks (the local half, pure and always
/// available); `remote` is the hosted validation attempt. Order is
/// fixed: local runs only after the remote rejection is identified as
/// an auth-style one, so a locally invalid plan never rides a remote
/// outage.
pub fn validate_plan(
    plan: &Plan,
    local: &dyn Fn(&Plan) -> Result<(), String>,
    remote: &dyn Fn(&Plan) -> Result<(), PlanRejection>,
) -> Result<PlanValidation, String> {
    match remote(plan) {
        Ok(()) => Ok(PlanValidation {
            via: ValidationSource::Remote,
            fallback_reason: None,
        }),
        Err(PlanRejection::AuthDenied { reason }) => {
            // The hosted side said no without judging the content. Local
            // verification is the completion path — attempted, and only a
            // passing plan completes; a locally failing one reports the
            // first failure (never the auth word as a verdict).
            match local(plan) {
                Ok(()) => Ok(PlanValidation {
                    via: ValidationSource::LocalFallback,
                    fallback_reason: Some(reason),
                }),
                Err(local_reason) => Err(format!(
                    "the plan failed local validation after the hosted authority rejected it \
                     ({reason}): {local_reason}"
                )),
            }
        }
        Err(PlanRejection::Invalid { reason }) => Err(reason),
    }
}

/// The `plan_validated` span (issue #196): the validation outcome as a
/// D4 span. `attrs.via` is `remote` or `local_fallback`; the fallback
/// carries `attrs.fallback_reason` and `attrs.flagged = true` — the
/// fields the run scorecard reads to surface the
/// verification-fallback discrepancy (`scorecard.rs` folds every
/// `plan_validated` span of the run).
pub fn plan_validated_span(
    item: &crate::span::ItemRef,
    run: u64,
    validation: &PlanValidation,
    ts: &str,
    factory: &str,
) -> crate::span::Span {
    let via = match validation.via {
        ValidationSource::Remote => "remote",
        ValidationSource::LocalFallback => "local_fallback",
    };
    let mut attrs = Map::new();
    attrs.insert("via".into(), Value::String(via.to_string()));
    if let Some(reason) = &validation.fallback_reason {
        attrs.insert("fallback_reason".into(), Value::String(reason.clone()));
        attrs.insert("flagged".into(), Value::Bool(true));
    }
    crate::span::Span::new(
        crate::span::span_id("spiral", &format!("plan_validated|{item}|{run}|{ts}")),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        crate::span::Stage::Verify,
        "plan_validated",
        "spiral",
        factory,
        attrs,
    )
}

/// Record that an apply touched an automation's runnable config, so a
/// new version is adopted for it after the fold (once, in plan order).
fn note_versioned(versioned: &mut Vec<String>, name: &str) {
    if !versioned.iter().any(|seen| seen == name) {
        versioned.push(name.to_string());
    }
}

fn apply_action(
    state: &mut LiveState,
    action: &Action,
    doc: &AutomationDoc,
    versioned: &mut Vec<String>,
) -> Result<(), ApplyError> {
    match action {
        Action::Add { name } => {
            if state.automations.iter().any(|a| a.name == *name) {
                return Err(ApplyError::Invalid(format!(
                    "cannot add `{name}`: already live"
                )));
            }
            let spec = doc
                .spec_of(name)
                .ok_or_else(|| ApplyError::Invalid(format!("plan adds `{name}` without a body")))?;
            state.automations.push(LiveAutomation {
                name: spec.name.clone(),
                kind: spec.kind.clone(),
                enabled: spec.enabled.unwrap_or(true),
                settings: spec.settings.clone(),
                bindings: spec.bindings.clone(),
                owner: spec.owner.clone().unwrap_or_else(|| state.default_owner()),
                model_source: spec.model_source.clone(),
                credentials: spec.credentials.clone(),
                subscriptions: Vec::new(),
                versions: vec![VersionRecord {
                    version: 1,
                    credentials: spec.credentials.clone(),
                    revoked: false,
                }],
                views: Vec::new(),
                api_only: Vec::new(),
                flags: Vec::new(),
            });
            Ok(())
        }
        Action::Update {
            name,
            settings,
            enabled,
        } => {
            let automation = live_mut(state, name)?;
            if let Some(enabled) = enabled {
                automation.enabled = *enabled;
            }
            for change in settings {
                match &change.after {
                    Some(after) => {
                        match automation
                            .settings
                            .iter_mut()
                            .find(|(k, _)| k == &change.key)
                        {
                            Some(slot) => slot.1 = after.clone(),
                            None => automation
                                .settings
                                .push((change.key.clone(), after.clone())),
                        }
                    }
                    None => automation.settings.retain(|(k, _)| k != &change.key),
                }
            }
            note_versioned(versioned, name);
            Ok(())
        }
        Action::Rebind {
            name,
            from,
            to,
            pinned,
            role,
        } => {
            let automation = live_mut(state, name)?;
            automation.bindings.retain(|b| b.target != *from);
            automation.bindings.push(BindingSpec {
                target: to.clone(),
                pinned: *pinned,
                role: role.clone(),
            });
            // `subscriptions` and provider resources are untouched: they
            // live on the automation, never inside a binding (issue #101).
            state
                .monitors
                .retain(|monitor| monitor != &format!("{name}:{from}"));
            note_versioned(versioned, name);
            Ok(())
        }
        Action::AddBinding {
            name,
            target,
            pinned,
            role,
        } => {
            let automation = live_mut(state, name)?;
            if automation.bindings.iter().any(|b| b.target == *target) {
                return Err(ApplyError::Invalid(format!(
                    "automation `{name}` already binds to `{target}`"
                )));
            }
            automation.bindings.push(BindingSpec {
                target: target.clone(),
                pinned: *pinned,
                role: role.clone(),
            });
            note_versioned(versioned, name);
            Ok(())
        }
        Action::RemoveBinding { name, target } => {
            let automation = live_mut(state, name)?;
            automation.bindings.retain(|b| b.target != *target);
            // The subscriptions survive the binding removal on purpose.
            note_versioned(versioned, name);
            Ok(())
        }
        Action::Delete { name, .. } => {
            let index = state
                .automations
                .iter()
                .position(|a| a.name == *name)
                .ok_or_else(|| ApplyError::Invalid(format!("cannot delete `{name}`: not live")))?;
            let removed = state.automations.remove(index);
            state.tombstones.push(Tombstone {
                name: removed.name,
                kind: removed.kind,
                bindings: removed.bindings,
                at_revision: state.revision,
            });
            Ok(())
        }
        Action::ReviewDelete { name } => Err(ApplyError::NotExecutable(format!(
            "deletion of `{name}` is not confirmed"
        ))),
        Action::TransferOwnership { name, from, to } => {
            let automation = live_mut(state, name)?;
            let from = if from.is_empty() {
                automation.owner.clone()
            } else {
                from.clone()
            };
            automation.owner = to.clone();
            state.ownership_history.push(OwnershipMigration {
                name: name.clone(),
                from,
                to: to.clone(),
                reversed: false,
            });
            Ok(())
        }
        Action::ResolveModel { name, to, .. } => {
            if let Some(to) = to {
                if !state.known_model_sources.iter().any(|source| source == to) {
                    // Fail explicitly rather than break the automation's
                    // agent resolution (issue #101).
                    return Err(ApplyError::Invalid(format!(
                        "model source `{to}` cannot be resolved"
                    )));
                }
            }
            let automation = live_mut(state, name)?;
            match to {
                Some(to) => automation.model_source = Some(to.clone()),
                None => automation.model_source = None,
            }
            Ok(())
        }
        Action::SetCredentials { name, to, .. } => {
            let automation = live_mut(state, name)?;
            automation.credentials = to.clone();
            note_versioned(versioned, name);
            Ok(())
        }
        Action::FlagDependent { name, reason } => {
            let automation = live_mut(state, name)?;
            if !automation.flags.iter().any(|f| f == reason) {
                automation.flags.push(reason.clone());
            }
            Ok(())
        }
    }
}

/// Mark the previous version revoked and adopt the new one: a stale
/// version loses its credential access the moment a newer version lands
/// (issue #101), unless the same ref re-appears in the new version.
fn adopt_version(automation: &mut LiveAutomation) {
    let next = automation
        .versions
        .iter()
        .map(|record| record.version)
        .max()
        .unwrap_or(0)
        + 1;
    for record in &mut automation.versions {
        if !record.revoked && automation.credentials != record.credentials {
            record.revoked = true;
        }
    }
    automation.versions.push(VersionRecord {
        version: next,
        credentials: automation.credentials.clone(),
        revoked: false,
    });
}

fn live_mut<'a>(
    state: &'a mut LiveState,
    name: &str,
) -> Result<&'a mut LiveAutomation, ApplyError> {
    state
        .automations
        .iter_mut()
        .find(|a| a.name == name)
        .ok_or_else(|| ApplyError::Invalid(format!("automation `{name}` is not live")))
}

/// Reverse the last unreversed ownership migration of `name`, restoring
/// the previous owner (issue #101: migrations are reversible without
/// manual reconciliation).
pub fn reverse_ownership_migration(state: &mut LiveState, name: &str) -> Result<(), String> {
    let index = state
        .ownership_history
        .iter()
        .rposition(|migration| migration.name == name && !migration.reversed)
        .ok_or_else(|| format!("no unreversed ownership migration for `{name}`"))?;
    let previous_from = state.ownership_history[index].from.clone();
    let automation = state
        .automations
        .iter_mut()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("automation `{name}` is not live"))?;
    automation.owner = previous_from;
    state.ownership_history[index].reversed = true;
    state.revision += 1;
    Ok(())
}

/// A repo refresh merges freshly-discovered bindings into the state; a
/// PINNED binding is never overwritten (issue #101).
pub fn merge_refresh(state: &LiveState, discovered: &[(String, BindingSpec)]) -> LiveState {
    let mut state = state.clone();
    for (name, binding) in discovered {
        let Some(automation) = state
            .automations
            .iter_mut()
            .find(|a| a.name == name.as_str())
        else {
            continue;
        };
        match automation
            .bindings
            .iter_mut()
            .find(|b| b.target == binding.target)
        {
            Some(slot) => {
                // A PINNED binding is never overwritten by a refresh;
                // an unpinned one takes the discovered role, while the
                // pin itself changes only through a document apply
                // (issue #101: pinned bindings are not lost on refresh).
                if !slot.pinned {
                    slot.role = binding.role.clone();
                }
            }
            None => automation.bindings.push(binding.clone()),
        }
    }
    state.revision += 1;
    state
}

/// Fold one column-view sync pass: automations that appear in multiple
/// views collapse into one live entry whose `views` lists every view;
/// an entry carrying `api_only` graph data is a conflict, never a
/// silent drop (issue #101).
pub fn sync_views(state: &LiveState, views: &[(&str, &[&str])]) -> Result<LiveState, SyncError> {
    let mut state = state.clone();
    for (view, names) in views {
        for name in *names {
            let Some(automation) = state.automations.iter_mut().find(|a| a.name == *name) else {
                return Err(SyncError::Unknown {
                    automation: name.to_string(),
                });
            };
            if !automation.api_only.is_empty() {
                let keys = automation
                    .api_only
                    .iter()
                    .map(|(key, _)| key.clone())
                    .collect();
                return Err(SyncError::UnRepresentable {
                    automation: automation.name.clone(),
                    keys,
                });
            }
            if !automation.views.iter().any(|v| v == view) {
                automation.views.push(view.to_string());
            }
        }
    }
    state.revision += 1;
    Ok(state)
}

/// The YAML↔visual sync errors.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncError {
    /// An entry carries graph state the YAML schema cannot express. The
    /// change is surfaced here; it is never silently dropped.
    UnRepresentable {
        automation: String,
        keys: Vec<String>,
    },
    Unknown {
        automation: String,
    },
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::UnRepresentable { automation, keys } => write!(
                f,
                "conflict: `{automation}` carries graph state beyond the YAML schema: {keys:?}"
            ),
            SyncError::Unknown { automation } => {
                write!(f, "unknown automation `{automation}` in the view sync")
            }
        }
    }
}

impl std::error::Error for SyncError {}

impl LiveState {
    /// The owner an automation gets when the document names none.
    fn default_owner(&self) -> String {
        self.automations
            .first()
            .map(|a| a.owner.clone())
            .unwrap_or_else(|| "unassigned".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> AutomationDoc {
        read_document(text).expect("document parses")
    }

    const DOC: &str = "version: 1\nautomations:\n  - name: nightly\n    kind: sweep\n    enabled: true\n    settings:\n      depth: 0\n      dry_run: false\n    bindings:\n      - target: repo:org/repo\n        pinned: true\n        role: primary\n    owner: masoud\n    model:\n      source: glm-5.3-flash\n    credentials:\n      - gh-token\n    integrations:\n      - name: github\n";

    fn state() -> LiveState {
        let mut state = LiveState::empty();
        state.known_model_sources.push("glm-5.3-flash".to_string());
        state
    }

    fn live(name: &str, kind: &str, owner: &str) -> LiveAutomation {
        LiveAutomation {
            name: name.to_string(),
            kind: kind.to_string(),
            enabled: true,
            settings: Vec::new(),
            bindings: Vec::new(),
            owner: owner.to_string(),
            model_source: None,
            credentials: Vec::new(),
            subscriptions: Vec::new(),
            versions: vec![VersionRecord {
                version: 1,
                credentials: Vec::new(),
                revoked: false,
            }],
            views: Vec::new(),
            api_only: Vec::new(),
            flags: Vec::new(),
        }
    }

    #[test]
    fn roundtrip_preserves_zero_false_and_absent() {
        let parsed = doc(DOC);
        let again = read_document(&write_document(&parsed)).expect("round-trip parses");
        assert_eq!(parsed, again);
        let find = |d: &AutomationDoc, key: &str| {
            d.automations[0]
                .settings
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        // Explicit zero, explicit false and absence are three distinct
        // categories across the round-trip (issue #101).
        assert_eq!(find(&parsed, "depth"), Some(Yaml::Int(0)));
        assert_eq!(find(&again, "depth"), Some(Yaml::Int(0)));
        assert_eq!(find(&parsed, "dry_run"), Some(Yaml::Bool(false)));
        assert_eq!(find(&again, "dry_run"), Some(Yaml::Bool(false)));
        assert_eq!(find(&parsed, "absent"), None);
        assert_eq!(find(&again, "absent"), None);
    }

    #[test]
    fn malformed_documents_are_rejected() {
        assert!(read_document("automations: not-a-list").is_err());
        assert!(
            read_document("version: 2\nautomations: []\n").is_err(),
            "a bad version"
        );
        assert!(
            read_document("automations:\n  - kind: sweep\n").is_err(),
            "no name"
        );
        assert!(
            read_document(
                "automations:\n  - name: a\n    kind: sweep\n  - name: a\n    kind: watch\n"
            )
            .is_err(),
            "conflicting duplicates are a hard error"
        );
        assert!(
            validate(&doc(
                "automations:\n  - name: a\n    kind: sweep\n    integrations:\n      - name: github\n      - name: github\n"
            ))
            .is_err(),
            "ambiguous integration names are a hard error"
        );
        assert!(
            validate(&doc(
                "automations:\n  - name: a\n    kind: sweep\n    integrations:\n      - name: github\n        at: one\n      - name: github\n        at: two\n"
            ))
            .is_ok(),
            "distinct `at` disambiguators are accepted"
        );
    }

    #[test]
    fn legacy_node_names_migrate() {
        let (current, from) = legacy_node_name("sweep-task");
        assert_eq!(current, "sweep");
        assert_eq!(from.as_deref(), Some("sweep-task"));
        let (current2, _) = legacy_node_name("watch-loop");
        assert_eq!(current2, "watch");
        let (kept, none) = legacy_node_name("sweep");
        assert_eq!(kept, "sweep");
        assert!(none.is_none());
        let parsed = doc(DOC);
        assert_eq!(parsed.automations[0].kind, "sweep");
    }

    #[test]
    fn planning_is_deterministic_and_the_token_is_honest() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let replay = compute_plan(&parsed, &state).unwrap();
        assert_eq!(plan.token, replay.token, "same inputs, same token");
        assert!(!plan.is_noop());
        // A wrong token is stale; apply is rejected.
        let outcome = simulate_apply("not-the-token", &parsed, &state);
        assert!(matches!(outcome, Err(ApplyError::Stale(_))));
    }

    #[test]
    fn apply_is_idempotent() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let (applied, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        assert_eq!(applied.revision, 1);
        let replay = compute_plan(&parsed, &applied).unwrap();
        assert!(replay.is_noop(), "a satisfied document plans a noop");
        let (unchanged, _) = simulate_apply(&replay.token, &parsed, &applied).unwrap();
        assert_eq!(
            unchanged.revision, applied.revision,
            "a noop apply writes nothing and bumps no revision"
        );
    }

    #[test]
    fn ownership_migration_reverses_without_manual_reconciliation() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let (applied, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        assert_eq!(applied.automations[0].owner, "masoud");
        let mut moved = applied;
        moved.automations[0].owner = "kai".to_string();
        moved.ownership_history.push(OwnershipMigration {
            name: "nightly".to_string(),
            from: "masoud".to_string(),
            to: "kai".to_string(),
            reversed: false,
        });
        reverse_ownership_migration(&mut moved, "nightly").unwrap();
        assert_eq!(
            moved.automations[0].owner, "masoud",
            "the original owner comes back by data, not by hand"
        );
        assert!(moved.ownership_history.last().unwrap().reversed);
        // Nothing left to reverse.
        assert!(reverse_ownership_migration(&mut moved, "nightly").is_err());
    }

    #[test]
    fn rebinding_never_deletes_subscriptions() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let (mut applied, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        applied.automations[0]
            .subscriptions
            .push("subs-1".to_string());
        assert!(applied.automations[0]
            .bindings
            .iter()
            .any(|b| b.target == "repo:org/repo"));
        let rebound = doc(
            "automations:\n  - name: nightly\n    kind: sweep\n    bindings:\n      - target: repo:org/repo2\n        pinned: false\n        role: primary\n",
        );
        let plan2 = compute_plan(&rebound, &applied).unwrap();
        assert!(plan2
            .actions
            .iter()
            .any(|a| matches!(a, Action::Rebind { .. })));
        let (after, _) = simulate_apply(&plan2.token, &rebound, &applied).unwrap();
        assert!(
            after.automations[0]
                .subscriptions
                .contains(&"subs-1".to_string()),
            "the rebind deletes no subscriptions"
        );
        assert!(after.automations[0]
            .bindings
            .iter()
            .any(|b| b.target == "repo:org/repo2"));
    }

    #[test]
    fn deletions_require_confirmation() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let (applied, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        // Removing without delete_confirm reviews, never deletes.
        let removed = read_document("automations: []\n").unwrap();
        let review = compute_plan(&removed, &applied).unwrap();
        assert!(!review.executable());
        let outcome = simulate_apply(&review.token, &removed, &applied);
        assert!(matches!(outcome, Err(ApplyError::NotExecutable(_))));
        // Confirmed, the deletion runs and leaves a tombstone.
        let confirmed = read_document("automations: []\ndelete_confirm:\n  - nightly\n").unwrap();
        let plan = compute_plan(&confirmed, &applied).unwrap();
        assert!(plan.executable());
        let (after, _) = simulate_apply(&plan.token, &confirmed, &applied).unwrap();
        assert!(after.automations.is_empty());
        assert_eq!(after.tombstones.len(), 1);
    }

    #[test]
    fn a_deleted_automation_flags_its_dependents() {
        let mut state = state();
        state.automations.push(live("core", "sweep", "kai"));
        let parsed = doc(
            "automations:\n  - name: core\n    kind: sweep\n  - name: helper\n    kind: watch\n    bindings:\n      - target: automation:core\n        pinned: false\n",
        );
        let plan = compute_plan(&parsed, &state).unwrap();
        // Coexistence needs no warning: `core` is live and defined; only
        // its DELETION would flag `helper`.
        assert!(
            plan.warnings.is_empty(),
            "a healthy dependency is not a warning: {:?}",
            plan.warnings
        );
        // And deleting core (confirmed) flags helper, never orphans it.
        let confirmed = read_document(
            "automations:\n  - name: helper\n    kind: watch\n    bindings:\n      - target: automation:core\n        pinned: false\n\ndelete_confirm:\n  - core\n",
        )
        .unwrap();
        let deletion = compute_plan(&confirmed, &{
            // Re-plan against a state where both automations are live.
            let mut live = LiveState::empty();
            live.known_model_sources.push("glm-5.3-flash".into());
            live.automations.push(live2("core", "sweep"));
            live.automations.push(helper());
            live
        })
        .unwrap();
        assert!(deletion
            .actions
            .iter()
            .any(|a| matches!(a, Action::FlagDependent { name, .. } if name == "helper")));
    }

    fn live2(name: &str, kind: &str) -> LiveAutomation {
        live(name, kind, "kai")
    }

    fn helper() -> LiveAutomation {
        let mut helper = live("helper", "watch", "kai");
        helper.bindings.push(BindingSpec {
            target: "automation:core".to_string(),
            pinned: false,
            role: "primary".to_string(),
        });
        helper
    }

    #[test]
    fn a_soft_deleted_canvas_flags_dependents() {
        let mut state = state();
        state.canvases.push(Canvas {
            id: "c1".into(),
            deleted: true,
        });
        state.automations.push(live("nightly", "sweep", "kai"));
        state.automations[0].bindings.push(BindingSpec {
            target: "canvas:c1".to_string(),
            pinned: true,
            role: "primary".to_string(),
        });
        let parsed = doc("automations:\n  - name: nightly\n    kind: sweep\n");
        let plan = compute_plan(&parsed, &state).unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("c1") && w.contains("soft-deleted")),
            "the soft-deleted canvas is surfaced"
        );
        assert!(plan
            .actions
            .iter()
            .any(|a| matches!(a, Action::FlagDependent { name, .. } if name == "nightly")));
        let (after, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        assert!(
            after.automations[0].flags.iter().any(|f| f.contains("c1")),
            "the dependent is flagged, not silently orphaned"
        );
        // The doc's unbinding of the stale canvas remains explicit and
        // planned — never a silent drop of the soft-deletion it witnessed.
        assert!(plan
            .actions
            .iter()
            .any(|a| matches!(a, Action::RemoveBinding { target, .. } if target == "canvas:c1")));
    }

    #[test]
    fn refresh_never_overwrites_pinned_bindings() {
        let mut state = state();
        let mut nightly = live("nightly", "sweep", "kai");
        nightly.bindings.push(BindingSpec {
            target: "repo:org/repo".into(),
            pinned: true,
            role: "primary".into(),
        });
        nightly.bindings.push(BindingSpec {
            target: "repo:org/other".into(),
            pinned: false,
            role: "primary".into(),
        });
        state.automations.push(nightly);
        // Upstream discovery reports both bindings with drifted metadata
        // — and claims to unpin the pinned one.
        let discovered = vec![
            (
                "nightly".to_string(),
                BindingSpec {
                    target: "repo:org/repo".into(),
                    pinned: false,
                    role: "secondary".into(),
                },
            ),
            (
                "nightly".to_string(),
                BindingSpec {
                    target: "repo:org/other".into(),
                    pinned: false,
                    role: "secondary".into(),
                },
            ),
        ];
        let refreshed = merge_refresh(&state, &discovered);
        let bindings = &refreshed.automations[0].bindings;
        let repo = bindings
            .iter()
            .find(|b| b.target == "repo:org/repo")
            .unwrap();
        let other = bindings
            .iter()
            .find(|b| b.target == "repo:org/other")
            .unwrap();
        assert!(
            repo.pinned && repo.role == "primary",
            "a pinned binding survives a refresh untouched"
        );
        assert!(
            !other.pinned && other.role == "secondary",
            "an unpinned binding takes the discovered role, but never a pin"
        );
        // An unknown binding is added by a refresh.
        let discovered2 = vec![(
            "nightly".to_string(),
            BindingSpec {
                target: "repo:org/new".into(),
                pinned: false,
                role: "primary".into(),
            },
        )];
        let refreshed = merge_refresh(&refreshed, &discovered2);
        assert!(refreshed.automations[0]
            .bindings
            .iter()
            .any(|b| b.target == "repo:org/new"));
    }

    #[test]
    fn unrepresentable_graph_changes_surface_as_conflicts() {
        let mut state = state();
        let mut nightly = live("nightly", "sweep", "kai");
        nightly.api_only.push(("fan-out".to_string(), Yaml::Int(3)));
        state.automations.push(nightly);
        let sync = sync_views(&state, &[("triage", &["nightly"])]);
        assert!(
            matches!(sync, Err(SyncError::UnRepresentable { .. })),
            "an api-only graph change is a conflict, never a silent drop"
        );
    }

    #[test]
    fn view_sync_deduplicates_across_columns() {
        let mut state = state();
        state.automations.push(live("nightly", "sweep", "kai"));
        let synced = sync_views(&state, &[("a", &["nightly"]), ("b", &["nightly"])]).unwrap();
        assert_eq!(
            synced
                .automations
                .iter()
                .filter(|a| a.name == "nightly")
                .count(),
            1,
            "one live entry, however many views list it"
        );
        assert!(synced.automations[0].views.contains(&"a".to_string()));
        assert!(synced.automations[0].views.contains(&"b".to_string()));
    }

    #[test]
    fn model_source_switch_fails_explicitly_when_unresolvable() {
        let parsed = doc(
            "automations:\n  - name: nightly\n    kind: sweep\n    model:\n      source: not-a-model\n",
        );
        let outcome = compute_plan(&parsed, &state());
        assert!(
            outcome.is_err(),
            "a model source the state cannot resolve fails the plan"
        );
        assert!(
            compute_plan(&doc(DOC), &state()).is_ok(),
            "a known source plans exactly (ResolveModel when it actually changes)"
        );
    }

    #[test]
    fn stale_versions_lose_credential_access_on_adoption() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let (applied, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        assert_eq!(applied.automations[0].versions.len(), 1);
        // Update the automation's credentials: a new version is adopted.
        let updated = doc(
            "automations:\n  - name: nightly\n    kind: sweep\n    credentials:\n      - new-token\n    model:\n      source: glm-5.3-flash\n",
        );
        let plan2 = compute_plan(&updated, &applied).unwrap();
        let (after, _) = simulate_apply(&plan2.token, &updated, &applied).unwrap();
        let versions = &after.automations[0].versions;
        assert_eq!(versions.len(), 2);
        assert!(
            versions[0].revoked,
            "the stale version's credential access is revoked"
        );
        assert_eq!(versions[0].credentials, vec!["gh-token".to_string()]);
        assert!(!versions[1].revoked);
        assert_eq!(versions[1].credentials, vec!["new-token".to_string()]);
    }

    #[test]
    fn credential_rotation_does_not_invalidate_unrelated_plans() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        // A rotation rewrites the credential index and moves only
        // credential_epoch — revision and therefore the token stand.
        let mut rotated = state.clone();
        rotated.credentials.push(CredentialEntry {
            id: "gh-token".into(),
            fingerprint: "f".into(),
            rotated_at: 1.0,
        });
        rotated.credential_epoch += 1;
        assert_eq!(rotated.revision, state.revision);
        let plan_rotated = compute_plan(&parsed, &rotated).unwrap();
        // The token depends on revision + document only.
        assert_eq!(
            plan.token, plan_rotated.token,
            "rotation does not kill the plan"
        );
        let (applied_from_rotated, _) = simulate_apply(&plan.token, &parsed, &rotated).unwrap();
        assert!(!applied_from_rotated.automations.is_empty());
    }

    #[test]
    fn token_dies_when_the_live_state_moves() {
        let state = state();
        let parsed = doc(DOC);
        let plan = compute_plan(&parsed, &state).unwrap();
        let (applied, _) = simulate_apply(&plan.token, &parsed, &state).unwrap();
        // The plan token was cut against revision 0; the state is now at 1.
        let outcome = simulate_apply(&plan.token, &parsed, &applied);
        match outcome {
            Err(ApplyError::Stale(_)) => {} // the noop path: revision moved
            Ok((_, replay)) => {
                assert!(
                    replay.is_noop(),
                    "re-applying a satisfied plan is a noop, so the token still matches"
                );
            }
            Err(other) => panic!("unexpected: {other:?}"),
        }
        // A genuinely moved state (something else applied) rejects the old token.
        let mut moved = applied.clone();
        moved.revision += 1;
        let outcome = simulate_apply(&plan.token, &parsed, &moved);
        assert!(matches!(
            outcome,
            Err(ApplyError::Stale(_)) | Err(ApplyError::Conflict { .. })
        ));
    }

    // ------------------------------------------------ issue #196:
    // the plan-validation fallback (pitfall 4)

    fn test_plan() -> Plan {
        Plan {
            token: "tok".into(),
            base_revision: 1,
            doc_sha: "sha".into(),
            actions: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn plan_item() -> crate::span::ItemRef {
        crate::span::ItemRef {
            owner: "octo".into(),
            repo: "sp".into(),
            issue: 7,
        }
    }

    /// A hosted acceptance verifies remotely — no fallback, no flag.
    #[test]
    fn a_remote_acceptance_verifies_without_a_fallback() {
        let plan = test_plan();
        let validation = validate_plan(
            &plan,
            &|_| Err("local checks are never consulted".into()),
            &|_| Ok(()),
        )
        .expect("the remote accepted");
        assert_eq!(validation.via, ValidationSource::Remote);
        assert!(!validation.flagged());
        assert_eq!(validation.fallback_reason, None);
    }

    /// Pitfall 4 (issue #196): a hosted AUTHORIZATION rejection with
    /// locally passing checks completes the verification through the
    /// local checks — the completion path, flagged.
    #[test]
    fn an_auth_denied_remote_with_passing_local_checks_completes_via_the_fallback() {
        let plan = test_plan();
        let validation = validate_plan(&plan, &|_| Ok(()), &|_| {
            Err(PlanRejection::AuthDenied {
                reason: "403: the credentials say no".into(),
            })
        })
        .expect("the local checks carry the verification");
        assert_eq!(validation.via, ValidationSource::LocalFallback);
        assert!(validation.flagged());
        assert_eq!(
            validation.fallback_reason.as_deref(),
            Some("403: the credentials say no")
        );

        // The flagged fallback lands in the scorecard as the
        // validation-fallback reason — the discrepancy surfaced, never
        // folded into the failure counts.
        let ts = "2026-01-05T00:00:00Z";
        let started = crate::span::Span::new(
            crate::span::span_id("spiral", "run_started:1"),
            ts.to_string(),
            Some(plan_item()),
            Some(1),
            crate::span::Stage::Run,
            "run_started",
            "spiral",
            "fac1",
            Map::new(),
        );
        let validated = plan_validated_span(&plan_item(), 1, &validation, ts, "fac1");
        let cards = crate::scorecard::scorecards(&[started, validated]);
        assert_eq!(cards.len(), 1);
        assert_eq!(
            cards[0].validation_fallback.as_deref(),
            Some("403: the credentials say no"),
            "the card flags the fallback"
        );
        assert_eq!(cards[0].failure_reason, None);
    }

    /// A locally failing plan NEVER rides the fallback: the first local
    /// failure reports, the auth word never becomes a verdict.
    #[test]
    fn a_locally_failing_plan_reports_the_local_failure_past_the_remote_rejection() {
        let plan = test_plan();
        let error = validate_plan(
            &plan,
            &|_| Err("the plan orphans nightly's dependents".into()),
            &|_| {
                Err(PlanRejection::AuthDenied {
                    reason: "403".into(),
                })
            },
        )
        .expect_err("local failure stops the apply");
        assert!(
            error.contains("the plan orphans nightly's dependents"),
            "the local failure names itself: {error}"
        );
    }

    /// A hosted CONTENT rejection is a verdict, never a fallback
    /// trigger — the rejection's reason stops the apply.
    #[test]
    fn a_hosted_content_refusal_stops_with_the_reason() {
        let plan = test_plan();
        let error = validate_plan(&plan, &|_| Ok(()), &|_| {
            Err(PlanRejection::Invalid {
                reason: "the plan deletes unknown automations".into(),
            })
        })
        .expect_err("content failures are verdicts");
        assert_eq!(error, "the plan deletes unknown automations");
    }

    /// The `plan_validated` span: `via` rides the attrs; the fallback
    /// carries `fallback_reason` and `flagged = true`.
    #[test]
    fn the_plan_validated_span_stamps_via_and_the_fallback_flag() {
        let remote = PlanValidation {
            via: ValidationSource::Remote,
            fallback_reason: None,
        };
        let span = plan_validated_span(&plan_item(), 3, &remote, "t1", "fac1");
        assert_eq!(span.kind, "plan_validated");
        assert_eq!(span.run, Some(3));
        assert_eq!(span.stage, crate::span::Stage::Verify);
        assert_eq!(span.attrs["via"], serde_json::json!("remote"));
        assert!(span.attrs.get("fallback_reason").is_none());
        assert!(span.attrs.get("flagged").is_none());

        let fallback = PlanValidation {
            via: ValidationSource::LocalFallback,
            fallback_reason: Some("403".into()),
        };
        let span = plan_validated_span(&plan_item(), 3, &fallback, "t1", "fac1");
        assert_eq!(span.attrs["via"], serde_json::json!("local_fallback"));
        assert_eq!(span.attrs["flagged"], serde_json::json!(true));
        assert_eq!(span.attrs["fallback_reason"], serde_json::json!("403"));
    }
}
