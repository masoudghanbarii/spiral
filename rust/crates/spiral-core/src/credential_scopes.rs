//! spiral_core::credential_scopes — scoped credential isolation for
//! agent runs (issue #288).
//!
//! The factory definition maps a run type to the named credential set
//! its agent may hold; this module is the whole door, pure: the closed
//! credential vocabulary, the `[credential_scopes]` table's config
//! shape and its validation, the in-memory credential broker whose
//! scope windows fail closed, the environment sanitizer that strips
//! the parent's secrets before injecting the scoped set, the git
//! credential protocol helper that answers over stdin/stdout without
//! touching `.git/config` or argv, the redirect guard that never
//! forwards credentials across a host boundary, and the audit record
//! every grant or denial renders as a trace span.
//!
//! The enforcement half's I/O — the spawn that applies the sanitized
//! environment, the process that pipes the helper protocol, the HTTP
//! client that applies the redirect guard — lives at the runtime edge
//! (ADR-0001 D1: the definition declares, the runtime enforces). Like
//! every module here there is no clock: every window and audit record
//! takes its RFC 3339 UTC instant as a parameter, compared with the
//! same chronological key the trace spans sort on.
//!
//! Three failure modes the issue names are first-class by
//! construction:
//!
//! - **no global fallback** — a run's scope is exactly the credentials
//!   its declared set carries; an empty or absent set grants nothing,
//!   and the broker never substitutes another value;
//! - **no secret in a message** — [`DoorError`] and the audit records
//!   carry names and reasons only; the secret values ride the
//!   dispensing calls, in memory, and nowhere else;
//! - **fail closed** — every use a window does not cover (never opened,
//!   revoked, or past its end) is an explicit typed denial, never an
//!   empty or default value.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::span::{span_id, validate_ts, Span, Stage};

// ------------------------------------------------------- vocabulary

/// The credential identifiers a set may name (issue #288 step 1): a
/// closed vocabulary — a config naming anything else is refused at
/// parse time (serde knows the variants), and every runtime decision
/// keys on the same three words. Growing the vocabulary is a code
/// change, never a config edit, so a typo can never mint a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialId {
    /// Read the repository (fetch, clone, the read API routes).
    RepoRead,
    /// Push to the repository (the write half of the git remote).
    RepoPush,
    /// Write to the provider APIs (issue comments, releases).
    ApiWrite,
}

impl CredentialId {
    /// The vocabulary, in its canonical order.
    pub const ALL: [CredentialId; 3] = [
        CredentialId::RepoRead,
        CredentialId::RepoPush,
        CredentialId::ApiWrite,
    ];

    /// The wire name: what `factory.toml` writes and what the audit
    /// records and door attributes carry.
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialId::RepoRead => "repo_read",
            CredentialId::RepoPush => "repo_push",
            CredentialId::ApiWrite => "api_write",
        }
    }

    /// Parse a wire name; `None` for anything outside the vocabulary.
    pub fn parse(name: &str) -> Option<CredentialId> {
        match name {
            "repo_read" => Some(CredentialId::RepoRead),
            "repo_push" => Some(CredentialId::RepoPush),
            "api_write" => Some(CredentialId::ApiWrite),
            _ => None,
        }
    }

    /// The environment variable name the granted value is injected
    /// under. Namespaced `SPIRAL_CRED_*`, which no marker of
    /// [`CREDENTIAL_MARKERS`] matches — a granted variable survives the
    /// sanitizer (which strips the parent's legacy secrets first, then
    /// injects this set), and a child can only ever see the doors its
    /// run declared.
    pub fn env_var(self) -> &'static str {
        match self {
            CredentialId::RepoRead => "SPIRAL_CRED_REPO_READ",
            CredentialId::RepoPush => "SPIRAL_CRED_REPO_PUSH",
            CredentialId::ApiWrite => "SPIRAL_CRED_API_WRITE",
        }
    }
}

/// The environment name fragments that mark a credential-bearing
/// variable (issue #288 step 3): a variable whose name carries any of
/// these (case-insensitive) is stripped from the child environment
/// before any grant is injected.
pub const CREDENTIAL_MARKERS: [&str; 5] = ["TOKEN", "SECRET", "KEY", "PASSWORD", "CREDENTIAL"];

/// Whether the variable name is credential-bearing: an uppercase
/// containment test over [`CREDENTIAL_MARKERS`] (`gh_token` strips, as
/// does `SSH_AUTH_KEY` or `MY_CREDENTIALS_DIR`).
pub fn is_credential_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    CREDENTIAL_MARKERS.iter().any(|m| upper.contains(m))
}

// ---------------------------------------------------- config tables

/// One named credential set: the identifiers it holds and the hosts it
/// authorizes (issue #288 steps 1 and 5 — the host allowlist the
/// redirect guard refuses cross-host credential forwarding at).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialSet {
    /// The credential identifiers the set names (closed vocabulary).
    #[serde(default)]
    pub credentials: Vec<CredentialId>,
    /// The hosts the set's credentials may travel to, exact and
    /// lowercase (`github.com`). Empty is a configuration error in
    /// [`validate`]: a set that can go nowhere grants nothing useful.
    #[serde(default)]
    pub hosts: Vec<String>,
}

