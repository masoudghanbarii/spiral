//! spiral_core::permissions — scoped agent permissions for elevated
//! capabilities (issue #157).
//!
//! Spiral's runs are intentionally scope-bound: a work item that needs
//! to modify CI workflow files, dependency manifests or read protected
//! sources asks for a capability the token cannot silently carry, and a
//! push past the capability's scope fails as an opaque infrastructure
//! error. This module sits between the daemon's scheduler and the
//! agent's execution: at run start the work item's declared change
//! scope (a capability label on the issue, or the queued payload's
//! `changed_paths`) is resolved against the operator's `[permissions]`
//! manifest, and the run is either provisioned with exactly the
//! authorized elevated scopes or stopped before any agent executes.
//!
//! The three contracts the issue names live here by construction:
//!
//! - **explicit operator opt-in** — the manifest entry's `opt_in`
//!   flag is only ever read as the operator wrote it; the parse
//!   rejects an entry with no `opt_in` key, so no capability can ever
//!   become authorized by accident or by a code-path default (the
//!   in-memory default, used by callers that parse no TOML, is
//!   precisely `false`);
//! - **fail fast, say what to do** — a denied run stops before the
//!   worktree or the agent exists, and the diagnostic names the
//!   capability, the missing scope and the configuration path that
//!   authorizes it;
//! - **no automatic expansion** — nothing in this module (or anywhere
//!   it is wired) broadens a token on its own: an authorized
//!   capability a run does not require is provisioned nowhere, and a
//!   denied run escalates nothing. Only the operator's configuration
//!   edit can unlock a capability.
//!
//! The `[permissions]` manifest is a capability-keyed table of the
//! `factory.toml` schema (ADR-0001 D9), mirroring how `[ci]` and
//! `[loop_guard]` ride the definition:
//!
//! ```toml
//! [permissions.workflow-edit]
//! scopes = ["write:workflows"]
//! opt_in = true   # the operator's deliberate, explicit opt-in
//! ```
//!
//! A capability named in no manifest entry is still detected from a
//! work item's declared scope (the label or the diff hint is the
//! item's ask) but denies with its canonical scope named — the layer
//! is armed from the table, and an ask without a declaration is a
//! denial with the missing declaration in the diagnostic.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The span builders share the runner's span shape
//! (source, stage, routed item and run); the runner/dispatch edge owns
//! every append.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::runner::runner_span;
use crate::span::{ItemRef, Span};

// ------------------------------------------------------------- ids

/// `workflow-edit` (issue #157): the capability a work item needs to
/// modify CI workflow files — pipeline definitions, build triggers,
/// deployment gates.
pub const WORKFLOW_EDIT: &str = "workflow-edit";

/// `dependency-update` (issue #157): the capability a work item needs
/// to change the dependency manifests the build resolves from.
pub const DEPENDENCY_UPDATE: &str = "dependency-update";

/// `secret-read` (issue #157): the capability a work item needs to
/// read protected source trees (the repositories' `security/` paths).
pub const SECRET_READ: &str = "secret-read";

/// A capability id the permission vocabulary recognizes.
///
/// The set is closed: the manifest parses with `deny_unknown_fields`,
/// so an unrecognized id is a configuration error at load time, never
/// a silent no-op (the models-table's posture, ADR-0001 D9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    /// CI workflow files.
    WorkflowEdit,
    /// Dependency manifests.
    DependencyUpdate,
    /// Protected sources.
    SecretRead,
}

/// Every recognized capability, in decision order (the order a
/// resolution reads them, so a diagnostic is stable).
pub const ALL: [Capability; 3] = [
    Capability::WorkflowEdit,
    Capability::DependencyUpdate,
    Capability::SecretRead,
];

impl Capability {
    /// `workflow-edit` → [`Capability`]; everything else is
    /// unrecognized (a label that misspells a capability id never
    /// requests anything).
    pub fn parse(name: &str) -> Option<Capability> {
        let found = ALL.iter().find(|capability| capability.as_str() == name);
        found.copied()
    }

    /// The id the manifests, spans and labels spell.
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::WorkflowEdit => WORKFLOW_EDIT,
            Capability::DependencyUpdate => DEPENDENCY_UPDATE,
            Capability::SecretRead => SECRET_READ,
        }
    }

    /// The path globs whose change scope demands this capability, the
    /// same `glob_match` semantics the CI classifier's lists use (the
    /// diff's CI-workflow file is exactly what `workflow-edit` exists
    /// to answer for — pitfall 1).
    pub fn detect_paths(self) -> &'static [&'static str] {
        match self {
            Capability::WorkflowEdit => &[".github/workflows/**"],
            Capability::DependencyUpdate => &["**/Cargo.toml", "**/Cargo.lock", "**/package.json"],
            Capability::SecretRead => &["security/**"],
        }
    }
}

