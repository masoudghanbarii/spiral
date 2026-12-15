//! spiral_core::sync — the durable Git sync source (issue #182).
//!
//! Spiral observes GitHub through webhooks and bounded polling; neither is
//! durable by itself. This module is the pure half of the sync source: the
//! **versioned record** every configured Git binding carries (schema,
//! generation counter, event-log cursor, credential reference by key id,
//! service-actor registry), the **durable inbox**'s rows and coalescing, the
//! **claim/generation fencing** of sync attempts, the pure **lock-order**
//! assertion, and the **reconciliation** bounds and classification that
//! recover open PR rows after downtime. The file side lives in
//! `spiral_store::sync`, the pass edge in `spiral-exec`'s reconcile module —
//! nothing here does I/O, touches a clock or spawns (ADR-0001 D2); time
//! arrives as epoch-second parameters and the Git host's answers as data.
//!
//! The contracts of the issue, as types:
//!
//!   - [`SyncSource`] — the versioned record: `schema`, `generation`,
//!     `cursor`, the active [`SyncClaim`]. Every mutation is one committed
//!     write in the store; a rolled-back write leaves attempt state exactly
//!     as before (the store's atomic-rewrite contract).
//!   - [`SyncClaim`] with [`CLAIM_TIMEOUT_S`] — the two-minute house
//!     timeout (issue #108's claim shape); [`complete_attempt`] fences the
//!     completion on holder, expiry and generation, so an expired claim or
//!     a stale worker can never write results.
//!   - [`InboxEvent`] and [`coalesce`] — the durable inbox's rows and the
//!     push coalescing: a binding's queued pushes collapse to the latest
//!     head while a started attempt's queue position and active claim stand.
//!   - [`EnqueueBatch`] — batched enqueue only: one flush covers a burst
//!     window's events; there is no per-event write path (the store's
//!     `enqueue_batch` is the only way rows enter an inbox).
//!   - [`check_lock_order`] — the binding-then-source assertion every
//!     both-locks path must pass; the order is annotated in the binding
//!     source (`schema.json`'s `lock_order` field, the [`LOCK_ORDER`] doc).
//!   - [`SyncBinding::eligible`] / [`member_count`] / [`resolve_credential`]
//!     — the service-actor registry filters everything: an app or bot
//!     identity never answers a credential lookup, a member count or a
//!     token resolution.
//!   - [`ReconcileBounds`], [`classify_row_error`] and [`next_backoff`] —
//!     the named row-error classes, the rate-limit backoff and the bounds
//!     the reconciliation pass reads; the pass decisions themselves are
//!     `crate::reconcile`'s (issue #258's pure layer: `reconcile_prs`,
//!     bounded, idempotent, unreachable rows never transitions) — this
//!     module adds the durable source, the inbox, the fencing, the lock
//!     order and the actor registry, and the pass edge wires the two
//!     together.

use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// The sync artifact's schema version. A store whose record carries a
/// schema this build does not know degrades to an empty record instead of
/// mis-reading it (the hooks ledger's shape).
pub const SYNC_SCHEMA: u64 = 1;

/// The claim expiry, in seconds (the hooks ledger's two minutes, issue
/// #108): a claim not touched for this long is stale and its holder can no
/// longer complete an attempt.
pub const CLAIM_TIMEOUT_S: f64 = 120.0;

/// The durable inbox's burst window, in seconds (issue #182): enqueue
/// flushes ride this window — one write per window, never one per event.
pub const BURST_WINDOW_S: f64 = 30.0;

/// The reconciliation gap (the bounded schedule): a pass that ran earlier
/// than this is skipped on the reactor cadence; `--force` bypasses. This
/// rides the reconcile state in the store, not a factory table, so a
/// replica's own cadence never depends on a checkout's configuration.
pub const RECONCILE_GAP_S: f64 = 900.0;

/// The reconciliation bounds' defaults (issue #182): a binding's page per
/// pass and the per-pass cap — a full-repo sweep is split across passes
/// via the state's position cursor, never one unbounded read.
pub const RECONCILE_PAGE: usize = 10;
pub const RECONCILE_CAP: usize = 25;
/// The rate-limit backoff: doubles from the floor up to this cap.
pub const RECONCILE_BACKOFF_FLOOR_S: f64 = 60.0;
pub const RECONCILE_BACKOFF_MAX_S: f64 = 3600.0;

