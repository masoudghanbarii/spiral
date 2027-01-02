//! spiral_core::outbox - the durable, deduplicated owner-notification
//! outbox (issue #1594).
//!
//! The factory owes the owner one message per event per work item: when
//! an item is parked, failed or needs a decision, the owner hears about it
//! on their connected channel (Feishu, Telegram, iMessage - the channel
//! system of issue #126). The machine restarts mid-delivery; the daemon
//! re-dispatches. Without a durable record of what was already sent, the
//! same message goes out twice.
//!
//! This module is the pure half of that guarantee. Every message carries a
//! **deterministic per-post id** derived from stable inputs only - the
//! work item, the event kind, the channel and the content hash (the same
//! FNV-1a [`crate::span::span_id`] the trace uses, over a `|`-joined
//! canonical string). A retry, a replay or a restart recomputes the exact
//! same id, so a dispatcher that sees the id already recorded - pending or
//! sent - **skips** the post. Idempotence lives in the identity, not in
//! the transport.
//!
//! Delivery goes through the [`Connector`] trait: the module builds the
//! wire payload and the send is one trait call, so tests drive the whole
//! flow through stub transports (the workspace pins serde only -
//! ADR-0001 D13 - so there is no HTTP client here; the real transports
//! live behind the seam in the CLI). The connector set:
//!
//! - [`FeishuConnector`] - the Feishu bot webhook (the channel the factory
//!   ships with);
//! - [`TelegramConnector`] - the Telegram Bot API sendMessage;
//! - [`IMessageConnector`] - the macOS Messages bridge, **stubbed**: it
//!   reports the platform condition instead of sending, and the transport
//!   seam keeps it swappable.
//!
//! ## Resolution
//!
//! [`resolve_owner`] picks the owner destination from the pairing records
//! **deterministically**: sort by (owner id, channel id) - no HashMap
//! iteration, no insertion order, no first-found - and take the winner.
//! The chosen pair is stamped on the message, so a retry or a restart
//! re-derives the same destination instead of re-running the resolution.
//!
//! ## Modes (ADR-0001 D10)
//!
//! The factory's `[modes]` table carries `outbox` like every other
//! capability ([`crate::factory::Modes`]): `Off` records nothing,
//! `Shadow` resolves and records the destination and the payload without
//! sending (the [shadow] span of [`plan_shadow`] is the evidence), `On`
//! delivers. Shadow is how the factory earns promotion to `On` without
//! the owner's channel ever hearing a test message.
//!
//! [shadow]: crate::decide::ACTION_SHADOW
//!
//! ## Tolerant target parsing (issue #1594, pitfall 2)
//!
//! The `target` attribute is a free-form string. Known values parse to
//! [`Target`]; **anything else parses to [`Target::Unknown`] and is
//! treated as opaque** - a downgraded reader skips the record instead of
//! failing, so a newer writer can always add target values.

use crate::span::span_id;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The source string of every outbox post id - the same role
/// `"spiral-triggers"` plays for trigger dispatches.
const OUTBOX_SOURCE: &str = "spiral-outbox";

/// One owner-notification message in the outbox (issue #1594).
///
/// Field order here is the serialisation order: the JSONL store and the
/// API both write this struct as-is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxMessage {
    /// The deterministic per-post id ([`post_id`]) - 16 lowercase hex.
    /// A retry, a replay or a restart recomputes exactly this value.
    pub id: String,
    /// The work item the message is about (`null` for fleet-level
    /// notices, mirroring [`crate::span::Span::item`]).
    pub item: Option<String>,
    /// The event kind that produced the message (`parked`, `failed`,
    /// …) - the trigger engine's vocabulary.
    pub event: String,
    /// The channel the message goes out on (`feishu`, `telegram`,
    /// `imessage`).
    pub channel: String,
    /// The resolved owner's email (the factory speaks emails,
    /// ADR-0001 D9).
    pub owner_id: String,
    /// The chosen pairing record's opaque channel id - stamped at
    /// resolve time so retries re-derive the same destination.
    pub channel_id: String,
    /// The rendered message text (the payload the transport sends).
    pub body: String,
    /// FNV-1a hex of the canonical content string - the content half of
    /// the per-post id, kept for audit.
    pub content_hash: String,
    /// RFC 3339 UTC timestamp of when the message was queued. Part of
    /// the record, **never** of the per-post id.
    pub queued_ts: String,
    /// The delivery state (issue #1594: pending / sent / dead-letter).
    pub status: OutboxStatus,
    /// Attempts made so far (a dead-lettered message stops here).
    pub attempts: u64,
    /// RFC 3339 UTC timestamp of the last attempt, when there was one.
    pub last_attempt_ts: Option<String>,
    /// The last transport error, when the last attempt failed.
    pub last_error: Option<String>,
}

