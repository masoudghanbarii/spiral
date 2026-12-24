//! spiral_core::subscription_runner — subscription-based external agent
//! runs with per-owner model selection and onboarding (issue #162).
//!
//! The capability in one paragraph: a repo target may run its agent
//! through a member's subscription instead of the factory's hosted
//! chain; the models the run may dispatch are that owner's own funded
//! set (resolved from the dispatch plan), the run is gated on the
//! owner's credential being alive at every layer, and every decision —
//! the flag, the resolved catalog, the pinned run config, the recorded
//! model — is a named, pure function of data the caller read.
//!
//! The pure half of the capability (ADR-0001 D2: takes data and returns
//! data — no I/O, no clock, no spawning):
//!
//!   - the flag ([`flag_enabled_env`] / [`flag_enabled_from`]):
//!     `SPIRAL_FLAG_SUBSCRIPTION_RUNNER`, the one source every layer
//!     reads — the JSON API layer, the intake/enqueue path and the
//!     runner dispatch all check THIS, so a flag-off deployment rejects
//!     the operation everywhere, not just on one layer (issue #238's
//!     spelling: `1`/`true`/`on` open, anything else stays off);
//!   - the owner catalog ([`owner_catalog`]): the owner's funded model
//!     set, resolved through `model_fallback`'s plan and filtered to
//!     the [`model_fallback::Route::Subscription`] entries — an owner
//!     resolves only its own catalog, never another owner's or the
//!     factory default's, and an empty catalog is a named error, never
//!     a silent fallback;
//!   - the credential state machine ([`admit_run`]): a run admits only
//!     with a live credential — expired, reassigned or revoked
//!     credentials and inactive/unconnected members are named
//!     refusals, identical signature on every layer;
//!   - the enqueue pin ([`PinnedRunConfig`] / [`admit_enqueued`]): the
//!     resolved catalog and credential snapshot are pinned on the job
//!     at enqueue and win over any mid-queue re-resolution — a queued
//!     run never walks a chain that changed after it queued;
//!   - the provenance stamp ([`provenance`]): the run's recorded model
//!     equals the resolved model, always.
//!
//! The dispatch decision ([`dispatch_decision`]) is pure registry data:
//! the runner registry (name → capabilities) resolves which external
//! agent may run a job, and a job whose registry entry is missing or
//! flag-off is a named refusal.

use crate::model_fallback::{PlanEntry, Route};
use crate::owners::{Account, AccountDirectory, AccountType, Connection, MemberStatus, OwnerError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// -------------------------------------------------------------- flag

/// The span source of the subscription-runner records (the fleet-level
/// producer namespace the feature flags record under).
pub const SOURCE: &str = "spiral";

/// The canonical feature flag's name, as operator documents spell it.
pub const FLAG_NAME: &str = "subscription_runner";

/// The canonical flag store (issue #162): this environment variable,
/// read by every layer through [`flag_enabled_env`] /
/// [`flag_enabled_from`]. `1`/`true`/`on` (any case) open it; anything
/// else — including unset — keeps it off (issue #238's spelling).
pub const FLAG_ENV: &str = "SPIRAL_FLAG_SUBSCRIPTION_RUNNER";

/// The flag's one-line refusal message (the named error every layer
/// returns when it is off).
pub const FLAG_OFF_REASON: &str =
    "the SPIRAL_FLAG_SUBSCRIPTION_RUNNER flag is off; the subscription runner is unavailable";

/// Whether one value read from [`FLAG_ENV`] turns the flag on.
fn value_is_on(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on"
    )
}

/// The flag, read from an injectable source (the test seam; production
/// callers use [`flag_enabled_env`]).
pub fn flag_enabled_from(env: impl Fn(&str) -> Option<String>) -> bool {
    env(FLAG_ENV).is_some_and(|value| value_is_on(&value))
}

/// The flag, read from the process environment.
pub fn flag_enabled_env() -> bool {
    flag_enabled_from(|key| std::env::var(key).ok())
}

