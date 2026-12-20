//! Credential/session security layer (issue #296) — the pure policy core
//! behind the sealed credential store and the serve API's bearer-token
//! gate. Like [`crate::credential_scopes`] and [`crate::authz`] this module
//! makes decisions only: it receives bytes and strings, returns decisions,
//! and never performs I/O, reads a clock, or spawns a process (ADR-0001
//! D2). Every time-aware decision takes the current instant as a
//! parameter; the enforcement edges in `spiral-cli` own reading the
//! actual clock.
//!
//! What lives here:
//!
//! - [`CredentialStore`] — the store contract the issue names: store,
//!   retrieve, delete, list and a generation counter, implementable at
//!   any edge. The reference implementation is
//!   `spiral-store::credentials_secure` (the sealed-at-rest index); the
//!   trait itself is pure. [`CredentialStore::generation_current`] is the
//!   stale-process gate: a caller holding an old generation must re-read.
//! - [`SessionToken`] — an issued session credential: opaque id, issue
//!   and expiry instants, the credential generation it was minted
//!   against, and a revocation flag. [`SessionManager::validate`] is the
//!   single gate: a token whose secret does not compare equal in
//!   constant time never validates, an expired token never validates, a
//!   token minted against a stale generation never validates, and a
//!   revoked token never validates.
//! - [`SessionManager`] — issue, validate, rotate, revoke, and
//!   generation-bump operations. The TTL cap is absolute: no call can
//!   ever mint a token live for more than [`MAX_TTL_SECONDS`] (15
//!   minutes), regardless of what the caller asks for.
//! - [`BearerForm`] / [`parse_bearer`] — how the serve edge reads the
//!   `Authorization: Bearer` header: the master credential or a
//!   `token_id:secret` session pair.
//! - [`MigrationPlan`] / [`migration_plan`] — the plaintext-to-sealed
//!   migration verdict: whether the plan is safe and what it must leave
//!   behind (never a plaintext copy).
//! - [`CredentialAccessPath`] / [`sandbox_decide`] — the desktop-sandbox
//!   posture for credential access: after migration only the sealed
//!   store path is permitted; a direct file read or an environment
//!   lookup of a credential value is refused.
//! - The rendered-content boundary: [`RENDER_SANDBOX_CSP`],
//!   [`wrap_untrusted_html`] and [`sanitize_untrusted_text`] — the strict
//!   shape agent-generated content must take wherever it is painted, and
//!   [`session_cookie_set`], the session cookie the serve edge may hand
//!   out (HttpOnly, SameSite=Strict, TTL-bounded) — never sufficient for
//!   authentication by itself.
//!
//! Token comparison is constant-time ([`session_token_eq`]): the serve
//! edge must not leak a valid token prefix through response timing.
//!
//! Provenance: issue #296 (credential/session security layer), following
//! the `credential_scopes` / `authz` module pattern of issue #124.

use sha2::{Digest, Sha256};

/// The absolute ceiling on any session token's lifetime: 15 minutes. No
/// issue call can produce a longer-lived token, whatever it is asked for
/// (issue #296 acceptance: "no TTL longer than 15 minutes is ever
/// issued").
pub const MAX_TTL_SECONDS: u64 = 15 * 60;

/// The default session lifetime when the caller does not choose one:
/// 15 minutes — the cap itself. Shorter than the cap is always allowed.
pub const DEFAULT_TTL_SECONDS: u64 = MAX_TTL_SECONDS;

/// The session cookie's name — the one the serve edge sets alongside a
/// minted session. It rides `HttpOnly`, `SameSite=Strict` and a capped
/// `Max-Age` ([`session_cookie_set`]), and it is never sufficient for
/// authentication by itself: the middleware always requires the bearer
/// header, because cookies do not scope by port and any local service on
/// the same host could hold the same cookie jar (issue #296's
/// cross-port pitfall).
pub const SESSION_COOKIE_NAME: &str = "spiral_session";

/// The content security policy every sandboxed render of agent-generated
/// content carries: no sources of any kind, no scripts, no connections,
/// no forms, no framing ancestors, no base rewrites. Rendered content
/// must never reach the credential store or make credentialed requests.
pub const RENDER_SANDBOX_CSP: &str = "default-src 'none'; script-src 'none';\
 connect-src 'none'; img-src data:; style-src data:; form-action 'none';\
 frame-ancestors 'none'; base-uri 'none'";

/// Why a presented token was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenRejection {
    /// The token is not one this manager issued (unknown id or a wrong
    /// secret — the two are refused identically so a wrong secret never
    /// learns whether its guess matched a real id).
    Unknown,
    /// The token's expiry instant has passed.
    Expired,
    /// The token was revoked explicitly.
    Revoked,
    /// The token was minted against an older credential generation:
    /// a credential migration or rotation happened after issuance, so
    /// the token is stale and must be re-issued.
    StaleGeneration {
        /// The generation the token was minted against.
        token_generation: u64,
        /// The generation the manager currently enforces.
        current_generation: u64,
    },
}

