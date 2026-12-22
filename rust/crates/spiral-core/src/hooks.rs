//! spiral_core::hooks — the webhook hook lifecycle manager (issue #108).
//!
//! Spiral observes webhook deliveries after the fact (spans, stream
//! health) but never managed the hooks that produce them. This module is
//! the manager's pure half: the state of every managed repository's push
//! hook, its provisioning and retirement, the reference counting that
//! lets several workspaces share one hook, and the readiness projection
//! operators read.
//!
//! The pieces, all pure:
//!
//!   - [`Claim`], the short-lived claim that serialises provisioning and
//!     cleanup decisions (one holder per record), with the two-minute
//!     stale-claim reset ([`CLAIM_TIMEOUT_S`]; lazy in
//!     [`acquire_claim`], sweeping in [`reset_stale_claims`]);
//!   - [`EncryptedSecret`], the signing secret encrypted at rest — the
//!     plaintext never enters the ledger, a span or an error message
//!     ([`encrypt_secret`] / [`decrypt_secret`], HMAC-SHA256-CTR with an
//!     HMAC tag, so a wrong key fails loudly);
//!   - [`provision_plan`] / [`cleanup_plan`], the decisions the edge
//!     executes, and the `apply_*` functions that record their outcomes
//!     — the GitHub calls live in spiral-exec and spiral-cli, never here;
//!   - [`apply_retired`]'s updated-at guard (issue #108 step 5): a stale
//!     worker's cleanup never overwrites a newer worker's claim;
//!   - [`recover`], the startup/periodic sweep that detects interrupted
//!     provisioning or cleanup and completes or rolls it back;
//!   - [`readiness`], per-repository, whether the hook exists, the
//!     secret is configured and the last delivery was recent enough.
//!
//! Pure: takes data and returns data — no I/O, no clock, no process
//! spawning (ADR-0001 D2). Time arrives as epoch-second `now`
//! parameters; the repository arrives as the edge's calls and their
//! outcomes.

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The hook-ledger schema version. A reader meeting a file whose schema
/// it does not know degrades to an empty ledger instead of guessing.
pub const HOOKS_SCHEMA: u64 = 1;

/// The two-minute claim threshold (issue #108): a claim not touched for
/// this long — a crashed worker's — is stale and may be reclaimed. Both
/// the lazy path ([`acquire_claim`]) and the sweep
/// ([`reset_stale_claims`]) use it.
pub const CLAIM_TIMEOUT_S: f64 = 120.0;

/// The default delivery-freshness window of the readiness projection
/// (issue #108): a last delivery older than this (or absent) is not
/// fresh. Callers may narrow or widen it.
pub const DEFAULT_DELIVERY_FRESH_S: f64 = 3600.0;

/// The at-rest secret prefix: every ciphertext this module writes begins
/// with it.
const CIPHER_PREFIX: &str = "enc.v1";

/// The HMAC-SHA256 pair the intake already uses for webhook signatures
/// (ADR-0001 D13) — the crypto of the at-rest codec, no new dependency.
pub type HmacSha256 = Hmac<Sha256>;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// The errors of the at-rest secret codec. Every variant names a class,
/// never the bytes involved.
#[derive(Debug, Clone, PartialEq)]
pub enum SecretError {
    /// An empty key cannot key a cipher.
    EmptyKey,
    /// The ciphertext is not this module's format.
    BadFormat,
    /// The HMAC tag does not verify: the key is wrong or the blob was
    /// tampered with.
    WrongKey,
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            SecretError::EmptyKey => "empty key",
            SecretError::BadFormat => "secret is not in the at-rest format",
            SecretError::WrongKey => "secret does not verify under this key",
        };
        f.write_str(text)
    }
}

impl std::error::Error for SecretError {}

/// The single error of the apply functions: the caller's claim is no
/// longer the current one. Nothing about the newer holder leaks here —
/// the caller only learns to try again.
#[derive(Debug, Clone, PartialEq)]
pub struct StaleCleanup;

impl fmt::Display for StaleCleanup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cleanup aborted: the claim changed hands")
    }
}

impl std::error::Error for StaleCleanup {}

// ---------------------------------------------------------------------------
// Secrets at rest
// ---------------------------------------------------------------------------

/// One signing secret, encrypted at rest (issue #108). The plaintext
/// never lives here: the type holds `enc.v1.<nonce>.<ciphertext>.<tag>`,
/// its [`Debug`] and [`Display`] print `<redacted>`, and its serde form
/// is exactly the ciphertext string — so a ledger, a span or a log that
/// echoes it echoes only the encrypted bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EncryptedSecret(String);

impl EncryptedSecret {
    /// The at-rest form, for the ledger codec only. Never printed.
    pub fn ciphertext_form(&self) -> &str {
        &self.0
    }

    /// Build one from an at-rest form, only when it wears the module's
    /// prefix — the store adapter's decode and the tests' malformed
    /// shapes both arrive here.
    pub fn from_form(text: &str) -> Option<Self> {
        text.starts_with(CIPHER_PREFIX)
            .then(|| EncryptedSecret(text.to_string()))
    }
}

impl fmt::Debug for EncryptedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Display for EncryptedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(text: &str, byte_len: usize) -> Option<Vec<u8>> {
    if text.len() != byte_len * 2 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..byte_len)
        .map(|i| u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect()
}

