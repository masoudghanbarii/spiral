//! spiral-exec::credential_lifecycle — the runner fleet's credential
//! lifecycle manager (issue #214). The daemon's runners work against a
//! stored access/refresh credential pair; a long task can outlive the
//! startup credential and fail at publication after the code changes
//! already landed. This module owns the full cycle — storage, rotation
//! (elapsed time *and* proximity to expiry), refresh, resync after
//! transient failures, the publication gate — and the guards around
//! it: every failure is classified before the stored tokens change,
//! the logs and messages are token-free by construction, a read-only
//! repository cannot gain a write scope, and recovery never races an
//! in-flight tool call.
//!
//! The contracts, each one a regression test in
//! `tests/credential_lifecycle_tests.rs`:
//!
//! - rotation fires on the elapsed interval *or* when the remaining
//!   lifetime closes past [`EXPIRY_PROXIMITY_SECONDS`]
//!   ([`CredentialLifecycle::rotation_is_due`]); a successful rotation
//!   installs the new credential first and revokes the old one after —
//!   a failed rotation never destroys the working credential;
//! - refresh errors classify into exactly three buckets
//!   ([`classify_refresh_error`]): transient (DNS failure, connection
//!   reset, EOF on body read, 5xx), permanent (`invalid_grant`,
//!   revoked token, insufficient scope) and contention (another
//!   refresh attempt holds the credential). A transient error
//!   preserves the stored tokens and schedules a resync with
//!   exponential backoff ([`ResyncSchedule`]); a permanent one clears
//!   the credential and requires full re-authorization; an
//!   unclassified error also preserves (the anti-wipe default — an
//!   unreadable failure must never cost the stored tokens);
//! - the publication gate ([`CredentialLifecycle::ensure_for_publication`])
//!   answers before a pull request opens: a credential below
//!   [`PUBLISH_MIN_REMAINING_SECONDS`] is refreshed proactively, so a
//!   task that outlives its startup credential still publishes;
//! - the refresh budget ([`RefreshBudget`]) runs from the refresh
//!   sequence's own start, never from the task's elapsed time — a
//!   task that has run for a day still gets its full budget;
//! - every log line is built token-free and scrubbed again through
//!   the proxy's `redact`, and URLs are stripped of query parameters
//!   ([`strip_query`]) — no credential material reaches the log, a
//!   message or a URL;
//! - scope policy ([`renewal_scopes`], [`grant_within_boundary`]): a
//!   read-only repository's renewal keeps only read scopes; a
//!   write-only request is refused outright, an over-scoped grant is
//!   never accepted;
//! - event-kind discipline ([`StreamEventKind`]):
//!   [`CredentialLifecycle::on_run_event`] considers credential
//!   recovery only on tool-execution events — a reasoning or progress
//!   event inside the expiry window triggers nothing; recovery fires
//!   on the tool-execution event that actually needs the credential;
//! - distinct surfaces per category ([`RefreshFailure::label`],
//!   [`RefreshFailure::user_message`], [`RefreshFailure::to_attrs`]):
//!   the user reads `temporary refresh failure`, `permanent rejection`,
//!   `connection contention` — never one generic message;
//! - tool-execution integrity ([`ToolTracker`]): recovery during an
//!   in-flight tool call waits for it, or cancels it cleanly first —
//!   the tool's effect is never duplicated.
//!
//! External effects sit behind [`CredentialAuthority`] (ADR-0001 D2):
//! the tests' fakes script the responses, no test touches the network.
//! Time is a parameter everywhere, so the whole lifecycle is
//! deterministic under tests.

use serde_json::{Map, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::sync::Arc;

use crate::credproxy::redact;

// ------------------------------------------------------------ constants

/// The elapsed-time rotation trigger (issue #214, handoff 1): four
/// hours since the credential was stored or last rotated, it rotates
/// whatever its remaining lifetime — long-lived tokens stop
/// accumulating.
pub const ROTATION_INTERVAL_SECONDS: f64 = 4.0 * 3600.0;

/// The proximity-to-expiry trigger (issue #214, handoff 1): a rotation
/// is due when less than this much lifetime remains, whatever the
/// elapsed interval says.
pub const EXPIRY_PROXIMITY_SECONDS: f64 = 300.0;

/// The publication gate's threshold (issue #214, handoff 4): a pull
/// request must not open on a credential with less lifetime left than
/// this — the gate refreshes proactively first.
pub const PUBLISH_MIN_REMAINING_SECONDS: f64 = 120.0;

/// The refresh retry budget (issue #214, handoff 9): each refresh
/// sequence — a first try and its resync attempts — owns this much
/// time, measured from the sequence's own start. The task's elapsed
/// time is never subtracted from it.
pub const REFRESH_BUDGET_SECONDS: f64 = 45.0;

/// The resync backoff base (issue #214, handoff 3): the first retry
/// waits `base`, the second `2 * base`, the third `4 * base` …
pub const RESYNC_BASE_SECONDS: f64 = 2.0;

/// The resync backoff cap: no single wait exceeds this.
pub const RESYNC_CAP_SECONDS: f64 = 60.0;

/// The resync attempt bound (issue #214): past this many consecutive
/// transient failures the schedule gives up and reports — the runner
/// surfaces the persistent-refresh state instead of retrying forever.
pub const RESYNC_MAX_ATTEMPTS: u32 = 6;

/// The contention retry spacing (issue #214, handoff 2): a concurrent
/// refresh attempt waits this long and retries once — the other
/// holder's work is the recovery.
pub const CONTENTION_RETRY_SECONDS: f64 = 1.0;

// ------------------------------------------------------- scope policy

/// Why a scope request or grant was refused (issue #214, handoff 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRefusal {
    /// The request asked only for write scopes on a read-only
    /// repository — there is nothing to narrow down to.
    WriteOnlyRequest {
        /// The scopes the caller asked for, as the refusal reports.
        requested: Vec<String>,
    },
    /// The authority granted at least one scope the credential's
    /// boundary forbids; the grant was not accepted.
    OverGrant {
        /// The granted scopes, as the refusal reports.
        granted: Vec<String>,
    },
}

