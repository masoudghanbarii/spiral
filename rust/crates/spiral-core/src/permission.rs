//! spiral-core::permission — launch-permission grants, env scrubbing,
//! relay tagging and restart semantics for full-access agent runs
//! (issue #2200).
//!
//! Pure data and `std::process::Command` configuration only: this module
//! never spawns a process (ADR-0001 D2/D12). Process supervision and the
//! runner wiring live in `spiral-exec`.
//!
//! Grant style: the daemon uses **env-only grants** ([`GrantStyle::Env`]) —
//! the grant rides the child process's environment overlay. Environment
//! variables of a running process cannot be changed from the parent, so a
//! mode switch on an env-granted live run MUST restart the agent process;
//! arg-style grants ([`GrantStyle::Arg`]) may stay live.

use crate::factory::{resolve_permission_mode_for, Mode, PermissionMode};
use crate::span::Span;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Env key carrying the resolved permission mode on the child.
pub const GRANT_ENV_MODE: &str = "SPIRAL_PERMISSION_MODE";
/// Env key carrying the granted identity on the child.
pub const GRANT_ENV_ID: &str = "SPIRAL_GRANT_ID";
/// Env key carrying the per-spawn handshake token (kept/reattached proof).
pub const GRANT_ENV_TOKEN: &str = "SPIRAL_GRANT_TOKEN";
/// Env flag marking a full-access child.
pub const GRANT_ENV_FULL_ACCESS: &str = "SPIRAL_FULL_ACCESS";
/// Env key carrying the compact relay tag on the child.
pub const GRANT_ENV_RELAY_TAG: &str = "SPIRAL_RELAY_TAG";
/// Env key carrying the granting factory version on the child.
pub const GRANT_ENV_FACTORY: &str = "SPIRAL_FACTORY_VERSION";

/// Canonical grant env keys (always scrubbed before any grant applies).
pub const KNOWN_PERMISSION_KEYS: &[&str] = &[
    GRANT_ENV_MODE,
    GRANT_ENV_ID,
    GRANT_ENV_TOKEN,
    GRANT_ENV_FULL_ACCESS,
    GRANT_ENV_RELAY_TAG,
    GRANT_ENV_FACTORY,
    "PERMISSION_MODE",
    "FULL_ACCESS",
    "OPENCODE_PERMISSION",
    "OPENCODE_PERMISSION_MODE",
    "AGENT_PERMISSION_MODE",
];

/// Whether an ambient or explicit env key can carry permission values.
///
/// Matching is ASCII case-insensitive so Windows-cased ambient keys (or
/// differently-cased Unix keys) never leak: any key containing
/// `PERMISSION`, ending in `FULL_ACCESS`, or starting with `SPIRAL_GRANT`
/// plus the relay-tag and factory-version grant keys is treated as
/// permission-bearing and stripped.
pub fn is_permission_bearing_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("PERMISSION")
        || upper == "FULL_ACCESS"
        || upper.ends_with("_FULL_ACCESS")
        || upper.starts_with("SPIRAL_GRANT")
        || upper == GRANT_ENV_RELAY_TAG
        || upper == GRANT_ENV_FACTORY
}

/// Case-insensitive env lookup over a pair list (later entries win, as in
/// a process environment where the last duplicate assignment sticks).
pub fn lookup_env_ci<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let target = key.to_ascii_uppercase();
    env.iter()
        .rev()
        .find(|(k, _)| k.to_ascii_uppercase() == target)
        .map(|(_, v)| v.as_str())
}

/// How a launch grant reaches the agent process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GrantStyle {
    /// Grant rides the environment overlay. The daemon's grant style:
    /// env-only grants cannot go live in place, so a mode switch on a
    /// live env-granted run restarts the process.
    #[default]
    Env,
    /// Grant rides command-line arguments, so a mode switch may stay
    /// live without respawning the process.
    Arg,
}

impl GrantStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            GrantStyle::Env => "env",
            GrantStyle::Arg => "arg",
        }
    }
}

/// What to do with a live agent process when its permission mode changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeSwitchAction {
    /// Terminate the old process and spawn a new one with the new grant.
    Restart,
    /// The process may keep running under the same pid.
    ContinueLive,
}