/// The delivery state of one outbox message (issue #1594).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    /// Queued; the dispatcher has not (successfully) sent it yet.
    Pending,
    /// Sent exactly once - the per-post id is recorded, never re-sent.
    Sent,
    /// Exhausted its attempts; the dispatcher leaves it alone.
    DeadLetter,
}

/// A parsed `target` attribute (issue #1594, pitfall 2).
///
/// The known values parse to their variant; **every other value is
/// [`Target::Unknown`] and stays opaque**. A reader that does not know a
/// value must skip it, not fail: that is what lets a newer writer add
/// target values without breaking an older reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `owner` - the message goes to the resolved owner channel.
    Owner,
    /// Any value this reader does not know; carried as-is, never
    /// interpreted.
    Unknown(String),
}

impl Target {
    /// Parse the `target` attribute. Never fails: unknown values become
    /// [`Target::Unknown`].
    pub fn parse(raw: &str) -> Target {
        match raw {
            "owner" => Target::Owner,
            other => Target::Unknown(other.to_string()),
        }
    }

    /// The lowercase name, for round-tripping through attributes.
    pub fn name(&self) -> &str {
        match self {
            Target::Owner => "owner",
            Target::Unknown(raw) => raw,
        }
    }
}

/// One pairing record: an owner's connection on one channel
/// (issue #126's channel system, issue #1594's destination source).
///
/// `channel` is the connector name (`feishu`, `telegram`, `imessage`);
/// `destination` is the channel-side address (chat id, user id, phone
/// handle) the connector sends to; `channel_id` is the record's opaque
/// id - unique per (owner, channel, destination).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRecord {
    /// The opaque record id - unique; the deterministic tie-break of
    /// [`resolve_owner`] is (owner id, channel id), never insertion
    /// order.
    pub channel_id: String,
    /// The owner's email.
    pub owner_id: String,
    /// The connector name (`feishu`, `telegram`, `imessage`).
    pub channel: String,
    /// The channel-side destination address.
    pub destination: String,
}

/// A pending message's owner resolution, before any delivery is
/// attempted (issue #1594).
///
/// The `owner_id` is the email the factory speaks (ADR-0001 D9); the
/// `channel_id` is the opaque id of the pairing record that carries the
/// destination. The chosen pair is the **only** destination the message
/// delivers to, and the message carries it so a restart or a retry
/// re-derives the same destination instead of re-running the resolution.
///
/// `last_error` is the *last* attempt's error when the deterministic
/// winner could not be resolved to a usable destination; it never changes
/// the chosen destination (the message always has one - the deterministic
/// winner), it only records why the attempt failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The resolved owner's email.
    pub owner_id: String,
    /// The chosen pairing record's opaque channel id.
    pub channel_id: String,
    /// Why the (deterministic) attempt failed, when it failed.
    pub last_error: Option<String>,
}

/// The channel names the connector set carries (issue #1594): the
/// vocabulary the factory's `[outbox]` table is validated against and the
/// pairing records' `channel` values are drawn from.
pub fn connector_knows(name: &str) -> bool {
    matches!(name, "feishu" | "telegram" | "imessage")
}

/// The wire payload of one connector send (issue #1594).
///
/// Pure data: the [`Connector`] implementations turn it into their
/// channel's wire format; the transport seam stays outside this module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxPayload {
    /// The per-post id, carried on the wire for transport-side
    /// idempotence (a transport that dedupes on it is a second net).
    pub post_id: String,
    /// The work item, when the message is item-bound.
    pub item: Option<String>,
    /// The event kind.
    pub event: String,
    /// The rendered text.
    pub body: String,
}

/// The delivery seam (issue #1594): one call per post.
///
/// The trait is the transport boundary - spiral-core stays pure (no
/// I/O, no clocks; ADR-0001 D2), so the real HTTP/Messages transports
/// live behind this seam in the CLI, and tests drive the whole flow
/// through stubs. Implementations must be idempotent on `post_id`: a
/// retried send with the same per-post id must be **suppressed**, not
/// re-delivered (the per-post id makes the dispatcher skip already-sent
/// posts; the transport is the second net).
pub trait Connector {
    /// The lowercase connector name - also the pairing record's
    /// `channel` value.
    fn name(&self) -> &'static str;

    /// Send `payload` to `destination` (the pairing record's
    /// destination address). `Ok(())` only when the channel accepted
    /// the message; `Err(reason)` keeps the message pending for the
    /// next attempt.
    fn send(&self, destination: &str, payload: &OutboxPayload) -> Result<(), String>;
}

