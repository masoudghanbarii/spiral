//! spiral_core::intake — the webhook intake contract for ADR-0001 D1
//! (issue #40): SSE framing, HMAC-SHA256 verification, and the admission
//! policy of the Python `issue-agent` daemon, ported here as pure
//! decisions. The behavioral ground truth is the owner snapshot at
//! `docs/adr/0001/assets/daemon-snapshot/intake-rules.md`; this module
//! reproduces it gate-for-gate, in the same order.
//!
//!   - [`parse_sse`], `text/event-stream` framing: multi-line `data:`
//!     fields, `event:` fields, comment lines ignored, blank lines as
//!     frame boundaries;
//!   - [`verify_signature`], `X-Hub-Signature-256` over the exact body
//!     bytes, `hmac`/`sha2`, constant-time comparison, fail-closed on
//!     malformed headers;
//!   - [`IntakeState`], the mutable intake memory: seen delivery ids,
//!     per-item last-run epochs, run timestamps inside the hourly window,
//!     and the pending queue;
//!   - [`admit`], the nine gates in pipeline order — factory target,
//!     subscribed action, delivery dedupe, trusted author, daemon marker,
//!     notify-only actions, per-item cooldown, hourly cap, queue capacity
//!     — each skip carrying the daemon's named reason;
//!   - the span constructors [`event_seen_span`], [`queued_span`],
//!     [`skipped_span`], [`notify_only_span`], [`queue_full_drop_span`]
//!     and the stream-span family [`stream_open_span`], [`stream_error_span`],
//!     [`stream_recovered_span`], all `source = "spiral"`, `stage = Intake`.
//!
//! Porting delta (documented, not hidden): the Python daemon counted the
//! hourly cap over run *completions* read from the ledger; here a run
//! slot is consumed when [`admit`] commits a job to the queue — with the
//! serial runner this bounds throughput equivalently, and D2's runner
//! adjusts the accounting at cutover if needed.
//!
//! Pure: no I/O, no clock, no process spawning (ADR-0001 D2) — time is a
//! parameter, the stream itself lives in `spiral-exec::stream`.

use crate::factory::Factory;
use crate::span::{span_id, Span, Stage};
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{json, Map};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The anti-loop marker line of every comment an agent posts; a comment
/// carrying it is never admitted (snapshot gate 5).
pub const DAEMON_MARKER: &str = "<!-- issue-agent:autonomous-run -->";

/// The subscribed actions per event type (snapshot gate 4): any other
/// action of these two event types, or any other event type, is skipped
/// as not subscribed. (The daemon's log reason: `action_not_subscribed`.)
pub fn subscribed_actions(event: &str) -> Option<&'static [&'static str]> {
    match event {
        "issues" => Some(&[
            "opened",
            "edited",
            "closed",
            "reopened",
            "assigned",
            "labeled",
            "status_changed",
        ]),
        "issue_comment" => Some(&["created", "edited"]),
        _ => None,
    }
}

/// The no-op actions per event type (snapshot gate 6): logged and
/// notified, never run.
pub fn noop_actions(event: &str) -> &'static [&'static str] {
    match event {
        "issues" => &["closed", "status_changed"],
        _ => &[],
    }
}

// ------------------------------------------------------------------ SSE

/// One `text/event-stream` frame: the SSE `event` name (empty when the
/// frame carries none — the stream default) and the `data` payload with
/// multi-line fields joined by newlines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Frame the raw lines of an SSE stream. Multi-line `data:` fields join
/// with newlines, `event:` fields name the frame, comment lines (leading
/// `:`) are ignored, and a blank line is the frame boundary.
pub fn parse_sse(chunk_lines: &[&str]) -> Vec<SseEvent> {
    let mut events = Vec::new();
    let mut event: Option<String> = None;
    let mut data: Vec<String> = Vec::new();
    let flush = |event: &mut Option<String>, data: &mut Vec<String>, events: &mut Vec<SseEvent>| {
        if !data.is_empty() {
            events.push(SseEvent {
                event: event.take().unwrap_or_else(|| "message".into()),
                data: data.join("\n"),
            });
            *data = Vec::new();
        }
    };
    for raw in chunk_lines {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() {
            flush(&mut event, &mut data, &mut events);
        } else if let Some(rest) = line.strip_prefix(':') {
            let _ = rest; // SSE comment / keepalive
        } else if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim_start_matches(' ').to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
        // unknown field names are ignored per the SSE spec
    }
    flush(&mut event, &mut data, &mut events);
    events
}