/// The `[credential_scopes]` table of `factory.toml` (issue #288 step
/// 1): the run type → set mapping plus the set definitions. The table
/// is optional — a factory that declares none has no credential door,
/// and the sanitizer still strips every credential-bearing variable
/// from every child it would have run.
///
/// Exactly one set per run type keeps a run's scope a single closed
/// list; a run type that needs two groups declares one set that
/// carries both. The same vocabulary the [permissions] table (issue
/// #157) scopes elevated capabilities with rides this door's
/// dispensing side.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialScopes {
    /// The run type → set name (`build`, `verify`, `release`,
    /// `analyze`, … — the key is the run's declared capability mode,
    /// not a fixed enum). A run type absent here holds no credentials:
    /// the broker refuses the grant. A value naming an absent set is a
    /// configuration error [`crate::factory::validate`] refuses — the
    /// parser rejects a factory that references a credential set not
    /// defined in the section (issue #288 step 9).
    #[serde(default)]
    pub runs: BTreeMap<String, String>,
    /// The named set definitions. A set that holds no credentials, or
    /// whose hosts list is absent, is refused by [`validate`].
    #[serde(default)]
    pub sets: BTreeMap<String, CredentialSet>,
}

impl CredentialScopes {
    /// Whether the table names anything at all: `false` when both maps
    /// are empty — an absent table, which serialises nothing on export
    /// and leaves an existing factory untouched.
    pub fn is_absent(&self) -> bool {
        self.runs.is_empty() && self.sets.is_empty()
    }

    /// The set name `run_type` declares; `None` when the run type is
    /// not mapped — a run of that type scopes to nothing.
    pub fn declared_set(&self, run_type: &str) -> Option<&str> {
        self.runs.get(run_type).map(String::as_str)
    }

    /// The table's configuration errors (wired from
    /// [`crate::factory::validate`]): the closed-vocabulary, non-empty
    /// and defined-set rules — and the host hygiene. Pure.
    pub fn validation_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, set) in &self.sets {
            if name.trim().is_empty() {
                errors
                    .push("factory.toml: credential_scopes.sets carries an empty set name".into());
            }
            if set.credentials.is_empty() {
                errors.push(format!(
                    "factory.toml: credential_scopes.sets.{name} holds no credential \
                     identifiers — a set that grants nothing is a configuration error"
                ));
            }
            if set.hosts.is_empty() {
                errors.push(format!(
                    "factory.toml: credential_scopes.sets.{name}.hosts is empty — a set \
                     whose credentials may travel to no host grants nothing; name the hosts"
                ));
            }
            let mut seen_hosts: Vec<&String> = Vec::new();
            for host in &set.hosts {
                if host.trim().is_empty() {
                    errors.push(format!(
                        "factory.toml: credential_scopes.sets.{name}.hosts holds an empty host"
                    ));
                }
                if seen_hosts.contains(&host) {
                    errors.push(format!(
                        "factory.toml: credential_scopes.sets.{name}.hosts repeats the \
                         host {host:?}"
                    ));
                }
                seen_hosts.push(host);
            }
        }
        for (run_type, set_name) in &self.runs {
            if run_type.trim().is_empty() {
                errors
                    .push("factory.toml: credential_scopes.runs carries an empty run type".into());
            }
            if !self.sets.contains_key(set_name) {
                errors.push(format!(
                    "factory.toml: credential_scopes.runs.{run_type} names the set \
                     {set_name:?}, which no credential_scopes.sets entry defines"
                ));
            }
        }
        errors
    }
}

// ----------------------------------------------------------- grants

/// The chronological key a window comparison rides — the spans' own
/// `ts_key` shape, seven integers.
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// `now` as the chronological sort key; `None` when an instant does
/// not parse, which every use below treats as *outside the window* —
/// fail closed, never fail open.
fn key(ts: &str) -> Option<TsKey> {
    crate::span::ts_key(ts)
}

/// The fail-closed scope window (issue #288 step 7): a grant lives
/// only between two explicit instants. Outside the window the
/// credential does not exist — a use is an explicit denial, never an
/// empty or default value. Both ends are caller-supplied RFC 3339 UTC
/// stamps (the broker validates them at the grant); the module keeps
/// no clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeWindow {
    /// The window opens here (inclusive).
    pub start: String,
    /// The window closes here (exclusive) — the instant a revoke or a
    /// transition pins, so a narrowing takes effect immediately.
    pub end: String,
}

impl ScopeWindow {
    /// Whether `now` falls inside the window. Chronological on
    /// [`crate::span::ts_key`]; any unparseable instant reads as
    /// outside (fail closed).
    pub fn contains(&self, now: &str) -> bool {
        match (key(self.start.as_str()), key(self.end.as_str()), key(now)) {
            (Some(start), Some(end), Some(now)) => now >= start && now < end,
            _ => false,
        }
    }