/// Is this scope outside a read-only credential's boundary (issue
/// #214, handoff 6)? A `write…` scope, or any scope that ends in
/// `:write`, is a write scope. Pure.
fn is_write_scope(scope: &str) -> bool {
    scope.starts_with("write") || scope.ends_with(":write")
}

/// The scopes a renewal may request (issue #214, handoff 6). A
/// read-only repository's renewal is narrowed to the read scopes —
/// any write scope is stripped before the wire — and an entirely
/// write-shaped request is refused before anything goes out. A
/// read-write repository's renewal passes through unchanged. Pure.
pub fn renewal_scopes(requested: &[String], read_only: bool) -> Result<Vec<String>, ScopeRefusal> {
    if !read_only {
        return Ok(requested.to_vec());
    }
    let kept: Vec<String> = requested
        .iter()
        .filter(|scope| !is_write_scope(scope))
        .cloned()
        .collect();
    if kept.is_empty() && !requested.is_empty() {
        Err(ScopeRefusal::WriteOnlyRequest {
            requested: requested.to_vec(),
        })
    } else {
        Ok(kept)
    }
}

/// Does a granted scope set pass the credential's boundary (issue
/// #214, handoff 6)? A read-only credential must never accept a write
/// scope, however the authority phrased the grant. Pure.
pub fn grant_within_boundary(granted: &[String], read_only: bool) -> Result<(), ScopeRefusal> {
    if !read_only {
        return Ok(());
    }
    if granted.iter().any(|scope| is_write_scope(scope)) {
        return Err(ScopeRefusal::OverGrant {
            granted: granted.to_vec(),
        });
    }
    Ok(())
}

// ------------------------------------------------- failure classification

/// Why a permanent rejection was decided (issue #214, handoff 2):
/// re-authorization is the recovery — retrying cannot help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermanentReason {
    /// The refresh grant is no longer accepted (`invalid_grant`).
    InvalidGrant,
    /// The credential's owner revoked it.
    Revoked,
    /// A read-only repository's boundary refused the scopes
    /// (insufficient scope).
    InsufficientScope,
}

impl PermanentReason {
    /// The reason's name, the structured `reason` field spans carry.
    pub fn name(self) -> &'static str {
        match self {
            PermanentReason::InvalidGrant => "invalid_grant",
            PermanentReason::Revoked => "revoked",
            PermanentReason::InsufficientScope => "insufficient_scope",
        }
    }
}

/// One credential-refresh failure, in exactly the issue's three
/// buckets (issue #214, handoff 2). The bucket decides what happens to
/// the stored tokens: transient and contention preserve them, a
/// permanent rejection clears them and requires re-authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshFailure {
    /// Retryable: a transport drop or a busy service. The stored
    /// tokens are preserved and a resync is scheduled.
    Transient {
        /// The one-line reason, a class name — never body or token material.
        reason: String,
    },
    /// The authority's verdict: the credential is no good. The stored
    /// tokens are cleared; the runner needs full re-authorization.
    Permanent {
        /// Which verdict it was.
        reason: PermanentReason,
    },
    /// Another refresh attempt already holds the credential. The
    /// stored tokens are preserved; this attempt loses without side
    /// effects.
    Contention,
}

impl RefreshFailure {
    /// The category's label (issue #214, handoff 8): the exact word
    /// the trace span carries and the dashboards aggregate by.
    pub fn label(&self) -> &'static str {
        match self {
            RefreshFailure::Transient { .. } => "transient_refresh_failure",
            RefreshFailure::Permanent { .. } => "permanent_rejection",
            RefreshFailure::Contention => "connection_contention",
        }
    }

    /// The user-facing message (issue #214, handoff 8): each category
    /// distinct, and every one says what the runner will do — no
    /// catch-all "refresh failed", and no advice that retry cannot
    /// help when the failure is actually transient.
    pub fn user_message(&self) -> String {
        match self {
            RefreshFailure::Transient { reason } => format!(
                "temporary refresh failure ({reason}): retrying helps; the stored credential \
                 is preserved and a resync is scheduled"
            ),
            RefreshFailure::Permanent { reason } => format!(
                "permanent {} rejection: retrying cannot help; re-authorization with a fresh \
                 sign-in is required",
                reason.name()
            ),
            RefreshFailure::Contention => {
                "connection contention: another refresh holds the credential; waiting for it, \
                 not duplicating the work"
                    .to_string()
            }
        }
    }

    /// The structured field set (issue #214, handoff 8) the trace-span
    /// emission merges into its span: the category label, the optional
    /// permanent reason, the redacted message and the HTTP status when
    /// one arrived.
    pub fn to_attrs(&self, message: &str, status: Option<u16>) -> Map<String, Value> {
        let mut attrs = Map::new();
        attrs.insert("category".into(), Value::String(self.label().into()));
        if let RefreshFailure::Permanent { reason } = self {
            attrs.insert("reason".into(), Value::String(reason.name().into()));
        }
        attrs.insert("message".into(), Value::String(message.to_string()));
        if let Some(status) = status {
            attrs.insert("status".into(), Value::from(status));
        }
        attrs
    }
}

/// The transient-failure fingerprints (issue #214, handoff 2): DNS
/// failures, connection resets, EOF on a body read — the transport's
/// vocabulary, matched case-insensitively. An unclassified message
/// defaults to transient: an unreadable failure must never wipe the
/// stored tokens (the anti-wipe default).
const TRANSIENT_MARKERS: [&str; 8] = [
    "dns",
    "resolve",
    "name or service not known",
    "connection reset",
    "reset by peer",
    "eof",
    "end of file",
    "broken pipe",
];