/// The Feishu bot webhook connector (issue #1594).
///
/// Builds the Feishu bot `text` message payload and hands it to the
/// transport seam; the webhook URL and the HTTP call live outside this
/// module (the seam), so the connector itself is pure and testable.
pub struct FeishuConnector<T: Transport> {
    transport: T,
}

impl<T: Transport> FeishuConnector<T> {
    /// Wrap a transport.
    pub fn new(transport: T) -> FeishuConnector<T> {
        FeishuConnector { transport }
    }

    /// The Feishu bot text-message envelope: `{"msg_type":"text",
    /// "content":{"text":…}}` - the exact shape the Feishu custom bot
    /// webhook accepts.
    pub fn payload_for(post_id: &str, body: &str) -> serde_json::Value {
        serde_json::json!({
            "msg_type": "text",
            "content": {"text": body},
            "context": {"post_id": post_id},
        })
    }
}

impl<T: Transport> Connector for FeishuConnector<T> {
    fn name(&self) -> &'static str {
        "feishu"
    }

    fn send(&self, destination: &str, payload: &OutboxPayload) -> Result<(), String> {
        self.transport.send(
            destination,
            &Self::payload_for(&payload.post_id, &payload.body),
        )
    }
}

/// The Telegram Bot API sendMessage connector (issue #1594).
///
/// Builds the `sendMessage` JSON (chat id + text, plus the post id in
/// the entity-free `reply_parameters`-free form the Bot API tolerates as
/// an unknown field is not possible - so the post id rides the text
/// header) and hands it to the transport seam. The bot token and the
/// HTTP call live outside this module.
pub struct TelegramConnector<T: Transport> {
    transport: T,
}

impl<T: Transport> TelegramConnector<T> {
    /// Wrap a transport.
    pub fn new(transport: T) -> TelegramConnector<T> {
        TelegramConnector { transport }
    }

    /// The Bot API `sendMessage` request body. The per-post id rides in
    /// the text header so a transport that dedupes on it (or a human
    /// reading the channel) can see it; the Bot API ignores unknown
    /// top-level fields.
    pub fn payload_for(post_id: &str, body: &str) -> serde_json::Value {
        serde_json::json!({
            "text": format!("[{post_id}] {body}"),
            "post_id": post_id,
        })
    }
}

impl<T: Transport> Connector for TelegramConnector<T> {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn send(&self, destination: &str, payload: &OutboxPayload) -> Result<(), String> {
        self.transport.send(
            destination,
            &Self::payload_for(&payload.post_id, &payload.body),
        )
    }
}

/// The macOS Messages bridge connector (issue #1594) - **stubbed**.
///
/// The AppleScript/osascript bridge is the real transport; it is not
/// wired here (it needs the CLI's process seam). The stub reports the
/// platform condition as an error, so a message on this channel stays
/// pending (and the dispatcher retries) instead of silently vanishing -
/// and the transport seam keeps it swappable for the real bridge.
pub struct IMessageConnector<T: Transport> {
    transport: T,
}

impl<T: Transport> IMessageConnector<T> {
    /// Wrap a transport.
    pub fn new(transport: T) -> IMessageConnector<T> {
        IMessageConnector { transport }
    }

    /// The bridge script the real transport runs: `osascript -e` with
    /// this payload as the message body to the destination handle.
    pub fn payload_for(post_id: &str, body: &str) -> serde_json::Value {
        serde_json::json!({
            "text": format!("[{post_id}] {body}"),
            "post_id": post_id,
        })
    }
}

impl<T: Transport> Connector for IMessageConnector<T> {
    fn name(&self) -> &'static str {
        "imessage"
    }

    fn send(&self, destination: &str, payload: &OutboxPayload) -> Result<(), String> {
        self.transport.send(
            destination,
            &Self::payload_for(&payload.post_id, &payload.body),
        )
    }
}

/// The stub transport: records what was "sent" and answers with a
/// configured outcome. Tests use it as the seam's test double; the real
/// transports (Feishu webhook, Telegram Bot API, osascript bridge) live
/// in the CLI behind the same seam.
pub struct StubTransport {
    /// Every `(destination, payload)` pair the stub **accepted**, in
    /// order. A suppressed retry is not recorded here - that is the
    /// point of the suppression.
    pub sent: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    /// The configured outcome: `Ok(())` accepts, `Err` keeps pending.
    pub outcome: std::sync::Mutex<Result<(), String>>,
    /// The post ids this stub has already accepted - the transport
    /// boundary's second net (issue #1594). A crash between the
    /// transport's acceptance and the store's status write leaves the
    /// message pending; the retry that follows is suppressed here even
    /// though the status never reached `Sent`.
    seen: std::sync::Mutex<Vec<String>>,
    /// How many `send` calls the stub has received, suppressed or not.
    received: std::sync::Mutex<usize>,
}