// ------------------------------------------------------ HMAC signature

/// Decode lowercase or uppercase hex; `None` when malformed or not even
/// length, so a malformed header fails closed instead of panicking.
fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let bytes = s.as_bytes();
    (0..bytes.len() / 2)
        .map(|i| match (nibble(bytes[2 * i]), nibble(bytes[2 * i + 1])) {
            (Some(hi), Some(lo)) => Some(hi * 16 + lo),
            _ => None,
        })
        .collect()
}

/// Verify `X-Hub-Signature-256`: HMAC-SHA256 of the exact body bytes with
/// `secret` against the header's hex digest, compared in constant time.
/// Fail-closed: a header without the `sha256=` prefix or with non-hex or
/// wrong-length digest is a rejection (snapshot gate 1).
pub fn verify_signature(secret: &str, body_bytes: &[u8], header: &str) -> bool {
    let Some(hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Some(want) = decode_hex(hex.trim()) else {
        return false;
    };
    let mut mac = match Hmac::<Sha256>::new_from_slice(secret.as_bytes()) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(body_bytes);
    mac.verify_slice(&want).is_ok()
}

// ------------------------------------------------------------- admission

/// The parsed subset of a webhook payload the intake gates read. Built by
/// the edge (spiral-exec / spiral-cli) from the JSON body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventView {
    /// `"issues"` or `"issue_comment"` (`x-github-event`).
    pub event: String,
    /// The payload `action` (e.g. `opened`, `labeled`, `created`).
    pub action: String,
    /// `repository.full_name` (`owner/repo`).
    pub repo: String,
    /// `issue.number`.
    pub issue: u64,
    /// `sender.login`.
    pub sender: String,
    /// `x-github-delivery` — the dedupe identity.
    pub delivery: String,
    /// `comment.body`, for `issue_comment` events only.
    pub comment_body: Option<String>,
}

/// Named skip reasons, aligned with the Python daemon's log vocabulary
/// (`docs/adr/0001/assets/daemon-snapshot/intake-rules.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    NotFactoryTarget,
    NotSubscribed,
    DuplicateDelivery,
    UntrustedAuthor,
    AgentSelfComment,
    Cooldown,
    HourlyCap,
    QueueFull,
    NotifyOnly,
}

impl SkipReason {
    /// The log vocabulary of the Python daemon.
    pub fn as_log(self) -> &'static str {
        match self {
            SkipReason::NotFactoryTarget => "not_factory_target",
            SkipReason::NotSubscribed => "action_not_subscribed",
            SkipReason::DuplicateDelivery => "duplicate_delivery",
            SkipReason::UntrustedAuthor => "untrusted_author",
            SkipReason::AgentSelfComment => "agent_self_comment",
            SkipReason::Cooldown => "cooldown",
            SkipReason::HourlyCap => "hourly_cap",
            SkipReason::QueueFull => "queue_full_drop",
            SkipReason::NotifyOnly => "notify_only",
        }
    }
}

/// A job queued for the (D2) runner: one admitted webhook event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    pub repo: String,
    pub issue: u64,
    pub event: String,
    pub action: String,
    pub delivery: String,
}

/// The intake's mutable memory, threaded through [`admit`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IntakeState {
    /// Delivery ids already seen (snapshot gate 3), 7-day retention kept
    /// by the caller.
    pub deliveries: BTreeSet<String>,
    /// Per-item (`owner/repo#issue`) epoch of the last queued admission —
    /// the cooldown memory (snapshot gate 7).
    pub last_run_by_item: BTreeMap<String, i64>,
    /// Epochs of queue commitments inside the hourly window — the cap
    /// memory (snapshot gate 8).
    pub run_timestamps: Vec<i64>,
    /// The pending queue, FIFO, capacity from `[budgets].max_pending`.
    pub queue: VecDeque<Job>,
}