/// The permanent-failure fingerprints (issue #214, handoff 2): the
/// authority's OAuth vocabulary and the revocation words.
const PERMANENT_MARKERS: [(&str, PermanentReason); 6] = [
    ("invalid_grant", PermanentReason::InvalidGrant),
    ("revoked token", PermanentReason::Revoked),
    ("token revoked", PermanentReason::Revoked),
    ("token was revoked", PermanentReason::Revoked),
    ("credential revoked", PermanentReason::Revoked),
    ("insufficient_scope", PermanentReason::InsufficientScope),
];

/// Classify one credential-refresh failure (issue #214, handoff 2),
/// from the status code the authority answered with (when it answered)
/// and its body text. Order: HTTP verdicts first, then the permanent
/// markers, then the transient markers — a permanent marker wins over
/// a transient one in the same body, because re-authorization is the
/// safe answer to a mixed signal. Pure.
pub fn classify_refresh_error(message: &str, status: Option<u16>) -> RefreshFailure {
    let folded = message.to_lowercase();
    if status == Some(409) || folded.contains("already in progress") {
        return RefreshFailure::Contention;
    }
    if status == Some(429) {
        return RefreshFailure::Transient {
            reason: "throttled".to_string(),
        };
    }
    if let Some(status) = status {
        if (500..600).contains(&status) {
            return RefreshFailure::Transient {
                reason: format!("server error {status}"),
            };
        }
        if status == 401 {
            return RefreshFailure::Permanent {
                reason: PermanentReason::InvalidGrant,
            };
        }
        if status == 403 {
            return RefreshFailure::Permanent {
                reason: PermanentReason::InsufficientScope,
            };
        }
    }
    for (marker, reason) in PERMANENT_MARKERS {
        if folded.contains(marker) {
            return RefreshFailure::Permanent { reason };
        }
    }
    for marker in TRANSIENT_MARKERS {
        if folded.contains(marker) {
            return RefreshFailure::Transient {
                reason: marker.to_string(),
            };
        }
    }
    RefreshFailure::Transient {
        reason: "unclassified transport failure".to_string(),
    }
}

// ------------------------------------------------------ resync schedule

/// The resync scheduler's state (issue #214, handoff 3): how many
/// transient failures the current sequence absorbed and when the next
/// attempt is due. Time is a parameter; the waits are exponential and
/// never re-zero the stored tokens.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ResyncSchedule {
    /// The transient failures this sequence absorbed so far.
    pub attempts: u32,
    /// The epoch second the next attempt is due at; `f64::INFINITY`
    /// when the sequence is exhausted or nothing is scheduled.
    pub next_attempt_at: f64,
}

impl ResyncSchedule {
    /// Record one more transient failure at `now`: the next attempt
    /// waits [`resync_backoff`] again. Past [`RESYNC_MAX_ATTEMPTS`]
    /// the sequence is exhausted and reports `f64::INFINITY` — the
    /// runner surfaces the persistent state instead of retrying
    /// forever.
    pub fn defer(&mut self, now: f64) {
        self.attempts += 1;
        if self.attempts >= RESYNC_MAX_ATTEMPTS {
            self.next_attempt_at = f64::INFINITY;
            return;
        }
        self.next_attempt_at = now + resync_backoff(self.attempts);
    }

    /// Is the scheduled attempt due at `now`? `false` when nothing is
    /// scheduled. Pure.
    pub fn due(&self, now: f64) -> bool {
        self.next_attempt_at.is_finite() && now >= self.next_attempt_at
    }

    /// The sequence succeeded (a refresh landed): the schedule clears.
    pub fn clear(&mut self) {
        self.attempts = 0;
        self.next_attempt_at = f64::INFINITY;
    }
}

/// The wait the retry after `failures_so_far` transient failures
/// takes, in seconds — exponential from [`RESYNC_BASE_SECONDS`]
/// (2, 4, 8, 16, …), capped at [`RESYNC_CAP_SECONDS`]. Pure and public
/// so the tests pin the sequence.
pub fn resync_backoff(failures_so_far: u32) -> f64 {
    let shift = failures_so_far.saturating_sub(1).min(6);
    (RESYNC_BASE_SECONDS * (1u64 << shift) as f64).min(RESYNC_CAP_SECONDS)
}

// ------------------------------------------------------- refresh budget

/// The refresh retry budget (issue #214, handoff 9): one sequence — a
/// first try plus its resync attempts — owns [`REFRESH_BUDGET_SECONDS`]
/// from *its own* start. A task that has been running for hours must
/// not have its budget consumed by that age, and the budget must not
/// borrow the task's remaining time — the two clocks are independent.
/// Time is a parameter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RefreshBudget {
    /// The epoch second the sequence started at (the first attempt).
    pub started_at: f64,
    /// The budget's total length, in seconds.
    pub limit_seconds: f64,
}

impl RefreshBudget {
    /// A fresh budget for the sequence starting at `at` — the task's
    /// elapsed time never enters here.
    pub fn starting(at: f64) -> RefreshBudget {
        RefreshBudget {
            started_at: at,
            limit_seconds: REFRESH_BUDGET_SECONDS,
        }
    }

    /// The budget's remaining seconds at `now`, in the range `[0,
    /// limit]`. Pure.
    pub fn remaining(&self, now: f64) -> f64 {
        (self.limit_seconds - (now - self.started_at).max(0.0)).clamp(0.0, self.limit_seconds)
    }

    /// Is the budget exhausted at `now`? Pure.
    pub fn exhausted(&self, now: f64) -> bool {
        self.remaining(now) <= 0.0
    }
}

// ---------------------------------------------------------- event kinds