/// The lock-order annotation (issue #182): any operation touching both the
/// binding definition and the sync source takes the **binding-level lock
/// first, then the source lock**. The reverse order deadlocks a source
/// holder against a binding waiter, so the order is asserted in code
/// ([`check_lock_order`]) and annotated here and in the store's
/// `schema.json`.
pub const LOCK_ORDER: &str = "binding-then-source";

/// One lock of the sync artifact, in the order [`check_lock_order`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    /// The binding-level lock — the binding table's writers take this
    /// first, and every code path that continues to a source lock takes it
    /// first too (never the reverse; a deadlock is one bad path away).
    Binding,
    /// A sync source's lock — one per binding's source record.
    Source,
}

/// Why an acquisition order was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockOrderError;

impl LockOrderError {
    /// The span/attribute name the callers report.
    pub fn as_str(&self) -> &'static str {
        "lock_order"
    }
}

impl std::fmt::Display for LockOrderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a source lock may not be taken before the binding lock")
    }
}

impl std::error::Error for LockOrderError {}

/// The pure assertion every code path that takes both locks runs before its
/// first acquire: reading `taken` in acquisition order, a source lock taken
/// before the binding lock is the deadlock the issue names. A `Source`
/// lock alone is fine (most read paths take only the source); `Binding`
/// alone is fine; `Binding` then `Source` is the annotated order.
pub fn check_lock_order(taken: &[LockKind]) -> Result<(), LockOrderError> {
    let binding_first = taken.iter().position(|lock| *lock == LockKind::Binding);
    let source_first = taken.iter().position(|lock| *lock == LockKind::Source);
    match (binding_first, source_first) {
        (Some(binding), Some(source)) if source < binding => Err(LockOrderError),
        _ => Ok(()),
    }
}

/// The binding definition (issue #182): one Git repository the factory
/// syncs, its credential **reference** (the key id — the row never holds
/// secret material, ADR-0001 D12), and the service-actor registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncBinding {
    /// The repository, `owner/name` — the table's key.
    pub repo: String,
    /// The credential's key id this binding syncs with. A reference only:
    /// no token, password or fingerprint rides the binding.
    pub credential: String,
    /// The managed service actors (apps, automation identities, bots) of
    /// the binding: excluded from every credential enumeration, member
    /// count and token lookup (`eligible`, [`member_count`],
    /// [`resolve_credential`]) — an identity in this set never answers as
    /// a member.
    #[serde(default)]
    pub actors: BTreeSet<String>,
    /// The binding definition's version — bumped by every mutation, the
    /// read-modify-write counter the store's row lock races against.
    #[serde(default)]
    pub version: u64,
    /// The record's last touch of any kind.
    #[serde(default)]
    pub updated_at: f64,
}

impl SyncBinding {
    /// A fresh binding for `repo` with credential reference `credential`.
    pub fn new(repo: impl Into<String>, credential: impl Into<String>, updated_at: f64) -> Self {
        SyncBinding {
            repo: repo.into(),
            credential: credential.into(),
            actors: BTreeSet::new(),
            version: 0,
            updated_at,
        }
    }

    /// The members eligible behind the actor filter: everything of
    /// `members` that is not a registered service actor (issue #182 —
    /// actors never answer as members). Order preserved, duplicates kept
    /// (the caller's list's shape; the filter only removes).
    pub fn eligible<'a>(&self, members: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        members
            .into_iter()
            .filter(|member| !member.is_empty() && !self.actors.contains(*member))
            .collect()
    }

    /// The credential reference for `member`'s token resolution (issue
    /// #182): a service actor refuses — phantom identities are exactly
    /// what the registry exists to keep out.
    pub fn resolve_credential(&self, member: &str) -> Result<&str, SyncError> {
        if self.actors.contains(member) {
            return Err(SyncError::ServiceActor(member.to_string()));
        }
        Ok(&self.credential)
    }
}

/// The eligible-member count behind the actor filter (issue #182): the
/// binding's member/collaborator count never counts an app or bot.
pub fn member_count(binding: &SyncBinding, members: &[String]) -> usize {
    binding.eligible(members.iter().map(String::as_str)).len()
}

/// The sync errors of the binding's resolvers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// The identity is a registered service actor; credential and token
    /// resolution refuse it.
    ServiceActor(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::ServiceActor(actor) => {
                write!(f, "{actor} is a registered service actor, not a member")
            }
        }
    }
}

impl std::error::Error for SyncError {}