    /// The verdict a use outside the window falls on: `None` when the
    /// instant is covered. Unparseable inputs are outside — the closed
    /// side of the door.
    pub fn exclusion(&self, now: &str) -> Option<WindowVerdict> {
        if self.contains(now) {
            return None;
        }
        Some(match (key(self.start.as_str()), key(now)) {
            (Some(start), Some(now)) if now < start => WindowVerdict::NotOpen,
            _ => WindowVerdict::Closed,
        })
    }
}

/// The reason a use outside its window was denied (issue #288 step 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowVerdict {
    /// The instant precedes the window's start: the grant is not open yet.
    NotOpen,
    /// The instant is at or past the window's end: the grant is dead.
    Closed,
}

impl WindowVerdict {
    /// The stable label the audit record's reason carries.
    pub fn label(self) -> &'static str {
        match self {
            WindowVerdict::NotOpen => "window_not_open",
            WindowVerdict::Closed => "window_closed",
        }
    }
}

/// One dispensed grant (issue #288 step 2): the values, in memory, for
/// exactly one run's declared scope. The debug form never prints a
/// value — a log line can carry a grant, never a secret.
#[derive(Clone, PartialEq, Eq)]
pub struct Grant {
    /// The run the grant belongs to.
    pub run: u64,
    /// The run type the grant's window declares (its declared scope).
    pub run_type: String,
    /// The credential set name the grant rode.
    pub set: String,
    /// The window the grant lives inside.
    pub window: ScopeWindow,
    /// The credential values, keyed by the closed vocabulary.
    pub credentials: BTreeMap<CredentialId, String>,
}

impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.credentials.keys().map(|id| id.as_str()).collect();
        write!(
            f,
            "Grant {{ run: {}, run_type: {:?}, set: {:?}, window: {:?}, \
             credentials: {} (values sealed) }}",
            self.run,
            self.run_type,
            self.set,
            self.window,
            names.join(", ")
        )
    }
}

impl Grant {
    /// The (env name, value) pairs the sanitizer injects for this
    /// grant, in the vocabulary's canonical order. The names are the
    /// namespaced [`CredentialId::env_var`] spellings.
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        CredentialId::ALL
            .iter()
            .filter(|id| self.credentials.contains_key(id))
            .map(|id| (id.env_var().to_string(), self.credentials[id].clone()))
            .collect()
    }
}

// ----------------------------------------------------------- errors

/// Why the door refused (issue #288 steps 2, 4 and 7). Every variant
/// is a typed, explicit denial — never an empty credential or a
/// default value — and none carries secret material: a host name, a
/// set name, a credential identifier or a reason word, and nothing
/// else that was ever a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoorError {
    /// The grant or `hold` named a set the factory never defined.
    UnknownSet(String),
    /// The begin or transition named a run type the factory never mapped.
    UnknownRunType(String),
    /// The run holds no scope window at all — a grant, use or revoke
    /// for a run that never began (or whose window ended earlier; see
    /// [`DoorError::ScopeEnded`] for the ended case).
    NotGranted(u64),
    /// The requested set is not the run's declared scope.
    NotDeclared { run: u64, set: String },
    /// The run's window has ended (revoked, transitioned over or
    /// expired) and the use arrived anyway — the late-child denial.
    ScopeEnded { run: u64, why: &'static str },
    /// The use arrived before the window opened.
    NotOpen(u64),
    /// The credential is not in the run's current scope.
    NotInScope { run: u64, credential: String },
    /// The transition would broaden the run's scope — redeclare the
    /// run instead.
    Broadened { run: u64, credential: String },
    /// The credential's use was aimed at a host its set does not allow.
    HostNotAllowed { host: String, credential: String },
    /// The vault holds no value for a credential the set names — the
    /// hold refused, so the grant refuses rather than dispense a hole.
    MissingValue { set: String, credential: String },
    /// A malformed helper request: the protocol's lines carried no
    /// door attribute (or no host), so there is nothing to check the
    /// scope against. Nothing was dispensed.
    Request(&'static str),
    /// A window stamp is not a usable RFC 3339 UTC instant, or the end
    /// does not follow the start.
    WindowShape(String),
}

impl fmt::Display for DoorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DoorError::UnknownSet(set) => {
                write!(f, "no credential set {set:?} is defined in the door policy")
            }
            DoorError::UnknownRunType(kind) => {
                write!(f, "no credential set is declared for run type {kind:?}")
            }
            DoorError::NotGranted(run) => write!(f, "run {run} holds no credential scope window"),
            DoorError::NotDeclared { run, set } => write!(
                f,
                "credential set {set:?} is not within run {run}'s declared scope"
            ),
            DoorError::ScopeEnded { run, why } => write!(
                f,
                "run {run}'s credential scope window has ended ({why}); the credential \
                 does not exist any more"
            ),
            DoorError::NotOpen(run) => {
                write!(f, "run {run}'s credential scope window has not opened yet")
            }
            DoorError::NotInScope { run, credential } => write!(
                f,
                "credential {credential:?} is not within run {run}'s scope"
            ),
            DoorError::Broadened { run, credential } => write!(
                f,
                "run {run}'s transition to read-only or narrower scope may not regain \
                 credential {credential:?} — redeclare the run instead"
            ),
            DoorError::HostNotAllowed { host, credential } => write!(
                f,
                "credential {credential:?} may not travel to host {host:?}"
            ),
            DoorError::MissingValue { set, credential } => write!(
                f,
                "credential set {set:?} names {credential:?} but the vault holds no \
                 value for it"
            ),
            DoorError::Request(reason) => write!(f, "the credential request is unusable: {reason}"),
            DoorError::WindowShape(text) => write!(
                f,
                "the scope window stamp {text:?} is not a usable RFC 3339 UTC instant, \
                 or the end does not follow the start"
            ),
        }
    }
}