/// The subscription path's flag gate, from the process environment
/// (issue #162): every layer — the JSON API, the intake/enqueue path,
/// the runner dispatch — calls THIS at its seam, so a flag-off
/// deployment refuses the subscription operation at every layer with
/// the one named [`Denial::FlagOff`], never a silent fallback onto the
/// hosted chain. `Ok(())` when the flag is on (the layer proceeds down
/// the subscription path); `Err(Denial::FlagOff)` when it is off.
pub fn require_flag_env() -> Result<(), Denial> {
    if flag_enabled_env() {
        Ok(())
    } else {
        Err(Denial::FlagOff)
    }
}

/// The subscription path's flag gate, from an injectable source (the
/// test seam; production callers use [`require_flag_env`]).
pub fn require_flag_from(env: impl Fn(&str) -> Option<String>) -> Result<(), Denial> {
    if flag_enabled_from(env) {
        Ok(())
    } else {
        Err(Denial::FlagOff)
    }
}

// --------------------------------------------------------- the runner registry

/// One external agent runner the fleet may dispatch (issue #162). The
/// registry is pure data — the pluggable interface the runner side
/// implements; the module never spawns, it only decides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerEntry {
    /// The registry name the factory spells (`external`, `credproxy`,
    /// …).
    pub name: String,
    /// Whether this runner dispatches through the owner's subscription
    /// (the flag-gated path).
    pub subscription: bool,
}

/// The runner registry: name → entry. Pure data, resolved by
/// [`dispatch_decision`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerRegistry {
    /// The registered runners, in name order.
    entries: BTreeMap<String, RunnerEntry>,
}

impl RunnerRegistry {
    /// An empty registry.
    pub fn new() -> RunnerRegistry {
        RunnerRegistry::default()
    }

    /// Register one runner (a later registration replaces an earlier
    /// one on the same name — the registry is config, not a history).
    pub fn insert(&mut self, entry: RunnerEntry) {
        self.entries.insert(entry.name.clone(), entry);
    }

    /// The registered runner of one name, if any.
    pub fn get(&self, name: &str) -> Option<&RunnerEntry> {
        self.entries.get(name)
    }

    /// The registered runners, in name order.
    pub fn entries(&self) -> Vec<&RunnerEntry> {
        self.entries.values().collect()
    }
}

// ------------------------------------------------------------- the catalog

/// The owner's funded model set, resolved for a subscription run
/// (issue #162): the [`PlanEntry`] list the run's chain resolves to,
/// filtered to the entries the owner's subscription funds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerCatalog {
    /// The owner's email the catalog resolved for (the factory's only
    /// spelling).
    pub owner_email: String,
    /// The funded entries, in plan order.
    pub entries: Vec<PlanEntry>,
}

/// Why an owner's catalog could not be resolved (issue #162). Every
/// variant names the failing condition; `code` is the span-attribute
/// spelling — identical on every layer, so one refusal has one
/// signature everywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// The owner names no email at all (the target carries no owner).
    NoOwner,
    /// The owner's email is not a directory email (issue #126's
    /// validation, carried).
    Owner(OwnerError),
    /// The owner has no funded subscription entries in its catalog —
    /// a named error, never a silent fallback to the factory chain.
    EmptyCatalog,
}

impl CatalogError {
    /// The stable reason code: `no_owner`, `not_email`,
    /// `unknown_email`, `inactive_member`, `not_human`,
    /// `not_connected`, or `empty_catalog`.
    pub fn code(&self) -> &'static str {
        match self {
            CatalogError::NoOwner => "no_owner",
            CatalogError::Owner(err) => err.code(),
            CatalogError::EmptyCatalog => "empty_catalog",
        }
    }

    /// The owner email the error names, if any (the denial's span
    /// carries it beside the reason).
    pub fn owner_email(&self) -> Option<&str> {
        match self {
            CatalogError::Owner(err) => Some(err.email()),
            _ => None,
        }
    }
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CatalogError::NoOwner => {
                write!(f, "the target names no owner; a subscription run needs one")
            }
            CatalogError::Owner(err) => write!(f, "owner resolution failed: {err}"),
            CatalogError::EmptyCatalog => {
                write!(
                    f,
                    "the owner's catalog carries no subscription-funded model"
                )
            }
        }
    }
}

