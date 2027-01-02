//! spiral_core::secret_scope — per-agent-profile secret scoping (issue
//! #470). Pure schema helpers, default-policy resolution, known-store
//! validation and the dashboard/CLI audit view model. No secret values
//! ever appear here: every list and report entry is an identifier only.
//!
//! Default policy when `secrets` is omitted (`DEFAULT_SECRET_POLICY`):
//! `none` — the profile receives **zero** scoped secrets, never the whole
//! store and never the ambient environment's secrets. The policy is a
//! documented, explicit default and is always overridable by declaring
//! `secrets = [...]` on the definition-wide `[agent]` block or on a
//! `[[target]]`'s `agent` override (`AgentSettings::resolve` lets an
//! explicit target list win over an omitted default, and an explicit
//! default list fill a target that omits `secrets`).

use crate::factory::{AgentSettings, Factory};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The documented default policy when a profile omits `secrets`: no
/// secrets are granted (`[]` effective scope). Never silently all.
pub const DEFAULT_SECRET_POLICY: &str = "none";

/// Environment-variable prefix for secrets injected into a run. Only
/// identifiers in the resolved scope are injected under this prefix; any
/// inherited variable carrying this prefix is removed first.
pub const SECRET_ENV_PREFIX: &str = "SPIRAL_SECRET_";

/// The name of the definition-wide default agent profile (`[agent]`).
pub const DEFAULT_PROFILE_NAME: &str = "default";

/// The field name carried on run spans (top-level and in `attrs`).
pub const SECRET_SCOPE_FIELD: &str = "secret_scope";

/// The environment variable name one secret identifier is injected as:
/// `SPIRAL_SECRET_` + the identifier uppercased with every non-ASCII
/// alphanumeric character replaced by `_` (`ci.token` →
/// `SPIRAL_SECRET_CI_TOKEN`).
#[must_use]
pub fn secret_env_var(id: &str) -> String {
    let mut name = String::with_capacity(SECRET_ENV_PREFIX.len() + id.len());
    name.push_str(SECRET_ENV_PREFIX);
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name
}

/// Whether `id` is a well-formed secret-store identifier: one plain file
/// name, never a path, never padded or empty, no NUL/control characters.
#[must_use]
pub fn is_valid_secret_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && id.trim() == id
        && id != "."
        && id != ".."
        && !id.contains('/')
        && !id.contains('\\')
        && !id.chars().any(|c| c.is_control())
}

