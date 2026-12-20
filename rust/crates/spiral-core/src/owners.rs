//! spiral_core::owners — owner identity for factory targets (issue #126).
//!
//! Every `[[target]]` may name an `owner`: the human accountable for the
//! repository, written as an **email address** — the portable spelling
//! (`who@example.com`), never an opaque internal account id, because ids
//! do not survive any other system while an email does. The identity a
//! factory carries and serialises is the email, everywhere: configuration,
//! export, spans, dashboard, JSON API.
//!
//! Resolution validates one owner against the operator's account
//! directory, fail-closed, each failure named:
//!
//! 1. the address must be an email shape (`owner_problem`, also enforced
//!    by `factory::validate` at load time),
//! 2. an account with that email must exist,
//! 3. the account must be an active member,
//! 4. the account must be a human (bots and services never own work),
//! 5. the account's subscription must be connected.
//!
//! One unresolvable owner never blinds the others: `resolve_targets`
//! walks every target and collects every failure — no first-fail abort.
//! A target with no `owner` is untouched by all of it.
//!
//! Pure: takes data and returns data — the durable half (the
//! `owner_directory/` store) lives in `spiral_store::owner_directory`
//! (ADR-0001 D2).

use crate::factory::Factory;
use crate::span::Span;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// One directory account: what a real account system would tell the
/// factory about a person (issue #126). `id` is the system's opaque
/// numeric identifier — carried, never surfaced outside this resolution
/// (the factory speaks emails only). `email` is the resolution key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The account system's opaque numeric identifier.
    pub id: u64,
    /// The email address; unique in the directory.
    pub email: String,
    /// A human-readable name (`"Masoud Ghanbari"`); never a resolution
    /// input.
    pub display_name: String,
    /// The account type: a human, or an automation.
    pub account_type: AccountType,
    /// The membership status: an inactive member is known but gone.
    pub member_status: MemberStatus,
    /// The subscription connection: an unconnected account cannot act.
    pub connection: Connection,
}

/// The kind of an account directory entry (issue #126). Only a
/// [`AccountType::Human`] may be a target's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountType {
    Human,
    Bot,
    Service,
}

impl AccountType {
    /// The lowercase name of the kind (`human`/`bot`/`service`), as the
    /// CLI spells it.
    pub fn name(&self) -> &'static str {
        match self {
            AccountType::Human => "human",
            AccountType::Bot => "bot",
            AccountType::Service => "service",
        }
    }

    /// The kind a CLI's type word names; `None` for anything else.
    pub fn from_name(name: &str) -> Option<AccountType> {
        match name {
            "human" => Some(AccountType::Human),
            "bot" => Some(AccountType::Bot),
            "service" => Some(AccountType::Service),
            _ => None,
        }
    }
}

/// The membership status of an account directory entry (issue #126).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberStatus {
    Active,
    Inactive,
}

impl MemberStatus {
    /// The lowercase name of the status (`active`/`inactive`), as the
    /// CLI spells it.
    pub fn name(&self) -> &'static str {
        match self {
            MemberStatus::Active => "active",
            MemberStatus::Inactive => "inactive",
        }
    }

    /// The status a CLI's status word names; `None` for anything else.
    pub fn from_name(name: &str) -> Option<MemberStatus> {
        match name {
            "active" => Some(MemberStatus::Active),
            "inactive" => Some(MemberStatus::Inactive),
            _ => None,
        }
    }
}

/// The subscription connection of an account directory entry (issue #126).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Connection {
    Connected,
    Disconnected,
}

impl Account {
    /// The everyday entry: an active, connected human.
    pub fn human(id: u64, email: &str, display_name: &str) -> Account {
        Account {
            id,
            email: email.to_string(),
            display_name: display_name.to_string(),
            account_type: AccountType::Human,
            member_status: MemberStatus::Active,
            connection: Connection::Connected,
        }
    }
}

/// The identity a resolved owner carries (issue #126): the account's
/// directory id (for the account system's conversation, if one is ever
/// needed) and the email — the spelling every surface keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerIdentity {
    /// The directory's opaque numeric id of the account.
    pub account_id: u64,
    /// The account's email — the factory's only spelling of the owner.
    pub email: String,
}