/// Restart semantics per grant style (issue #2200): env-only grants need
/// a restart on any real mode switch; arg grants may continue live.
pub fn mode_switch_action(
    style: GrantStyle,
    from: PermissionMode,
    to: PermissionMode,
) -> ModeSwitchAction {
    if from == to {
        return ModeSwitchAction::ContinueLive;
    }
    match style {
        GrantStyle::Env => ModeSwitchAction::Restart,
        GrantStyle::Arg => ModeSwitchAction::ContinueLive,
    }
}

/// An explicit full-access environment grant. Constructed only by
/// [`build_grant`] for modes that authorize full access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvGrant {
    pub grant_id: String,
    pub mode: PermissionMode,
    pub factory_version: String,
    pub handshake_token: String,
    pub style: GrantStyle,
    /// The env overlay applied AFTER inherited permission keys are
    /// scrubbed — never before, so scrubbing cannot delete the grant.
    pub entries: Vec<(String, String)>,
}

static GRANT_NONCE: AtomicU64 = AtomicU64::new(1);

fn fnv1a_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Build the full-access grant for `mode`, or `None` when `mode` does not
/// authorize full access (`ask`, `read-only`, `tool-free`,
/// `model-discovery` never produce a grant).
///
/// `nonce` distinguishes process spawns/restarts of the same run so a
/// restarted child gets a fresh handshake token. Use
/// [`build_grant`] for the common fresh-nonce case.
pub fn build_grant_with_nonce(
    mode: PermissionMode,
    factory_version: &str,
    run: u64,
    style: GrantStyle,
    nonce: u64,
) -> Option<EnvGrant> {
    if !mode.authorizes_full_access() {
        return None;
    }
    let grant_id = format!("grant-full-access-{factory_version}-{run}");
    let handshake_token = format!(
        "hs-{}",
        fnv1a_hex(&format!("{factory_version}\0{run}\0{nonce}\0{grant_id}"))
    );
    let entries = vec![
        (GRANT_ENV_MODE.to_string(), mode.as_str().to_string()),
        (GRANT_ENV_FULL_ACCESS.to_string(), "1".to_string()),
        (GRANT_ENV_ID.to_string(), grant_id.clone()),
        (GRANT_ENV_TOKEN.to_string(), handshake_token.clone()),
        (
            GRANT_ENV_RELAY_TAG.to_string(),
            format!("relay/fa/{factory_version}/{grant_id}"),
        ),
        (GRANT_ENV_FACTORY.to_string(), factory_version.to_string()),
    ];
    Some(EnvGrant {
        grant_id,
        mode,
        factory_version: factory_version.to_string(),
        handshake_token,
        style,
        entries,
    })
}

/// [`build_grant_with_nonce`] with a fresh process-wide spawn nonce, so a
/// restarted process never shares a handshake token with the killed one.
pub fn build_grant(
    mode: PermissionMode,
    factory_version: &str,
    run: u64,
    style: GrantStyle,
) -> Option<EnvGrant> {
    let nonce = GRANT_NONCE.fetch_add(1, Ordering::Relaxed);
    build_grant_with_nonce(mode, factory_version, run, style, nonce)
}

/// Remove every permission-bearing key from an inherited env pair list
/// (case-insensitively). Non-permission variables are preserved.
pub fn scrub_permission_env(inherited: &[(String, String)]) -> Vec<(String, String)> {
    inherited
        .iter()
        .filter(|(k, _)| !is_permission_bearing_key(k))
        .cloned()
        .collect()
}