impl TokenRejection {
    /// A short stable code for logs and wire bodies.
    pub fn code(&self) -> &'static str {
        match self {
            TokenRejection::Unknown => "unknown",
            TokenRejection::Expired => "expired",
            TokenRejection::Revoked => "revoked",
            TokenRejection::StaleGeneration { .. } => "stale_generation",
        }
    }
}

/// One issued session token (issue #296).
///
/// `token_id` is the opaque public identifier (the part presented on the
/// wire, prefixed for routing); `secret` is the sealed comparison value
/// the issuing edge derived from it. The manager validates the pair
/// together; either half alone is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionToken {
    /// Opaque public identifier, unique per issuance.
    pub token_id: String,
    /// The sealed comparison value (never the plaintext presented to a
    /// caller; the edge hashes before storing and compares in constant
    /// time).
    pub secret: String,
    /// RFC 3339 UTC instant the token was issued at, as supplied by the
    /// issuing edge's clock.
    pub issued_at: String,
    /// RFC 3339 UTC instant the token expires at. Guaranteed by
    /// `SessionManager::issue` to be at most `issued_at + MAX_TTL_SECONDS`.
    pub expires_at: String,
    /// The credential generation this token was minted against.
    pub generation: u64,
    /// Explicit revocation flag.
    pub revoked: bool,
}

/// Constant-time comparison of two secret strings, free of short-circuit
/// leakage. Returns false immediately on length mismatch (lengths are not
/// secret), then compares every byte regardless of where a difference
/// occurs.
pub fn session_token_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The SHA-256 hex digest of `input` — the sealing transform the edges
/// apply to presented secrets before comparing them against stored ones.
pub fn seal_digest(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Parse an RFC 3339 UTC instant into a comparable Unix-seconds value.
/// Accepts the strict shape the session gate speaks (`2026-12-18T12:00:00Z`,
/// optionally with fractional seconds) and nothing else: a security
/// comparison must never reinterpret an offset — the repo's other
/// RFC 3339 readers ([`crate::scorecard::rfc3339_utc_to_epoch`]) accept
/// offsets for sort keys; this one refuses them on purpose. Pure: the
/// string is compared, no clock is read.
pub fn parse_rfc3339_utc_secs(instant: &str) -> Option<u64> {
    // Shape: YYYY-MM-DDTHH:MM:SS(.frac)?Z
    let bytes = instant.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    if *bytes.last().unwrap() != b'Z' {
        return None;
    }
    let date: &[u8] = &bytes[0..10];
    // The time part is always the fixed 8 chars at 11..19; fractional
    // seconds follow at 19..len-1 (before the trailing Z) and are
    // accepted only if every char is a digit.
    let time: &[u8] = &bytes[11..19];
    if time[2] != b':' || time[5] != b':' {
        return None;
    }
    if bytes.len() > 20 {
        if bytes[19] != b'.' {
            return None;
        }
        if !bytes[20..bytes.len() - 1]
            .iter()
            .all(|b| b.is_ascii_digit())
        {
            return None;
        }
    }
    let num = |slice: &[u8]| -> Option<u64> {
        let mut v = 0u64;
        for b in slice {
            if !b.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (b - b'0') as u64;
        }
        Some(v)
    };
    let year = num(&date[0..4])?;
    let month = num(&date[5..7])?;
    let day = num(&date[8..10])?;
    let hour = num(&time[0..2])?;
    let minute = num(&time[3..5])?;
    let second = num(&time[6..8])?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Days from epoch (Howard Hinnant's civil algorithm), then compose.
    let y = if month <= 2 {
        year as i64 - 1
    } else {
        year as i64
    };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days as u64 * 86400 + hour * 3600 + minute * 60 + second)
}

/// Format Unix seconds as an RFC 3339 UTC instant. Pure inverse of
/// [`parse_rfc3339_utc_secs`] for whole-second instants.
pub fn format_rfc3339_utc_secs(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let secs_of_day = secs % 86400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// How an `Authorization` header presents its bearer token (issue #296).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BearerForm<'a> {
    /// No `Authorization` header at all.
    Missing,
    /// The header is present but says nothing usable: not
    /// `Bearer <token>`, an empty token, or a session pair missing
    /// either half.
    Malformed,
    /// `Bearer <token>` naming the master credential — the value the
    /// operator's environment holds. The edge compares it to its
    /// configured secret in constant time.
    Master(&'a str),
    /// `Bearer <token_id>:<secret>` — a minted session pair. Only ids
    /// starting `sess-` are session ids; anything else stays
    /// [`BearerForm::Master`] so an operator's master value may take any
    /// shape.
    Session {
        /// The token's public id (the routing half).
        token_id: &'a str,
        /// The token's secret (the comparison half).
        secret: &'a str,
    },
}

/// Read one `Authorization` header value into its bearer form. The
/// scheme is ASCII case-insensitive (RFC 9110); a session pair is
/// `<sess-…>:<secret>` and the remaining space is one value.
pub fn parse_bearer(value: Option<&str>) -> BearerForm<'_> {
    let Some(value) = value else {
        return BearerForm::Missing;
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        // `Bearer` with no token, or a foreign scheme (`Basic x`, …).
        return BearerForm::Malformed;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return BearerForm::Malformed;
    }
    let token = token.trim();
    if token.is_empty() {
        return BearerForm::Malformed;
    }
    if let Some((token_id, secret)) = token.split_once(':') {
        if token_id.starts_with("sess-") {
            // A `sess-` id is always a session id: with a secret it is
            // the pair; without one the header says nothing usable.
            return if secret.is_empty() {
                BearerForm::Malformed
            } else {
                BearerForm::Session { token_id, secret }
            };
        }
    }
    BearerForm::Master(token)
}

/// Why a [`CredentialStore`] call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialStoreError {
    /// The caller held a generation the store no longer enforces. The
    /// caller must re-read the store at its current generation — the
    /// issue's stale-tab/stale-process gate.
    StaleGeneration {
        /// The generation the caller cached.
        held: u64,
        /// The generation the store enforces now.
        current: u64,
    },
    /// The store's master key is not available from the environment
    /// (unset or empty) — the store cannot seal or open anything.
    KeyUnavailable(String),
    /// An underlying store error (bad JSON, an I/O failure), carrying
    /// the location — never credential material.
    Io(String),
}