/// Why one owner could not be resolved (issue #126). Every variant names
/// the failing condition; `code` is the span-attribute spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerError {
    /// The configured value is not an email address at all.
    NotEmail(String),
    /// The directory carries no account with that email.
    UnknownEmail(String),
    /// The account exists but is not an active member.
    InactiveMember(String),
    /// The account exists and is active, but is not a human.
    NotHuman(String),
    /// The account is an active human, but the subscription is
    /// disconnected.
    NotConnected(String),
}

impl OwnerError {
    /// The span attribute spelling (`attrs.owner_reason`):
    /// `not_email`, `unknown_email`, `inactive_member`, `not_human`,
    /// `not_connected`.
    pub fn code(&self) -> &'static str {
        match self {
            OwnerError::NotEmail(_) => "not_email",
            OwnerError::UnknownEmail(_) => "unknown_email",
            OwnerError::InactiveMember(_) => "inactive_member",
            OwnerError::NotHuman(_) => "not_human",
            OwnerError::NotConnected(_) => "not_connected",
        }
    }

    /// The email the failure is about (the configured value, trimmed
    /// spelling aside).
    pub fn email(&self) -> &str {
        match self {
            OwnerError::NotEmail(v)
            | OwnerError::UnknownEmail(v)
            | OwnerError::InactiveMember(v)
            | OwnerError::NotHuman(v)
            | OwnerError::NotConnected(v) => v,
        }
    }
}

impl fmt::Display for OwnerError {
    /// The descriptive, self-diagnosing spelling: what failed, what to
    /// do. No silent substitution is ever available, so every message
    /// points at a fix.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OwnerError::NotEmail(v) => write!(
                f,
                "owner {v:?} is not an email address; use an email address \
                 (the form person@example.com) — opaque account ids are not portable"
            ),
            OwnerError::UnknownEmail(v) => write!(
                f,
                "no account carries the email {v:?}; add it to the account \
                 directory (`spiral owner add {v} ...`) or correct the address"
            ),
            OwnerError::InactiveMember(v) => write!(
                f,
                "the account {v:?} is not an active member; make the \
                 membership active or name a different owner"
            ),
            OwnerError::NotHuman(v) => write!(
                f,
                "the account {v:?} is not a human (a bot or service \
                 cannot own work); name a human owner"
            ),
            OwnerError::NotConnected(v) => write!(
                f,
                "the account {v:?} is an active human but its subscription \
                 is disconnected; reconnect it or name a different owner"
            ),
        }
    }
}

/// The owner value a target carries must be an email address — the
/// portable spelling, never an opaque id (issue #126). `None` when it is;
/// `Some(phrase)` names the problem for the validate report (the calling
/// site prefixes `factory.toml: target[i].owner "…"` and the value).
pub fn owner_problem(owner: &str) -> Option<String> {
    if is_email(owner) {
        return None;
    }
    if !owner.is_empty() && owner.bytes().all(|b| b.is_ascii_digit()) {
        return Some(
            "is an internal account id, not an email address; use an email address (opaque ids are not portable)".to_string(),
        );
    }
    Some("is not an email address; use an email address (the form person@example.com)".to_string())
}

/// Whether `text` is an email address of the shape the factory accepts:
/// exactly one `@`, a non-empty local part, a dotted domain
/// (`who@example.com`), no whitespace, and a domain that neither starts
/// nor ends on a dot. This is a shape check, not a delivery guarantee —
/// resolution (the directory) decides whether the address means anyone.
pub fn is_email(text: &str) -> bool {
    let parts: Vec<&str> = text.split('@').collect();
    if parts.len() != 2 {
        return false;
    }
    let (local, domain) = (parts[0], parts[1]);
    !local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !text.chars().any(char::is_whitespace)
}

/// The account directory as the resolution reads it (issue #126): the
/// operator-managed accounts, keyed by their email. Built from the
/// durable store's rows (`spiral_store::owner_directory`); duplicates are
/// a construction error, never a silent pick.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AccountDirectory {
    accounts: BTreeMap<String, Account>,
}