impl std::error::Error for DoorError {}

// ----------------------------------------------------------- broker

/// The vault keys a broker's held secrets: (`set`, identifier) →
/// value. Values live in memory only — the broker writes nothing to
/// disk and nothing to a child process beyond the dispensing calls.
type Vault = BTreeMap<String, BTreeMap<CredentialId, String>>;

/// One run's live scope: the declared run type, its set, the window and
/// the credentials dispensed for it — the broker's state per run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunScope {
    run_type: String,
    set: String,
    window: ScopeWindow,
    credentials: BTreeMap<CredentialId, String>,
    /// Why the window ended (the reason the next late use carries);
    /// `Some` only after a revoke, an end or a transition.
    closed_why: Option<&'static str>,
}

/// The credential broker (issue #288 step 2): holds the actual secret
/// values in memory, keyed by credential set name, and dispenses them
/// only to runs whose declared scope includes that set. Every grant,
/// revoke and denial is recorded ([`CredentialBroker::audit`]) so the
/// caller can render the records as trace spans (issue #288 step 8).
///
/// The fail-closed rules are structural:
///
/// - a `grant`/`use` for a run whose window ended returns the explicit
///   [`DoorError::ScopeEnded`] — a late child can never see an empty
///   or default credential;
/// - a `grant` for a set the run's declared scope does not include is
///   refused — there is no global token to fall back to;
/// - a `transition` may only narrow (issue #288 step 6) — the old
///   scope's credentials are dropped in the same call, so a push
///   credential vanishes the instant the run moves to verifying.
pub struct CredentialBroker {
    scopes: CredentialScopes,
    vault: Vault,
    windows: BTreeMap<u64, RunScope>,
    audit: Vec<CredentialAudit>,
}

impl CredentialBroker {
    /// A broker for `scopes`: the vault starts empty, no run is scoped.
    pub fn new(scopes: CredentialScopes) -> CredentialBroker {
        CredentialBroker {
            scopes,
            vault: BTreeMap::new(),
            windows: BTreeMap::new(),
            audit: Vec::new(),
        }
    }

    /// The door policy the broker dispenses against.
    pub fn scopes(&self) -> &CredentialScopes {
        &self.scopes
    }

    /// Store one secret value in memory (issue #288 step 2): `set` must
    /// be a defined set (the vault is keyed by credential set name), and
    /// a later hold for the same slot replaces the value (a rotation).
    /// Nothing is written anywhere.
    pub fn hold(
        &mut self,
        set: &str,
        credential: CredentialId,
        value: &str,
    ) -> Result<(), DoorError> {
        if !self.scopes.sets.contains_key(set) {
            return Err(DoorError::UnknownSet(set.to_string()));
        }
        if value.is_empty() {
            return Err(DoorError::MissingValue {
                set: set.to_string(),
                credential: credential.as_str().to_string(),
            });
        }
        self.vault
            .entry(set.to_string())
            .or_default()
            .insert(credential, value.to_string());
        Ok(())
    }

    /// Open run `run`'s first scope window (issue #288 step 2): the run
    /// type's declared set is dispensed for `[start, until)`. When the
    /// run already holds a live window the same narrowing rule a
    /// transition applies — re-declaring may never broaden.
    pub fn begin(
        &mut self,
        run: u64,
        run_type: &str,
        start: &str,
        until: &str,
    ) -> Result<Grant, DoorError> {
        if self.windows.contains_key(&run) {
            return self.transition(run, run_type, start, until);
        }
        self.open_window(run, run_type, start, until)
    }