impl CredentialStoreError {
    /// A short stable code for logs.
    pub fn code(&self) -> &'static str {
        match self {
            CredentialStoreError::StaleGeneration { .. } => "stale_generation",
            CredentialStoreError::KeyUnavailable(_) => "key_unavailable",
            CredentialStoreError::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for CredentialStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredentialStoreError::StaleGeneration { held, current } => {
                write!(
                    f,
                    "the caller's generation {held} is stale (the store enforces {current})"
                )
            }
            CredentialStoreError::KeyUnavailable(detail) => {
                write!(f, "the store's master key is unavailable: {detail}")
            }
            CredentialStoreError::Io(detail) => write!(f, "the store failed: {detail}"),
        }
    }
}

/// The secure credential-store contract (issue #296, handoff item 1):
/// `store`/`retrieve`/`delete`/`list_keys` plus the generation counter.
///
/// The trait is pure: it names the operations a store must answer; the
/// implementations own the I/O. The reference implementation is the
/// sealed-at-rest index in `spiral-store::credentials_secure` — the
/// secret bytes are never readable at rest, which is what the acceptance
/// criterion means by "OS-level secure storage, not plaintext": the
/// platform's secret-store APIs are not reachable from this workspace
/// without the crates D13 forbids, so the design falls back exactly as
/// the issue's handoff permits ("on unsupported platforms, fall back to
/// a file with 0600 permissions") — a file whose every secret byte is
/// sealed under an environment-held master key.
pub trait CredentialStore {
    /// Seal and store `secret` under `key`, creating or replacing the
    /// entry. Any write is a credential-generation event: a store that
    /// enforces the generation gate bumps its generation.
    fn store(&mut self, key: &str, secret: &str) -> Result<(), CredentialStoreError>;

    /// Retrieve the secret stored under `key` (`Ok(None)` when the key
    /// is unknown). A sealing store returns the unsealed secret to the
    /// caller — the caller's process, in memory, never a file.
    fn retrieve(&self, key: &str) -> Result<Option<String>, CredentialStoreError>;

    /// Atomically delete the entry under `key`: whether the entry
    /// existed and is now gone. A delete is also a generation event —
    /// a process holding the pre-delete generation fails
    /// [`CredentialStore::generation_current`] and must re-read.
    fn delete(&mut self, key: &str) -> Result<bool, CredentialStoreError>;

    /// The store's lookup identifiers, sorted. A store that seals its
    /// key names returns the sealed ids (digests), never the key bytes.
    fn list_keys(&self) -> Result<Vec<String>, CredentialStoreError>;

    /// The credential generation the store currently enforces. The
    /// counter moves on every sealed write, every delete and every
    /// migration; every retrieve should be paired with this check.
    fn generation(&self) -> Result<u64, CredentialStoreError>;

    /// The stale-process gate (issue #296, handoff item 5): a caller
    /// holding `held` may keep using its cached answer only while the
    /// store still enforces that generation. A mismatch forces a
    /// re-read — exactly the "old tab restoring a deleted credential"
    /// defense.
    fn generation_current(&self, held: u64) -> Result<bool, CredentialStoreError> {
        Ok(self.generation()? == held)
    }
}

/// The session issuer/validator (issue #296).
///
/// Holds issued tokens and the current credential generation. Time never
/// comes from a clock: every time-aware call takes the current instant
/// as an RFC 3339 UTC parameter.
#[derive(Clone, Debug, Default)]
pub struct SessionManager {
    tokens: Vec<SessionToken>,
    generation: u64,
}

impl SessionManager {
    /// A fresh manager at credential generation 0 with no tokens.
    pub fn new() -> Self {
        Self::default()
    }