/// The effective secret identifiers for resolved agent settings: the
/// declared list when present (sorted, deduplicated), else the documented
/// default policy's empty set. Never returns all secrets implicitly.
#[must_use]
pub fn scope_for(settings: &AgentSettings) -> Vec<String> {
    settings
        .secrets
        .as_ref()
        .map(|list| {
            list.iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .unwrap_or_default()
}

/// Schema-level errors for a profile's `secrets` declaration (prefix is
/// the TOML path of the `agent` block, e.g. `agent` or `target[0].agent`).
#[must_use]
pub fn validation_errors(prefix: &str, secrets: Option<&[String]>) -> Vec<String> {
    let Some(list) = secrets else {
        return Vec::new();
    };
    let mut errors = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut env_owners: BTreeMap<String, &str> = BTreeMap::new();
    for id in list {
        if !is_valid_secret_identifier(id) {
            errors.push(format!(
                "factory.toml: {prefix}.secrets entry {id:?} is not a valid secret identifier \
                 (expected a non-empty plain secret name, never a path)"
            ));
            continue;
        }
        if !seen.insert(id.as_str()) {
            errors.push(format!(
                "factory.toml: {prefix}.secrets lists secret identifier {id:?} more than once"
            ));
        }
        let env = secret_env_var(id);
        if let Some(other) = env_owners.get(&env) {
            if *other != id.as_str() {
                errors.push(format!(
                    "factory.toml: {prefix}.secrets identifiers {other:?} and {id:?} collide on \
                     environment variable {env}"
                ));
            }
        } else {
            env_owners.insert(env, id.as_str());
        }
    }
    errors
}

/// Validation errors for declared scopes whose identifiers are absent
/// from `known` (the known secret store's identifiers). Checks every
/// declared list in the file — the `[agent]` default and every target's
/// explicit `agent.secrets` override.
#[must_use]
pub fn known_store_errors(factory: &Factory, known: &BTreeSet<String>) -> Vec<String> {
    let mut errors = Vec::new();
    let mut check = |prefix: &str, declared: Option<&[String]>| {
        if let Some(list) = declared {
            for id in list {
                if !known.contains(id) {
                    errors.push(format!(
                        "factory.toml: {prefix}.secrets references unknown secret identifier \
                         {id:?} (not present in the secret store)"
                    ));
                }
            }
        }
    };
    check("agent", factory.agent.secrets.as_deref());
    for (i, target) in factory.target.iter().enumerate() {
        if let Some(agent) = target.agent.as_ref() {
            check(&format!("target[{i}].agent"), agent.secrets.as_deref());
        }
    }
    errors
}

/// Validate a factory's declared secret scopes against the known secret
/// store. Returns every unknown-identifier error together.
pub fn validate_known_secrets(
    factory: &Factory,
    known: &BTreeSet<String>,
) -> Result<(), Vec<String>> {
    let errors = known_store_errors(factory, known);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Whether any profile in the factory declares an explicit `secrets` list.
#[must_use]
pub fn declares_secret_scopes(factory: &Factory) -> bool {
    factory.agent.secrets.is_some()
        || factory
            .target
            .iter()
            .any(|t| t.agent.as_ref().is_some_and(|a| a.secrets.is_some()))
}

/// Parse `factory.toml` text and validate its secret scopes against the
/// known secret store at parse time. Unknown identifiers are rejected
/// with an error naming the profile and identifier.
pub fn parse_with_known_secrets(text: &str, known: &BTreeSet<String>) -> Result<Factory, String> {
    let factory = Factory::parse(text)?;
    let mut errors = agent_syntax_errors(&factory);
    errors.extend(known_store_errors(&factory, known));
    if errors.is_empty() {
        Ok(factory)
    } else {
        Err(errors.join("\n"))
    }
}

fn agent_syntax_errors(factory: &Factory) -> Vec<String> {
    let mut errors = validation_errors("agent", factory.agent.secrets.as_deref());
    for (i, target) in factory.target.iter().enumerate() {
        if let Some(agent) = target.agent.as_ref() {
            errors.extend(validation_errors(
                &format!("target[{i}].agent"),
                agent.secrets.as_deref(),
            ));
        }
    }
    errors
}

/// One profile's effective secret scope for audit and dashboard display.
/// `secrets` and `scoped_in` both carry the exact in-scope identifiers;
/// `excluded` lists the known secret-store identifiers left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSecretScope {
    /// Profile name: `"default"` for `[agent]`, `owner/repo` for a target.
    pub profile: String,
    /// The target's `owner/repo` for target profiles, `None` for default.
    pub target: Option<String>,
    /// Whether the profile wrote an explicit `secrets` list.
    pub explicit: bool,
    /// Policy applied when `secrets` is omitted (`"none"`).
    pub default_policy: String,
    /// The exact in-scope secret identifiers (never values).
    pub secrets: Vec<String>,
    /// Same in-scope identifiers, named explicitly for audit consumers.
    pub scoped_in: Vec<String>,
    /// Known secret-store identifiers excluded from this profile.
    pub excluded: Vec<String>,
    /// Identifiers in scope that were not found in the known store (empty
    /// for a validated factory).
    pub unknown: Vec<String>,
    /// True when the profile is scoped down / restricted (default policy
    /// lock or a subset narrower than all known secrets). Prominent in UI.
    pub scoped_down: bool,
    /// Alias flag for consumers checking `restricted`.
    pub restricted: bool,
    /// Machine-readable prominence indicator (`"scoped_down"` when set).
    pub indicator: Option<String>,
    /// Human-visible badge text (`"SCOPED DOWN"` when restricted).
    pub badge: Option<String>,
}

/// The full secret-scope audit report across default and target profiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretScopeReport {
    pub default_policy: String,
    pub known_secrets: Vec<String>,
    pub profiles: Vec<ProfileSecretScope>,
}

/// Build the per-profile secret-scope report from the factory definition
/// and the known secret identifiers (sorted set). Never includes values.
#[must_use]
pub fn report(factory: &Factory, known: &BTreeSet<String>) -> SecretScopeReport {
    let known_vec: Vec<String> = known.iter().cloned().collect();
    let mut profiles = Vec::with_capacity(factory.target.len() + 1);
    profiles.push(profile_entry(
        DEFAULT_PROFILE_NAME,
        None,
        &factory.agent,
        known,
    ));
    for target in &factory.target {
        let resolved = factory.agent_settings(&target.repo);
        profiles.push(profile_entry(
            &target.repo,
            Some(&target.repo),
            &resolved,
            known,
        ));
    }
    SecretScopeReport {
        default_policy: DEFAULT_SECRET_POLICY.to_string(),
        known_secrets: known_vec,
        profiles,
    }
}

fn profile_entry(
    profile: &str,
    target: Option<&str>,
    settings: &AgentSettings,
    known: &BTreeSet<String>,
) -> ProfileSecretScope {
    let explicit = settings.secrets.is_some();
    let scoped_in = scope_for(settings);
    let in_set: BTreeSet<&str> = scoped_in.iter().map(String::as_str).collect();
    let excluded: Vec<String> = known
        .iter()
        .filter(|id| !in_set.contains(id.as_str()))
        .cloned()
        .collect();
    let unknown: Vec<String> = scoped_in
        .iter()
        .filter(|id| !known.contains(*id))
        .cloned()
        .collect();
    let scoped_down = !explicit || scoped_in.len() < known.len();
    ProfileSecretScope {
        profile: profile.to_string(),
        target: target.map(str::to_string),
        explicit,
        default_policy: DEFAULT_SECRET_POLICY.to_string(),
        secrets: scoped_in.clone(),
        scoped_in,
        excluded,
        unknown,
        scoped_down,
        restricted: scoped_down,
        indicator: scoped_down.then(|| "scoped_down".to_string()),
        badge: scoped_down.then(|| "SCOPED DOWN".to_string()),
    }
}