impl AccountDirectory {
    /// Build from the store's rows. Two accounts on one email, or one
    /// opaque id, are a directory defect — named, never resolved by
    /// "first one wins".
    pub fn build(accounts: Vec<Account>) -> Result<AccountDirectory, String> {
        let mut directory = AccountDirectory::default();
        for account in accounts {
            if directory.accounts.contains_key(&account.email) {
                return Err(format!(
                    "account directory: the email {:?} appears more than once",
                    account.email
                ));
            }
            if directory.accounts.values().any(|a| a.id == account.id) {
                return Err(format!(
                    "account directory: the id {} appears more than once",
                    account.id
                ));
            }
            directory.accounts.insert(account.email.clone(), account);
        }
        Ok(directory)
    }

    /// The accounts, in email order.
    pub fn accounts(&self) -> Vec<Account> {
        self.accounts.values().cloned().collect()
    }

    /// One account by its email (issue #360): the display-name lookup
    /// the owner-grouped lifecycle view does after a resolve; `None`
    /// when the directory carries no such account.
    pub fn account_by_email(&self, email: &str) -> Option<&Account> {
        self.accounts.get(email)
    }

    /// Resolve one owner spelling (issue #126): the five conditions in
    /// order, first failure named — a value that is not even an email
    /// fails at (1) and never reaches the directory.
    pub fn resolve(&self, owner: &str) -> Result<OwnerIdentity, OwnerError> {
        if !is_email(owner) {
            return Err(OwnerError::NotEmail(owner.to_string()));
        }
        let account = self
            .accounts
            .get(owner)
            .ok_or_else(|| OwnerError::UnknownEmail(owner.to_string()))?;
        if account.member_status != MemberStatus::Active {
            return Err(OwnerError::InactiveMember(owner.to_string()));
        }
        if account.account_type != AccountType::Human {
            return Err(OwnerError::NotHuman(owner.to_string()));
        }
        if account.connection != Connection::Connected {
            return Err(OwnerError::NotConnected(owner.to_string()));
        }
        Ok(OwnerIdentity {
            account_id: account.id,
            email: account.email.clone(),
        })
    }

    /// Resolve every owner-carrying target of the factory (issue #126),
    /// in target order, collecting every failure: one bad owner never
    /// blocks its neighbours, and a target with no `owner` takes no part.
    pub fn resolve_targets(&self, factory: &Factory) -> TargetOwners {
        let mut resolved = Vec::new();
        let mut failures = Vec::new();
        for target in &factory.target {
            let Some(owner) = target.owner.as_deref() else {
                continue;
            };
            match self.resolve(owner) {
                Ok(identity) => resolved.push((target.repo.clone(), identity)),
                Err(error) => failures.push((target.repo.clone(), error)),
            }
        }
        TargetOwners { resolved, failures }
    }
}

/// The owner resolutions of one factory's targets (issue #126): both
/// sides kept — the resolved identities, by target `owner/name`, and the
/// failures, each with its named reason.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TargetOwners {
    /// The resolved identities, in target order.
    pub resolved: Vec<(String, OwnerIdentity)>,
    /// The failures, in target order: the target, and why its owner
    /// could not be resolved.
    pub failures: Vec<(String, OwnerError)>,
}

impl TargetOwners {
    /// The resolved identity of one target (`owner/name`); `None` both
    /// for targets without an owner and for targets whose owner failed
    /// (read [`TargetOwners::failure_for`] for the reason).
    pub fn identity_for(&self, repo: &str) -> Option<&OwnerIdentity> {
        self.resolved
            .iter()
            .find(|(target, _)| target == repo)
            .map(|(_, identity)| identity)
    }

    /// The failure of one target (`owner/name`), the named reason riding
    /// with it.
    pub fn failure_for(&self, repo: &str) -> Option<OwnerError> {
        self.failures
            .iter()
            .find(|(target, _)| target == repo)
            .map(|(_, error)| error.clone())
    }
}

/// One item's owner as it was first carried (issue #126): the first span
/// in the store's slice order whose `attrs.owner` is a non-empty string —
/// the intake-time spelling the item was queued under, read the same way
/// `attribution::first_in` reads its fields. `None` when no span carries
/// one (pre-#126 items and owner-less targets serialise exactly as
/// before).
pub fn first_in(spans: &[Span]) -> Option<String> {
    spans.iter().find_map(|span| match span.attrs.get("owner") {
        Some(Value::String(owner)) if !owner.is_empty() => Some(owner.clone()),
        _ => None,
    })
}