    /// The credential generation currently enforced.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The number of tokens currently held (issued or revoked).
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Issue a token live for `ttl_seconds` from `issued_at` (RFC 3339
    /// UTC), against the current generation.
    ///
    /// The TTL cap is absolute: a request for more than
    /// [`MAX_TTL_SECONDS`] is clamped, never honoured — the acceptance
    /// criterion is "no TTL longer than 15 minutes is **ever** issued",
    /// which a rejection could not guarantee if callers retried with a
    /// larger value. `ttl_seconds` of 0 clamps to 1 second so a token is
    /// never born expired.
    ///
    /// Returns the new token. `token_id` and `secret` are derived
    /// deterministically from the inputs (pure module: no randomness
    /// source); the issuing edge layers its own entropy by varying
    /// `issued_at` at real issuance and keeping the returned secret.
    pub fn issue(&mut self, issued_at: &str, ttl_seconds: u64) -> Option<SessionToken> {
        let issued_secs = parse_rfc3339_utc_secs(issued_at)?;
        let ttl = ttl_seconds.clamp(1, MAX_TTL_SECONDS);
        let expires_secs = issued_secs.saturating_add(ttl);
        let generation = self.generation;
        let id_seed = seal_digest(&format!("id|{issued_at}|{}", self.tokens.len()));
        let token_id = format!("sess-{}-{}", &id_seed[..16], generation);
        let secret = seal_digest(&format!("secret|{issued_at}|{token_id}|{generation}"));
        let token = SessionToken {
            token_id,
            secret,
            issued_at: issued_at.to_string(),
            expires_at: format_rfc3339_utc_secs(expires_secs),
            generation,
            revoked: false,
        };
        self.tokens.push(token.clone());
        Some(token)
    }

    /// Issue a token with an explicit public id and its secret's sealed
    /// comparison value (the edge supplies its own opaque id and hands
    /// the plaintext to its caller only). Same TTL cap and generation
    /// semantics as [`issue`](Self::issue).
    pub fn issue_with_id(
        &mut self,
        token_id: &str,
        sealed_secret: &str,
        issued_at: &str,
        ttl_seconds: u64,
    ) -> Option<SessionToken> {
        let issued_secs = parse_rfc3339_utc_secs(issued_at)?;
        if token_id.is_empty() || sealed_secret.is_empty() {
            return None;
        }
        let ttl = ttl_seconds.clamp(1, MAX_TTL_SECONDS);
        let generation = self.generation;
        let token = SessionToken {
            token_id: token_id.to_string(),
            secret: sealed_secret.to_string(),
            issued_at: issued_at.to_string(),
            expires_at: format_rfc3339_utc_secs(issued_secs.saturating_add(ttl)),
            generation,
            revoked: false,
        };
        self.tokens.push(token.clone());
        Some(token)
    }

    /// Validate a presented (id, sealed secret) pair against `now`
    /// (RFC 3339 UTC). The single gate every enforcement edge must call.
    ///
    /// `Ok(token)` only when the id is known, the secret compares equal
    /// in constant time, the token is not revoked, its generation is
    /// current, and `now` is at or before `expires_at`. The checks run
    /// in that order so a wrong secret learns nothing about a real
    /// token's state — the answer to any difference is plain
    /// [`TokenRejection::Unknown`].
    pub fn validate(
        &self,
        token_id: &str,
        sealed_secret: &str,
        now: &str,
    ) -> Result<&SessionToken, TokenRejection> {
        let token = self
            .tokens
            .iter()
            .find(|t| t.token_id == token_id)
            .ok_or(TokenRejection::Unknown)?;
        if !session_token_eq(&token.secret, sealed_secret) {
            return Err(TokenRejection::Unknown);
        }
        if token.revoked {
            return Err(TokenRejection::Revoked);
        }
        if token.generation != self.generation {
            return Err(TokenRejection::StaleGeneration {
                token_generation: token.generation,
                current_generation: self.generation,
            });
        }
        let now_secs = parse_rfc3339_utc_secs(now).ok_or(TokenRejection::Unknown)?;
        let expires_secs =
            parse_rfc3339_utc_secs(&token.expires_at).ok_or(TokenRejection::Unknown)?;
        if now_secs > expires_secs {
            return Err(TokenRejection::Expired);
        }
        Ok(token)
    }

    /// Why a presented pair was refused, without handing back the token
    /// (for logs and 401 bodies).
    pub fn rejection(
        &self,
        token_id: &str,
        sealed_secret: &str,
        now: &str,
    ) -> Option<TokenRejection> {
        self.validate(token_id, sealed_secret, now).err()
    }

    /// Rotate one token: revoke the replaced one and issue its
    /// replacement against the current generation, live from `now`
    /// (RFC 3339 UTC). `None` when the replaced id is unknown or already
    /// revoked — a rotation never resurrects anything.
    pub fn rotate_token(&mut self, replaced: &str, now: &str) -> Option<SessionToken> {
        if !self.revoke(replaced) {
            return None;
        }
        self.issue(now, DEFAULT_TTL_SECONDS)
    }

    /// Rotate the whole session generation: every held token is revoked
    /// and the credential generation moves one step. Tokens issued
    /// before the rotation are stale from the next `validate` onward —
    /// the acceptance criterion "a stale generation causes retrieval
    /// failure". Returns the number of tokens this call revoked.
    pub fn rotate(&mut self) -> usize {
        self.generation += 1;
        let mut revoked = 0;
        for token in &mut self.tokens {
            if token.generation < self.generation && !token.revoked {
                token.revoked = true;
                revoked += 1;
            }
        }
        revoked
    }

    /// Bump the credential generation without revoking held tokens
    /// explicitly — they become stale by generation mismatch alone.
    pub fn bump_generation(&mut self) {
        self.generation += 1;
    }

    /// Revoke one token by id. Returns whether it was found and revoked.
    pub fn revoke(&mut self, token_id: &str) -> bool {
        for token in &mut self.tokens {
            if token.token_id == token_id && !token.revoked {
                token.revoked = true;
                return true;
            }
        }
        false
    }

    /// Revoke every token (full session wipe). Returns the count revoked.
    pub fn revoke_all(&mut self) -> usize {
        let mut revoked = 0;
        for token in &mut self.tokens {
            if !token.revoked {
                token.revoked = true;
                revoked += 1;
            }
        }
        revoked
    }

    /// Drop revoked tokens from the store (housekeeping at the edge;
    /// validation semantics are unchanged — revoked tokens never
    /// validate either way). Returns the count dropped.
    pub fn prune_revoked(&mut self) -> usize {
        let before = self.tokens.len();
        self.tokens.retain(|t| !t.revoked);
        before - self.tokens.len()
    }

    /// The sealed (digest) form of every held token's secret — what the
    /// persistence edge may write to disk. Plaintext secrets never pass
    /// through this method's return value; the edge hands the plaintext
    /// to `issue_with_id` once and stores the result.
    pub fn sealed_records(&self) -> Vec<(String, String, String, String, u64, bool)> {
        self.tokens
            .iter()
            .map(|t| {
                (
                    t.token_id.clone(),
                    t.secret.clone(),
                    t.issued_at.clone(),
                    t.expires_at.clone(),
                    t.generation,
                    t.revoked,
                )
            })
            .collect()
    }
}

/// The plaintext-to-sealed credential migration verdict (issue #296).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPlan {
    /// Plaintext credential files found at migration time.
    pub plaintext_sources: Vec<String>,
    /// Whether every source was sealed successfully.
    pub sealed_ok: bool,
    /// Whether any plaintext copy survived the run. Must be false for a
    /// successful migration (acceptance: "no plaintext credentials on
    /// disk after migration").
    pub plaintext_survived: bool,
    /// The credential generation the migration landed on — the session
    /// layer bumps to this so tokens minted before the migration are
    /// stale (acceptance: "stale generation causes retrieval failure").
    pub new_generation: u64,
}