/// What a run's event was, as the credential path must see it (issue
/// #214, handoff 7): reasoning and progress events are narration with
/// no side effects, a tool-execution event actually does something.
/// The distinction decides whether credential recovery may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEventKind {
    /// The model's thinking — narration only.
    Reasoning,
    /// Progress narration — narration only.
    Progress,
    /// A tool call executed — the only kind credential recovery
    /// considers.
    ToolExecution,
}

impl StreamEventKind {
    /// One event kind by the transcript's `type` word (issue #214,
    /// handoff 7): `reasoning`/`thinking` are reasoning,
    /// `progress`/`status` are progress, `tool_use`/`tool_execution`/
    /// `tool_call` are tool execution; `None` for anything else.
    pub fn parse(word: &str) -> Option<StreamEventKind> {
        match word {
            "reasoning" | "thinking" => Some(StreamEventKind::Reasoning),
            "progress" | "status" => Some(StreamEventKind::Progress),
            "tool_use" | "tool_execution" | "tool_call" | "tool" => {
                Some(StreamEventKind::ToolExecution)
            }
            _ => None,
        }
    }

    /// The kind's canonical name.
    pub fn name(self) -> &'static str {
        match self {
            StreamEventKind::Reasoning => "reasoning",
            StreamEventKind::Progress => "progress",
            StreamEventKind::ToolExecution => "tool_execution",
        }
    }

    /// Does this kind trigger credential recovery (issue #214,
    /// handoff 7)? Only tool execution does — equating any narration
    /// event with tool execution silently skips safe recovery.
    /// Pure.
    pub fn triggers_credential_recovery(self) -> bool {
        matches!(self, StreamEventKind::ToolExecution)
    }
}

// ---------------------------------------------------------- tool tracker

/// A tool call's lifecycle state, as the tracker holds it (issue #214,
/// handoff 10): nothing is in flight, a call is running, or a call was
/// cancelled cleanly by the recovery path (the executor honours the
/// cancellation and never re-runs the call's body).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ToolState {
    /// Nothing is running.
    #[default]
    Idle,
    /// A call is in flight: recovery must wait.
    Running { id: u64 },
    /// A call was cancelled cleanly: its unverified result is
    /// discarded and recovery may proceed.
    Cancelled { id: u64 },
}

/// The in-flight tool tracker (issue #214, handoff 10): credential
/// recovery during a tool call must wait for the call or cancel it
/// cleanly — never retry the call while its previous effect is still
/// possible, never duplicate the tool's external side effect.
#[derive(Debug, Default)]
pub struct ToolTracker {
    state: ToolState,
    next_id: u64,
}

impl ToolTracker {
    /// A tool call started: the tracker holds it.
    pub fn begin(&mut self) -> u64 {
        self.next_id += 1;
        self.state = ToolState::Running { id: self.next_id };
        self.next_id
    }

    /// The tool call completed. `true` when the call ran to
    /// completion and its result may be committed; `false` when the
    /// call had been cancelled — its result must be discarded, not
    /// committed — the recovery path cannot verify the effect landed
    /// once.
    pub fn complete(&mut self, id: u64) -> bool {
        match self.state {
            ToolState::Running { id: held } if held == id => {
                self.state = ToolState::Idle;
                true
            }
            ToolState::Cancelled { id: held } if held == id => {
                self.state = ToolState::Idle;
                false
            }
            _ => false,
        }
    }

    /// Cancel the in-flight call cleanly (issue #214, handoff 10): the
    /// executor honours the flag and stops the call without retrying
    /// it. `false` when nothing is in flight.
    pub fn cancel_inflight(&mut self) -> bool {
        match self.state {
            ToolState::Running { id } => {
                self.state = ToolState::Cancelled { id };
                true
            }
            _ => false,
        }
    }

    /// Is a tool call in flight right now? Pure.
    pub fn anything_in_flight(&self) -> bool {
        matches!(self.state, ToolState::Running { .. })
    }

    /// The recovery gate's answer to this tracker's state. Pure by
    /// construction — it reads, it changes nothing.
    pub fn decision(&self) -> RecoveryDecision {
        match self.state {
            ToolState::Idle => RecoveryDecision::Proceed,
            ToolState::Running { .. } => RecoveryDecision::Wait,
            ToolState::Cancelled { .. } => RecoveryDecision::CancelledCallDiscardAndProceed,
        }
    }
}

/// What credential recovery may do right now (issue #214, handoff 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// Nothing is in flight: recovery may run.
    Proceed,
    /// A tool call is in flight: wait for it — retrying now could
    /// duplicate its external side effect.
    Wait,
    /// A tool call was cancelled cleanly: discard its unverified
    /// result and proceed with recovery.
    CancelledCallDiscardAndProceed,
}

// ----------------------------------------------------------- authorities

/// One authority rejection (issue #214): the status code the authority
/// answered with (`0` when no answer arrived) and the body. The body
/// is the classifier's input, never a message's — the surfaces a human
/// sees are built from the class, not the body, so no token and no
/// provider page can travel out of a rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityReject {
    /// The HTTP status the authority answered with (`0`: none).
    pub status: u16,
    /// The (raw) response body.
    pub body: String,
}

/// One authority grant: the new access and refresh tokens, their
/// expiry and the granted scopes.
#[derive(Debug, Clone, PartialEq)]
pub struct IssuedGrant {
    /// The new access token.
    pub access: String,
    /// The new refresh token.
    pub refresh: String,
    /// When the access token expires (epoch seconds).
    pub expires_at: f64,
    /// The scopes the grant carries.
    pub scopes: Vec<String>,
}