/// Resolve the owner's funded model set: the dispatch plan's entries
/// that ride the [`Route::Subscription`] route, in plan order. The
/// caller passes the plan (resolved through `model_fallback::plan`
/// from the factory's chain, routes and the owner's own selection);
/// the module filters, never re-resolves.
///
/// A missing owner is [`CatalogError::NoOwner`]; a directory that
/// refuses the owner's email carries the directory's own error
/// ([`CatalogError::Owner`]); a plan with no subscription entry is
/// [`CatalogError::EmptyCatalog`] — every refusal named, never a
/// silent walk of the factory chain.
pub fn owner_catalog(
    owner_email: Option<&str>,
    directory: &AccountDirectory,
    plan: &[PlanEntry],
) -> Result<OwnerCatalog, CatalogError> {
    let email = owner_email.map(str::trim).filter(|text| !text.is_empty());
    let Some(email) = email else {
        return Err(CatalogError::NoOwner);
    };
    directory.resolve(email).map_err(CatalogError::Owner)?;
    let entries: Vec<PlanEntry> = plan
        .iter()
        .filter(|entry| entry.route == Route::Subscription)
        .cloned()
        .collect();
    if entries.is_empty() {
        return Err(CatalogError::EmptyCatalog);
    }
    Ok(OwnerCatalog {
        owner_email: email.to_string(),
        entries,
    })
}

// --------------------------------------------------- credential state machine

/// The credential state a subscription run admits through (issue
/// #162). The caller reads the store and passes the state; the module
/// decides, never the clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialState {
    /// The credential is active and its owner's account is active and
    /// connected.
    Active,
    /// The credential expired (the store's version check refuses it).
    Expired,
    /// The credential was reassigned to another member
    /// (`rotate_owner`); the lease is revalidating and the old owner
    /// may no longer run.
    Reassigned,
    /// The credential was revoked (the store's `revocation_pending`
    /// drain finished, or the operator revoked it).
    Revoked,
}

impl CredentialState {
    /// The span-attribute spelling: `active`, `expired`, `reassigned`,
    /// `revoked`.
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialState::Active => "active",
            CredentialState::Expired => "expired",
            CredentialState::Reassigned => "reassigned",
            CredentialState::Revoked => "revoked",
        }
    }
}

/// The owner state a subscription run admits through (issue #162):
/// the directory's view of the credential's owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerState {
    /// The owner's email.
    pub email: String,
    /// The directory account (issue #126) — the member status and
    /// connection the run checks.
    pub account: Option<Account>,
}

/// Why a run was denied at a gate (issue #162). One stable reason per
/// variant, identical signature on every layer — the denial's span
/// carries `code()` and the owner beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial {
    /// The flag is off: the subscription runner is unavailable
    /// everywhere.
    FlagOff,
    /// The owner names no email at all.
    NoOwner,
    /// The owner's email failed directory validation (issue #126's
    /// codes: `not_email`, `unknown_email`).
    Owner(OwnerError),
    /// The named runner is not in the registry (issue #162): a
    /// subscription job never dispatches through an unregistered
    /// runner, named and never substituted.
    UnregisteredRunner(String),
    /// The named runner is registered but does not dispatch through
    /// subscriptions (issue #162): named, never silently substituted
    /// for a subscription-capable runner.
    NotASubscriptionRunner(String),
    /// The member is not active (suspended, invited-but-not-joined).
    InactiveMember,
    /// The member is not a human account (bots never own runs).
    NotHuman,
    /// The member's account is disconnected.
    Disconnected,
    /// The credential expired.
    ExpiredCredential,
    /// The credential was reassigned to another member.
    ReassignedCredential,
    /// The credential was revoked.
    RevokedCredential,
    /// The owner's catalog carries no subscription-funded model.
    EmptyCatalog,
}