impl MigrationPlan {
    /// Whether the migration is complete and safe: everything sealed,
    /// nothing plaintext left behind.
    pub fn is_clean(&self) -> bool {
        self.sealed_ok && !self.plaintext_survived
    }
}

/// Plan a migration from `plaintext_sources` (paths, for the report
/// only) onto `new_generation`. Pure: the edge performs the actual
/// seal-and-unlink and reports the outcome; this composes the verdict
/// the session layer enforces afterwards.
pub fn migration_plan(
    plaintext_sources: &[String],
    sealed_ok: bool,
    plaintext_survived: bool,
    new_generation: u64,
) -> MigrationPlan {
    MigrationPlan {
        plaintext_sources: plaintext_sources.to_vec(),
        sealed_ok,
        plaintext_survived,
        new_generation,
    }
}

/// Which credential-access paths the sandbox permits (issue #296's
/// desktop-sandbox criterion, at the policy level: the pure module
/// decides, the desktop edge enforces).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialAccessPath {
    /// The sealed store (`spiral_store::credentials_secure`) — the only
    /// permitted path after migration.
    SealedStore,
    /// A direct file read of a credential path.
    FileRead,
    /// An environment-variable lookup of a credential value.
    EnvLookup,
}

impl CredentialAccessPath {
    /// Whether this path is permitted under the sandbox policy.
    pub fn permitted(&self) -> bool {
        matches!(self, CredentialAccessPath::SealedStore)
    }
}

/// The sandbox policy verdict for one access attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxVerdict {
    /// The path that was attempted.
    pub path: CredentialAccessPath,
    /// Whether it is permitted.
    pub permitted: bool,
    /// Why (stable code), for the enforcing edge's log.
    pub reason: &'static str,
}

/// Decide one credential-access attempt under the issue #296 sandbox
/// policy: sealed store yes, file reads no, environment lookups no.
pub fn sandbox_decide(path: CredentialAccessPath) -> SandboxVerdict {
    let permitted = path.permitted();
    SandboxVerdict {
        path,
        permitted,
        reason: if permitted {
            "sealed-store"
        } else {
            "sandbox-policy"
        },
    }
}