/// Scrub-then-apply over an inherited env pair list: permission-bearing
/// ambient keys are removed first, then the intended grant (if any, and
/// only for an authorizing mode on an env-style grant) is applied LAST so
/// scrubbing can never delete it.
pub fn apply_grant_env(
    inherited: &[(String, String)],
    grant: Option<&EnvGrant>,
) -> Vec<(String, String)> {
    let mut out = scrub_permission_env(inherited);
    if let Some(g) = grant.filter(|g| g.style == GrantStyle::Env && g.mode.authorizes_full_access())
    {
        for (k, v) in &g.entries {
            out.retain(|(existing, _)| !existing.eq_ignore_ascii_case(k));
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

/// Scrub-then-apply directly on a [`Command`]'s environment: removes all
/// permission-bearing keys from the ambient process env and from explicit
/// `Command::env` settings first, then applies the grant last.
pub fn apply_grant_to_command(cmd: &mut Command, grant: Option<&EnvGrant>) {
    let mut keys: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| is_permission_bearing_key(k))
        .collect();
    for (k, _) in cmd.get_envs() {
        if let Some(name) = k.to_str() {
            if is_permission_bearing_key(name) {
                keys.push(name.to_string());
            }
        }
    }
    for known in KNOWN_PERMISSION_KEYS {
        keys.push((*known).to_string());
    }
    keys.sort();
    keys.dedup();
    for k in keys {
        cmd.env_remove(k);
    }
    if let Some(g) = grant.filter(|g| g.style == GrantStyle::Env && g.mode.authorizes_full_access())
    {
        for (k, v) in &g.entries {
            cmd.env(k, v);
        }
    }
}

/// The explicit environment overrides currently set on a [`Command`]
/// (after scrubbing and grant application), for verification.
pub fn command_env_snapshot(cmd: &Command) -> Vec<(String, String)> {
    cmd.get_envs()
        .filter_map(|(k, v)| {
            let key = k.to_str()?.to_string();
            Some((key, v?.to_str()?.to_string()))
        })
        .collect()
}

/// Verify that a grant actually survived into `env` (every entry present
/// under a case-insensitive key, and handshake token and grant id
/// matching). Never trusts intent alone.
pub fn verify_grant_in_env(grant: &EnvGrant, env: &[(String, String)]) -> bool {
    if !grant.mode.authorizes_full_access() {
        return false;
    }
    grant
        .entries
        .iter()
        .all(|(k, v)| lookup_env_ci(env, k) == Some(v.as_str()))
        && lookup_env_ci(env, GRANT_ENV_TOKEN) == Some(grant.handshake_token.as_str())
        && lookup_env_ci(env, GRANT_ENV_ID) == Some(grant.grant_id.as_str())
}

/// Apply an arg-style grant's arguments to `args` (after stripping any
/// pre-existing permission-grant flags). No-op for non-authorizing grants.
pub fn apply_arg_grant(args: &mut Vec<String>, grant: Option<&EnvGrant>) {
    args.retain(|a| {
        let upper = a.to_ascii_lowercase();
        !upper.starts_with("--permission-mode")
            && !upper.starts_with("--full-access")
            && !upper.starts_with("--grant-id")
    });
    if let Some(g) = grant.filter(|g| g.style == GrantStyle::Arg && g.mode.authorizes_full_access())
    {
        args.push("--permission-mode".to_string());
        args.push(g.mode.as_str().to_string());
        args.push("--grant-id".to_string());
        args.push(g.grant_id.clone());
    }
}

/// Relay annotation carried alongside an escalated session. Only a relay
/// with `escalated == true`, `mode.authorizes_full_access()` and a
/// `grant_id` is treated as escalated; unannotated relays default to
/// non-escalated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTag {
    pub grant_id: Option<String>,
    pub mode: PermissionMode,
    pub factory_version: String,
    pub escalated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handshake_token: Option<String>,
}

impl RelayTag {
    /// Non-escalated relay annotation. Ask-tagged relays use `mode: Ask`
    /// and a `relay/ask/...` tag string, distinctly tagged from
    /// full-access `relay/fa/...` tags.
    pub fn non_escalated(mode: PermissionMode, factory_version: &str) -> Self {
        let mode = if mode.authorizes_full_access() {
            PermissionMode::Ask
        } else {
            mode
        };
        RelayTag {
            grant_id: None,
            mode,
            factory_version: factory_version.to_string(),
            escalated: false,
            handshake_token: None,
        }
    }

    /// Tag for a run: full-access when a real grant is present, otherwise
    /// a distinctly-tagged non-escalated relay.
    pub fn for_run(grant: Option<&EnvGrant>, mode: PermissionMode, factory_version: &str) -> Self {
        match grant {
            Some(g) if g.mode.authorizes_full_access() && mode.authorizes_full_access() => {
                RelayTag {
                    grant_id: Some(g.grant_id.clone()),
                    mode: g.mode,
                    factory_version: factory_version.to_string(),
                    escalated: true,
                    handshake_token: Some(g.handshake_token.clone()),
                }
            }
            _ => RelayTag::non_escalated(mode, factory_version),
        }
    }

    /// Whether this annotation actually describes an escalated relay.
    pub fn is_escalated(&self) -> bool {
        self.escalated
            && self.mode.authorizes_full_access()
            && self.grant_id.as_deref().is_some_and(|id| !id.is_empty())
    }

    /// The compact relay tag string stamped on spans and env. Full-access
    /// relays and Ask relays never share a tag shape.
    pub fn tag_string(&self) -> String {
        if self.is_escalated() {
            format!(
                "relay/fa/{}/{}",
                self.factory_version,
                self.grant_id.as_deref().unwrap_or_default()
            )
        } else {
            format!("relay/{}/{}", self.mode.as_str(), self.factory_version)
        }
    }
}

/// Treat an unannotated relay as non-escalated, and normalize an
/// annotated one so inconsistent escalated flags never grant access.
pub fn effective_relay_tag(annotated: Option<&RelayTag>, factory_version: &str) -> RelayTag {
    match annotated {
        Some(tag) if tag.is_escalated() => tag.clone(),
        Some(tag) => RelayTag::non_escalated(tag.mode, &tag.factory_version),
        None => RelayTag::non_escalated(PermissionMode::Ask, factory_version),
    }
}

/// Build the compact relay tag string for a run (see [`RelayTag::tag_string`]).
pub fn tag_relay(grant: Option<&EnvGrant>, mode: PermissionMode, factory_version: &str) -> String {
    RelayTag::for_run(grant, mode, factory_version).tag_string()
}

/// Report for a kept or reattached process's grant annotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptProcessAttestation {
    pub grant_id: Option<String>,
    pub mode: PermissionMode,
    pub escalated: bool,
    pub relay_tag: String,
    pub verified: bool,
}