    /// Dispense the run's granted credentials (issue #288 step 2): a
    /// grant whose window is over is the explicit
    /// [`DoorError::ScopeEnded`], never an empty credential; a set the
    /// run's declared scope does not include is refused, never a global
    /// fallback.
    pub fn grant(&mut self, run: u64, set: &str, now: &str) -> Result<Grant, DoorError> {
        let scope = self.open_run(run, now)?;
        if scope.set != set {
            let err = DoorError::NotDeclared {
                run,
                set: set.to_string(),
            };
            self.deny(run, set, "set_not_declared", now);
            return Err(err);
        }
        let grant = Grant {
            run,
            run_type: scope.run_type.clone(),
            set: scope.set.clone(),
            window: scope.window.clone(),
            credentials: scope.credentials.clone(),
        };
        self.audit.push(CredentialAudit {
            run,
            set: set.to_string(),
            action: CredentialAction::Grant,
            reason: String::new(),
            at: real_stamp(now),
        });
        Ok(grant)
    }

    /// Re-declare the run's scope as its next phase (issue #288 step 6):
    /// the old window ends at `now` (its credentials are unavailable
    /// immediately — the same call), the new phase's declared scope is
    /// evaluated, and a scope that would broaden anything is refused —
    /// explicit re-declaration of a broader run type, never a widening
    /// grant through the transition.
    pub fn transition(
        &mut self,
        run: u64,
        next_run_type: &str,
        now: &str,
        until: &str,
    ) -> Result<Grant, DoorError> {
        let current = self.open_run(run, now)?;
        let next_set = match self.scopes.declared_set(next_run_type).map(str::to_string) {
            Some(set) => set,
            None => {
                let err = DoorError::UnknownRunType(next_run_type.to_string());
                self.deny(run, "<unknown>", "unknown_run_type", now);
                return Err(err);
            }
        };
        // The narrowing rule: every credential the next scope carries
        // must be one the current scope already carries — the door
        // never re-widens mid-run.
        let next_creds = match self.vault.get(&next_set) {
            Some(values) => values,
            None => {
                return Err(DoorError::MissingValue {
                    set: next_set.clone(),
                    credential: CredentialId::RepoRead.as_str().to_string(),
                })
            }
        };
        for credential in next_creds.keys() {
            if !current.credentials.contains_key(credential) {
                let err = DoorError::Broadened {
                    run,
                    credential: credential.as_str().to_string(),
                };
                self.deny(run, next_set.as_str(), "scope_would_broaden", now);
                return Err(err);
            }
        }
        let old_set = current.set.clone();
        self.windows.insert(
            run,
            RunScope {
                run_type: next_run_type.to_string(),
                set: next_set.clone(),
                window: ScopeWindow {
                    start: now.to_string(),
                    end: until.to_string(),
                },
                credentials: next_creds.clone(),
                closed_why: None,
            },
        );
        self.audit.push(CredentialAudit {
            run,
            set: old_set,
            action: CredentialAction::Revoke,
            reason: format!("transitioned_to:{next_run_type}"),
            at: real_stamp(now),
        });
        self.audit.push(CredentialAudit {
            run,
            set: next_set.clone(),
            action: CredentialAction::Grant,
            reason: String::new(),
            at: real_stamp(now),
        });
        Ok(Grant {
            run,
            run_type: next_run_type.to_string(),
            set: next_set,
            window: ScopeWindow {
                start: now.to_string(),
                end: until.to_string(),
            },
            credentials: next_creds.clone(),
        })
    }

    /// Invalidate every grant for the run (issue #288 step 2): the
    /// window ends at `now`, the values are dropped, and any later
    /// grant or use for the run is the explicit
    /// [`DoorError::ScopeEnded`]. Idempotent on an absent run (nothing
    /// to revoke), refused explicitly on an already-ended window.
    pub fn revoke(&mut self, run: u64, now: &str) -> Result<(), DoorError> {
        self.close(run, now, "revoked")
    }

    /// End the run's scope window at `now` without the revoke's
    /// semantics (a run finishing its phase cleanly): the next use is
    /// the explicit [`DoorError::ScopeEnded`], reason `ended`.
    pub fn end_window(&mut self, run: u64, now: &str) -> Result<(), DoorError> {
        self.close(run, now, "ended")
    }

    /// Look up one credential's value for a current use (issue #288
    /// step 7): the fail-closed read edge — outside the window the
    /// answer is an explicit denial, never a value or a default.
    pub fn lookup(
        &mut self,
        run: u64,
        credential: CredentialId,
        now: &str,
    ) -> Result<String, DoorError> {
        let scope = self.open_run(run, now)?;
        let Some(value) = scope.credentials.get(&credential) else {
            let err = DoorError::NotInScope {
                run,
                credential: credential.as_str().to_string(),
            };
            self.deny(run, scope.set.as_str(), "credential_not_in_scope", now);
            return Err(err);
        };
        Ok(value.clone())
    }