/// The sync attempt's claim (issue #182), the hooks ledger's claim shape
/// with expiry (the generation check rides the completion fence).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncClaim {
    /// The holder: a worker id, a replica id.
    pub holder: String,
    /// When this claim began.
    pub claimed_at: f64,
    /// When the claim expires (`CLAIM_TIMEOUT_S` after the claim began;
    /// the store re-stamps it at a takeover).
    pub expires_at: f64,
}

impl SyncClaim {
    /// A fresh claim for `holder`.
    pub fn new(holder: impl Into<String>, now: f64) -> Self {
        SyncClaim {
            holder: holder.into(),
            claimed_at: now,
            expires_at: now + CLAIM_TIMEOUT_S,
        }
    }

    /// Whether the claim is expired at `now`.
    pub fn expired(&self, now: f64) -> bool {
        now >= self.expires_at
    }
}

/// The webhook event type's row kind (issue #182): the pushes the inbox
/// coalesces, the pull-request events, everything else — a pure read
/// every enqueue caller shares, so the row kinds spell one vocabulary.
pub fn event_kind_of(event: &str) -> InboxEventKind {
    match event {
        "push" => InboxEventKind::Push,
        "pull_request" | "pull_request_review" | "pull_request_target" => InboxEventKind::Pull,
        _ => InboxEventKind::Other,
    }
}

/// The durable inbox's row (issue #182). One row per received event, its
/// `seq` the queue position inside the binding's record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxEvent {
    /// The queue position (`seq`), assigned by the batched enqueue's one
    /// write; the first event a binding received is `seq` 0.
    pub seq: u64,
    /// The delivery GUID (the host's id), the row's dedup key.
    pub delivery: String,
    /// The webhook's event type (`push`, `pull_request`, …) — the
    /// rejudging reads it back (a replay judges the row's body).
    #[serde(default)]
    pub event: String,
    /// The typed event's action, when it carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// The event kind.
    pub kind: InboxEventKind,
    /// For pushes, the head the push carries — the coalescing key's
    /// payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The raw webhook body, JSON object form (the judging's payload), or
    /// `None` for a body that was not an object. Durable: the judging
    /// reads it back from the row, never from a lost wire buffer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Where the row was enqueued (epoch seconds).
    #[serde(default)]
    pub enqueued_at: f64,
    /// Where the row was enqueued (RFC 3339 UTC, the span's spelling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enqueued_ts: Option<String>,
    /// The generation of the started attempt that anchored this row (the
    /// coalescing's anchor: an in-flight attempt's position and claim
    /// stand), set by `begin_attempt`; `None` for an unclaimed row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
}

impl InboxEvent {
    /// The row kind's debug name (the tests' evidence).
    pub fn kind_debug(&self) -> String {
        format!("{:?}", self.kind)
    }

    /// The webhook event the row's body judges under, as a
    /// `WebhookEvent`'s pieces would read it: the stored event type.
    pub fn event_name(&self) -> &str {
        self.event.as_str()
    }

    /// The row's body as a JSON value (`None` for a body that was not an
    /// object), the replay-path's read.
    pub fn body_json(&self) -> Option<serde_json::Value> {
        self.body
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
    }
}

/// One inbound event's kind (issue #182): the pushes the webhook queue
/// exists for, the PR/pull-request events, and everything else received
/// (they queue too — the queue positions stay dense).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InboxEventKind {
    Push,
    Pull,
    Other,
}

/// One event the batched enqueue's caller hands in (the burst window's
/// row shape, issue #182): the delivery id, the webhook's event type and
/// action, the row's kind, the push head and the body. Never token
/// material — a body is a JSON webhook payload (the host's own, the
/// judgment of which follows processing, and a replay re-judges from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRowInput {
    pub delivery: String,
    /// The webhook's event type (`push`, `pull_request`, `issues`, …).
    pub event: String,
    /// The typed event's action (`opened`, `closed`, …), when it carries
    /// one.
    pub action: Option<String>,
    pub kind: InboxEventKind,
    pub head: Option<String>,
    pub body: Option<String>,
}

impl SourceRowInput {
    /// One row input from the transport's parsed event.
    pub fn new(
        delivery: impl Into<String>,
        event: impl Into<String>,
        kind: InboxEventKind,
    ) -> Self {
        SourceRowInput {
            delivery: delivery.into(),
            event: event.into(),
            action: None,
            kind,
            head: None,
            body: None,
        }
    }