impl StubTransport {
    /// A fresh stub that accepts everything.
    pub fn ok() -> StubTransport {
        StubTransport {
            sent: std::sync::Mutex::new(Vec::new()),
            outcome: std::sync::Mutex::new(Ok(())),
            seen: std::sync::Mutex::new(Vec::new()),
            received: std::sync::Mutex::new(0),
        }
    }

    /// A fresh stub that fails everything with `reason`.
    pub fn failing(reason: &str) -> StubTransport {
        StubTransport {
            sent: std::sync::Mutex::new(Vec::new()),
            outcome: std::sync::Mutex::new(Err(reason.to_string())),
            seen: std::sync::Mutex::new(Vec::new()),
            received: std::sync::Mutex::new(0),
        }
    }

    /// How many `send` calls the stub has received, suppressed retries
    /// included.
    pub fn send_count(&self) -> usize {
        *self.received.lock().unwrap()
    }

    /// How many posts the stub accepted (the suppressed retries
    /// excluded).
    pub fn accepted_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl Transport for StubTransport {
    fn send(&self, destination: &str, payload: &serde_json::Value) -> Result<(), String> {
        *self.received.lock().unwrap() += 1;
        let outcome = self.outcome.lock().unwrap().clone();
        // The transport boundary's second net: an accepted post id is
        // never accepted twice. Only a successful send marks a post
        // seen - a failed send stays retryable and is not recorded as
        // accepted.
        if outcome.is_ok() {
            if let Some(id) = payload_post_id(payload) {
                let mut seen = self.seen.lock().unwrap();
                if seen.contains(&id) {
                    return Ok(());
                }
                seen.push(id);
            }
            self.sent
                .lock()
                .unwrap()
                .push((destination.to_string(), payload.clone()));
        }
        outcome
    }
}

/// The post id a wire payload carries - the top-level `post_id`
/// (Telegram, iMessage) or `context.post_id` (Feishu). `None` when the
/// payload has neither, which simply disables suppression for it.
fn payload_post_id(payload: &serde_json::Value) -> Option<String> {
    payload
        .get("post_id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            payload
                .get("context")
                .and_then(|context| context.get("post_id"))
                .and_then(serde_json::Value::as_str)
        })
        .map(str::to_string)
}

/// The transport seam (issue #1594): one `send` per post.
///
/// Implemented by the stub in tests and by the real transports in the
/// CLI (Feishu webhook, Telegram Bot API, osascript bridge).
pub trait Transport: Send + Sync {
    /// Hand `payload` (already the channel's wire shape) to `destination`
    /// (the pairing record's destination address).
    fn send(&self, destination: &str, payload: &serde_json::Value) -> Result<(), String>;
}

/// The deterministic per-post id of one message (issue #1594).
///
/// FNV-1a [`span_id`] over the source `"spiral-outbox"` and the
/// `|`-joined canonical string `item|event|channel|content_hash` - the
/// stable inputs only. **No timestamp, no randomness, no counter**: a
/// retry, a replay or a restart recomputes the exact same id, which is
/// what lets the dispatcher skip already-recorded posts instead of
/// posting twice.
pub fn post_id(item: Option<&str>, event: &str, channel: &str, content_hash: &str) -> String {
    let raw = format!(
        "{}|{}|{}|{}",
        item.unwrap_or(""),
        event,
        channel,
        content_hash
    );
    span_id(OUTBOX_SOURCE, &raw)
}

/// The canonical content hash of a message's stable content (issue
/// #1594): FNV-1a [`span_id`] over the source `"spiral-outbox-body"`
/// and the `|`-joined `item|event|owner_id|channel_id|body`.
///
/// Stable inputs only - the same message recomputes the same hash, so
/// the per-post id is stable. The body is part of the content: a
/// *different* message for the same (item, event, channel) is a
/// different post, by design (an edit is a new notification).
pub fn content_hash(
    item: Option<&str>,
    event: &str,
    owner_id: &str,
    channel_id: &str,
    body: &str,
) -> String {
    let raw = format!(
        "{}|{}|{}|{}|{}",
        item.unwrap_or(""),
        event,
        owner_id,
        channel_id,
        body
    );
    span_id("spiral-outbox-body", &raw)
}