// ------------------------------------------------------------- manifest

/// One capability's `[permissions.<id>]` entry (issue #157): the
/// elevated scopes the capability demands and the operator's opt-in.
///
/// `opt_in` is a required key by parse: an entry without it is a
/// refused manifest, so the flag can only ever hold what the operator
/// explicitly wrote for that entry — an implicit or defaulted
/// authorization does not exist. Deliberate refusals spell it too
/// (`opt_in = false`), which is what the shipped default carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionCapability {
    /// The elevated scopes the capability demands, provisioned to the
    /// run's token exactly as a set — the union over the run's
    /// required-and-authorized capabilities, no more, no less.
    pub scopes: Vec<String>,
    /// The operator's explicit opt-in. `false` (or the key's absence,
    /// which the parse refuses) is unauthorized: a run that requires
    /// the capability is denied with the diagnostic that names the
    /// path enabling it.
    pub opt_in: bool,
}

/// The `[permissions]` table of `factory.toml` (issue #157): the
/// capability-keyed manifest. Absent is the default — the whole
/// permission layer is inert, and every run behaves exactly as
/// before (an unrecognized capability label is an ordinary label).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    /// The `workflow-edit` entry: the manifest's key is the capability
    /// id, the field's rename spells it.
    #[serde(
        rename = "workflow-edit",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub workflow_edit: Option<PermissionCapability>,
    /// The `dependency-update` entry.
    #[serde(
        rename = "dependency-update",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub dependency_update: Option<PermissionCapability>,
    /// The `secret-read` entry.
    #[serde(
        rename = "secret-read",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub secret_read: Option<PermissionCapability>,
}

impl Permissions {
    /// Whether the manifest is absent: an entirely empty table arms
    /// nothing, detects nothing and provisions nothing — the run-time
    /// behavior of every pre-#157 factory (the layer's inertness
    /// contract).
    pub fn is_absent(&self) -> bool {
        self.workflow_edit.is_none()
            && self.dependency_update.is_none()
            && self.secret_read.is_none()
    }

    /// The entry of one capability, if the manifest declares it.
    pub fn entry(&self, capability: Capability) -> Option<&PermissionCapability> {
        match capability {
            Capability::WorkflowEdit => self.workflow_edit.as_ref(),
            Capability::DependencyUpdate => self.dependency_update.as_ref(),
            Capability::SecretRead => self.secret_read.as_ref(),
        }
    }
}

/// The table key one capability's entry lives under.
pub fn table_key(capability: Capability) -> String {
    format!("permissions.{}", capability.as_str())
}

/// The configuration path a run's denial names — the exact setting
/// whose explicit change enables the capability (the operator
/// diagnostic's third field).
pub fn config_path(capability: Capability) -> String {
    format!("{}.opt_in", table_key(capability))
}

/// The canonical scope of a capability declared nowhere: the scope the
/// denial names when the manifest carries no entry to read scopes
/// from. A declared entry's own scopes are authoritative.
pub fn canonical_scope(capability: Capability) -> &'static str {
    match capability {
        Capability::WorkflowEdit => "write:workflows",
        Capability::DependencyUpdate => "write:dependencies",
        Capability::SecretRead => "read:secrets",
    }
}

// ------------------------------------------------------------- decisions

/// The permission resolution of one work item (issue #157): either the
/// run is provisioned with exactly the authorized elevated scopes, or
/// the run is denied before anything exists — agent, worktree, push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Every capability the work item requires is operator-authorized.
    /// `scopes` is the union of the required-and-authorized entries'
    /// scopes, deduplicated in capability order — exactly what the
    /// run's token carries, no more, no less (an authorized capability
    /// the run does not require provisions nothing).
    Granted {
        /// The capabilities this run requires, in decision order.
        capabilities: Vec<Capability>,
        /// The provisioned scope set.
        scopes: Vec<String>,
    },
    /// The work item requires a capability the manifest does not
    /// authorize. The run is stopped here: no chain attempt, no
    /// worktree, no push — the silent token failure is impossible
    /// because the failure happens before anything runs.
    Denied {
        /// The first unauthorized capability, in decision order.
        capability: Capability,
        /// The elevated scope of the capability the run would need.
        scope: String,
        /// The configuration path to set `opt_in = true` at.
        config_path: String,
        /// Whether the capability is declared in the manifest at all
        /// (a `false` here names the missing declaration too).
        declared: bool,
    },
}