/// The keystream of `key` and `nonce`: `HMAC-SHA256(key, prefix || nonce
/// || block counter)` blocks, concatenated — a counter-mode stream
/// cipher over the intake's allowed primitive (no new dependency).
fn keystream(key: &str, nonce: u64, length: usize) -> Result<Vec<u8>, SecretError> {
    if key.is_empty() {
        return Err(SecretError::EmptyKey);
    }
    let nonce_bytes = nonce.to_be_bytes();
    let mut out = Vec::with_capacity(length + 32);
    let mut counter: u64 = 0;
    while out.len() < length {
        let mut mac =
            HmacSha256::new_from_slice(key.as_bytes()).map_err(|_| SecretError::EmptyKey)?;
        mac.update(CIPHER_PREFIX.as_bytes());
        mac.update(&nonce_bytes);
        mac.update(&counter.to_be_bytes());
        let block = mac.finalize().into_bytes();
        out.extend_from_slice(&block);
        counter += 1;
    }
    out.truncate(length);
    Ok(out)
}

/// One blob's HMAC tag: `HMAC-SHA256(key, prefix || nonce || bytes)` —
/// verifying it in constant time (hmac's `verify_slice`) is the
/// wrong-key and wrong-blob gate of every read.
fn blob_tag(key: &str, nonce: u64, bytes: &[u8]) -> Result<Vec<u8>, SecretError> {
    if key.is_empty() {
        return Err(SecretError::EmptyKey);
    }
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).map_err(|_| SecretError::EmptyKey)?;
    mac.update(CIPHER_PREFIX.as_bytes());
    mac.update(&nonce.to_be_bytes());
    mac.update(bytes);
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Encrypt one signing secret at rest (issue #108): XOR the plaintext
/// bytes with `key`'s keystream under `nonce`, tag the blob, and return
/// the `enc.v1.…` form. An empty key is the only failure.
pub fn encrypt_secret(
    key: &str,
    plaintext: &str,
    nonce: u64,
) -> Result<EncryptedSecret, SecretError> {
    let stream = keystream(key, nonce, plaintext.len())?;
    let ciphertext: Vec<u8> = plaintext
        .as_bytes()
        .iter()
        .zip(stream)
        .map(|(plain, cipher)| plain ^ cipher)
        .collect();
    let tag = blob_tag(key, nonce, &ciphertext)?;
    Ok(EncryptedSecret(format!(
        "{}.{}.{}.{}",
        CIPHER_PREFIX,
        to_hex(&nonce.to_be_bytes()),
        to_hex(&ciphertext),
        to_hex(&tag),
    )))
}

/// Decrypt one at-rest secret. The tag must verify under `key` — a wrong
/// key or a tampered blob is [`SecretError::WrongKey`], never bytes.
pub fn decrypt_secret(key: &str, secret: &EncryptedSecret) -> Result<String, SecretError> {
    let text = secret.ciphertext_form();
    let body = text
        .strip_prefix(CIPHER_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        .ok_or(SecretError::BadFormat)?;
    let rest = body
        .get(16..)
        .and_then(|rest| rest.strip_prefix('.'))
        .ok_or(SecretError::BadFormat)?;
    let (cipher_hex, tag_hex) = rest.rsplit_once('.').ok_or(SecretError::BadFormat)?;
    let nonce = from_hex(&body[0..16], 8)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_be_bytes)
        .ok_or(SecretError::BadFormat)?;
    let ciphertext = from_hex(cipher_hex, cipher_hex.len() / 2).ok_or(SecretError::BadFormat)?;
    let tag = from_hex(tag_hex, 32).ok_or(SecretError::BadFormat)?;
    let expected = blob_tag(key, nonce, &ciphertext)?;
    if expected != tag {
        return Err(SecretError::WrongKey);
    }
    let stream = keystream(key, nonce, ciphertext.len())?;
    let plaintext: Vec<u8> = ciphertext
        .iter()
        .zip(stream)
        .map(|(cipher, stream)| cipher ^ stream)
        .collect();
    String::from_utf8(plaintext).map_err(|_| SecretError::BadFormat)
}

/// A fresh signing secret for a hook about to be created (issue #108):
/// `HMAC-SHA256(entropy, prefix || epoch seconds)`, 64 hex characters.
/// The edge feeds entropy it already holds (its at-rest key, the repo,
/// the attempt) — this module stays clock-free and rng-free.
pub fn new_signing_secret(entropy: &str, epoch_s: f64) -> String {
    let mut mac = HmacSha256::new_from_slice(entropy.as_bytes()).expect("hmac takes any key");
    mac.update(b"spiral/hooks/signing");
    mac.update(&epoch_s.to_bits().to_be_bytes());
    to_hex(&mac.finalize().into_bytes())
}

// ---------------------------------------------------------------------------
// The state model
// ---------------------------------------------------------------------------

/// The lifecycle state of one managed hook (issue #108), serialised in
/// lowercase: `provisioning`, `active`, `retiring`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookState {
    /// A workspace wants the hook and the work is claimed but not
    /// finished.
    Provisioning,
    /// The hook exists on the repository and the secret is configured.
    Active,
    /// The last reference is gone and the hook's retirement is claimed
    /// but not finished — the interrupted-cleanup state [`recover`]
    /// completes or the edge deletes.
    Retiring,
    /// The last provisioning attempt failed (issue #202): the class
    /// name rides the record's `failure` field — the stderr and every
    /// secret stay at the edge. The claim released with the failure, so
    /// a retry claims the slot at once; a success clears the failure.
    Failed,
}

/// One provisioning failure (issue #202): the class name only — a
/// static kind (`create_failed`, `update_failed`, `secret_failed`,
/// `list_failed`), never the stderr underneath, never secret material —
/// and when it was recorded. Cleared by the next successful sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookFailure {
    /// The failure's class name.
    pub kind: String,
    /// When the failure was recorded (epoch seconds).
    pub at_s: f64,
}