    /// The git credential protocol helper's fill (issue #288 step 4):
    /// answer `username`/`password` lines from the run's scope for the
    /// credential the request's `door` attribute names — never through
    /// `.git/config`, argv or anything on disk. Refusals: the scope
    /// window is closed ([`DoorError::ScopeEnded`]), the request names
    /// a credential outside the scope (#4's push-credential refusal), or
    /// the request's host is outside the set's allowlist.
    pub fn git_credential_fill(
        &mut self,
        run: u64,
        request: &GitCredentialRequest,
        now: &str,
    ) -> Result<GitCredentialAnswer, DoorError> {
        let scope = self.open_run(run, now)?;
        let raw_door = match &request.door {
            Some(door) if !door.trim().is_empty() => door.trim().to_string(),
            _ => {
                self.deny(run, scope.set.as_str(), "no_door_attribute", now);
                return Err(DoorError::Request("the request carries no door attribute"));
            }
        };
        let Some(credential) = CredentialId::parse(&raw_door) else {
            let err = DoorError::NotInScope {
                run,
                credential: raw_door.clone(),
            };
            self.deny(run, scope.set.as_str(), "credential_not_in_scope", now);
            return Err(err);
        };
        let Some(value) = scope.credentials.get(&credential) else {
            let err = DoorError::NotInScope {
                run,
                credential: credential.as_str().to_string(),
            };
            self.deny(run, scope.set.as_str(), "credential_not_in_scope", now);
            return Err(err);
        };
        let Some(host) = request.host.as_ref().map(|h| h.trim().to_ascii_lowercase()) else {
            self.deny(run, scope.set.as_str(), "malformed_git_request", now);
            return Err(DoorError::Request("the request carries no host"));
        };
        if !self.host_allowed(&scope.set, &host) {
            let err = DoorError::HostNotAllowed {
                host,
                credential: credential.as_str().to_string(),
            };
            self.deny(run, scope.set.as_str(), "host_not_allowed", now);
            return Err(err);
        }
        Ok(GitCredentialAnswer {
            username: GIT_CREDENTIAL_USERNAME.to_string(),
            password: value.clone(),
        })
    }

    /// The redirect guard's decision (issue #288 step 5): may the
    /// credential ride to `to_host`? `false` — with a denial recorded —
    /// when the host is outside the credential's set allowlist: the
    /// caller drops the authorization headers and follows the redirect
    /// anonymous. The window still governs: a use after its close is
    /// the explicit [`DoorError::ScopeEnded`].
    pub fn redirect_allowed(
        &mut self,
        run: u64,
        credential: CredentialId,
        to_host: &str,
        now: &str,
    ) -> Result<bool, DoorError> {
        let scope = self.open_run(run, now)?;
        if !scope.credentials.contains_key(&credential) {
            let err = DoorError::NotInScope {
                run,
                credential: credential.as_str().to_string(),
            };
            self.deny(run, scope.set.as_str(), "credential_not_in_scope", now);
            return Err(err);
        }
        let host = to_host.trim().to_ascii_lowercase();
        if self.host_allowed(&scope.set, &host) {
            return Ok(true);
        }
        self.deny(
            run,
            scope.set.as_str(),
            &format!("redirect_to_not_allowed_host:{host}"),
            now,
        );
        Ok(false)
    }

    /// The audit trail (issue #288 step 8): one record per grant,
    /// revoke and denial, in order — the caller renders each as a trace
    /// span with [`credential_span`].
    pub fn audit(&self) -> &[CredentialAudit] {
        &self.audit
    }

    // ---- internals

    /// The live scope of a run at `now`, or the explicit denial. The
    /// scope is returned owned: the broker's audit trail grows under
    /// every decision, so nothing borrows across it.
    fn open_run(&mut self, run: u64, now: &str) -> Result<RunScope, DoorError> {
        let Some(scope) = self.windows.get(&run).cloned() else {
            self.deny(run, "<none>", "no_scope_window", now);
            return Err(DoorError::NotGranted(run));
        };
        match scope.window.exclusion(now) {
            Some(WindowVerdict::NotOpen) => {
                self.deny(run, scope.set.as_str(), WindowVerdict::NotOpen.label(), now);
                Err(DoorError::NotOpen(run))
            }
            Some(WindowVerdict::Closed) => {
                let why = scope.closed_why.unwrap_or(WindowVerdict::Closed.label());
                self.deny(run, scope.set.as_str(), why, now);
                Err(DoorError::ScopeEnded { run, why })
            }
            None => Ok(scope),
        }
    }