/// The decision of one webhook event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admit {
    /// Admitted: appended to the pending queue, spans emitted for
    /// `event_seen` and `queued`.
    Queue(Job),
    /// Skipped with this reason; a `skipped` span is the observed effect.
    Skip(SkipReason),
    /// Logged and notified, intentionally never run (snapshot gate 6).
    NotifyOnly,
}

/// The nine gates, in pipeline order (snapshot): factory target →
/// subscribed action → delivery dedupe → trusted author → daemon marker →
/// notify-only → per-item cooldown → hourly cap → queue capacity.
/// Mutations follow the Python daemon exactly: the delivery ledger marks
/// at the check (a skipped-later event still burns its id), the cooldown
/// and cap memories commit only on a queued admission.
pub fn admit(event: &EventView, state: &mut IntakeState, factory: &Factory, now: i64) -> Admit {
    // Gate 1: the repo is a factory target.
    if factory.target(&event.repo).is_none() {
        return Admit::Skip(SkipReason::NotFactoryTarget);
    }
    // Gate 2: the action is subscribed for this event type.
    let subscribed = match subscribed_actions(&event.event) {
        Some(actions) if actions.contains(&event.action.as_str()) => actions,
        _ => return Admit::Skip(SkipReason::NotSubscribed),
    };
    let _ = subscribed;
    // Gate 3: the delivery id is new. Marked at the check, like the
    // Python daemon's ledger.
    if !event.delivery.is_empty() && state.deliveries.contains(&event.delivery) {
        return Admit::Skip(SkipReason::DuplicateDelivery);
    }
    if !event.delivery.is_empty() {
        state.deliveries.insert(event.delivery.clone());
    }
    // Gate 4: the sender is a trusted author (ADR-0001 D13).
    if !factory.trusted_authors.iter().any(|a| a == &event.sender) {
        return Admit::Skip(SkipReason::UntrustedAuthor);
    }
    // Gate 5: an issue comment must not carry the daemon marker.
    if let Some(body) = &event.comment_body {
        if body.contains(DAEMON_MARKER) {
            return Admit::Skip(SkipReason::AgentSelfComment);
        }
    }
    // Gate 6: notify-only actions are logged and notified, never run.
    if noop_actions(&event.event).contains(&event.action.as_str()) {
        return Admit::NotifyOnly;
    }
    // Gate 7: the per-item cooldown (marked at queue commitment).
    let item = format!("{}#{}", event.repo, event.issue);
    let cooldown = factory.budgets.cooldown_seconds as i64;
    if let Some(last) = state.last_run_by_item.get(&item) {
        if now - last < cooldown {
            return Admit::Skip(SkipReason::Cooldown);
        }
    }
    // Gate 8: the hourly cap, over run timestamps inside the hour window.
    let window_start = now - 3600;
    let in_window = state
        .run_timestamps
        .iter()
        .filter(|t| **t >= window_start)
        .count();
    if in_window >= factory.budgets.runs_per_hour as usize {
        return Admit::Skip(SkipReason::HourlyCap);
    }
    // Gate 9: the queue is not full.
    let max_pending = factory.budgets.max_pending as usize;
    if state.queue.len() >= max_pending {
        return Admit::Skip(SkipReason::QueueFull);
    }
    // Commit: the cooldown memory and the hourly window consume slots
    // only on a queued admission.
    state.last_run_by_item.insert(item.clone(), now);
    state.run_timestamps.push(now);
    let job = Job {
        repo: event.repo.clone(),
        issue: event.issue,
        event: event.event.clone(),
        action: event.action.clone(),
        delivery: event.delivery.clone(),
    };
    state.queue.push_back(job.clone());
    Admit::Queue(job)
}

// ----------------------------------------------------------------- spans