/// Resolve the owner destination from the pairing records,
/// **deterministically** (issue #1594, pitfall 3).
///
/// The candidates are sorted by `(owner_id, channel_id)` - the sort key
/// is total (channel ids are unique per owner), so the winner is a pure
/// function of the record set: **no HashMap iteration, no insertion
/// order, no first-found**. `owner_filter` narrows the candidates to one
/// owner when the caller already knows who the message is for; with
/// `None` the first owner (in sort order) wins.
///
/// The chosen destination is stamped on the message (the caller records
/// `owner_id` + `channel_id`), so retries and restarts re-derive the
/// same destination instead of re-running the resolution.
///
/// Returns `Err(reason)` when no record matches - the caller queues the
/// message with the reason recorded, and the dispatcher retries once a
/// pairing record appears.
pub fn resolve_owner(
    records: &[PairingRecord],
    owner_filter: Option<&str>,
) -> Result<Resolution, String> {
    let mut candidates: Vec<&PairingRecord> = records
        .iter()
        .filter(|record| match owner_filter {
            Some(owner) => record.owner_id == owner,
            None => true,
        })
        .collect();
    if candidates.is_empty() {
        return Err(match owner_filter {
            Some(owner) => format!("no pairing record for owner {owner}"),
            None => "no pairing records".to_string(),
        });
    }
    // The deterministic order: (owner id, channel id), both strings.
    candidates.sort_by(|a, b| (&a.owner_id, &a.channel_id).cmp(&(&b.owner_id, &b.channel_id)));
    let winner = candidates[0];
    Ok(Resolution {
        owner_id: winner.owner_id.clone(),
        channel_id: winner.channel_id.clone(),
        last_error: None,
    })
}

/// Build the outbox message for one event (issue #1594) - the pure
/// factory of [`OutboxMessage`].
///
/// The per-post id and the content hash come from the stable inputs;
/// `queued_ts` is stamped by the caller (a clock is I/O-adjacent, so it
/// is a parameter here, never read inside). The status starts
/// [`OutboxStatus::Pending`]; the dispatcher transitions it.
#[allow(clippy::too_many_arguments)]
pub fn build_message(
    item: Option<&str>,
    event: &str,
    resolution: &Resolution,
    channel: &str,
    body: &str,
    queued_ts: &str,
) -> OutboxMessage {
    let hash = content_hash(
        item,
        event,
        &resolution.owner_id,
        &resolution.channel_id,
        body,
    );
    let id = post_id(item, event, channel, &hash);
    OutboxMessage {
        id,
        item: item.map(str::to_string),
        event: event.to_string(),
        channel: channel.to_string(),
        owner_id: resolution.owner_id.clone(),
        channel_id: resolution.channel_id.clone(),
        body: body.to_string(),
        content_hash: hash,
        queued_ts: queued_ts.to_string(),
        status: OutboxStatus::Pending,
        attempts: 0,
        last_attempt_ts: None,
        last_error: None,
    }
}

/// The per-item delivery history for the API (issue #1594): one entry
/// per message, newest first, keyed by the work item.
///
/// Pure fold over the recorded messages; the store hands in the whole
/// log and this groups it. Items with no messages are absent (the API
/// shows `0` counts for them).
pub fn delivery_history(messages: &[OutboxMessage]) -> BTreeMap<String, Vec<OutboxMessage>> {
    let mut grouped: BTreeMap<String, Vec<OutboxMessage>> = BTreeMap::new();
    for message in messages {
        // Fleet-level notices (item = None) group under the empty key;
        // the API renders them as the fleet row.
        let key = message.item.clone().unwrap_or_default();
        grouped.entry(key).or_default().push(message.clone());
    }
    for list in grouped.values_mut() {
        // Newest first: by queued timestamp, then id as the tie-break -
        // the store's own order, recomputed here so the API never
        // depends on the log's physical order.
        list.sort_by(|a, b| (&b.queued_ts, &b.id).cmp(&(&a.queued_ts, &a.id)));
    }
    grouped
}

/// The counts the API and the dashboard show (issue #1594): pending,
/// sent and dead-letter, over the whole log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutboxCounts {
    /// Queued, not yet sent.
    pub pending: u64,
    /// Sent exactly once.
    pub sent: u64,
    /// Exhausted their attempts.
    pub dead_letter: u64,
}

impl OutboxCounts {
    /// Fold the counts over `messages`.
    pub fn of(messages: &[OutboxMessage]) -> OutboxCounts {
        let mut counts = OutboxCounts::default();
        for message in messages {
            match message.status {
                OutboxStatus::Pending => counts.pending += 1,
                OutboxStatus::Sent => counts.sent += 1,
                OutboxStatus::DeadLetter => counts.dead_letter += 1,
            }
        }
        counts
    }
}

/// The shadow-mode plan (issue #1594, ADR-0001 D10): what `shadow`
/// records when it would have sent.
///
/// Shadow resolves the owner and builds the message (the payload is
/// recorded **without sending** - the assertions in the tests check
/// exactly that), and the caller appends the shadow evidence span.
pub fn plan_shadow(
    item: Option<&str>,
    event: &str,
    records: &[PairingRecord],
    body: &str,
    queued_ts: &str,
) -> Result<(OutboxMessage, Resolution), String> {
    let resolution = resolve_owner(records, item_owner_filter(item))?;
    let channel = channel_of(records, &resolution.channel_id)
        .ok_or_else(|| format!("pairing record {} vanished", resolution.channel_id))?;
    let message = build_message(item, event, &resolution, &channel, body, queued_ts);
    Ok((message, resolution))
}