    /// With the typed event's action.
    pub fn with_action(mut self, action: Option<String>) -> Self {
        self.action = action;
        self
    }

    /// With the push's head and the raw body.
    pub fn with_facts(mut self, head: Option<String>, body: Option<String>) -> Self {
        self.head = head;
        self.body = body;
        self
    }
}

/// The **versioned sync source record** (issue #182) — one per configured
/// Git binding, the whole durable state of the binding's sync plane in one
/// document: schema, generation counter, event-log cursor, the active
/// claim, and the durable inbox's rows and next position. Every mutation
/// rewrites the record in **one committed write** (temp + rename), so a
/// rolled-back or half-crashed write leaves the record exactly as before:
/// no half-written attempt rows, no advanced cursor, no half-consumed
/// inbox — the transaction discipline the issue asks for, with no
/// cross-file dance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncSource {
    /// The record's schema ([`SYNC_SCHEMA`]).
    pub schema: u64,
    /// The generation counter (issue #182): every takeover of the
    /// attempt advances it, and completions fence on it — a displaced or
    /// expired worker's write is refused, never half-applied.
    pub generation: u64,
    /// The event-log cursor (issue #182): the last inbox sequence the
    /// consumption flush processed.
    pub cursor: u64,
    /// The record's version — bumped by every committed mutation, the
    /// optimistic counter the row lock races against.
    pub version: u64,
    /// The active claim, if an attempt is running.
    #[serde(default)]
    pub claim: Option<SyncClaim>,
    /// The durable inbox's rows, in queue order.
    #[serde(default)]
    pub rows: Vec<InboxEvent>,
    /// The next position the enqueue assigns (the queue's high-water
    /// mark; coalescing drops rows behind it and never rewinds it).
    #[serde(default)]
    pub next_seq: u64,
}

impl SyncSource {
    /// The zero record: nothing received, nothing claimed.
    pub fn zero() -> Self {
        SyncSource {
            schema: SYNC_SCHEMA,
            generation: 0,
            cursor: 0,
            version: 0,
            claim: None,
            rows: Vec::new(),
            next_seq: 0,
        }
    }

    /// Whether the record is a schema this build knows (a future record
    /// is not one the store may re-write — it refuses, never overwrites).
    pub fn is_current(&self) -> bool {
        self.schema == SYNC_SCHEMA
    }

    /// The inbox's queued depth (rows awaiting consumption).
    pub fn depth(&self) -> usize {
        self.rows.len()
    }
}

/// Why an attempt's completion was refused: the caller's claim is no
/// longer the one that started the attempt — expired, displaced, or the
/// generation moved underneath it. Nothing about the newer holder leaks;
/// the caller only learns to try again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleClaim;

impl std::fmt::Display for StaleClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("attempt aborted: the claim or generation changed")
    }
}

impl std::error::Error for StaleClaim {}

/// Take over the source's attempt (issue #182): under the source lock the
/// pure side answers the claim the caller may run under. A fresh foreign
/// claim refuses; a stale or absent claim is taken and `generation`
/// advances — which is exactly the fence that invalidates the displaced
/// worker's later completion.
///
/// The takeover also **anchors** the currently queued rows to the new
/// generation (`attempt` set): the queue positions and active claims of a
/// started attempt stand thereafter — coalescing never drops or moves a
/// row a live attempt has anchored, and the attempt processes exactly the
/// rows it anchored. The record comes back mutated but uncommitted: the
/// store's one write commits it.
pub fn begin_attempt(
    source: &SyncSource,
    holder: &str,
    now: f64,
) -> Result<SyncSource, StaleClaim> {
    if let Some(claim) = &source.claim {
        if claim.holder != holder && !claim.expired(now) {
            return Err(StaleClaim);
        }
    }
    let mut next = source.clone();
    let generation = next.generation.saturating_add(1);
    next.generation = generation;
    next.version = next.version.saturating_add(1);
    next.claim = Some(SyncClaim::new(holder, now));
    for row in &mut next.rows {
        if row.attempt.is_none() {
            row.attempt = Some(generation);
        }
    }
    Ok(next)
}

/// The completion's input: what the attempt did, as the fence it began
/// under and the queues it processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptFence {
    /// The generation the attempt began under.
    pub generation: u64,
    /// The holder the attempt's claim named.
    pub holder: String,
}