impl Decision {
    /// Whether the resolution provisions nothing at all: the inert
    /// decision — no capability was required, so no span is emitted
    /// and the run behaves exactly as before.
    pub fn is_inert(&self) -> bool {
        match self {
            Decision::Granted { capabilities, .. } => capabilities.is_empty(),
            Decision::Denied { .. } => false,
        }
    }

    /// The human-readable denial diagnostic (issue #157 pitfall 2):
    /// names the capability, the missing scope and the configuration
    /// path, and says what to change. A granted decision has none.
    pub fn diagnostic(&self) -> Option<String> {
        let Decision::Denied {
            capability,
            scope,
            config_path,
            declared,
        } = self
        else {
            return None;
        };
        let enable = if *declared {
            format!("Enable it deliberately: set `opt_in = true` at `{config_path}`.")
        } else {
            format!(
                "Enable it deliberately: add the `[{}]` entry with its scopes and \
                 `opt_in = true` (set it at `{config_path}`).",
                table_key(*capability)
            )
        };
        Some(format!(
            "Permission denied: this work item needs `{}` (elevated scope `{}`), which the \
             operator manifest does not authorize. {enable} The run stopped here — nothing \
             was attempted, nothing was pushed.",
            capability.as_str(),
            scope,
        ))
    }
}

/// The capabilities a work item requires: every recognized capability
/// the item asks for — a label carrying the capability id, or a
/// declared change path matching the capability's detection globs —
/// in [`ALL`] order. Only recognized ids are read: `workflowedit`,
/// `write:workflows` and friends are ordinary labels, never a
/// capability.
pub fn required(labels: &[String], changed_paths: &[String]) -> Vec<Capability> {
    ALL.iter()
        .filter(|capability| {
            labels.iter().any(|label| label == capability.as_str())
                || changed_paths.iter().any(|path| {
                    capability
                        .detect_paths()
                        .iter()
                        .any(|glob| crate::ci::glob_match(glob, path))
                })
        })
        .copied()
        .collect()
}

/// Resolve a work item's permission requirement against the manifest
/// (issue #157, the scheduling-time gate): compare every required
/// capability against its authorization and either grant exactly the
/// union of the authorized scopes or deny on the first gap.
///
/// An absent manifest resolves inert — no requirement, no grant, no
/// denial: the permission layer only exists where the operator put a
/// `[permissions]` table, and that table's presence is the layer's
/// arming switch.
pub fn resolve(manifest: &Permissions, labels: &[String], changed_paths: &[String]) -> Decision {
    if manifest.is_absent() {
        return Decision::Granted {
            capabilities: Vec::new(),
            scopes: Vec::new(),
        };
    }
    let mut granted_capabilities = Vec::new();
    let mut granted_scopes: Vec<String> = Vec::new();
    for capability in required(labels, changed_paths) {
        match manifest.entry(capability) {
            Some(entry) if entry.opt_in => {
                granted_capabilities.push(capability);
                for scope in &entry.scopes {
                    if !granted_scopes.contains(scope) {
                        granted_scopes.push(scope.clone());
                    }
                }
            }
            Some(_) => {
                return Decision::Denied {
                    capability,
                    scope: first_declared_scope(capability, manifest),
                    config_path: config_path(capability),
                    declared: true,
                };
            }
            None => {
                return Decision::Denied {
                    capability,
                    scope: canonical_scope(capability).to_string(),
                    config_path: config_path(capability),
                    declared: false,
                };
            }
        }
    }
    Decision::Granted {
        capabilities: granted_capabilities,
        scopes: granted_scopes,
    }
}

/// The scope a denial names for a declared capability: its first
/// declared scope, or the canonical one when the entry's scopes list
/// is empty (an empty entry is a configuration error at validation;
/// the diagnostic still says something concrete).
fn first_declared_scope(capability: Capability, manifest: &Permissions) -> String {
    match manifest.entry(capability).map(|entry| entry.scopes.first()) {
        Some(Some(scope)) => scope.clone(),
        _ => canonical_scope(capability).to_string(),
    }
}