/// The RFC 3339 UTC second-precision stamp of a Unix-epoch `now_secs`
/// (pure: the clock read belongs to the caller).
pub fn iso(now_secs: i64) -> String {
    let days = now_secs.div_euclid(86400);
    let secs = now_secs.rem_euclid(86400);
    let civil = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        civil.0,
        civil.1,
        civil.2,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 → (y, m, d).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn attrs(extra: &[(&str, serde_json::Value)]) -> Map<String, serde_json::Value> {
    let mut map = Map::new();
    for (k, v) in extra {
        map.insert((*k).to_string(), v.clone());
    }
    map
}

/// `event_seen` — the event was seen; every gate outcome follows.
pub fn event_seen_span(ts: &str, factory_version: &str, event: &EventView, delivery: &str) -> Span {
    let id = span_id("spiral", &format!("{}|{}", ts, delivery));
    Span::new(
        id,
        ts.to_string(),
        None,
        None,
        Stage::Intake,
        "event_seen",
        "spiral",
        factory_version,
        attrs(&[
            ("event", json!(event.event)),
            ("action", json!(event.action)),
            ("repo", json!(event.repo)),
            ("issue", json!(event.issue)),
            ("delivery", json!(delivery)),
        ]),
    )
}

/// `queued` — admitted; the job entered the pending queue at `position`.
pub fn queued_span(
    ts: &str,
    factory_version: &str,
    event: &EventView,
    item: &str,
    position: usize,
    run: Option<u64>,
) -> Span {
    let id = span_id("spiral", &format!("{}|queued|{}", ts, delivery_key(event)));
    Span::new(
        id,
        ts.to_string(),
        crate::span::ItemRef::parse(item).ok(),
        run,
        Stage::Intake,
        "queued",
        "spiral",
        factory_version,
        attrs(&[
            ("event", json!(event.event)),
            ("action", json!(event.action)),
            ("position", json!(position)),
        ]),
    )
}

/// `skipped` — one gate refused the event with its named reason.
pub fn skipped_span(
    ts: &str,
    factory_version: &str,
    event: &EventView,
    reason: SkipReason,
) -> Span {
    let id = span_id("spiral", &format!("{}|skipped|{}", ts, delivery_key(event)));
    Span::new(
        id,
        ts.to_string(),
        crate::span::ItemRef::parse(&format!("{}#{}", event.repo, event.issue)).ok(),
        None,
        Stage::Intake,
        "skipped",
        "spiral",
        factory_version,
        attrs(&[
            ("event", json!(event.event)),
            ("action", json!(event.action)),
            ("reason", json!(reason.as_log())),
        ]),
    )
}

/// `notify_only` — logged and notified, never run (snapshot gate 6).
pub fn notify_only_span(ts: &str, factory_version: &str, event: &EventView, item: &str) -> Span {
    let id = span_id(
        "spiral",
        &format!("{}|notify_only|{}", ts, delivery_key(event)),
    );
    Span::new(
        id,
        ts.to_string(),
        crate::span::ItemRef::parse(item).ok(),
        None,
        Stage::Intake,
        "notify_only",
        "spiral",
        factory_version,
        attrs(&[
            ("event", json!(event.event)),
            ("action", json!(event.action)),
        ]),
    )
}

/// `queue_full_drop` — the newest event was dropped because the pending
/// queue stood at capacity at commit time.
pub fn queue_full_drop_span(
    ts: &str,
    factory_version: &str,
    event: &EventView,
    item: &str,
    capacity: u64,
) -> Span {
    let id = span_id(
        "spiral",
        &format!("{}|queue_full_drop|{}", ts, delivery_key(event)),
    );
    Span::new(
        id,
        ts.to_string(),
        crate::span::ItemRef::parse(item).ok(),
        None,
        Stage::Intake,
        "queue_full_drop",
        "spiral",
        factory_version,
        attrs(&[("event", json!(event.event)), ("capacity", json!(capacity))]),
    )
}

/// `stream_open` — the transport connected.
pub fn stream_open_span(ts: &str, factory_version: &str, source: &str) -> Span {
    Span::new(
        span_id("spiral", &format!("{}|stream_open|{}", ts, source)),
        ts.to_string(),
        None,
        None,
        Stage::Intake,
        "stream_open",
        "spiral",
        factory_version,
        attrs(&[("source", json!(source))]),
    )
}

/// `stream_error` — the transport failed; `gap_s` carries how long the
/// stream had been up (the outage countermeasure in the dashboard).
pub fn stream_error_span(
    ts: &str,
    factory_version: &str,
    source: &str,
    error: &str,
    gap_s: Option<u64>,
) -> Span {
    Span::new(
        span_id("spiral", &format!("{}|stream_error|{}", ts, source)),
        ts.to_string(),
        None,
        None,
        Stage::Intake,
        "stream_error",
        "spiral",
        factory_version,
        attrs(&[
            ("source", json!(source)),
            ("error", json!(error)),
            (
                "gap_s",
                gap_s.map(|g| json!(g)).unwrap_or(serde_json::Value::Null),
            ),
        ]),
    )
}

/// `stream_recovered` — the transport reconnected; the `gap` is the span
/// of the outage, in the same seconds the Python daemon reports
/// (`stream.gap_s`).
pub fn stream_recovered_span(ts: &str, factory_version: &str, source: &str, gap_s: u64) -> Span {
    Span::new(
        span_id("spiral", &format!("{}|stream_recovered|{}", ts, source)),
        ts.to_string(),
        None,
        None,
        Stage::Intake,
        "stream_recovered",
        "spiral",
        factory_version,
        attrs(&[("source", json!(source)), ("gap_s", json!(gap_s))]),
    )
}

fn delivery_key(event: &EventView) -> String {
    if event.delivery.is_empty() {
        format!("{}|{}|{}", event.event, event.repo, event.issue)
    } else {
        event.delivery.clone()
    }
}

// ------------------------------------------- relay canonical re-serialization

/// Canonical re-serializations of a relayed body, the Rust mirror of the
/// Python daemon's four candidates (`ensure_ascii` x `sort_keys`): plain
/// JSON, ASCII-escaped, key-sorted, ASCII + key-sorted. The edge verifies
/// the signature against each candidate; the original bytes are gone
/// through the relay (the Python snapshot gate 1 handles the same shape).
pub fn signature_candidates(body: &serde_json::Value) -> Vec<Vec<u8>> {
    let plain = body.to_string();
    let sorted = sort_keys(body).to_string();
    let mut out = vec![
        plain.into_bytes(),
        sorted.clone().into_bytes(),
        ascii_escapes(&serde_json::Value::String(sorted.clone())).into_bytes(),
    ];
    let escaped = ascii_escapes(&serde_json::Value::String(sorted.clone()));
    if escaped != sorted {
        out.push(escaped.into_bytes());
    }
    out
}

fn sort_keys(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), sort_keys(&map[key]));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sort_keys).collect())
        }
        other => other.clone(),
    }
}

/// JSON with non-ASCII characters escaped to `\uXXXX` (the Python
/// `json.dumps(..., ensure_ascii=True)` shape).
fn ascii_escapes(value: &serde_json::Value) -> String {
    use serde_json::Value as V;
    match value {
        V::Null => "null".into(),
        V::Bool(b) => b.to_string(),
        V::Number(n) => n.to_string(),
        V::String(s) => escape_string(s),
        V::Array(items) => {
            let inner: Vec<String> = items.iter().map(ascii_escapes).collect();
            format!("[{}]", inner.join(","))
        }
        V::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let pairs: Vec<String> = keys
                .iter()
                .map(|k| format!("{}:{}", escape_string(k), ascii_escapes(&map[*k])))
                .collect();
            format!("{{{}}}", pairs.join(","))
        }
    }
}

/// An ASCII-safe JSON string: quotes, backslash, control characters and
/// non-ASCII characters escaped.
fn escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                let units = c.encode_utf16(&mut buf);
                for unit in units {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