impl Denial {
    /// The stable reason code: `flag_off`, `no_owner`, `not_email`,
    /// `unknown_email`, `unregistered_runner`,
    /// `not_a_subscription_runner`, `inactive_member`, `not_human`,
    /// `disconnected`, `expired_credential`, `reassigned_credential`,
    /// `revoked_credential`, `empty_catalog`.
    pub fn code(&self) -> &'static str {
        match self {
            Denial::FlagOff => "flag_off",
            Denial::NoOwner => "no_owner",
            Denial::Owner(err) => match err {
                OwnerError::NotEmail(_) => "not_email",
                OwnerError::UnknownEmail(_) => "unknown_email",
                OwnerError::InactiveMember(_) => "inactive_member",
                OwnerError::NotHuman(_) => "not_human",
                OwnerError::NotConnected(_) => "not_connected",
            },
            Denial::UnregisteredRunner(_) => "unregistered_runner",
            Denial::NotASubscriptionRunner(_) => "not_a_subscription_runner",
            Denial::InactiveMember => "inactive_member",
            Denial::NotHuman => "not_human",
            Denial::Disconnected => "disconnected",
            Denial::ExpiredCredential => "expired_credential",
            Denial::ReassignedCredential => "reassigned_credential",
            Denial::RevokedCredential => "revoked_credential",
            Denial::EmptyCatalog => "empty_catalog",
        }
    }

    /// The owner email the denial names, if any (the span carries it
    /// beside the reason).
    pub fn owner_email(&self) -> Option<&str> {
        match self {
            Denial::Owner(err) => Some(err.email()),
            _ => None,
        }
    }
}

impl std::fmt::Display for Denial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Denial::FlagOff => write!(f, "{FLAG_OFF_REASON}"),
            Denial::NoOwner => write!(f, "the target names no owner; a subscription run needs one"),
            Denial::Owner(err) => write!(f, "owner resolution failed: {err}"),
            Denial::UnregisteredRunner(name) => write!(f, "the runner {name:?} is not in the registry; a subscription job never dispatches through an unregistered runner"),
            Denial::NotASubscriptionRunner(name) => write!(f, "the runner {name:?} does not dispatch through subscriptions"),
            Denial::InactiveMember => write!(f, "the owner's member is not active; the run cannot dispatch"),
            Denial::NotHuman => write!(f, "the owner is not a human account; the run cannot dispatch"),
            Denial::Disconnected => write!(f, "the owner's account is disconnected; the run cannot dispatch"),
            Denial::ExpiredCredential => write!(f, "the owner's credential expired; the run cannot dispatch"),
            Denial::ReassignedCredential => write!(f, "the owner's credential was reassigned to another member; the run cannot dispatch"),
            Denial::RevokedCredential => write!(f, "the owner's credential was revoked; the run cannot dispatch"),
            Denial::EmptyCatalog => write!(f, "the owner's catalog carries no subscription-funded model"),
        }
    }
}

/// Check the owner and credential state a subscription run admits
/// through (issue #162): the directory account first (issue #126's
/// validation), then the member/connection gates, then the credential
/// state. The first failing gate is the named denial — identical
/// signature on every layer.
pub fn admit_run(
    owner_state: Option<&OwnerState>,
    credential: CredentialState,
) -> Result<(), Denial> {
    let Some(state) = owner_state else {
        return Err(Denial::NoOwner);
    };
    let Some(account) = &state.account else {
        return Err(Denial::Owner(OwnerError::UnknownEmail(state.email.clone())));
    };
    if account.account_type != AccountType::Human {
        return Err(Denial::NotHuman);
    }
    if account.member_status != MemberStatus::Active {
        return Err(Denial::InactiveMember);
    }
    if account.connection != Connection::Connected {
        return Err(Denial::Disconnected);
    }
    match credential {
        CredentialState::Active => Ok(()),
        CredentialState::Expired => Err(Denial::ExpiredCredential),
        CredentialState::Reassigned => Err(Denial::ReassignedCredential),
        CredentialState::Revoked => Err(Denial::RevokedCredential),
    }
}