impl KeptProcessAttestation {
    fn non_escalated(tag: &RelayTag) -> Self {
        KeptProcessAttestation {
            grant_id: None,
            mode: tag.mode,
            escalated: false,
            relay_tag: tag.tag_string(),
            verified: false,
        }
    }
}

/// Verify a kept or reattached process's grant from its ACTUAL
/// environment (handshake token, grant id, mode and factory version),
/// never from the relay annotation alone. A process whose environment
/// lacks the handshake token — or whose annotation is missing, Ask-mode
/// or mismatched — is annotated as non-escalated.
pub fn verify_kept_process_grant(
    annotated: Option<&RelayTag>,
    child_env: &[(String, String)],
) -> KeptProcessAttestation {
    let Some(tag) = annotated else {
        return KeptProcessAttestation {
            grant_id: None,
            mode: PermissionMode::Ask,
            escalated: false,
            relay_tag: RelayTag::non_escalated(PermissionMode::Ask, "unannotated").tag_string(),
            verified: false,
        };
    };
    let fallback_tag = effective_relay_tag(Some(tag), &tag.factory_version);
    if !tag.is_escalated() {
        return KeptProcessAttestation::non_escalated(&fallback_tag);
    }
    let Some(expected_token) = tag.handshake_token.as_deref() else {
        return KeptProcessAttestation::non_escalated(&fallback_tag);
    };
    let token_ok = lookup_env_ci(child_env, GRANT_ENV_TOKEN) == Some(expected_token);
    let id_ok = tag
        .grant_id
        .as_deref()
        .is_some_and(|id| lookup_env_ci(child_env, GRANT_ENV_ID) == Some(id));
    let mode_ok = lookup_env_ci(child_env, GRANT_ENV_MODE)
        .is_some_and(|m| m.eq_ignore_ascii_case(PermissionMode::FullAccess.as_str()));
    let factory_ok = lookup_env_ci(child_env, GRANT_ENV_FACTORY)
        .is_some_and(|v| v == tag.factory_version.as_str());
    if token_ok && id_ok && mode_ok && factory_ok {
        KeptProcessAttestation {
            grant_id: tag.grant_id.clone(),
            mode: PermissionMode::FullAccess,
            escalated: true,
            relay_tag: tag.tag_string(),
            verified: true,
        }
    } else {
        KeptProcessAttestation::non_escalated(&fallback_tag)
    }
}