/// The credential authority (issue #214, ADR-0001 D2): issue, refresh,
/// revoke. The shipped implementation speaks HTTP to the token
/// endpoint; the tests script fakes, so no test touches the network.
pub trait CredentialAuthority: Send + Sync {
    /// Issue a brand-new credential for `runner` with `scopes`.
    fn issue(&self, runner: &str, scopes: &[String]) -> Result<IssuedGrant, AuthorityReject>;
    /// Exchange the refresh grant for a renewed credential.
    fn refresh(
        &self,
        runner: &str,
        refresh: &str,
        scopes: &[String],
    ) -> Result<IssuedGrant, AuthorityReject>;
    /// Revoke one access token (issue #214, handoff 1: rotation
    /// revokes the old credential after the new one is installed).
    fn revoke(&self, runner: &str, access: &str) -> Result<(), AuthorityReject>;
}

// ------------------------------------------------------------------ log

/// One lifecycle log entry (issue #214, handoff 5): the line is built
/// token-free and scrubbed through the proxy's `redact` against every
/// secret the manager has ever held, so no credential material
/// reaches the log or the trace.
#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    /// The epoch second the entry was written at.
    pub at: f64,
    /// The redacted line.
    pub line: String,
}

/// The lifecycle manager's config (issue #214): the knobs that are the
/// caller's, passed as values rather than read from an env.
#[derive(Debug, Clone)]
pub struct LifecycleConfig {
    /// The runner identity the credentials belong to.
    pub runner: String,
    /// The scopes rotations and refreshes request.
    pub scopes: Vec<String>,
    /// Is the credential's repository read-only (issue #214, handoff
    /// 6)? A read-only credential's renewals never carry or accept a
    /// write scope.
    pub read_only: bool,
}

impl LifecycleConfig {
    /// The config for a read-write `runner` requesting `scopes`.
    pub fn read_write(runner: impl Into<String>, scopes: &[&str]) -> LifecycleConfig {
        LifecycleConfig {
            runner: runner.into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            read_only: false,
        }
    }

    /// The config for a read-only `runner`: renewal requests only
    /// read scopes ([`renewal_scopes`] narrows, [`grant_within_boundary`]
    /// guards).
    pub fn read_only(runner: impl Into<String>, scopes: &[&str]) -> LifecycleConfig {
        LifecycleConfig {
            runner: runner.into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            read_only: true,
        }
    }
}

/// The stored credential pair (issue #214): the secrets live here and
/// nowhere else, the lifetime and the scope boundary ride alongside.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCredential {
    /// The access token (secret; never leaves this module's struct).
    pub access: String,
    /// The refresh token (secret).
    pub refresh: String,
    /// When the access token expires (epoch seconds).
    pub expires_at: f64,
    /// The access token's scopes.
    pub scopes: Vec<String>,
}

/// What happened when the manager rotated (issue #214, handoff 1).
#[derive(Debug, Clone, PartialEq)]
pub enum RotationOutcome {
    /// A new credential was installed and the old token revoked.
    Rotated {
        /// The remaining lifetime after the rotation (seconds).
        remaining_after: f64,
    },
    /// Rotation was not due — nothing ran.
    NotDue,
    /// Rotation was due but the authority refused; the working
    /// credential is preserved (a failed rotation never destroys it).
    Refused {
        /// The classification of the refusal.
        class: RefreshFailure,
    },
    /// Rotation was due but the scope policy refused — the boundary
    /// keeps the working credential (issue #214, handoff 6).
    RefusedByBoundary {
        /// The scope policy's refusal.
        refusal: ScopeRefusal,
    },
}

/// What happened when the manager refreshed, by category (issue #214,
/// handoffs 2 and 3).
#[derive(Debug, Clone, PartialEq)]
pub enum RefreshOutcome {
    /// The stored tokens were replaced with the renewed grant.
    Renewed {
        /// The remaining lifetime after the renewal (seconds).
        remaining_after: f64,
    },
    /// A transient failure: the stored tokens are preserved (issue
    /// #214 — a momentary network blip never wipes them) and a resync
    /// is scheduled.
    PreservedAwaitingResync {
        /// When the next attempt is due (epoch seconds).
        next_attempt_at: f64,
    },
    /// A permanent failure: the stored tokens are cleared and the
    /// manager sits in re-authorization-required state.
    ReauthorizationRequired,
    /// Another refresh attempt holds the credential: tokens
    /// preserved, nothing wiped.
    Contention,
}

/// The publication gate's answer (issue #214, handoff 4): what a
/// run's publication step may do with the credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationCredential {
    /// The credential outlives the gate's threshold, as stored.
    Current,
    /// Proactively refreshed in the gate: publish with the renewal.
    Refreshed,
    /// No credential to publish with — a refresh did not land (a
    /// resync is scheduled, or the permanent path wants a fresh
    /// sign-in). Publication must not open.
    Unusable,
}

/// What `on_run_event` decided (issue #214, handoff 7): the
/// event-kind discipline, as the run loop reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAction {
    /// Narration only — no credential recovery was considered.
    None,
    /// A tool-execution event passed the gate; nothing needed doing.
    Observed,
    /// A tool-execution event found the credential below the
    /// expiry threshold and refreshed it proactively.
    ProactivelyRefreshed,
    /// A tool-execution event could not refresh.
    RecoveryFailed,
}

/// The runner fleet's credential lifecycle manager (issue #214): it
/// stores, rotates and refreshes one runner's credential pair, owns
/// the failure classification and the resync schedule, and holds the
/// token-free log. The clock is a parameter on every step; the
/// authority is injectable.
pub struct CredentialLifecycle {
    /// The caller's knobs.
    config: LifecycleConfig,
    /// The credential authority (issue/refresh/revoke).
    authority: Arc<dyn CredentialAuthority>,
    /// The stored pair, `None` after a permanent failure cleared it.
    credential: Option<StoredCredential>,
    /// Rotation bookkeeping: the epoch second of the last successful
    /// rotation (or the initial store).
    last_rotation_at: Option<f64>,
    /// The resync schedule for transient failures.
    resync: ResyncSchedule,
    /// This sequence's refresh budget (opens with each first try).
    budget: Option<RefreshBudget>,
    /// The in-flight tool tracker (issue #214, handoff 10).
    tools: ToolTracker,
    /// The token-free log (issue #214, handoff 5).
    log: Vec<LogEntry>,
    /// Every secret ever seen, for the redaction pass.
    secrets: Vec<String>,
}