// ------------------------------------------------------------- enqueue pin

/// The pinned run config (issue #162): what the enqueue resolved,
/// stamped on the job and immutable for the rest of the queue's life.
/// A queued run never re-resolves — the pinned value wins over any
/// mid-queue change (the factory chain, the owner's catalog or the
/// credential state all changed after the job queued).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedRunConfig {
    /// The owner's email the run resolved for.
    pub owner_email: String,
    /// The resolved catalog's model list, in plan order (the run
    /// walks exactly these).
    pub models: Vec<String>,
    /// The credential state the run admitted through (`active`).
    pub credential_state: String,
}

/// The dispatch decision for one queued job (issue #162): the pinned
/// config wins; the registry decides whether the runner may dispatch;
/// the flag gates the whole path. Pure data in, decision out — the
/// runner side acts on the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Dispatch: the job's pinned models, the registry runner named.
    Dispatch { runner: String, models: Vec<String> },
    /// Refuse: the named reason, identical signature everywhere.
    Refuse(Denial),
}

/// Decide one queued job's dispatch (issue #162), from an injectable
/// flag source (the test seam; production callers use
/// [`dispatch_decision_env`]). The flag gates first (flag off →
/// [`Denial::FlagOff`], every layer), then the pinned config — the
/// resolved catalog and the admitted credential state — walk as
/// pinned, never re-resolved; the registry decides whether the named
/// runner may dispatch (missing entry, or a non-subscription entry on
/// a subscription job, is a named refusal).
pub fn dispatch_decision_from(
    env: impl Fn(&str) -> Option<String>,
    pinned: Option<&PinnedRunConfig>,
    registry: &RunnerRegistry,
    runner_name: &str,
) -> Decision {
    if !flag_enabled_from(env) {
        return Decision::Refuse(Denial::FlagOff);
    }
    let Some(pinned) = pinned else {
        return Decision::Refuse(Denial::NoOwner);
    };
    if pinned.models.is_empty() {
        return Decision::Refuse(Denial::EmptyCatalog);
    }
    let Some(entry) = registry.get(runner_name) else {
        return Decision::Refuse(Denial::UnregisteredRunner(runner_name.to_string()));
    };
    if !entry.subscription {
        return Decision::Refuse(Denial::NotASubscriptionRunner(runner_name.to_string()));
    }
    Decision::Dispatch {
        runner: entry.name.clone(),
        models: pinned.models.clone(),
    }
}

/// Decide one queued job's dispatch (issue #162), from the process
/// environment (the production entry).
pub fn dispatch_decision_env(
    pinned: Option<&PinnedRunConfig>,
    registry: &RunnerRegistry,
    runner_name: &str,
) -> Decision {
    dispatch_decision_from(|key| std::env::var(key).ok(), pinned, registry, runner_name)
}

// ------------------------------------------------------------- provenance

/// The run's provenance (issue #162): the resolved model the run
/// records. The recorded model equals the resolved model, always —
/// the stamp never rewrites, only records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// The model text the run resolved to (the catalog's head).
    pub model: String,
    /// The funding route the run dispatched through (`subscription`).
    pub route: String,
    /// The owner's email the model resolved for.
    pub owner_email: String,
}

/// Stamp the run's provenance (issue #162): the resolved model of the
/// owner's catalog, the subscription route, the owner's email. The
/// recorded model is the resolved model by construction — no
/// rewriting, no substitution.
pub fn provenance(catalog: &OwnerCatalog) -> Provenance {
    Provenance {
        model: catalog
            .entries
            .first()
            .map(|entry| entry.model.clone())
            .unwrap_or_default(),
        route: Route::Subscription.as_str().to_string(),
        owner_email: catalog.owner_email.clone(),
    }
}

#[cfg(test)]
mod tests;