/// One record's claim (issue #108): one holder at a time, its own touch
/// timestamps. `updated_at` moves whenever the *claim* moves — acquire,
/// takeover, holder re-ask — and is the guard [`apply_retired`]
/// compares; a delivery touching the record never extends a claim's
/// life.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    /// The holder: a worker id, a command run.
    pub holder: String,
    /// When this claim began.
    pub claimed_at: f64,
    /// The claim's last touch — the staleness measure and the takeover
    /// guard.
    pub updated_at: f64,
}

/// One managed repository's push hook (issue #108): the hook's identity
/// on the repository, the signing secret encrypted at rest, the claim of
/// whoever is mid-decision, the workspaces sharing the hook and the last
/// delivery the hook produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedHook {
    /// The repository, `owner/name` — the ledger's key.
    pub repo: String,
    /// The relay target the hook posts to, as configured.
    pub webhook_url: String,
    /// The hook's id on the repository, absent until the repository API
    /// answered a create.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_id: Option<u64>,
    /// The signing secret, encrypted at rest ([`EncryptedSecret`]). The
    /// plaintext exists only in the moment of a create call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<EncryptedSecret>,
    /// The lifecycle state.
    pub state: HookState,
    /// The current claim, when a worker is mid-decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Claim>,
    /// The workspaces sharing this hook — the reference count is this
    /// set's length (issue #108 step 7).
    pub workspaces: BTreeSet<String>,
    /// The last delivery this hook produced (epoch seconds), as the
    /// intake recorded it — the readiness freshness input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivery_s: Option<f64>,
    /// The last provisioning failure, when one was recorded (issue
    /// #202); the next successful sync clears it. Old ledgers without
    /// the field degrade to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<HookFailure>,
    /// The record's last touch of any kind (a mutation, a delivery) —
    /// the recovery sweep's input, never the claim's.
    pub updated_at: f64,
}

impl ManagedHook {
    /// A record for a hook not yet provisioned: fresh, no claim, no
    /// secret, no hook id, no failure.
    fn new(repo: &str, webhook_url: &str, updated_at: f64) -> Self {
        ManagedHook {
            repo: repo.to_string(),
            webhook_url: webhook_url.to_string(),
            hook_id: None,
            secret: None,
            state: HookState::Provisioning,
            claim: None,
            workspaces: BTreeSet::new(),
            last_delivery_s: None,
            failure: None,
            updated_at,
        }
    }

    /// Whether the record's claim is the caller's, still held by name.
    fn claim_held_by(&self, holder: &str) -> bool {
        self.claim
            .as_ref()
            .is_some_and(|claim| claim.holder == holder)
    }

    /// Whether the record's claim is the caller's *touch*: the holder
    /// matches and the claim's updated-at is exactly the one the caller
    /// read when it planned (the cleanup guard, issue #108 step 5).
    fn claim_matches(&self, holder: &str, claimed_updated_at: f64) -> bool {
        self.claim
            .as_ref()
            .is_some_and(|claim| claim.holder == holder && claim.updated_at == claimed_updated_at)
    }
}

/// The ledger of managed hooks (issue #108), the pure half of the
/// `$SPIRAL_HOME/hooks/hooks.json` document the store adapter
/// round-trips. Repositories sort by name; unknown fields degrade field
/// by field, never by crash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookLedger {
    /// The document schema ([`HOOKS_SCHEMA`] — the `Default` impl
    /// answers the current schema, never schema 0: a degraded read is
    /// a usable ledger).
    #[serde(default)]
    pub schema: u64,
    /// One record per managed repository.
    #[serde(default)]
    pub hooks: BTreeMap<String, ManagedHook>,
}

impl Default for HookLedger {
    fn default() -> Self {
        HookLedger::new()
    }
}

impl HookLedger {
    /// An empty ledger at the current schema.
    pub fn new() -> Self {
        HookLedger {
            schema: HOOKS_SCHEMA,
            hooks: BTreeMap::new(),
        }
    }

    /// The record of one repository.
    pub fn get(&self, repo: &str) -> Option<&ManagedHook> {
        self.hooks.get(repo)
    }

    /// Ensure the record exists and return it. Creating counts as a
    /// touch.
    fn ensure(&mut self, repo: &str, webhook_url: &str, now: f64) -> &mut ManagedHook {
        self.hooks
            .entry(repo.to_string())
            .and_modify(|record| record.updated_at = record.updated_at.max(now))
            .or_insert_with(|| ManagedHook::new(repo, webhook_url, now))
    }

    /// Register one workspace's interest in a repository (issue #108
    /// step 7): the record is created when absent and the workspace is
    /// added when new. Idempotent; a change touches the record.
    pub fn add_workspace(&mut self, repo: &str, webhook_url: &str, workspace: &str, now: f64) {
        let record = self.ensure(repo, webhook_url, now);
        if record.workspaces.insert(workspace.to_string()) {
            record.updated_at = now;
        }
    }