impl CredentialLifecycle {
    /// A manager over `authority` with `config`.
    pub fn new(config: LifecycleConfig, authority: Arc<dyn CredentialAuthority>) -> Self {
        CredentialLifecycle {
            config,
            authority,
            credential: None,
            last_rotation_at: None,
            resync: ResyncSchedule::default(),
            budget: None,
            tools: ToolTracker::default(),
            log: Vec::new(),
            secrets: Vec::new(),
        }
    }

    /// Store the run's startup credential (issue #214: "startup
    /// credentials expiring during long-running tasks"). The scope
    /// policy narrows the stored scopes at once for a read-only
    /// repository — a write-only request dies at the doorstep, not
    /// after a rotation failed.
    pub fn store(
        &mut self,
        access: impl Into<String>,
        refresh: impl Into<String>,
        expires_at: f64,
        now: f64,
    ) -> Result<(), ScopeRefusal> {
        let scopes = renewal_scopes(&self.config.scopes, self.config.read_only)?;
        let access = access.into();
        let refresh = refresh.into();
        self.secrets.push(access.clone());
        self.secrets.push(refresh.clone());
        self.credential = Some(StoredCredential {
            access,
            refresh,
            expires_at,
            scopes,
        });
        self.last_rotation_at = Some(now);
        self.note(now, "credential stored for the runner");
        Ok(())
    }

    /// The stored credential's remaining lifetime at `now` (seconds);
    /// `None` when nothing is stored. Pure.
    pub fn remaining(&self, now: f64) -> Option<f64> {
        self.credential.as_ref().map(|cred| cred.expires_at - now)
    }

    /// The stored pair — the proxy lease path's one caller that must
    /// hand the concrete access token to its consumer.
    pub fn stored(&self) -> Option<&StoredCredential> {
        self.credential.as_ref()
    }

    /// Is the credential's repository read-only (issue #214, handoff
    /// 6)? Pure.
    pub fn read_only(&self) -> bool {
        self.config.read_only
    }

    /// The redacted log (issue #214, handoff 5).
    pub fn log(&self) -> &[LogEntry] {
        &self.log
    }

    /// The resync schedule's view (the fleet dashboard's
    /// persistent-refresh read).
    pub fn resync(&self) -> ResyncSchedule {
        self.resync
    }

    /// Whether the current state wants full re-authorization (the
    /// permanent path's read).
    pub fn reauthorization_required(&self) -> bool {
        self.credential.is_none()
    }

    /// The in-flight tool tracker, for the run loop's own reads.
    pub fn tools(&self) -> &ToolTracker {
        &self.tools
    }

    /// A tool call started in the fleet's run (issue #214, handoff
    /// 10): the tracker holds it while its external effect is
    /// possible.
    pub fn on_tool_begin(&mut self) -> u64 {
        self.tools.begin()
    }

    /// A tool call completed: `false` when the call had been
    /// cancelled clean — its result must be discarded, not committed
    /// (the effect is never verified to have landed exactly once).
    pub fn on_tool_complete(&mut self, id: u64) -> bool {
        self.tools.complete(id)
    }

    /// Cancel the in-flight tool call cleanly (issue #214, handoff
    /// 10) — the recovery path's answer to "the call must not be
    /// retried while its effect is still possible".
    pub fn cancel_inflight_tool(&mut self) -> bool {
        self.tools.cancel_inflight()
    }

    /// The recovery gate's answer (issue #214, handoff 10). The caller
    /// re-asks after the in-flight call completes — or cancels it
    /// cleanly first — and then retries: the tool's effect is never
    /// duplicated.
    pub fn recovery_decision(&self) -> RecoveryDecision {
        self.tools.decision()
    }

    /// Append a redacted log entry (issue #214, handoff 5): the line
    /// is built token-free, then scrubbed against every secret the
    /// manager holds — belt and braces, so an interpolation mistake
    /// cannot leak a token.
    fn note(&mut self, at: f64, line: &str) {
        let line = redact(line, &self.secrets);
        self.log.push(LogEntry { at, line });
    }

    /// The run loop's context line, piped into the token-free log
    /// (issue #214, handoff 5): callers narrate what happened around
    /// the credential — a fetched URL, a proxy hop — and the line is
    /// scrubbed against every secret the manager holds before it
    /// lands, with any URL's query parameters stripped. Whatever the
    /// caller interpolates, no credential material survives here.
    pub fn log_line(&mut self, now: f64, line: &str) {
        let scrubbed = strip_query(&redact(line, &self.secrets));
        self.log.push(LogEntry {
            at: now,
            line: scrubbed,
        });
    }

    /// Is a rotation due at `now` (issue #214, handoff 1)? Two
    /// triggers: the elapsed interval since the last rotation, or the
    /// remaining lifetime closing within
    /// [`EXPIRY_PROXIMITY_SECONDS`]. With nothing stored and nothing
    /// recorded there is nothing to trigger on. Pure.
    pub fn rotation_is_due(&self, now: f64) -> bool {
        let elapsed = self
            .last_rotation_at
            .is_some_and(|at| now - at >= ROTATION_INTERVAL_SECONDS);
        let proximate = self
            .remaining(now)
            .is_some_and(|remaining| remaining <= EXPIRY_PROXIMITY_SECONDS);
        elapsed || proximate
    }