/// Escape a string for HTML text and attribute contexts — the exact set
/// the dashboard's renderer uses (&, <, >, ", '), the minimum an
/// untrusted value needs before it may travel inside markup.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Wrap agent-generated markup inside the sandboxed frame the content
/// policy requires (issue #296, handoff item 4): no same-origin access
/// (`sandbox` with no allow-* tokens means no scripts, no forms, no
/// storage, no same-origin), the strict [`RENDER_SANDBOX_CSP`], and the
/// body itself escaped into `srcdoc`. The frame can reach nothing — not
/// the parent, not the network, not the sealed store's origin.
pub fn wrap_untrusted_html(markup: &str) -> String {
    format!(
        "<iframe class=\"agent-sandbox\" sandbox=\"\" csp=\"{}\" srcdoc=\"{}\"></iframe>",
        escape_html(RENDER_SANDBOX_CSP),
        escape_html(markup),
    )
}

/// Sanitize one piece of agent-generated text for the desktop app's
/// text rendering (issue #296, handoff item 4): terminal escape
/// sequences are removed (an injected `ESC [ …` must stay inert in any
/// downstream consumer), every other control character except newline
/// and tab is dropped, and the rest passes through as plain text the
/// renderer will paint, never interpret.
pub fn sanitize_untrusted_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // The terminal-escape state: 0 = text, 1 = plain two-character
    // escape (or the introducer's first byte), 2 = inside a CSI/DCS
    // sequence waiting for its final byte.
    let mut esc: u8 = 0;
    for c in text.chars() {
        if esc > 0 {
            if esc == 1 {
                // An introducer (CSI `[`, DCS `P`, …) switches to the
                // parameter-eating stage; any other byte ends the
                // two-character escape.
                esc = if matches!(c, '[' | 'X' | '^' | '_') {
                    2
                } else {
                    0
                };
            } else {
                // Parameters (0x20..=0x3F) ride the sequence, waiting
                // for the final byte (0x40..=0x7E) — any other byte
                // ends it (a mis-encoded sender's, included).
                let b = c as u32;
                if !(('\u{20}' as u32)..=('\u{3f}' as u32)).contains(&b) {
                    esc = 0;
                }
            }
            continue;
        }
        if c == '\u{1b}' {
            esc = 1;
            continue;
        }
        if c == '\u{7f}' {
            continue;
        }
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    out
}