/// The declared change scope of a queued work item (issue #157): the
/// payload's `changed_paths` — a JSON array of non-empty strings, the
/// same key the CI classifier's recorded decisions carry
/// (`crate::ci`). Duplicates are dropped in first-appearance order; a
/// payload that is not an object, or a `changed_paths` that is not a
/// string array, declares nothing.
pub fn declared_paths(payload: Option<&Value>) -> Vec<String> {
    let Some(paths) = payload
        .and_then(Value::as_object)
        .and_then(|object| object.get("changed_paths"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut declared: Vec<String> = Vec::new();
    for path in paths {
        if let Some(path) = path.as_str() {
            let path = path.trim();
            if !path.is_empty() && !declared.iter().any(|seen| seen == path) {
                declared.push(path.to_string());
            }
        }
    }
    declared
}

// ------------------------------------------------------------- spans

/// `permission_denied` (issue #157): the run required a capability the
/// operator manifest does not authorize, and the gate stopped it
/// before the worktree or the agent existed. Routed like
/// `run_started`: `repo`/`issue` → the item, `run` → the run. `attrs`
/// keep `capability`, `scope`, `config_path` and `reason`
/// (`permission-denied`) — the structured diagnostic the fold, the
/// scorecards and the dashboard surface as the distinct class.
pub fn permission_denied_span(
    item: &ItemRef,
    run: u64,
    capability: Capability,
    scope: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("capability".into(), json!(capability.as_str()));
    attrs.insert("scope".into(), json!(scope));
    attrs.insert("config_path".into(), json!(config_path(capability)));
    attrs.insert("reason".into(), json!(DENIED_REASON));
    runner_span(
        format!("permission_denied:{item}:{run}", item = item),
        ts,
        Some(item.clone()),
        Some(run),
        "permission_denied",
        attrs,
        factory_version,
    )
}

/// `permission_granted` (issue #157): the run required elevated
/// capabilities, every one of them operator-authorized, and the run's
/// token is provisioned with exactly `scopes` — recorded as active
/// from run start, so the permission surface is auditable over time.
/// Only runs that actually required a capability carry one (an
/// inert run emits nothing, exactly as before). Routed like
/// `run_started`.
pub fn permission_granted_span(
    item: &ItemRef,
    run: u64,
    capabilities: &[Capability],
    scopes: &[String],
    ts: &str,
    factory_version: &str,
) -> Span {
    let ids: Vec<&str> = capabilities
        .iter()
        .map(|capability| capability.as_str())
        .collect();
    let mut attrs = Map::new();
    attrs.insert("capabilities".into(), json!(ids));
    attrs.insert("scopes".into(), json!(scopes));
    runner_span(
        format!("permission_granted:{item}:{run}", item = item),
        ts,
        Some(item.clone()),
        Some(run),
        "permission_granted",
        attrs,
        factory_version,
    )
}

/// The failure-class reason a permission-denied run records (issue
/// #157): the signature the fold, the scorecards and the analysis
/// engine all spell — a failure class of its own, never a generic
/// build failure.
pub const DENIED_REASON: &str = "permission-denied";

// ------------------------------------------------------------- validation

/// The manifest's validation errors (wired from
/// `crate::factory::validate`): every present entry needs a non-empty
/// scopes list of well-formed `action:resource` scope tokens — a
/// capability that authorizes nothing, or authorizes an unreadable
/// scope, is a configuration error the loader refuses, not a silent
/// gap. The absent table has nothing to check. Pure.
pub fn validation_errors(manifest: &Permissions) -> Vec<String> {
    ALL.iter()
        .filter_map(|capability| {
            manifest
                .entry(*capability)
                .map(|entry| (*capability, entry))
        })
        .flat_map(|(capability, entry)| entry_errors(capability, entry))
        .collect()
}

fn entry_errors(capability: Capability, entry: &PermissionCapability) -> Vec<String> {
    let name = table_key(capability);
    let mut errors = Vec::new();
    if entry.scopes.is_empty() {
        errors.push(format!(
            "factory.toml: {name}.scopes is empty — name at least one elevated scope"
        ));
    }
    for scope in &entry.scopes {
        if crate::authz::parse_scope_text(scope).is_empty() {
            errors.push(format!(
                "factory.toml: {name}.scopes holds {scope:?}, not a scope of the \
                 `action:resource` vocabulary"
            ));
        }
    }
    errors
}