/// Whether an escalated relay annotation may be adopted for an escalated
/// run on build `target_factory_version` (e.g. after a rollback).
///
/// Unannotated relays, Ask-mode (or otherwise non-escalated) relays, and
/// relays tagged with a different — in particular newer — factory version
/// are NEVER adopted as escalated relays.
pub fn can_adopt_escalated_relay(
    annotated: Option<&RelayTag>,
    target_factory_version: &str,
) -> bool {
    let Some(tag) = annotated else {
        return false;
    };
    tag.is_escalated()
        && tag.mode == PermissionMode::FullAccess
        && !target_factory_version.is_empty()
        && tag.factory_version == target_factory_version
}

/// Relay annotation to carry into a run on `target_factory_version` with
/// resolved `mode`: only adopts a matching escalated relay when `mode`
/// itself authorizes full access (so rollback to Ask never adopts a
/// granted relay); otherwise returns a fresh non-escalated annotation.
pub fn adopt_relay_for_mode(
    annotated: Option<&RelayTag>,
    target_factory_version: &str,
    mode: PermissionMode,
) -> RelayTag {
    if mode.authorizes_full_access() && can_adopt_escalated_relay(annotated, target_factory_version)
    {
        return effective_relay_tag(annotated, target_factory_version);
    }
    RelayTag::non_escalated(mode, target_factory_version)
}

/// Validated directives from launch notes on a run spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchDirectives {
    pub mode_override: Option<PermissionMode>,
    pub style: GrantStyle,
}

impl Default for LaunchDirectives {
    fn default() -> Self {
        LaunchDirectives {
            mode_override: None,
            style: GrantStyle::Env,
        }
    }
}

/// Error for an unknown or malformed launch note. Always fails closed:
/// the caller aborts the launch with no grant applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchError {
    pub note: String,
    pub reason: String,
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid launch note {:?}: {}", self.note, self.reason)
    }
}

impl std::error::Error for LaunchError {}

/// Parse launch notes from a run spec. Known notes:
/// - `mode=<mode>` or `mode:<mode>` (`ask`, `read-only`, `tool-free`,
///   `model-discovery`, `full-access`) — narrows the launch mode (full
///   access is still subject to the factory capability gate).
/// - `grant-style=<style>` or `grant-style:<style>` (`env` or `arg`).
///
/// Anything else — empty notes, bare words, unknown modes or unknown
/// styles — returns `Err(LaunchError)` (fail closed, never guess).
pub fn parse_launch_notes(notes: &[String]) -> Result<LaunchDirectives, LaunchError> {
    let mut out = LaunchDirectives::default();
    for raw in notes {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(LaunchError {
                note: raw.clone(),
                reason: "empty launch note".to_string(),
            });
        }
        let (key, value) = trimmed
            .split_once('=')
            .or_else(|| trimmed.split_once(':'))
            .ok_or_else(|| LaunchError {
                note: raw.clone(),
                reason: "expected key=value launch note".to_string(),
            })?;
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if value.is_empty() {
            return Err(LaunchError {
                note: raw.clone(),
                reason: "empty launch note value".to_string(),
            });
        }
        match key.as_str() {
            "mode" | "permission-mode" => {
                let Some(mode) = PermissionMode::parse(value) else {
                    return Err(LaunchError {
                        note: raw.clone(),
                        reason: format!("unknown permission mode {value:?}"),
                    });
                };
                out.mode_override = Some(match out.mode_override {
                    Some(prev) => prev.narrower(mode),
                    None => mode,
                });
            }
            "grant-style" => {
                out.style = match value.to_ascii_lowercase().as_str() {
                    "env" => GrantStyle::Env,
                    "arg" => GrantStyle::Arg,
                    _ => {
                        return Err(LaunchError {
                            note: raw.clone(),
                            reason: format!("unknown grant style {value:?}"),
                        });
                    }
                };
            }
            _ => {
                return Err(LaunchError {
                    note: raw.clone(),
                    reason: format!("unknown launch note key {key:?}"),
                });
            }
        }
    }
    Ok(out)
}