/// Complete the attempt (issue #182): the fence is revalidated at
/// completion time — the record's claim must still be the caller's,
/// unexpired, and the generation must not have moved. A stale worker's
/// write is refused with the record untouched.
pub fn complete_attempt(
    source: &SyncSource,
    fence: &AttemptFence,
    now: f64,
) -> Result<(), StaleClaim> {
    let Some(claim) = &source.claim else {
        return Err(StaleClaim);
    };
    if claim.holder != fence.holder || claim.expired(now) || source.generation != fence.generation {
        return Err(StaleClaim);
    }
    Ok(())
}

/// Drop the claim after a completed attempt (the record mutation the
/// commit folds in one write with the consumption and the cursor
/// advance).
/// Clear the attempt anchors (the abort's shape): the rows re-anchor at
/// the next attempt's takeover. Positions and heads stand.
pub fn unanchor_rows(source: &SyncSource) -> SyncSource {
    let mut next = source.clone();
    for row in &mut next.rows {
        row.attempt = None;
    }
    next.version = next.version.saturating_add(1);
    next
}

pub fn release_claim(source: &SyncSource) -> SyncSource {
    let mut next = source.clone();
    next.claim = None;
    next.version = next.version.saturating_add(1);
    next
}

/// Drop `consumed` sequences from the record's inbox and advance the
/// cursor to their high-water mark (issue #182 — cursor and inbox move in
/// one committed write). The rows keep their order; `next_seq` never
/// rewinds.
pub fn consume_rows(source: &SyncSource, consumed: &[u64]) -> SyncSource {
    let consumed_set: std::collections::BTreeSet<u64> = consumed.iter().copied().collect();
    let mut next = source.clone();
    next.rows.retain(|row| !consumed_set.contains(&row.seq));
    if let Some(last) = consumed.iter().max() {
        next.cursor = next.cursor.max(*last);
    }
    next.version = next.version.saturating_add(1);
    next
}

/// Append one batch (issue #182): the rows join the record's inbox with
/// contiguous positions, deduplicated by delivery id in queue order —
/// the same delivery twice is the host's retry, not a second event. The
/// caller commits the result as one write.
pub fn enqueue(source: &SyncSource, deliveries: &[String], now: f64) -> Vec<InboxEvent> {
    let existing: std::collections::BTreeSet<&str> = source
        .rows
        .iter()
        .map(|row| row.delivery.as_str())
        .collect();
    let mut source_hi = source.next_seq;
    let mut appended = Vec::with_capacity(deliveries.len());
    for delivery in deliveries {
        if delivery.is_empty() || existing.contains(delivery.as_str()) {
            continue;
        }
        let row = InboxEvent {
            seq: source_hi,
            delivery: delivery.clone(),
            event: String::new(),
            action: None,
            kind: InboxEventKind::Push,
            head: None,
            body: None,
            enqueued_at: now,
            enqueued_ts: None,
            attempt: None,
        };
        source_hi += 1;
        appended.push(row);
    }
    appended
}

/// The batch's full record (the enqueue's read-modify-write result the
/// store commits in one write): `appended` rows joined at the tail.
pub fn enqueue_applied(source: &SyncSource, appended: Vec<InboxEvent>) -> SyncSource {
    let mut next = source.clone();
    for row in appended {
        next.next_seq = next.next_seq.max(row.seq) + 1;
        next.rows.push(row);
    }
    next.version = next.version.saturating_add(1);
    next
}

/// Stamp a batch's row with the event facts (the webhook's event type
/// and action, the kind, the head, the body) — the enqueue's caller
/// fills the row once, within the same flush, so the durable row exists
/// before any processing of the event reads it.
pub fn stamp(mut row: InboxEvent, input: &SourceRowInput) -> InboxEvent {
    row.event = input.event.clone();
    row.action = input.action.clone();
    row.kind = input.kind;
    row.head = input.head.clone();
    row.body = input.body.clone();
    row
}