    /// Open (or re-open over a live window — the caller only) a run's
    /// window from `run_type`'s declared set.
    fn open_window(
        &mut self,
        run: u64,
        run_type: &str,
        start: &str,
        until: &str,
    ) -> Result<Grant, DoorError> {
        if validate_ts(start).is_err() {
            return Err(DoorError::WindowShape(start.to_string()));
        }
        if validate_ts(until).is_err() {
            return Err(DoorError::WindowShape(until.to_string()));
        }
        match (key(start), key(until)) {
            (Some(s), Some(u)) if s < u => {}
            _ => return Err(DoorError::WindowShape(until.to_string())),
        }
        let Some(set_name) = self.scopes.declared_set(run_type).map(str::to_string) else {
            let err = DoorError::UnknownRunType(run_type.to_string());
            self.deny(run, "<unknown>", "unknown_run_type", start);
            return Err(err);
        };
        let Some(values) = self.vault.get(&set_name) else {
            return Err(DoorError::MissingValue {
                set: set_name.clone(),
                credential: CredentialId::RepoRead.as_str().to_string(),
            });
        };
        let set_creds: Vec<CredentialId> = self
            .scopes
            .sets
            .get(&set_name)
            .map(|s| s.credentials.clone())
            .unwrap_or_default();
        let mut credentials = BTreeMap::new();
        for credential in &set_creds {
            let Some(value) = values.get(credential) else {
                return Err(DoorError::MissingValue {
                    set: set_name.clone(),
                    credential: credential.as_str().to_string(),
                });
            };
            credentials.insert(*credential, value.clone());
        }
        self.windows.insert(
            run,
            RunScope {
                run_type: run_type.to_string(),
                set: set_name.clone(),
                window: ScopeWindow {
                    start: start.to_string(),
                    end: until.to_string(),
                },
                credentials: credentials.clone(),
                closed_why: None,
            },
        );
        self.audit.push(CredentialAudit {
            run,
            set: set_name.clone(),
            action: CredentialAction::Grant,
            reason: String::new(),
            at: real_stamp(start),
        });
        Ok(Grant {
            run,
            run_type: run_type.to_string(),
            set: set_name,
            window: ScopeWindow {
                start: start.to_string(),
                end: until.to_string(),
            },
            credentials,
        })
    }

    /// Close a run's window at `now` (`closed_why` explains the next
    /// denial): revokes drop the values immediately.
    fn close(&mut self, run: u64, now: &str, why: &'static str) -> Result<(), DoorError> {
        let Some(mut scope) = self.windows.get(&run).cloned() else {
            self.deny(run, "<none>", "no_scope_window", now);
            return Err(DoorError::NotGranted(run));
        };
        if scope.window.exclusion(now).is_some() {
            self.deny(run, scope.set.as_str(), why, now);
            return Err(DoorError::ScopeEnded { run, why });
        }
        let set = scope.set.clone();
        scope.window.end = now.to_string();
        scope.closed_why = Some(why);
        scope.credentials.clear();
        self.windows.insert(run, scope);
        self.audit.push(CredentialAudit {
            run,
            set,
            action: CredentialAction::Revoke,
            reason: why.to_string(),
            at: real_stamp(now),
        });
        Ok(())
    }

    fn deny(&mut self, run: u64, set: &str, reason: &str, now: &str) {
        self.audit.push(CredentialAudit {
            run,
            set: set.to_string(),
            action: CredentialAction::Deny,
            reason: reason.to_string(),
            at: real_stamp(now),
        });
    }

    fn host_allowed(&self, set: &str, host: &str) -> bool {
        self.scopes
            .sets
            .get(set)
            .map(|s| {
                s.hosts
                    .iter()
                    .any(|h| h.trim().to_ascii_lowercase() == host)
            })
            .unwrap_or(false)
    }
}

/// The audit instant: the caller's RFC 3339 UTC stamp, kept verbatim.
/// Window ends are validated at the grant ([`validate_ts`]); check
/// instants ride the same caller clock, so the records that reach
/// [`credential_span`] carry the shape the trace store accepts.
fn real_stamp(stamp: &str) -> String {
    stamp.to_string()
}

// ------------------------------------------------- env sanitizer

/// The environment sanitizer (issue #288 step 3): strip every
/// credential-bearing variable from the base environment (the parent's
/// `GH_TOKEN`, `GITHUB_TOKEN`, `API_SECRET`, …), then inject exactly
/// the granted set. When a scoped grant is empty there is no
/// fallback — the child runs credential-free, never with the parent's
/// global token.
pub fn sanitize_environment(
    base: &BTreeMap<String, String>,
    grant: &Grant,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base
        .iter()
        .filter(|(name, _)| !is_credential_env_name(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    for (name, value) in grant.env_pairs() {
        env.insert(name, value);
    }
    env
}

// ------------------------------------------- git credential helper

/// The username the git credential helper answers with — git needs the
/// pair; the door's identity rides the password field (the token), so
/// the username is a constant, never the credential's value and never
/// a secret.
pub const GIT_CREDENTIAL_USERNAME: &str = "spiral";

/// A parsed git credential protocol request (issue #288 step 4): the
/// `key=value` lines the caller pipes on stdin, plus Spiral's `door`
/// attribute — the credential identifier the wrapping invocation
/// selects (`door=repo_push`), which rides stdin too, never argv.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitCredentialRequest {
    pub protocol: Option<String>,
    pub host: Option<String>,
    pub path: Option<String>,
    pub door: Option<String>,
}

impl GitCredentialRequest {
    /// Parse the protocol's stdin payload: `key=value` lines (a
    /// multi-value spelling `key[]=` reads as `key`), unknown keys are
    /// ignored (git adds attributes over time; the door never
    /// dispenses on one). A blank line ends the request.
    pub fn parse(stdin: &str) -> GitCredentialRequest {
        let mut request = GitCredentialRequest::default();
        for line in stdin.lines() {
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                break;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim_end_matches("[]").trim();
            let slot = match key {
                "protocol" => &mut request.protocol,
                "host" => &mut request.host,
                "path" => &mut request.path,
                "door" => &mut request.door,
                _ => continue,
            };
            *slot = Some(value.to_string());
        }
        request
    }
}

/// The helper's answer: the credential pair git asked for. The debug
/// form never prints the password — a log line can carry that a fill
/// happened, never its token.
#[derive(Clone, PartialEq, Eq)]
pub struct GitCredentialAnswer {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for GitCredentialAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GitCredentialAnswer {{ username: {:?}, password: <sealed> }}",
            self.username
        )
    }
}