/// Parse the run spec's `launch_notes` JSON value (absent or `null` is an
/// empty note list; present but not an array of strings fails closed).
pub fn parse_launch_notes_value(value: Option<&Value>) -> Result<Vec<String>, LaunchError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut notes = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => notes.push(s.to_string()),
                    None => {
                        return Err(LaunchError {
                            note: item.to_string(),
                            reason: "launch_notes entries must be strings".to_string(),
                        });
                    }
                }
            }
            Ok(notes)
        }
        Some(other) => Err(LaunchError {
            note: other.to_string(),
            reason: "launch_notes must be an array of strings".to_string(),
        }),
    }
}

/// What a run's spans report about its launch permission and grant. A
/// grant is only recorded on `grant_id` / `escalated` after verification
/// against the environment the child actually received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchAttestation {
    pub mode: PermissionMode,
    pub grant_id: Option<String>,
    pub relay_tag: String,
    pub escalated: bool,
    pub grant_style: GrantStyle,
    pub restarted: bool,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<String>,
}

impl LaunchAttestation {
    /// Unescalated / aborted attestation: records the resolved mode and
    /// non-escalated relay tag, and explicitly `null` grant id.
    pub fn unescalated(mode: PermissionMode, factory_version: &str, style: GrantStyle) -> Self {
        let tag_mode = if mode.authorizes_full_access() {
            PermissionMode::Ask
        } else {
            mode
        };
        let relay_tag = RelayTag::non_escalated(tag_mode, factory_version).tag_string();
        LaunchAttestation {
            mode,
            grant_id: None,
            relay_tag,
            escalated: false,
            grant_style: style,
            restarted: false,
            verified: false,
            aborted_reason: None,
        }
    }

    /// Attestation from an intended grant and the environment that will
    /// actually be passed to the child: claims the grant only when
    /// `verify_grant_in_env` confirms every grant entry survived.
    pub fn for_env(
        resolved_mode: PermissionMode,
        grant: Option<&EnvGrant>,
        child_env: &[(String, String)],
        factory_version: &str,
        style: GrantStyle,
    ) -> Self {
        match grant
            .filter(|g| resolved_mode.authorizes_full_access() && g.mode.authorizes_full_access())
        {
            Some(g) if verify_grant_in_env(g, child_env) => {
                let relay_tag =
                    RelayTag::for_run(Some(g), resolved_mode, factory_version).tag_string();
                LaunchAttestation {
                    mode: resolved_mode,
                    grant_id: Some(g.grant_id.clone()),
                    relay_tag,
                    escalated: true,
                    grant_style: style,
                    restarted: false,
                    verified: true,
                    aborted_reason: None,
                }
            }
            _ => LaunchAttestation::unescalated(resolved_mode, factory_version, style),
        }
    }

    /// Arg-style counterpart of [`LaunchAttestation::for_env`]: verifies
    /// the grant's flags are present in `args` before claiming it.
    pub fn for_args(
        resolved_mode: PermissionMode,
        grant: Option<&EnvGrant>,
        args: &[String],
        factory_version: &str,
    ) -> Self {
        match grant
            .filter(|g| resolved_mode.authorizes_full_access() && g.mode.authorizes_full_access())
        {
            Some(g)
                if args
                    .windows(2)
                    .any(|w| w[0] == "--permission-mode" && w[1] == resolved_mode.as_str())
                    && args
                        .windows(2)
                        .any(|w| w[0] == "--grant-id" && w[1] == g.grant_id) =>
            {
                let relay_tag =
                    RelayTag::for_run(Some(g), resolved_mode, factory_version).tag_string();
                LaunchAttestation {
                    mode: resolved_mode,
                    grant_id: Some(g.grant_id.clone()),
                    relay_tag,
                    escalated: true,
                    grant_style: GrantStyle::Arg,
                    restarted: false,
                    verified: true,
                    aborted_reason: None,
                }
            }
            _ => LaunchAttestation::unescalated(resolved_mode, factory_version, GrantStyle::Arg),
        }
    }
}