/// Coalesce the record's queued pushes (issue #182): among the **unanchored**
/// push rows, only the latest head survives — an older push whose head a
/// newer push superseded is dropped, so a burst of pushes syncs once, not
/// once per row. A headless push has nothing to supersede with and never
/// drops; non-push rows never coalesce.
///
/// The queue position and active claims of a started attempt stand: rows
/// the attempt anchored (`attempt` set) are never dropped or moved, and
/// their heads are never overwritten — an in-flight attempt's head stands
/// even when a newer push arrived mid-attempt. Survivors keep their order
/// and positions; `next_seq` (the position future events take) is a
/// high-water mark coalescing never rewinds.
pub fn coalesce(source: &SyncSource) -> SyncSource {
    let latest_head = source
        .rows
        .iter()
        .rev()
        .filter(|row| row.attempt.is_none() && row.kind == InboxEventKind::Push)
        .find_map(|row| row.head.clone());
    let mut next = source.clone();
    next.rows.retain(|row| {
        if row.attempt.is_some() {
            // A started attempt's row: position, head and claim stand.
            return true;
        }
        if row.kind != InboxEventKind::Push {
            return true;
        }
        match &row.head {
            // A headless push has nothing to supersede with.
            None => true,
            // Only the latest head survives; every other queued head
            // was superseded by it.
            Some(head) => Some(head) == latest_head.as_ref(),
        }
    });
    next.version = next.version.saturating_add(1);
    next
}

// ------------------------------------------------- reconcile error classes

/// Why one reconciliation row's host read has no authoritative answer,
/// named (issue #182): the issue requires deleted repositories and
/// removed PRs to **surface as sync errors, and named ones** — the
/// reconciliation layer (`crate::reconcile::RowError`) already refuses to
/// transition unreachable rows; this classification only names the row's
/// class for the `sync_error` span the edge records, so the operator sees
/// *which* kind of row is gone.
///
/// gh's message is the only channel the distinctions ride on: a rate-limit
/// phrase names backoff (`rate_limited`), "not found"/404 names a
/// removal, and everything else is transport — a row with no
/// authoritative answer is never misread as a closure of any kind
/// (`crate::reconcile`'s `PrAction::Error` semantics are untouched here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncRowClass {
    /// The repository is gone (404 on the repo-level read).
    RepoDeleted,
    /// The pull request row is gone (404 on the row read).
    PrDeleted,
    /// The host is rate-limiting: the pass backs off before the next one.
    RateLimited,
    /// Any other unreachable read (network, auth, timeout).
    Unreachable,
}

impl SyncRowClass {
    /// The span-attribute name.
    pub fn as_str(self) -> &'static str {
        match self {
            SyncRowClass::RepoDeleted => "repo_deleted",
            SyncRowClass::PrDeleted => "pr_deleted",
            SyncRowClass::RateLimited => "rate_limited",
            SyncRowClass::Unreachable => "unreachable",
        }
    }
}

/// Classify one failed row read (issue #182). `reason` is
/// [`crate::reconcile::RowError::Unreachable`]'s reason string; a gh
/// "not found" on a *row* read names the PR, on a *binding* read the
/// repository — `row_read` says which the pass made.
pub fn classify_row_error(reason: &str, row_read: bool) -> SyncRowClass {
    let text = reason.to_ascii_lowercase();
    if text.contains("rate limit") {
        SyncRowClass::RateLimited
    } else if text.contains("not found") || text.contains("http 404") {
        // A not-found on a repo-level read (for example the pass's first
        // call, opening the binding's row sweep) names the repository;
        // every per-row read names the PR.
        if row_read {
            SyncRowClass::PrDeleted
        } else {
            SyncRowClass::RepoDeleted
        }
    } else {
        SyncRowClass::Unreachable
    }
}

/// The backoff the next reconciliation pass waits (issue #182): a pass
/// that met a rate limit doubles its previous backoff (capped); every
/// other outcome resets to the floor. `previous` is the backoff the state
/// carried before this pass.
pub fn next_backoff(rate_limited: bool, previous: f64, bounds: &ReconcileBounds) -> f64 {
    match rate_limited {
        true => (previous * 2.0)
            .max(bounds.backoff_floor_s)
            .min(bounds.backoff_max_s),
        false => bounds.backoff_floor_s,
    }
}

/// The reconciliation bounds (issue #182): a binding's page per pass, the
/// per-pass cap and the backoff range. Defaults from the constants; the
/// store's reconcile state carries the realized values so a replica's
/// schedule is its own and bound changes land without code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReconcileBounds {
    /// Rows one binding's pass reads at most (page).
    pub page: usize,
    /// Rows one pass reads at most across bindings (cap).
    pub cap: usize,
    /// The backoff floor in seconds.
    pub backoff_floor_s: f64,
    /// The backoff cap in seconds.
    pub backoff_max_s: f64,
}