/// The `Set-Cookie` value for one minted session (issue #296): the id
/// only — never the secret — under the fixed attributes the policy
/// allows: `HttpOnly` (no script reach), `SameSite=Strict` (no
/// cross-site ride-along), `Path=/` and a `Max-Age` clamped to the
/// session cap. The cookie is a convenience hint for same-site
/// scripting clients; the serve middleware always requires the bearer
/// header, so the cookie alone can never authenticate (the cross-port
/// pitfall cookies cannot isolate away).
pub fn session_cookie_set(value: &str, max_age_seconds: u64) -> String {
    let max_age = max_age_seconds.clamp(1, MAX_TTL_SECONDS);
    format!("{SESSION_COOKIE_NAME}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_clamps_ttl_to_the_fifteen_minute_cap() {
        let mut m = SessionManager::new();
        let t = m
            .issue("2026-12-18T12:00:00Z", MAX_TTL_SECONDS + 3600)
            .expect("issue");
        assert_eq!(t.expires_at, "2026-12-18T12:15:00Z");
        // And via the explicit-id entry point: even `u64::MAX` lands on
        // the cap — the "no longer TTL ever issued" guarantee.
        let t2 = m
            .issue_with_id("x", "s", "2026-12-18T12:00:00Z", u64::MAX)
            .expect("issue");
        assert_eq!(t2.expires_at, "2026-12-18T12:15:00Z");
    }

    #[test]
    fn validate_gate_rejects_wrong_secret_first_then_generation_then_revocation_then_expiry() {
        let mut m = SessionManager::new();
        m.issue_with_id("tok", "sec", "2026-12-18T12:00:00Z", 900)
            .expect("issue");
        // Valid inside the window.
        assert!(m.validate("tok", "sec", "2026-12-18T12:14:59Z").is_ok());
        // Expired after it.
        assert_eq!(
            m.rejection("tok", "sec", "2026-12-18T12:15:01Z"),
            Some(TokenRejection::Expired)
        );
        // Wrong secret: unknown, not "expired" or "revoked".
        assert_eq!(
            m.rejection("tok", "wrong", "2026-12-18T12:00:30Z"),
            Some(TokenRejection::Unknown)
        );
        // Revoked — a wrong secret still learns nothing beyond "unknown".
        m.revoke("tok");
        assert_eq!(
            m.rejection("tok", "sec", "2026-12-18T12:00:30Z"),
            Some(TokenRejection::Revoked)
        );
        assert_eq!(
            m.rejection("tok", "wrong", "2026-12-18T12:00:30Z"),
            Some(TokenRejection::Unknown)
        );
        // Stale generation.
        let mut m2 = SessionManager::new();
        m2.issue_with_id("tok2", "sec2", "2026-12-18T12:00:00Z", 900)
            .expect("issue");
        m2.bump_generation();
        assert_eq!(
            m2.rejection("tok2", "sec2", "2026-12-18T12:00:30Z"),
            Some(TokenRejection::StaleGeneration {
                token_generation: 0,
                current_generation: 1
            })
        );
        // Expired and revoked and stale at once: revocation names
        // first — it is the explicit fact; staleness is the implicit one.
        let mut m3 = SessionManager::new();
        m3.issue_with_id("t3", "s3", "2026-12-18T12:00:00Z", 5)
            .expect("issue");
        m3.revoke("t3");
        m3.bump_generation();
        assert_eq!(
            m3.rejection("t3", "s3", "2026-12-18T12:00:30Z"),
            Some(TokenRejection::Revoked)
        );
    }

    #[test]
    fn rotate_revokes_and_stales_prior_tokens() {
        let mut m = SessionManager::new();
        m.issue_with_id("a", "sa", "2026-12-18T12:00:00Z", 900)
            .expect("issue");
        m.issue_with_id("b", "sb", "2026-12-18T12:00:00Z", 900)
            .expect("issue");
        assert_eq!(m.rotate(), 2);
        assert_eq!(m.generation(), 1);
        assert_eq!(
            m.rejection("a", "sa", "2026-12-18T12:00:30Z"),
            Some(TokenRejection::Revoked)
        );
        let fresh = m
            .issue_with_id("c", "sc", "2026-12-18T12:00:30Z", 900)
            .expect("issue");
        assert_eq!(fresh.generation, 1);
        assert!(m.validate("c", "sc", "2026-12-18T12:01:00Z").is_ok());
    }

    #[test]
    fn rotate_token_swaps_one_id_only() {
        let mut m = SessionManager::new();
        m.issue_with_id("old", "so", "2026-12-18T12:00:00Z", 900)
            .expect("issue");
        m.issue_with_id("other", "sx", "2026-12-18T12:00:00Z", 900)
            .expect("issue");
        let rotated = m
            .rotate_token("old", "2026-12-18T12:01:00Z")
            .expect("rotation");
        // The replacement is fresh (a full new TTL window from `now`).
        assert_eq!(rotated.expires_at, "2026-12-18T12:16:00Z");
        assert!(m.validate("old", "so", "2026-12-18T12:01:30Z").is_err());
        assert!(m
            .validate(
                rotated.token_id.as_str(),
                rotated.secret.as_str(),
                "2026-12-18T12:01:30Z"
            )
            .is_ok());
        assert!(m.validate("other", "sx", "2026-12-18T12:01:30Z").is_ok());
        // An unknown or already-revoked id rotates to nothing.
        assert!(m.rotate_token("ghost", "2026-12-18T12:02:00Z").is_none());
        m.revoke("other");
        assert!(m.rotate_token("other", "2026-12-18T12:02:00Z").is_none());
    }

    #[test]
    fn constant_time_compare_matches_plain_equality() {
        assert!(session_token_eq("abc", "abc"));
        assert!(!session_token_eq("abc", "abd"));
        assert!(!session_token_eq("abc", "abcd"));
        assert!(!session_token_eq("", "x"));
        assert!(session_token_eq("", ""));
    }

    #[test]
    fn bearer_forms_parse() {
        assert_eq!(parse_bearer(None), BearerForm::Missing);
        assert_eq!(parse_bearer(Some("")), BearerForm::Malformed);
        assert_eq!(parse_bearer(Some("bearer")), BearerForm::Malformed);
        assert_eq!(parse_bearer(Some("Basic abc")), BearerForm::Malformed);
        assert_eq!(parse_bearer(Some("Bearer  ")), BearerForm::Malformed);
        assert_eq!(parse_bearer(Some("bearer abc")), BearerForm::Master("abc"));
        assert_eq!(parse_bearer(Some("BEARER abc")), BearerForm::Master("abc"));
        // A session pair: a id starting `sess-` and a non-empty secret.
        assert_eq!(
            parse_bearer(Some("Bearer sess-abc:123")),
            BearerForm::Session {
                token_id: "sess-abc",
                secret: "123"
            }
        );
        // A non-sess id with a colon stays the master form (an
        // operator's master value may take any shape).
        assert_eq!(
            parse_bearer(Some("Bearer x:123")),
            BearerForm::Master("x:123")
        );
        // A session id with an empty secret is malformed, not master:
        // `sess-x:` would otherwise present an empty-comparison secret.
        assert_eq!(parse_bearer(Some("Bearer sess-x:")), BearerForm::Malformed);
    }

    #[test]
    fn rfc3339_round_trip() {
        // Known instants (verified against the Unix epoch):
        //   2026-12-18T12:00:00Z == 1_797_595_200
        //   2024-02-29T23:59:59Z == 1_709_251_199 (leap day)
        let secs = parse_rfc3339_utc_secs("2026-12-18T12:00:00Z").expect("parse");
        assert_eq!(secs, 1_797_595_200);
        assert_eq!(format_rfc3339_utc_secs(secs), "2026-12-18T12:00:00Z");
        assert_eq!(
            parse_rfc3339_utc_secs("2024-02-29T23:59:59Z"),
            Some(1_709_251_199)
        );
        assert_eq!(
            format_rfc3339_utc_secs(1_709_251_199),
            "2024-02-29T23:59:59Z"
        );
        // Fractional seconds parse and are ignored for whole-second math.
        assert_eq!(
            parse_rfc3339_utc_secs("2026-12-18T12:00:00.250Z"),
            Some(1_797_595_200)
        );
        // Rejections: garbage, missing Z, offset reinterpreted shapes —
        // the gate speaks one shape only.
        assert!(parse_rfc3339_utc_secs("not-a-time").is_none());
        assert!(parse_rfc3339_utc_secs("2026-12-18T12:00:00").is_none());
        assert!(parse_rfc3339_utc_secs("2026-12-18T12:00:00.5+00:00").is_none());
        assert!(parse_rfc3339_utc_secs("2026-12-18T12:00:00.5xZ").is_none());
    }

    #[test]
    fn migration_and_sandbox_policies() {
        let plan = migration_plan(
            &["/home/u/.config/spiral/cred.json".to_string()],
            true,
            false,
            7,
        );
        assert!(plan.is_clean());
        assert_eq!(plan.new_generation, 7);
        let dirty = migration_plan(&[], true, true, 7);
        assert!(!dirty.is_clean());

        assert!(sandbox_decide(CredentialAccessPath::SealedStore).permitted);
        assert!(!sandbox_decide(CredentialAccessPath::FileRead).permitted);
        assert!(!sandbox_decide(CredentialAccessPath::EnvLookup).permitted);
    }

    #[test]
    fn the_trait_gate_reports_a_stale_holder() {
        let mut store = MemoryCredentialStore::default();
        store.store("a", "secret-a").expect("store");
        let held = store.generation().expect("generation");
        assert!(store.generation_current(held).expect("current"));
        store.delete("a").expect("delete");
        // The stale holder must now re-read at the new generation.
        assert_eq!(
            store.generation_current(held),
            Ok(false),
            "a delete must invalidate the held generation"
        );
        assert_eq!(store.retrieve("a"), Ok(None), "the entry is gone");
    }

    #[test]
    fn the_cookie_is_bounded_and_attribute_fixed() {
        let cookie = session_cookie_set("sess-1", MAX_TTL_SECONDS);
        assert!(cookie.starts_with("spiral_session=sess-1;"));
        assert!(cookie.contains("HttpOnly; SameSite=Strict; Path=/"));
        assert!(cookie.ends_with("; Max-Age=900"));
        // A larger ask still lands on the cap.
        assert!(session_cookie_set("sess-2", 10_000_000).ends_with("; Max-Age=900"));
    }

    #[test]
    fn rendered_content_is_sandboxed() {
        let markup = "<script>alert(1)</script> & <b>run</b>";
        let wrapped = wrap_untrusted_html(markup);
        assert!(wrapped.starts_with("<iframe class=\"agent-sandbox\" sandbox=\"\""));
        assert!(wrapped.contains("csp=\"default-src &#39;none&#39;"));
        assert!(wrapped.contains("script-src &#39;none&#39;"));
        assert!(wrapped.contains("connect-src &#39;none&#39;"));
        assert!(wrapped.contains("frame-ancestors &#39;none&#39;"));
        // The body is escaped into the attribute — the markup never
        // executes, in the frame or outside it.
        assert!(wrapped.contains("&lt;script&gt;"));
        assert!(!wrapped.contains("<script>"));
        assert!(RENDER_SANDBOX_CSP.contains("script-src 'none'"));
        assert!(RENDER_SANDBOX_CSP.contains("connect-src 'none'"));
        assert!(RENDER_SANDBOX_CSP.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn untrusted_text_is_sanitized() {
        // Terminal escape sequences go inert; the visible text stays.
        assert_eq!(
            sanitize_untrusted_text("\u{1b}[31mRED\u{1b}[0m plain"),
            "RED plain"
        );
        assert_eq!(sanitize_untrusted_text("a\u{7f}b\u{8}c"), "abc");
        assert_eq!(sanitize_untrusted_text("line\nnew\ttab"), "line\nnew\ttab");
        assert_eq!(sanitize_untrusted_text(""), "");
    }
}

/// A plain in-memory implementation of [`CredentialStore`] — the pure
/// tests' store and the sealed store's semantic oracle. Every write
/// bumps the generation, every delete bumps it, retrieval returns the
/// stored value or nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryCredentialStore {
    entries: std::collections::BTreeMap<String, String>,
    generation: u64,
}

impl CredentialStore for MemoryCredentialStore {
    fn store(&mut self, key: &str, secret: &str) -> Result<(), CredentialStoreError> {
        self.entries.insert(key.to_string(), secret.to_string());
        self.bump();
        Ok(())
    }

    fn retrieve(&self, key: &str) -> Result<Option<String>, CredentialStoreError> {
        Ok(self.entries.get(key).cloned())
    }

    fn delete(&mut self, key: &str) -> Result<bool, CredentialStoreError> {
        let deleted = self.entries.remove(key).is_some();
        if deleted {
            self.bump();
        }
        Ok(deleted)
    }

    fn list_keys(&self) -> Result<Vec<String>, CredentialStoreError> {
        Ok(self.entries.keys().cloned().collect())
    }

    fn generation(&self) -> Result<u64, CredentialStoreError> {
        Ok(self.generation)
    }
}

impl MemoryCredentialStore {
    fn bump(&mut self) {
        self.generation += 1;
    }
}