/// A fully resolved and validated job launch permission plan. On
/// `Err(LaunchError)` the launch MUST abort with no grant applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedJobLaunch {
    pub mode: PermissionMode,
    pub style: GrantStyle,
    pub notes: Vec<String>,
}

impl ResolvedJobLaunch {
    /// Build the env grant for this plan, or `None` for restricted modes.
    pub fn grant(&self, factory_version: &str, run: u64) -> Option<EnvGrant> {
        build_grant(self.mode, factory_version, run, self.style)
    }
}

/// Resolve a job's launch permission from the factory's intake capability
/// mode, issue labels and the run spec's JSON payload.
///
/// Per-issue overrides come from `payload.permission_mode` (string), issue
/// labels spelled `permission:<mode>` (e.g. `permission:ask`,
/// `permission:read-only`, `permission:full-access`), and `mode=` launch
/// notes. Multiple overrides combine by taking the most restrictive
/// mode (never escalating). `full-access` is only honored when
/// `intake_mode == Mode::On`. Any malformed or unknown `permission_mode`,
/// `permission:*` label or launch note returns `Err(LaunchError)` (fail
/// closed).
pub fn resolve_job_launch(
    intake_mode: Mode,
    labels: &[String],
    payload: &Value,
) -> Result<ResolvedJobLaunch, LaunchError> {
    let nested_notes = payload.get("launch").and_then(|v| v.get("notes"));
    let raw_notes = match (payload.get("launch_notes"), nested_notes) {
        (Some(a), None) => parse_launch_notes_value(Some(a))?,
        (None, Some(b)) => parse_launch_notes_value(Some(b))?,
        (None, None) => Vec::new(),
        (Some(a), Some(b)) => {
            let mut both = parse_launch_notes_value(Some(a))?;
            both.extend(parse_launch_notes_value(Some(b))?);
            both
        }
    };
    let directives = parse_launch_notes(&raw_notes)?;

    let mut overrides: Vec<PermissionMode> = Vec::new();
    if let Some(value) = payload.get("permission_mode") {
        if !value.is_null() {
            let parsed = value
                .as_str()
                .and_then(PermissionMode::parse)
                .ok_or_else(|| LaunchError {
                    note: value.to_string(),
                    reason: "permission_mode is not a known permission mode".to_string(),
                })?;
            overrides.push(parsed);
        }
    }
    for label in labels {
        let trimmed = label.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(suffix) = lower.strip_prefix("permission:") {
            let mode = PermissionMode::parse(suffix).ok_or_else(|| LaunchError {
                note: label.clone(),
                reason: format!("unknown permission label {label:?}"),
            })?;
            overrides.push(mode);
        }
    }
    if let Some(note_mode) = directives.mode_override {
        overrides.push(note_mode);
    }
    let combined = overrides.into_iter().reduce(PermissionMode::narrower);
    let mode = resolve_permission_mode_for(intake_mode, combined);
    Ok(ResolvedJobLaunch {
        mode,
        style: directives.style,
        notes: raw_notes,
    })
}

/// Record resolved permission mode, grant id, relay tag, grant style and
/// escalation/verification flags on a span's `attrs` (alongside
/// `span.factory`, which already carries the factory version).
pub fn stamp_span_attestation(span: &mut Span, att: &LaunchAttestation) {
    span.attrs
        .insert("permission_mode".to_string(), json!(att.mode.as_str()));
    span.attrs.insert(
        "grant_id".to_string(),
        match &att.grant_id {
            Some(id) => json!(id),
            None => Value::Null,
        },
    );
    span.attrs
        .insert("relay_tag".to_string(), json!(att.relay_tag));
    span.attrs
        .insert("escalated".to_string(), json!(att.escalated));
    span.attrs
        .insert("grant_style".to_string(), json!(att.grant_style.as_str()));
    span.attrs
        .insert("grant_verified".to_string(), json!(att.verified));
    if att.restarted {
        span.attrs
            .insert("grant_restarted".to_string(), json!(true));
    }
    if let Some(reason) = &att.aborted_reason {
        span.attrs.insert("launch_aborted".to_string(), json!(true));
        span.attrs.insert("launch_error".to_string(), json!(reason));
    }
}