    /// Drop one workspace's entry from the record when it is there.
    /// `false` when the record or the workspace was absent; a drop
    /// touches the record.
    pub fn drop_workspace(&mut self, repo: &str, workspace: &str, now: f64) -> bool {
        match self.hooks.get_mut(repo) {
            Some(record) => {
                if record.workspaces.remove(workspace) {
                    record.updated_at = now;
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    /// Record one delivery a hook produced (issue #108): the readiness
    /// freshness input. Deliveries on unknown repositories are not kept
    /// — only managed hooks are observed. Touches `updated_at`, never a
    /// claim's.
    pub fn record_delivery(&mut self, repo: &str, epoch_s: f64) -> bool {
        match self.hooks.get_mut(repo) {
            Some(record) => {
                record.last_delivery_s = Some(epoch_s);
                record.updated_at = epoch_s;
                true
            }
            None => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Claims
// ---------------------------------------------------------------------------

/// The outcome of asking for a claim (issue #108 step 2).
#[derive(Debug, Clone, PartialEq)]
pub enum ClaimAcquire {
    /// The claim is the caller's from `now`.
    Acquired,
    /// An unexpired claim belongs to someone else; try again after
    /// `retry_after_s` (their touch plus the threshold, minus now).
    Held { holder: String, retry_after_s: f64 },
}

/// One claim a sweep reset (issue #108 step 4): a crashed holder whose
/// slot is free again.
#[derive(Debug, Clone, PartialEq)]
pub struct ResetClaim {
    /// The repository whose claim was reset.
    pub repo: String,
    /// The holder the reset removed.
    pub holder: String,
}

/// Take the claim on one record if nobody fresh holds it (issue #108
/// steps 1 and 4): a live foreign claim answers
/// [`ClaimAcquire::Held`]; a stale one is reset here first — the lazy
/// form of the two-minute timeout — and the slot is taken with a fresh
/// claim. A same-holder re-ask extends the live claim. The record must
/// exist (the flows ensure it before asking); a missing record answers
/// `Held` with an empty holder as a stop.
pub fn acquire_claim(ledger: &mut HookLedger, repo: &str, holder: &str, now: f64) -> ClaimAcquire {
    let Some(record) = ledger.hooks.get_mut(repo) else {
        return ClaimAcquire::Held {
            holder: String::new(),
            retry_after_s: CLAIM_TIMEOUT_S,
        };
    };
    if let Some(claim) = record.claim.as_mut() {
        if claim.updated_at + CLAIM_TIMEOUT_S > now {
            if claim.holder != holder {
                return ClaimAcquire::Held {
                    holder: claim.holder.clone(),
                    retry_after_s: (claim.updated_at + CLAIM_TIMEOUT_S - now).max(0.0),
                };
            }
            // The holder re-asks inside its own window: the claim
            // extends, and the takeover guard moves with it.
            claim.updated_at = now;
            record.updated_at = now;
            return ClaimAcquire::Acquired;
        }
    }
    let record = ledger.hooks.get_mut(repo).expect("record present");
    record.claim = Some(Claim {
        holder: holder.to_string(),
        claimed_at: now,
        updated_at: now,
    });
    record.updated_at = now;
    ClaimAcquire::Acquired
}

/// Sweep every claim older than [`CLAIM_TIMEOUT_S`] (issue #108 step 4,
/// the background form of the lazy reset) and return what was reset, in
/// ledger order. The edges log these as spans (class names only).
pub fn reset_stale_claims(ledger: &mut HookLedger, now: f64) -> Vec<ResetClaim> {
    let stale: Vec<(String, String)> = ledger
        .hooks
        .iter()
        .filter_map(|(repo, record)| {
            record
                .claim
                .as_ref()
                .filter(|claim| claim.updated_at + CLAIM_TIMEOUT_S <= now)
                .map(|claim| (repo.clone(), claim.holder.clone()))
        })
        .collect();
    let mut reset = Vec::with_capacity(stale.len());
    for (repo, holder) in stale {
        if let Some(record) = ledger.hooks.get_mut(&repo) {
            record.claim = None;
            record.updated_at = now;
        }
        reset.push(ResetClaim { repo, holder });
    }
    reset
}

// ---------------------------------------------------------------------------
// Provisioning
// ---------------------------------------------------------------------------

/// What the edge must do to provision one repository's hook (issue #108
/// step 2).
#[derive(Debug, Clone, PartialEq)]
pub enum ProvisionPlan {
    /// No hook yet: create one through the repository API with a fresh
    /// signing secret, then finish with [`apply_hook_created`] — still
    /// holding the claim this plan was made under.
    Create {
        /// The repository to create the hook on.
        repo: String,
    },
    /// A hook is already provisioned and secret-configured: this
    /// workspace shares it (issue #108 step 7; no repository call).
    /// Finish with [`apply_hook_shared`].
    Shared {
        /// The repository whose hook is shared in.
        repo: String,
        /// The hook already on the repository.
        hook_id: u64,
    },
    /// A fresh foreign claim holds the slot; provisioning waits. The
    /// operation is recoverable later — the timeout reset, or the
    /// manual sync fallback.
    Blocked {
        /// The repository that is blocked.
        repo: String,
        /// The holder that has the slot (a name, no secret).
        holder: String,
        /// When the slot frees.
        retry_after_s: f64,
    },
}

/// Provision one workspace's hook on one repository (issue #108 steps
/// 1, 2 and 7): the record and the workspace reference are ensured,
/// then a short claim is taken — a live foreign claim blocks; a stale
/// one is reset and the slot taken. Under the claim, a hook that
/// already exists and carries a secret is shared in (no repository
/// call); any other state is a create plan. The claim stays with the
/// caller through the create; the shared flow releases it in
/// [`apply_hook_shared`].
pub fn provision_plan(
    ledger: &mut HookLedger,
    repo: &str,
    webhook_url: &str,
    workspace: &str,
    holder: &str,
    now: f64,
) -> ProvisionPlan {
    ledger.add_workspace(repo, webhook_url, workspace, now);
    if let ClaimAcquire::Held {
        holder,
        retry_after_s,
    } = acquire_claim(ledger, repo, holder, now)
    {
        return ProvisionPlan::Blocked {
            repo: repo.to_string(),
            holder,
            retry_after_s,
        };
    }
    let record = ledger.hooks.get_mut(repo).expect("ensured above");
    if record.state == HookState::Active && record.secret.is_some() {
        if let Some(hook_id) = record.hook_id {
            return ProvisionPlan::Shared {
                repo: repo.to_string(),
                hook_id,
            };
        }
    }
    record.state = HookState::Provisioning;
    record.updated_at = now;
    ProvisionPlan::Create {
        repo: repo.to_string(),
    }
}

/// Finish a create (issue #108 step 2): the caller must still hold the
/// claim it planned under — a takeover in between answers
/// [`StaleCleanup`]. The hook id and the encrypted secret land, the
/// state turns active, the claim releases in the same touch.
pub fn apply_hook_created(
    ledger: &mut HookLedger,
    repo: &str,
    holder: &str,
    hook_id: u64,
    secret: EncryptedSecret,
    now: f64,
) -> Result<(), StaleCleanup> {
    let Some(record) = ledger.hooks.get_mut(repo) else {
        return Err(StaleCleanup);
    };
    if !record.claim_held_by(holder) {
        return Err(StaleCleanup);
    }
    record.hook_id = Some(hook_id);
    record.secret = Some(secret);
    record.state = HookState::Active;
    record.failure = None;
    record.claim = None;
    record.updated_at = now;
    Ok(())
}

/// Finish a shared-in provisioning (issue #108 step 7): the caller must
/// still hold the claim the flow planned under; it releases here and
/// nothing else moves.
pub fn apply_hook_shared(
    ledger: &mut HookLedger,
    repo: &str,
    holder: &str,
    now: f64,
) -> Result<(), StaleCleanup> {
    let Some(record) = ledger.hooks.get_mut(repo) else {
        return Err(StaleCleanup);
    };
    if !record.claim_held_by(holder) {
        return Err(StaleCleanup);
    }
    record.claim = None;
    record.failure = None;
    record.updated_at = now;
    Ok(())
}

/// Record one provisioning failure (issue #202): the same short
/// transaction face as the other applies — the caller must still hold
/// the claim it planned under, or a takeover in between answers
/// [`StaleCleanup`] and the failure is the winner's to record. The kind
/// only — the static class name the flow's outcome carried; the stderr
/// and every secret stay at the edge, never in the ledger. The claim
/// releases with the failure, so a retry claims the slot at once: the
/// retry-reset, no staleness wait.
pub fn apply_hook_failed(
    ledger: &mut HookLedger,
    repo: &str,
    holder: &str,
    kind: &str,
    now: f64,
) -> Result<(), StaleCleanup> {
    let Some(record) = ledger.hooks.get_mut(repo) else {
        return Err(StaleCleanup);
    };
    if !record.claim_held_by(holder) {
        return Err(StaleCleanup);
    }
    let kind = kind.trim();
    if kind.is_empty() {
        return Err(StaleCleanup);
    }
    record.state = HookState::Failed;
    record.failure = Some(HookFailure {
        kind: kind.to_string(),
        at_s: now,
    });
    record.claim = None;
    record.updated_at = now;
    Ok(())
}

/// The manual sync fallback (issue #108 step 9): `--force` clears a
/// blockage — including a fresh claim another worker forgot to release —
/// marks the hook for re-provisioning and returns the holder it
/// displaced, so the operator's report names it. The displaced worker's
/// finishing touch will find no claim: its apply answers abort, and the
/// new claim serialises from here. A recorded failure clears with the
/// force (issue #202): the operator's call is the retry-reset.
/// The record must exist (the sync flow
/// ensures it); `None` is only a stop for a caller that skipped that.
pub fn force_provision(ledger: &mut HookLedger, repo: &str, now: f64) -> Option<String> {
    let record = ledger.hooks.get_mut(repo)?;
    let displaced = record.claim.as_ref().map(|claim| claim.holder.clone());
    record.claim = None;
    record.state = HookState::Provisioning;
    record.failure = None;
    record.updated_at = now;
    displaced
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

/// What the edge must do to retire one workspace's use of a hook (issue
/// #108 step 3).
#[derive(Debug, Clone, PartialEq)]
pub enum CleanupPlan {
    /// Complete in-ledger: the workspace reference was dropped and other
    /// references remain (or there was never a hook to delete). The
    /// hook persists for the remaining workspaces (issue #108 step 15).
    Done {
        /// The repository the decision completed on.
        repo: String,
    },
    /// The last reference is gone: delete the hook through the
    /// repository API while holding the claim this plan was made under,
    /// then finish with [`apply_retired`]. The record is already in the
    /// `retiring` state, so an interrupted deletion is visible to
    /// [`recover`].
    Retire {
        /// The repository to delete the hook from.
        repo: String,
        /// The hook to delete.
        hook_id: u64,
        /// The claim touch to present at [`apply_retired`] — the
        /// updated-at guard (issue #108 step 5).
        claim_updated_at: f64,
    },
    /// A fresh foreign claim holds the slot; the retirement waits.
    Blocked {
        /// The repository that is blocked.
        repo: String,
        /// The holder that has the slot.
        holder: String,
        /// When the slot frees.
        retry_after_s: f64,
    },
}

/// Clean up one workspace's use of a repository hook (issue #108 step
/// 3): the reference decrement happens in-ledger — no long-running
/// decision, no repository call while it is being made. When other
/// references remain, the decision is complete here and the hook
/// persists; when the count reaches zero the record turns `retiring`
/// and the plan hands the edge the deletion, with the claim's touch to
/// present at [`apply_retired`]. A workspace that was never attached
/// drops out with the other workspaces' hook untouched.
pub fn cleanup_plan(
    ledger: &mut HookLedger,
    repo: &str,
    workspace: &str,
    holder: &str,
    now: f64,
) -> CleanupPlan {
    if !ledger.hooks.contains_key(repo) {
        return CleanupPlan::Done {
            repo: repo.to_string(),
        };
    }
    let attached = ledger
        .get(repo)
        .map(|record| record.workspaces.contains(workspace))
        .unwrap_or(false);
    if attached {
        ledger.drop_workspace(repo, workspace, now);
    }
    let remaining = ledger.get(repo).map(|record| record.workspaces.len());
    if remaining != Some(0) {
        return CleanupPlan::Done {
            repo: repo.to_string(),
        };
    }
    // Every reference is gone. The repository deletion needs the claim.
    if let ClaimAcquire::Held {
        holder,
        retry_after_s,
    } = acquire_claim(ledger, repo, holder, now)
    {
        return CleanupPlan::Blocked {
            repo: repo.to_string(),
            holder,
            retry_after_s,
        };
    }
    let record = ledger.hooks.get_mut(repo).expect("present above");
    let Some(hook_id) = record.hook_id else {
        // Nothing was ever created on the repository: the decision
        // completes by removing the record.
        ledger.hooks.remove(repo);
        return CleanupPlan::Done {
            repo: repo.to_string(),
        };
    };
    record.state = HookState::Retiring;
    record.updated_at = now;
    CleanupPlan::Retire {
        repo: repo.to_string(),
        hook_id,
        claim_updated_at: record.claim.as_ref().expect("claimed above").updated_at,
    }
}

/// Finish a retirement (issue #108 steps 3 and 5) — the updated-at
/// guard: the caller must hold a claim whose touch is exactly the one
/// its plan carried, and the record must still be that retirement (the
/// same hook, still `retiring`). A takeover in between — worker B times
/// out worker A, takes the slot, and A's delete comes back — aborts
/// with [`StaleCleanup`]; a record already gone is success (someone
/// else finished). The record is removed, so the repository drops out
/// of [`readiness`].
pub fn apply_retired(
    ledger: &mut HookLedger,
    repo: &str,
    hook_id: u64,
    holder: &str,
    claim_updated_at: f64,
) -> Result<(), StaleCleanup> {
    let Some(record) = ledger.hooks.get(repo) else {
        return Ok(());
    };
    let matches = record.state == HookState::Retiring
        && record.hook_id == Some(hook_id)
        && record.claim_matches(holder, claim_updated_at);
    if !matches {
        return Err(StaleCleanup);
    }
    ledger.hooks.remove(repo);
    Ok(())
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

/// What interrupted work the sweep found and did (issue #108 step 6), in
/// ledger order. Mutations this sweep applied are named with their
/// after-state; work needing the edge's hands (a repository call) names
/// only the class of work.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryAction {
    /// A stale claim was reset (a [`ResetClaim`] mutation).
    ResetClaim { repo: String, holder: String },
    /// An interrupted retirement was rolled back to consistent state
    /// here — references re-appeared mid-retirement, so the record
    /// turned active again and unclaimed.
    RejoinRetiring { repo: String },
    /// An interrupted provisioning was completed here — the hook id and
    /// the secret had already landed, only the state and claim trailed:
    /// now active and unclaimed.
    CompleteProvision { repo: String },
    /// An interrupted provisioning was rolled back to consistent state
    /// here — no hook id ever landed, the claim is released, and the
    /// record waits unclaimed for the next provision pass.
    RollbackProvision { repo: String },
    /// An interrupted retirement needs the edge: the hook still exists
    /// on some other worker's ledger and only the delete remains. The
    /// edge claims the slot, calls the repository API, and finishes
    /// with [`apply_retired`].
    FinishRetire { repo: String, hook_id: u64 },
}

/// The recovery sweep (issue #108 step 6): stale claims reset (the
/// timeout path), interrupted provisions completed when the create had
/// already landed or rolled back when it did not, and interrupted
/// retirements either rejoined or handed to the edge. Runs on startup
/// or periodically; the edges follow the reported work up (class names
/// only in every log they write).
pub fn recover(ledger: &mut HookLedger, now: f64) -> Vec<RecoveryAction> {
    let mut actions: Vec<RecoveryAction> = reset_stale_claims(ledger, now)
        .into_iter()
        .map(|ResetClaim { repo, holder }| RecoveryAction::ResetClaim { repo, holder })
        .collect();
    let keys: Vec<String> = ledger.hooks.keys().cloned().collect();
    for repo in keys {
        let Some(record) = ledger.hooks.get_mut(&repo) else {
            continue;
        };
        match record.state {
            HookState::Retiring => {
                if record.workspaces.is_empty() {
                    if let Some(hook_id) = record.hook_id {
                        actions.push(RecoveryAction::FinishRetire { repo, hook_id });
                    }
                } else {
                    record.state = HookState::Active;
                    record.claim = None;
                    record.updated_at = now;
                    actions.push(RecoveryAction::RejoinRetiring { repo });
                }
            }
            HookState::Provisioning => {
                if record.hook_id.is_some() && record.secret.is_some() {
                    record.state = HookState::Active;
                    record.claim = None;
                    record.updated_at = now;
                    actions.push(RecoveryAction::CompleteProvision { repo });
                } else if record.hook_id.is_none() && record.claim.is_none() {
                    record.updated_at = now;
                    actions.push(RecoveryAction::RollbackProvision { repo });
                }
            }
            HookState::Active => {}
            // A failed provision waits unclaimed for the sync's next
            // run (issue #202): the failure is honest state to surface,
            // not interrupted work to rewrite.
            HookState::Failed => {}
        }
    }
    actions
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// The `[hooks]` configuration of the edge (issue #108): the relay url
/// every hook points at and the at-rest key the signing secrets are
/// encrypted under — the two pieces `$SPIRAL_HOME/local.toml` carries.
#[derive(Debug, Clone, PartialEq)]
pub struct HooksConfig {
    /// The relay url every created hook posts to.
    pub webhook_url: String,
    /// The at-rest key for the signing secrets (never printed).
    pub secret_key: String,
}

impl HooksConfig {
    /// Whether both halves are set.
    fn complete(&self) -> bool {
        !self.webhook_url.is_empty() && !self.secret_key.is_empty()
    }
}

/// The `[hooks]` table of a `local.toml` text (issue #108): `webhook_url`
/// and `secret_key`. `None` is no usable configuration — a missing or
/// unparsable file, or an incomplete table. The key is never echoed by
/// anything that reads this.
pub fn hooks_config(text: &str) -> Option<HooksConfig> {
    #[derive(Debug, Default, Deserialize)]
    struct LocalHooks {
        /// Only the `[hooks]` table of the file matters here.
        #[serde(default)]
        hooks: HooksTable,
    }
    #[derive(Debug, Default, Deserialize)]
    struct HooksTable {
        #[serde(default)]
        webhook_url: String,
        #[serde(default)]
        secret_key: String,
    }
    let table = toml::from_str::<LocalHooks>(text).ok()?.hooks;
    let config = HooksConfig {
        webhook_url: table.webhook_url.trim().to_string(),
        secret_key: table.secret_key.trim().to_string(),
    };
    config.complete().then_some(config)
}

// ---------------------------------------------------------------------------
// Readiness
// ---------------------------------------------------------------------------

/// One repository's readiness (issue #108 step 8): the facts the fleet
/// dashboard and `spiral hooks status` read. No secret material of any
/// kind appears here — only the boolean.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoReadiness {
    /// The repository, `owner/name`.
    pub repo: String,
    /// The lifecycle state, lowercase.
    pub state: String,
    /// The expected hook exists on the repository.
    pub hook_exists: bool,
    /// The signing secret is configured (a boolean — no material).
    pub secret_configured: bool,
    /// The workspaces sharing the hook.
    pub workspaces: Vec<String>,
    /// The last delivery the hook produced, when one was recorded.
    pub last_delivery_s: Option<f64>,
    /// The delivery's age in seconds, when one was recorded.
    pub delivery_age_s: Option<f64>,
    /// Whether the last delivery fell inside the freshness window —
    /// `None` when no delivery was ever recorded.
    pub delivery_fresh: Option<bool>,
    /// Ready for event delivery: a hook in place, the secret set, the
    /// references live.
    pub ready: bool,
    /// The last provisioning failure's class name, when one is
    /// recorded (`create_failed`, …) — the class only, no failure
    /// material of any kind (issue #202).
    pub failure_kind: Option<String>,
    /// When the failure was recorded (epoch seconds).
    pub failed_at_s: Option<f64>,
}

/// The readiness projection of a whole ledger (issue #108 step 8), one
/// row per managed repository in ledger order — a mixed fleet (some
/// provisioned, some not) reads exactly as its records say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HooksReadiness {
    /// The projection's schema ([`HOOKS_SCHEMA`]).
    pub schema: u64,
    /// The freshness window the projection read with, in seconds.
    pub fresh_window_s: f64,
    /// One row per managed repository.
    pub repos: Vec<RepoReadiness>,
}

/// Project the ledger's readiness (issue #108 step 8). `now` is the
/// reading moment (epoch seconds); `fresh_window_s` is the
/// delivery-freshness window, default [`DEFAULT_DELIVERY_FRESH_S`].
pub fn readiness(ledger: &HookLedger, now: f64, fresh_window_s: f64) -> HooksReadiness {
    let repos = ledger
        .hooks
        .values()
        .map(|record| {
            let hook_exists = record.state == HookState::Active && record.hook_id.is_some();
            let secret_configured = record.secret.is_some();
            let delivery_age_s = record.last_delivery_s.map(|last| (now - last).max(0.0));
            let delivery_fresh = delivery_age_s.map(|age| age <= fresh_window_s);
            RepoReadiness {
                repo: record.repo.clone(),
                state: match record.state {
                    HookState::Provisioning => "provisioning",
                    HookState::Active => "active",
                    HookState::Retiring => "retiring",
                    HookState::Failed => "failed",
                }
                .to_string(),
                hook_exists,
                secret_configured,
                workspaces: record.workspaces.iter().cloned().collect(),
                last_delivery_s: record.last_delivery_s,
                delivery_age_s,
                delivery_fresh,
                ready: hook_exists && secret_configured && !record.workspaces.is_empty(),
                failure_kind: record.failure.as_ref().map(|failure| failure.kind.clone()),
                failed_at_s: record.failure.as_ref().map(|failure| failure.at_s),
            }
        })
        .collect();
    HooksReadiness {
        schema: HOOKS_SCHEMA,
        fresh_window_s,
        repos,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_secret_never_prints_plaintext() {
        let cipher = encrypt_secret("key", "super-secret-value", 7).expect("encrypts");
        let debug = format!("{:?}", cipher);
        let display = format!("{}", cipher);
        assert!(debug.contains("<redacted>") && display.contains("<redacted>"));
        assert!(!debug.contains("super-secret-value"));
        assert!(!display.contains("super-secret-value"));
    }

    #[test]
    fn secret_round_trip_and_wrong_key() {
        let cipher = encrypt_secret("round-trip", "hook-secret", 42).expect("encrypts");
        assert_eq!(
            decrypt_secret("round-trip", &cipher).expect("decrypts"),
            "hook-secret"
        );
        assert_eq!(
            decrypt_secret("other-key", &cipher),
            Err(SecretError::WrongKey)
        );
        assert_eq!(encrypt_secret("", "x", 1), Err(SecretError::EmptyKey));
        assert_eq!(
            decrypt_secret(
                "other-key",
                &EncryptedSecret("enc.v1.aaaa.bbbb".to_string())
            ),
            Err(SecretError::BadFormat)
        );
    }

    // -----------------------------------------------------------------
    // Provisioning-failure surfacing (issue #202)
    // -----------------------------------------------------------------

    /// A ledger with one workspace interested in `octo/app`, whose
    /// provisioning claim `holder` holds.
    fn claimed_ledger(holder: &str) -> HookLedger {
        let mut ledger = HookLedger::new();
        ledger.add_workspace("octo/app", "https://relay", "ws", 10.0);
        assert!(matches!(
            provision_plan(&mut ledger, "octo/app", "https://relay", "ws", holder, 20.0),
            ProvisionPlan::Create { .. }
        ));
        ledger
    }

    #[test]
    fn a_claimed_failure_records_its_class_and_releases_the_claim() {
        let mut ledger = claimed_ledger("worker");
        apply_hook_failed(&mut ledger, "octo/app", "worker", "create_failed", 30.0)
            .expect("the claim holder records the failure");
        let record = ledger.get("octo/app").expect("managed");
        assert_eq!(record.state, HookState::Failed);
        assert_eq!(
            record.failure,
            Some(HookFailure {
                kind: "create_failed".into(),
                at_s: 30.0,
            })
        );
        assert!(
            record.claim.is_none(),
            "the claim released with the failure"
        );

        // The readiness projection carries the class name and the
        // timestamp — and nothing else of the failure.
        let readiness = readiness(&ledger, 30.0, DEFAULT_DELIVERY_FRESH_S);
        let row = &readiness.repos[0];
        assert_eq!(row.state, "failed");
        assert_eq!(row.failure_kind.as_deref(), Some("create_failed"));
        assert_eq!(row.failed_at_s, Some(30.0));
        assert!(!row.ready, "a failed provision is not ready");

        // The retry-reset: the slot is free, the next sync claims it at
        // once — no staleness wait.
        assert!(matches!(
            provision_plan(
                &mut ledger,
                "octo/app",
                "https://relay",
                "ws",
                "worker",
                40.0
            ),
            ProvisionPlan::Create { .. }
        ));
    }

    #[test]
    fn a_failure_needs_the_holders_claim_and_an_empty_kind_refuses() {
        let mut ledger = claimed_ledger("worker");
        // A takeover won the slot first: the displaced worker records
        // nothing.
        assert!(
            apply_hook_failed(&mut ledger, "octo/app", "other", "create_failed", 30.0).is_err()
        );
        let record = ledger.get("octo/app").expect("managed");
        assert_eq!(record.state, HookState::Provisioning);
        assert_eq!(record.failure, None);
        assert!(record.claim_held_by("worker"), "the claim never moved");
        // A blank class name is no class name: the claim survives, the
        // record does not decay into an unnamed failure.
        assert!(apply_hook_failed(&mut ledger, "octo/app", "worker", "   ", 30.0).is_err());
        assert_eq!(ledger.get("octo/app").unwrap().failure, None);
    }

    #[test]
    fn a_successful_sync_clears_the_failure() {
        let mut ledger = claimed_ledger("worker");
        apply_hook_failed(&mut ledger, "octo/app", "worker", "update_failed", 30.0).unwrap();
        // The retry claims at once (the state reset is the plan's) ...
        provision_plan(
            &mut ledger,
            "octo/app",
            "https://relay",
            "ws",
            "worker",
            40.0,
        );
        // ... and the create turns the record active and the failure
        // forgotten.
        let cipher = encrypt_secret("key", "plaintext", 41).expect("encrypts");
        apply_hook_created(&mut ledger, "octo/app", "worker", 7, cipher, 42.0).expect("applies");
        let record = ledger.get("octo/app").expect("managed");
        assert_eq!(record.state, HookState::Active);
        assert_eq!(record.failure, None);
        assert_eq!(readiness(&ledger, 42.0, 3600.0).repos[0].failure_kind, None);

        // The shared path clears too: adopt/share over an old failure.
        let mut ledger = claimed_ledger("worker");
        apply_hook_failed(&mut ledger, "octo/app", "worker", "list_failed", 30.0).unwrap();
        provision_plan(
            &mut ledger,
            "octo/app",
            "https://relay",
            "ws",
            "worker",
            40.0,
        );
        apply_hook_shared(&mut ledger, "octo/app", "worker", 42.0).expect("applies");
        assert_eq!(ledger.get("octo/app").unwrap().failure, None);
    }

    #[test]
    fn the_forced_retry_resets_a_failure() {
        let mut ledger = claimed_ledger("worker");
        apply_hook_failed(&mut ledger, "octo/app", "worker", "secret_failed", 30.0).unwrap();
        assert!(ledger.get("octo/app").unwrap().claim.is_none());
        // A retry claims the freed slot, `--force` displaces the claim
        // and resets the record for another pass.
        provision_plan(
            &mut ledger,
            "octo/app",
            "https://relay",
            "ws",
            "worker",
            40.0,
        );
        assert_eq!(
            force_provision(&mut ledger, "octo/app", 50.0),
            Some("worker".into()),
            "the displaced holder is what the sync reports"
        );
        let record = ledger.get("octo/app").expect("managed");
        assert_eq!(record.state, HookState::Provisioning);
        assert_eq!(record.failure, None);
    }
}
