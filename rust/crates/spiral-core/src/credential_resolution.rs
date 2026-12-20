//! spiral_core::credential_resolution — the credential resolution
//! contract (issue #357): a run's credential resolves through one
//! ordered source list, and the resolved source kind is recorded on the
//! run's trace so a credential is always visible even when the run
//! never names it.
//!
//! The gap it closes: the runner's lease path already picks the first
//! candidate that answers, but the choice was never recorded — a run
//! that resolved through the ambient environment default looked exactly
//! like a run that resolved through a saved secret, and the gating path
//! that checks "is a credential available" consulted the store
//! directly, so a saved secret the lease path would never have used was
//! invisible to the run's own record.
//!
//! The resolution walks the candidates in a fixed priority order and
//! the first match wins — a later source never overrides an earlier
//! match:
//!
//!   1. `run_override` — the run's own named credential binding;
//!   2. `saved_secret` — a credential the daemon's store holds for the
//!      run (the lease path's pinned credential);
//!   3. `connected_account` — a credential the connected-account
//!      integration vouches for;
//!   4. `environment_default` — the ambient default the machine holds.
//!
//! The resolved source kind and its non-sensitive identifier ride the
//! run's `credential_resolved` span (`credential_source`,
//! `credential_source_kind`), so the dashboard and the JSON API can show
//! where a run's credential came from — including the implicit default,
//! which is the case a run most needs to see spelled out.
//!
//! The module is pure policy: `resolve` walks the candidates it is given
//! and never touches the store, the environment, or the clock. The
//! caller passes the resolution instant (the runner's `now`, like
//! `git_identity`'s), and the store/environment reads are the caller's —
//! the same discipline `credential_session` and `git_identity` follow.

use serde::{Deserialize, Serialize};

/// One candidate of the resolution, in the contract's priority order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialCandidate {
    /// The run's own named binding: a credential the run's definition
    /// pins, spelled by the factory's `credential_binding` field.
    RunOverride { identifier: String },
    /// A credential the daemon's store holds for this run — the lease
    /// path's pinned credential.
    SavedSecret { identifier: String },
    /// A credential the connected-account integration vouches for.
    ConnectedAccount { identifier: String },
    /// The ambient default the machine holds.
    EnvironmentDefault { identifier: String },
}

/// The resolved source kind of a run's credential (issue #357). The
/// wire spelling is the snake_case variant name; `as_str` is the
/// stable form the span and the API carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSourceKind {
    /// The run's own named binding won.
    RunOverride,
    /// A saved secret in the daemon's store won.
    SavedSecret,
    /// The connected-account integration won.
    ConnectedAccount,
    /// The ambient default won — the pre-#357 invisible case.
    EnvironmentDefault,
}

impl CredentialSourceKind {
    /// The stable wire form of the kind.
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialSourceKind::RunOverride => "run_override",
            CredentialSourceKind::SavedSecret => "saved_secret",
            CredentialSourceKind::ConnectedAccount => "connected_account",
            CredentialSourceKind::EnvironmentDefault => "environment_default",
        }
    }

    /// Parse the wire form back.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "run_override" => Some(CredentialSourceKind::RunOverride),
            "saved_secret" => Some(CredentialSourceKind::SavedSecret),
            "connected_account" => Some(CredentialSourceKind::ConnectedAccount),
            "environment_default" => Some(CredentialSourceKind::EnvironmentDefault),
            _ => None,
        }
    }
}

/// The resolved credential of a run: the source kind that won, the
/// non-sensitive identifier it won with (never the secret value), and
/// the instant the resolution happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialResolution {
    /// Which source kind won.
    pub source_kind: CredentialSourceKind,
    /// The non-sensitive identifier of the winning source — the
    /// candidate's name, never its value.
    pub identifier: String,
    /// The RFC 3339 UTC instant of the resolution. The caller passes
    /// the instant (the runner's `now`): the module never reads the
    /// clock.
    pub resolved_at: String,
}

impl CredentialResolution {
    /// The resolution's one-line trace form: the source kind and the
    /// identifier, the two fields the span and the API carry. The
    /// secret value is never part of it, by construction.
    pub fn describe(&self) -> String {
        format!("{}:{}", self.source_kind.as_str(), self.identifier)
    }
}

/// Resolve a run's credential through the candidates in the contract's
/// priority order: the first candidate that matches wins, and no later
/// source overrides an earlier match. The candidates arrive in the
/// caller's order — the caller builds them from the run's definition,
/// the store, and the environment, and the contract decides which
/// candidate's source kind the run records.
///
/// Returns `None` when no candidate matches — the run has no credential
/// at all, which is itself a recordable state (the gating path refuses
/// it before a run starts).
pub fn resolve(
    candidates: &[CredentialCandidate],
    resolved_at: &str,
) -> Option<CredentialResolution> {
    let winner = candidates.first()?;
    Some(CredentialResolution {
        source_kind: kind_of(winner),
        identifier: identifier_of(winner).to_string(),
        resolved_at: resolved_at.to_string(),
    })
}

/// The source kind a candidate resolves to.
fn kind_of(candidate: &CredentialCandidate) -> CredentialSourceKind {
    match candidate {
        CredentialCandidate::RunOverride { .. } => CredentialSourceKind::RunOverride,
        CredentialCandidate::SavedSecret { .. } => CredentialSourceKind::SavedSecret,
        CredentialCandidate::ConnectedAccount { .. } => CredentialSourceKind::ConnectedAccount,
        CredentialCandidate::EnvironmentDefault { .. } => CredentialSourceKind::EnvironmentDefault,
    }
}

/// The non-sensitive identifier a candidate carries.
fn identifier_of(candidate: &CredentialCandidate) -> &str {
    match candidate {
        CredentialCandidate::RunOverride { identifier }
        | CredentialCandidate::SavedSecret { identifier }
        | CredentialCandidate::ConnectedAccount { identifier }
        | CredentialCandidate::EnvironmentDefault { identifier } => identifier,
    }
}

#[cfg(test)]
mod tests;