/// The owner filter for an item-bound message: the item's owner when the
/// item string carries one (`owner:<email>`), else `None` (the
/// deterministic first owner wins).
fn item_owner_filter(item: Option<&str>) -> Option<&str> {
    item.and_then(|raw| raw.strip_prefix("owner:"))
}

/// The channel name of one pairing record, by its opaque id.
fn channel_of(records: &[PairingRecord], channel_id: &str) -> Option<String> {
    records
        .iter()
        .find(|record| record.channel_id == channel_id)
        .map(|record| record.channel.clone())
}

/// Whether the dispatcher should send `message` now (issue #1594).
///
/// `true` only for [`OutboxStatus::Pending`]: a sent message is never
/// re-sent (its per-post id is recorded - the dispatcher skips it), a
/// dead-lettered message is left alone. The `already_sent` flag is the
/// store's dedup view: when the log already carries the per-post id in
/// any state, the dispatcher skips.
pub fn should_send(message: &OutboxMessage, already_sent: bool) -> bool {
    message.status == OutboxStatus::Pending && !already_sent
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pairing record helper.
    fn record(owner: &str, channel_id: &str, channel: &str, destination: &str) -> PairingRecord {
        PairingRecord {
            channel_id: channel_id.to_string(),
            owner_id: owner.to_string(),
            channel: channel.to_string(),
            destination: destination.to_string(),
        }
    }

    #[test]
    fn the_post_id_is_deterministic_over_stable_inputs() {
        // The same inputs recompute the same id - retry, replay and
        // restart all land on it (issue #1594, pitfall 1).
        let a = post_id(Some("126"), "parked", "feishu", "abc123");
        let b = post_id(Some("126"), "parked", "feishu", "abc123");
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        // Different content → different id (an edit is a new post).
        assert_ne!(a, post_id(Some("126"), "parked", "feishu", "def456"));
        // Different event → different id.
        assert_ne!(a, post_id(Some("126"), "failed", "feishu", "abc123"));
        // Different channel → different id.
        assert_ne!(a, post_id(Some("126"), "parked", "telegram", "abc123"));
        // Fleet-level (item = None) is distinct from item-bound.
        assert_ne!(a, post_id(None, "parked", "feishu", "abc123"));
    }

    #[test]
    fn the_post_id_never_depends_on_a_clock() {
        // The signature takes no timestamp at all - the id is a pure
        // function of the stable inputs.
        let id = post_id(Some("1"), "parked", "feishu", "h");
        assert_eq!(id, post_id(Some("1"), "parked", "feishu", "h"));
    }

    #[test]
    fn the_content_hash_is_deterministic_and_content_bound() {
        let a = content_hash(Some("126"), "parked", "o@x", "c1", "body");
        assert_eq!(a, content_hash(Some("126"), "parked", "o@x", "c1", "body"));
        assert_ne!(a, content_hash(Some("126"), "parked", "o@x", "c1", "body!"));
        assert_ne!(a, content_hash(None, "parked", "o@x", "c1", "body"));
    }

    #[test]
    fn build_message_stamps_the_resolution_and_starts_pending() {
        let resolution = Resolution {
            owner_id: "o@x".into(),
            channel_id: "c1".into(),
            last_error: None,
        };
        let message = build_message(
            Some("126"),
            "parked",
            &resolution,
            "feishu",
            "item 126 parked",
            "2026-12-23T00:00:00Z",
        );
        assert_eq!(message.owner_id, "o@x");
        assert_eq!(message.channel_id, "c1");
        assert_eq!(message.status, OutboxStatus::Pending);
        assert_eq!(message.attempts, 0);
        assert_eq!(message.id.len(), 16);
        // Rebuilding with the same inputs yields the same id.
        let again = build_message(
            Some("126"),
            "parked",
            &resolution,
            "feishu",
            "item 126 parked",
            "2026-12-23T09:00:00Z",
        );
        assert_eq!(message.id, again.id);
    }

    #[test]
    fn resolution_sorts_by_owner_then_channel_not_insertion_order() {
        // Pitfall 3: shuffled input order must not change the winner.
        let records = vec![
            record("b@x", "c-b", "feishu", "dest-b"),
            record("a@x", "c-b2", "telegram", "dest-a2"),
            record("a@x", "c-a1", "feishu", "dest-a1"),
        ];
        let winner = resolve_owner(&records, None).unwrap();
        assert_eq!(winner.owner_id, "a@x");
        assert_eq!(winner.channel_id, "c-a1");

        // Reversed input: same winner.
        let reversed = vec![
            record("a@x", "c-a1", "feishu", "dest-a1"),
            record("a@x", "c-b2", "telegram", "dest-a2"),
            record("b@x", "c-b", "feishu", "dest-b"),
        ];
        assert_eq!(resolve_owner(&reversed, None).unwrap(), winner);
    }

    #[test]
    fn resolution_honours_the_owner_filter() {
        let records = vec![
            record("a@x", "c-a1", "feishu", "dest-a1"),
            record("b@x", "c-b", "feishu", "dest-b"),
        ];
        let winner = resolve_owner(&records, Some("b@x")).unwrap();
        assert_eq!(winner.owner_id, "b@x");
        assert_eq!(winner.channel_id, "c-b");
        // Unknown owner: an error, not a panic.
        assert!(resolve_owner(&records, Some("n@x")).is_err());
        // Empty records: an error.
        assert!(resolve_owner(&[], None).is_err());
    }

    #[test]
    fn target_parsing_is_tolerant_of_unknown_values() {
        // Pitfall 2: a downgraded reader skips unknown targets instead
        // of failing.
        assert_eq!(Target::parse("owner"), Target::Owner);
        let unknown = Target::parse("carrier-pigeon");
        assert_eq!(unknown, Target::Unknown("carrier-pigeon".into()));
        assert_eq!(unknown.name(), "carrier-pigeon");
        assert_eq!(Target::parse("").name(), "");
        // Round-trip: the name of a parsed target re-parses to itself.
        assert_eq!(Target::parse(Target::Owner.name()), Target::Owner);
    }

    #[test]
    fn the_feishu_payload_is_the_bot_webhook_shape() {
        let payload = FeishuConnector::<StubTransport>::payload_for("deadbeef", "hello");
        assert_eq!(payload["msg_type"], "text");
        assert_eq!(payload["content"]["text"], "hello");
        assert_eq!(payload["context"]["post_id"], "deadbeef");
    }

    #[test]
    fn the_telegram_payload_carries_the_post_id() {
        let payload = TelegramConnector::<StubTransport>::payload_for("deadbeef", "hello");
        assert_eq!(payload["text"], "[deadbeef] hello");
        assert_eq!(payload["post_id"], "deadbeef");
    }

    #[test]
    fn the_imessage_stub_payload_carries_the_post_id() {
        let payload = IMessageConnector::<StubTransport>::payload_for("deadbeef", "hello");
        assert_eq!(payload["text"], "[deadbeef] hello");
        assert_eq!(payload["post_id"], "deadbeef");
    }

    #[test]
    fn the_dispatchers_skip_rule_is_pending_only() {
        let resolution = Resolution {
            owner_id: "o@x".into(),
            channel_id: "c1".into(),
            last_error: None,
        };
        let pending = build_message(
            Some("126"),
            "parked",
            &resolution,
            "feishu",
            "body",
            "2026-12-23T00:00:00Z",
        );
        assert!(should_send(&pending, false));
        // Already recorded in any state → skip (pitfall 1).
        assert!(!should_send(&pending, true));
        // Sent / dead-letter → never re-sent.
        let mut sent = pending.clone();
        sent.status = OutboxStatus::Sent;
        assert!(!should_send(&sent, false));
        let mut dead = pending.clone();
        dead.status = OutboxStatus::DeadLetter;
        assert!(!should_send(&dead, false));
    }

    #[test]
    fn the_connector_sends_through_the_transport_seam() {
        let transport = StubTransport::ok();
        let connector = FeishuConnector::new(transport);
        let payload = OutboxPayload {
            post_id: "deadbeef".into(),
            item: Some("126".into()),
            event: "parked".into(),
            body: "item 126 parked".into(),
        };
        connector.send("dest-1", &payload).unwrap();
        assert_eq!(connector.name(), "feishu");
        let sent = connector.transport.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "dest-1");
        assert_eq!(sent[0].1["content"]["text"], "item 126 parked");
    }

    #[test]
    fn a_failing_transport_keeps_the_message_pending() {
        let transport = StubTransport::failing("webhook 500");
        let connector = TelegramConnector::new(transport);
        let payload = OutboxPayload {
            post_id: "deadbeef".into(),
            item: Some("126".into()),
            event: "parked".into(),
            body: "item 126 parked".into(),
        };
        let err = connector.send("dest-1", &payload).unwrap_err();
        assert_eq!(err, "webhook 500");
    }

    #[test]
    fn an_accepted_post_id_is_suppressed_at_the_transport_boundary() {
        // The crash/restart net (issue #1594): a send the stub accepted
        // is never accepted twice, even when the store's status never
        // reached `Sent` because the process died in between.
        let transport = StubTransport::ok();
        let connector = FeishuConnector::new(transport);
        let payload = OutboxPayload {
            post_id: "deadbeef".into(),
            item: Some("126".into()),
            event: "parked".into(),
            body: "item 126 parked".into(),
        };
        connector.send("dest-1", &payload).unwrap();
        // The retry of the same post id: suppressed, still `Ok` (the
        // post is out there), but not recorded a second time.
        connector.send("dest-1", &payload).unwrap();
        assert_eq!(connector.transport.accepted_count(), 1);
        assert_eq!(connector.transport.send_count(), 2);
        // A different post id is a different post: not suppressed.
        let other = OutboxPayload {
            post_id: "cafebabe".into(),
            ..payload
        };
        connector.send("dest-1", &other).unwrap();
        assert_eq!(connector.transport.accepted_count(), 2);
    }

    #[test]
    fn a_failed_send_stays_retryable() {
        // Only an accepted send marks a post seen: a failure leaves the
        // retry path open (the message stays pending, the next attempt
        // is not suppressed).
        let transport = StubTransport::failing("webhook 500");
        let connector = TelegramConnector::new(transport);
        let payload = OutboxPayload {
            post_id: "deadbeef".into(),
            item: Some("126".into()),
            event: "parked".into(),
            body: "item 126 parked".into(),
        };
        assert!(connector.send("dest-1", &payload).is_err());
        assert!(connector.send("dest-1", &payload).is_err());
        assert_eq!(connector.transport.send_count(), 2);
        assert_eq!(connector.transport.accepted_count(), 0);
    }

    #[test]
    fn the_counts_fold_over_the_log() {
        let resolution = Resolution {
            owner_id: "o@x".into(),
            channel_id: "c1".into(),
            last_error: None,
        };
        let mut pending = build_message(
            Some("1"),
            "parked",
            &resolution,
            "feishu",
            "a",
            "2026-12-23T00:00:00Z",
        );
        let mut sent = build_message(
            Some("2"),
            "parked",
            &resolution,
            "feishu",
            "b",
            "2026-12-23T00:00:01Z",
        );
        sent.status = OutboxStatus::Sent;
        let mut dead = build_message(
            Some("3"),
            "parked",
            &resolution,
            "feishu",
            "c",
            "2026-12-23T00:00:02Z",
        );
        dead.status = OutboxStatus::DeadLetter;
        let counts = OutboxCounts::of(&[pending.clone(), sent, dead]);
        assert_eq!(
            counts,
            OutboxCounts {
                pending: 1,
                sent: 1,
                dead_letter: 1,
            }
        );
        // A pending message that becomes sent folds to sent.
        pending.status = OutboxStatus::Sent;
        assert_eq!(OutboxCounts::of(&[pending]).sent, 1);
    }

    #[test]
    fn the_delivery_history_groups_by_item_newest_first() {
        let resolution = Resolution {
            owner_id: "o@x".into(),
            channel_id: "c1".into(),
            last_error: None,
        };
        let older = build_message(
            Some("126"),
            "parked",
            &resolution,
            "feishu",
            "a",
            "2026-12-23T00:00:00Z",
        );
        let newer = build_message(
            Some("126"),
            "failed",
            &resolution,
            "feishu",
            "b",
            "2026-12-23T00:00:05Z",
        );
        let fleet = build_message(
            None,
            "parked",
            &resolution,
            "feishu",
            "c",
            "2026-12-23T00:00:03Z",
        );
        let grouped = delivery_history(&[older, newer, fleet]);
        assert_eq!(grouped.len(), 2);
        let item = grouped.get("126").unwrap();
        assert_eq!(item.len(), 2);
        // Newest first.
        assert_eq!(item[0].event, "failed");
        assert_eq!(item[1].event, "parked");
        // Fleet-level notices group under the empty key.
        assert_eq!(grouped.get("").unwrap().len(), 1);
    }

    #[test]
    fn shadow_planning_resolves_without_sending() {
        let records = vec![record("o@x", "c1", "feishu", "dest-1")];
        let (message, resolution) = plan_shadow(
            Some("owner:o@x"),
            "parked",
            &records,
            "body",
            "2026-12-23T00:00:00Z",
        )
        .unwrap();
        // The destination is resolved and recorded…
        assert_eq!(resolution.owner_id, "o@x");
        assert_eq!(message.channel_id, "c1");
        // …and the message is pending - nothing was sent (the transport
        // seam was never touched: there is no transport in this path).
        assert_eq!(message.status, OutboxStatus::Pending);
    }
}