    /// Rotate now, whatever the due point says (issue #214, handoff
    /// 1): issue a new credential, install it, and only then revoke
    /// the old access token — the new pair never depends on the old,
    /// and a failed rotation leaves the working pair in place.
    pub fn rotate(&mut self, now: f64) -> RotationOutcome {
        if !self.rotation_is_due(now) {
            return RotationOutcome::NotDue;
        }
        // The requested scopes respect the boundary before the wire
        // (issue #214, handoff 6).
        let scopes = match renewal_scopes(&self.config.scopes, self.config.read_only) {
            Ok(scopes) => scopes,
            Err(refusal) => {
                self.note(
                    now,
                    "rotation refused: the request left the read-only scope boundary",
                );
                return RotationOutcome::RefusedByBoundary { refusal };
            }
        };
        let grant = match self.authority.issue(&self.config.runner, &scopes) {
            Ok(grant) => grant,
            Err(reject) => {
                let class = classify_refresh_error(&reject.body, nonzero(reject.status));
                self.note(now, &format!("rotation refused: {}", class.label()));
                return RotationOutcome::Refused { class };
            }
        };
        if grant_within_boundary(&grant.scopes, self.config.read_only).is_err() {
            // The authority tried to hand the runner write scopes it
            // must not hold: the grant is refused, the working pair
            // stays (issue #214, handoff 6).
            self.note(
                now,
                "rotation refused: the granted scope left the read-only boundary",
            );
            return RotationOutcome::RefusedByBoundary {
                refusal: ScopeRefusal::OverGrant {
                    granted: grant.scopes.clone(),
                },
            };
        }
        let old_access = self.credential.as_ref().map(|cred| cred.access.clone());
        let remaining_after = grant.expires_at - now;
        self.secrets.push(grant.access.clone());
        self.secrets.push(grant.refresh.clone());
        self.credential = Some(StoredCredential {
            access: grant.access.clone(),
            refresh: grant.refresh.clone(),
            expires_at: grant.expires_at,
            scopes: grant.scopes.clone(),
        });
        self.last_rotation_at = Some(now);
        // The old credential is revoked after the new one is installed
        // (issue #214, handoff 1): a revoke failure does not
        // un-install the new pair — it is logged for the next tick's
        // revoke retry.
        if let Some(old_access) = old_access {
            match self.authority.revoke(&self.config.runner, &old_access) {
                Ok(()) => self.note(now, "the old credential was revoked after the rotation"),
                Err(reject) => self.note(
                    now,
                    &format!(
                        "the old credential's revoke failed (status {}); the new pair is live \
                         and a revoke retry is due",
                        reject.status
                    ),
                ),
            }
        }
        self.note(now, "the credential was rotated");
        RotationOutcome::Rotated { remaining_after }
    }

    /// The tick (issue #214): rotation when due, then a resync
    /// attempt when due.
    pub fn tick(&mut self, now: f64) {
        if self.rotation_is_due(now) {
            self.rotate(now);
        }
        if self.resync.due(now) {
            self.resync_attempt(now);
        }
    }

    /// Refresh the credential at `now` (issue #214, handoffs 2 and
    /// 3): classify the authority's answer, spend the bucket's action
    /// on exactly the stored tokens, keep the log token-free.
    pub fn refresh(&mut self, now: f64) -> RefreshOutcome {
        // A read-only repository's refresh requests only its boundary's
        // scopes (issue #214, handoff 6).
        let scopes = match renewal_scopes(&self.config.scopes, self.config.read_only) {
            Ok(scopes) => scopes,
            Err(_) => {
                self.note(
                    now,
                    "refresh refused: the request left the read-only scope boundary",
                );
                return RefreshOutcome::ReauthorizationRequired;
            }
        };
        let Some(cred) = self.credential.clone() else {
            self.note(
                now,
                "refresh refused: nothing stored — re-authorization is required",
            );
            return RefreshOutcome::ReauthorizationRequired;
        };
        // The budget opens with the sequence's first try (issue #214,
        // handoff 9): from `now`, never from the task's start.
        if !self.resync.due(now) && self.budget.is_none() {
            self.budget = Some(RefreshBudget::starting(now));
        }
        match self
            .authority
            .refresh(&self.config.runner, &cred.refresh, &scopes)
        {
            Ok(grant) => {
                // The grant is only accepted within the boundary
                // (issue #214, handoff 6); an over-grant is kept out
                // and the stored pair stays.
                if grant_within_boundary(&grant.scopes, self.config.read_only).is_err() {
                    self.note(
                        now,
                        "refresh refused: the granted scope left the read-only boundary; the \
                         stored pair is preserved",
                    );
                    return RefreshOutcome::ReauthorizationRequired;
                }
                self.install(grant, now, "the credential was refreshed");
                RefreshOutcome::Renewed {
                    remaining_after: self.remaining(now).unwrap_or(0.0),
                }
            }
            Err(reject) => {
                let class = classify_refresh_error(&reject.body, nonzero(reject.status));
                self.apply_failure(now, class)
            }
        }
    }

    /// Spend one classified failure (issue #214, handoffs 2 and 3) on
    /// the stored tokens, the schedule and the log.
    fn apply_failure(&mut self, now: f64, class: RefreshFailure) -> RefreshOutcome {
        match &class {
            RefreshFailure::Transient { .. } => {
                // The stored tokens stand (issue #214: a momentary
                // network blip must never wipe them); the resync is
                // scheduled with exponential backoff.
                self.resync.defer(now);
                let next = self.resync.next_attempt_at;
                self.note(
                    now,
                    &format!(
                        "{} — the stored pair is preserved; resync scheduled",
                        class.label()
                    ),
                );
                RefreshOutcome::PreservedAwaitingResync {
                    next_attempt_at: next,
                }
            }
            RefreshFailure::Permanent { .. } => {
                // The authority's verdict: the pair is cleared and full
                // re-authorization is required.
                self.credential = None;
                self.resync.clear();
                self.budget = None;
                self.note(
                    now,
                    &format!("{} — re-authorization is required", class.label()),
                );
                RefreshOutcome::ReauthorizationRequired
            }
            RefreshFailure::Contention => {
                // The other holder is refreshing; this attempt loses
                // without side effects and retries shortly.
                self.resync.next_attempt_at = now + CONTENTION_RETRY_SECONDS;
                self.note(now, &format!("{} — waiting for the holder", class.label()));
                RefreshOutcome::Contention
            }
        }
    }