impl Default for ReconcileBounds {
    fn default() -> Self {
        ReconcileBounds {
            page: RECONCILE_PAGE,
            cap: RECONCILE_CAP,
            backoff_floor_s: RECONCILE_BACKOFF_FLOOR_S,
            backoff_max_s: RECONCILE_BACKOFF_MAX_S,
        }
    }
}

// ------------------------------------------------------------------- spans

/// The span kinds of the sync plane (issue #182), appended by the edges
/// that run it. `sync_enqueued` is one span per batched flush (the
/// batch's audit line — a burst writes one span, never N); the attempt
/// ledger is `started`/`completed`/`aborted` (the aborted line names the
/// stale fence's refusal); the pass's audit line is `sync_reconciled`; a
/// surfaced row error is `sync_error`. The convergence facts are the
/// ordinary GitHub kinds (`pr_merged`, `issue_closed`), so the fold, the
/// scorecards and the JSON API light up unchanged (ADR-0001 D5).
pub const SYNC_SOURCE: &str = "sync";

/// One `sync_enqueued` span (a fleet-level line): the flush's one audit
/// record — the batch's row count and its seq range, `batched` true
/// whenever the flush carried more than one row.
pub fn sync_enqueued_span(
    repo: &str,
    rows: usize,
    seq_range: Option<(u64, u64)>,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), Value::from(repo));
    attrs.insert("rows".into(), Value::from(rows as u64));
    if let Some((first, last)) = seq_range {
        attrs.insert("first_seq".into(), Value::from(first));
        attrs.insert("last_seq".into(), Value::from(last));
        if rows > 1 {
            attrs.insert("batched".into(), Value::from(true));
        }
    }
    sync_span("sync_enqueued", ts, factory, attrs)
}

/// One attempt-ledger span (`sync_attempt_started`/_`completed`/_`aborted`,
/// a fleet-level line): the record's generation and cursor ride the attrs.
pub fn sync_attempt_span(
    kind: &str,
    repo: &str,
    generation: u64,
    cursor: u64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), Value::from(repo));
    attrs.insert("generation".into(), Value::from(generation));
    attrs.insert("cursor".into(), Value::from(cursor));
    sync_span(kind, ts, factory, attrs)
}

/// One `sync_reconciled` span (a fleet-level line): the pass's counters
/// (the reconciliation layer's `PrPlan`) and the backoff the next pass
/// waits.
pub fn sync_reconciled_span(
    repo: &str,
    plan: &crate::reconcile::PrPlan,
    backoff_s: f64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), Value::from(repo));
    attrs.insert("considered".into(), Value::from(plan.considered as u64));
    attrs.insert("merges".into(), Value::from(plan.merges as u64));
    attrs.insert("closes".into(), Value::from(plan.closes as u64));
    attrs.insert("errors".into(), Value::from(plan.errors as u64));
    attrs.insert("deferred".into(), Value::from(plan.deferred as u64));
    attrs.insert("backoff_s".into(), Value::from(backoff_s));
    sync_span("sync_reconciled", ts, factory, attrs)
}

/// One `sync_error` span (issue #182): the surfaced, never-silently-closed
/// row. `class` is [`SyncRowClass`]'s name; the item ref rides the span,
/// the pull request rides the attrs.
pub fn sync_error_span(
    item: &ItemRef,
    pr: u64,
    class: &str,
    reason: &str,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), Value::from(pr));
    attrs.insert("class".into(), Value::from(class));
    attrs.insert("reason".into(), Value::from(class_reason_budget(reason)));
    let mut span = sync_span("sync_error", ts, factory, attrs);
    span.item = Some(item.clone());
    span.stage = Stage::Merge;
    span
}

/// The error reason's bound (ADR-0001 D12's hygiene shape — the record
/// names a class and short detail, never a body): a gh message's first
/// 200 characters, one line.
fn class_reason_budget(reason: &str) -> String {
    let line: String = reason
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    line
}

/// The common span shape of this module: stage `run` (the plane the sync
/// passes run in — the reactor's own stage), source `sync`, fleet-level
/// unless the caller stamps the item (the convergence facts carry the
/// item; the audit lines do not).
fn sync_span(kind: &str, ts: &str, factory: &str, attrs: Map<String, Value>) -> Span {
    Span::new(
        span_id(SYNC_SOURCE, &format!("{kind}:{ts}:{factory}")),
        ts.to_string(),
        None,
        None,
        Stage::Run,
        kind.to_string(),
        SYNC_SOURCE,
        factory.to_string(),
        attrs,
    )
}