/// Render the answer in the git credential protocol's stdout shape
/// (one `key=value` per line, then the blank line that ends the
/// message). Nothing is ever passed on a command line or written to
/// `.git/config` — the value exists here, in the pipe, and only here.
pub fn render_git_credential_answer(answer: &GitCredentialAnswer) -> String {
    format!(
        "username={}\npassword={}\n\n",
        answer.username, answer.password
    )
}

// -------------------------------------------------- redirect guard

/// The credential headers a cross-host redirect must drop (issue #288
/// step 5), case-insensitive: the authorization pair and any cookie
/// jar the request rode.
const CREDENTIAL_HEADERS: [&str; 2] = ["authorization", "cookie"];

/// Apply one redirect to a request's headers: when `allowed` the
/// headers ride unchanged; when not, the credential headers are
/// dropped so a bearer token is never forwarded across the host
/// boundary — the request continues authenticated to nothing.
pub fn headers_after_redirect(
    headers: &[(String, String)],
    allowed: bool,
) -> (Vec<(String, String)>, Vec<String>) {
    if allowed {
        return (headers.to_vec(), Vec::new());
    }
    let mut dropped = Vec::new();
    let kept = headers
        .iter()
        .filter(|(name, _)| {
            let lower = name.trim().to_ascii_lowercase();
            if CREDENTIAL_HEADERS.contains(&lower.as_str()) {
                dropped.push(name.clone());
                false
            } else {
                true
            }
        })
        .cloned()
        .collect();
    (kept, dropped)
}

// --------------------------------------------------------- audit

/// What a credential-scope audit record says happened (issue #288
/// step 8): a grant was installed, a grant was retired (a revoke or a
/// transition's old half), or a use was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialAction {
    Grant,
    Revoke,
    Deny,
}

impl CredentialAction {
    /// The span `kind` and the record's stable action label — the
    /// `credential_granted`/`credential_denied` vocabulary the issue
    /// names, in the `permission_granted` style the layer already
    /// speaks.
    pub fn label(self) -> &'static str {
        match self {
            CredentialAction::Grant => "credential_granted",
            CredentialAction::Revoke => "credential_revoked",
            CredentialAction::Deny => "credential_denied",
        }
    }
}

/// One credential-scope audit record: the run, the set, the action and
/// — for denials — the reason word (`window_closed`, `revoked`,
/// `set_not_declared`, `credential_not_in_scope`, `host_not_allowed`,
/// `scope_would_broaden`, …). No record ever carries a secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialAudit {
    /// The run the record belongs to.
    pub run: u64,
    /// The credential set name (or `<none>` for a run without a scope).
    pub set: String,
    /// What happened.
    pub action: CredentialAction,
    /// The denial reason word, empty on a grant or a clean revoke.
    pub reason: String,
    /// The record's RFC 3339 UTC instant (the caller's clock).
    pub at: String,
}

/// Render an audit record as a trace span (issue #288 step 8): kind is
/// the action label, `run` carries the run id, `attrs` the credential
/// set, the action word and — when refusal — the denial reason. The id
/// is deterministic in the record's decision (run, set, action,
/// reason), so a replayed decision logs the same span and the trace
/// store's dedup drops the copy, never a duplicate.
pub fn credential_span(audit: &CredentialAudit, factory: &str) -> Span {
    let raw = format!(
        "{}|{}|{}|{}",
        audit.run,
        audit.set,
        audit.action.label(),
        audit.reason
    );
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        "credential_set".to_string(),
        serde_json::Value::String(audit.set.clone()),
    );
    attrs.insert(
        "credential_action".to_string(),
        serde_json::Value::String(audit.action.label().to_string()),
    );
    if !audit.reason.is_empty() {
        attrs.insert(
            "denial_reason".to_string(),
            serde_json::Value::String(audit.reason.clone()),
        );
    }
    Span::new(
        span_id("credential", &raw),
        audit.at.clone(),
        None,
        Some(audit.run),
        Stage::Run,
        audit.action.label(),
        "spiral",
        factory,
        attrs,
    )
}