    /// Install one grant as the stored pair and log it redacted.
    fn install(&mut self, grant: IssuedGrant, now: f64, line: &str) {
        self.secrets.push(grant.access.clone());
        self.secrets.push(grant.refresh.clone());
        self.credential = Some(StoredCredential {
            access: grant.access.clone(),
            refresh: grant.refresh.clone(),
            expires_at: grant.expires_at,
            scopes: grant.scopes.clone(),
        });
        self.resync.clear();
        self.budget = None;
        self.note(now, line);
    }

    /// One scheduled resync attempt (issue #214, handoff 3): a
    /// transient failure that keeps the sequence alive defers again —
    /// with the budget still independent of the task's age; a renewed
    /// or permanent answer moves the state on.
    fn resync_attempt(&mut self, now: f64) {
        let Some(cred) = self.credential.clone() else {
            self.note(now, "resync dropped: nothing stored");
            self.resync.clear();
            return;
        };
        // The sequence's own budget: when it ran out, a fresh one
        // starts from now (issue #214, handoff 9) — the task's age
        // never enters either budget.
        let budget = self.budget.unwrap_or_else(|| RefreshBudget::starting(now));
        if budget.exhausted(now) {
            self.budget = Some(RefreshBudget::starting(now));
        }
        let scopes = renewal_scopes(&self.config.scopes, self.config.read_only)
            .unwrap_or_else(|_| Vec::new());
        match self
            .authority
            .refresh(&self.config.runner, &cred.refresh, &scopes)
        {
            Ok(grant) => {
                if grant_within_boundary(&grant.scopes, self.config.read_only).is_err() {
                    self.note(
                        now,
                        "resync refused: the granted scope left the read-only boundary",
                    );
                    self.credential = None;
                    self.note(now, "permanent_rejection — re-authorization is required");
                    return;
                }
                self.install(
                    grant,
                    now,
                    "the credential was refreshed (resync recovered)",
                );
            }
            Err(reject) => {
                let class = classify_refresh_error(&reject.body, nonzero(reject.status));
                self.apply_failure(now, class);
            }
        }
    }

    /// The publication gate (issue #214, handoff 4): answer what a
    /// pull request may open on. A credential with more lifetime than
    /// [`PUBLISH_MIN_REMAINING_SECONDS`] stands; below the threshold —
    /// or expired, the startup credential dying mid-task — the gate
    /// refreshes proactively, so the task's publication still lands.
    pub fn ensure_for_publication(&mut self, now: f64) -> PublicationCredential {
        let Some(remaining) = self.remaining(now) else {
            self.note(
                now,
                "publication gate: nothing stored — re-authorization is required",
            );
            return PublicationCredential::Unusable;
        };
        if remaining > PUBLISH_MIN_REMAINING_SECONDS {
            self.note(now, "publication gate: the credential stands");
            return PublicationCredential::Current;
        }
        self.note(
            now,
            &format!(
                "publication gate: {:.0}s remain, below the threshold — refreshing proactively",
                remaining.max(0.0)
            ),
        );
        match self.refresh(now) {
            RefreshOutcome::Renewed { .. } => PublicationCredential::Refreshed,
            // A transient miss keeps the stored tokens and the
            // resync; publication stays closed until a tick lands
            // the renewal.
            _ => PublicationCredential::Unusable,
        }
    }

    /// The run event's credential side (issue #214, handoff 7): only a
    /// tool-execution event considers recovery; a reasoning or
    /// progress event inside the expiry window triggers nothing.
    pub fn on_run_event(&mut self, kind_word: &str, now: f64) -> EventAction {
        let Some(kind) = StreamEventKind::parse(kind_word) else {
            return EventAction::None;
        };
        if !kind.triggers_credential_recovery() {
            return EventAction::None;
        }
        // A tool-execution event that needs the credential: the expiry
        // check runs here, before the call's effect is possible.
        let Some(remaining) = self.remaining(now) else {
            return EventAction::RecoveryFailed;
        };
        if remaining > EXPIRY_PROXIMITY_SECONDS {
            self.note(
                now,
                &format!("{} event observed: the credential stands", kind.name()),
            );
            return EventAction::Observed;
        }
        match self.refresh(now) {
            RefreshOutcome::Renewed { .. } => EventAction::ProactivelyRefreshed,
            _ => EventAction::RecoveryFailed,
        }
    }
}

/// Strip a URL's query parameters (issue #214, handoff 5: credentials
/// never travel in a URL — `?access_token=…` in any surfaced text
/// dies here). Pure.
pub fn strip_query(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => base.to_string(),
        None => url.to_string(),
    }
}

/// An authority status of `0` means "no answer arrived" — no verdict —
/// so the classifier must judge by the body alone. Pure.
fn nonzero(status: u16) -> Option<u16> {
    (status != 0).then_some(status)
}

// --------------------------------------------------------------- spans

/// A fleet-level `credential_refresh` span (issue #214, handoff 8):
/// the category label, the optional permanent reason, the redacted
/// message and the status code as structured `attrs` — the trace
/// store's per-failure surface, and never a byte of token material.
/// Time, identity and factory version are the caller's.
pub fn credential_span(item: &ItemRef, failure: &RefreshFailure, ts: &str, factory: &str) -> Span {
    let attrs = failure.to_attrs(&failure.user_message(), None);
    Span::new(
        span_id(
            "spiral",
            &format!("credential_refresh|{ts}|{}", failure.label()),
        ),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        "credential_refresh",
        "spiral",
        factory,
        attrs,
    )
}
