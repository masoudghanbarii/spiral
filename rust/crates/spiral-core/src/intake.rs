//! spiral_core::intake - the pure half of the intake capability
//! (ADR-0001 D1, issue #40, Phase 5). The Python daemon's front door,
//! ported: parse an SSE frame from the relay, verify the webhook
//! signature, and decide what an event may do - run, only notify, or be
//! skipped with a named reason.
//!
//! The gate pipeline and every effective value follow the owner-provided
//! snapshot at `docs/adr/0001/assets/daemon-snapshot/` (the behavioural
//! contract of the Python `issue-agent` daemon), reordered per the issue:
//!
//!   1. the repo is a factory target (and names a work item); then gate
//!      1b (issue #127) requires the event's source inside the
//!      definition's intake routing (an absent routing matches all),
//!   2. the action is subscribed,
//!   3. the delivery id was not seen before,
//!   4. the sender is in `trusted_authors`,
//!   5. an issue comment does not carry the daemon marker,
//!   6. the action is not notify-only,
//!   7. the per-item cooldown has passed,
//!   8. the hourly cap is not reached,
//!   9. the queue is not full.
//!
//! Every skip names its reason and is never silent; a full queue drops the
//! new event under its own span kind (`queue_full_drop`). Relay
//! configuration - the relay URL and hook secret - lives at the edge and
//! is never part of a span; signature verification here takes the secret
//! as a parameter. Nothing in this module reads a file, a clock or a
//! process: time arrives as `now`, bytes arrive as parameters (ADR-0001
//! D2).

use crate::admission::{Disposition, LedgerEntry};
use crate::factory::Factory;
use crate::span::{span_id, ItemRef, Span, Stage};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;

/// The anti-loop marker every comment the daemon posts carries (snapshot
/// §5): an issue comment with this text is the agent's own output.
pub const DAEMON_MARKER: &str = "<!-- issue-agent:autonomous-run -->";

/// The subscribed event types and their actions (snapshot §4). An event
/// type not listed lets no action pass, so an unknown type is never a run.
pub const SUBSCRIBED_ACTIONS: &[(&str, &[&str])] = &[
    (
        "issues",
        &[
            "opened",
            "edited",
            "reopened",
            "assigned",
            "labeled",
            "closed",
            "status_changed",
        ],
    ),
    ("issue_comment", &["created", "edited"]),
];

/// The no-op actions (snapshot §6): logged and notified, no run.
pub const NOTIFY_ONLY_ACTIONS: &[(&str, &[&str])] = &[("issues", &["closed", "status_changed"])];

/// The delivery-id retention, in seconds (snapshot §2): 7 days.
const DELIVERY_RETENTION: f64 = 7.0 * 24.0 * 3600.0;

/// The hourly-cap window, in seconds (snapshot §8): 1 hour.
pub const HOUR_WINDOW: f64 = 3600.0;

/// Whether the event type's action is subscribed (snapshot §4).
pub fn is_subscribed(event: &str, action: &str) -> bool {
    SUBSCRIBED_ACTIONS
        .iter()
        .any(|(event_type, actions)| *event_type == event && actions.contains(&action))
}

/// Whether the event type's action is notify-only (snapshot §6).
pub fn is_notify_only(event: &str, action: &str) -> bool {
    NOTIFY_ONLY_ACTIONS
        .iter()
        .any(|(event_type, actions)| *event_type == event && actions.contains(&action))
}

// ---------------------------------------------------------------------------
// SSE framing
// ---------------------------------------------------------------------------

/// One event of a `text/event-stream` chunk, as [`parse_sse`] framed it:
/// the GitHub event type (`x-github-event`), the delivery GUID
/// (`x-github-delivery`), the forwarded signature header when the relay
/// passes one through, and the data payload - multi-line `data:` fields
/// joined with `\n`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SseEvent {
    /// The event type: `issues`, `issue_comment`, `ping`, …
    pub event: String,
    /// The delivery GUID; one event may be redelivered, and the dedupe
    /// gate keys on this.
    pub delivery: String,
    /// The signature header (`sha256=<hex>`) when the relay forwards it.
    pub signature: Option<String>,
    /// The data payload, `data:` lines joined with `\n`.
    pub data: String,
}

/// Frame the SSE chunk's lines as events (the issue's `parse_sse`).
///
/// `chunk_lines` are the lines of zero or more frames, cut by one or more
/// blank lines; a final frame without a trailing blank still parses, so a
/// caller may flush a frame at the end of a stream. `:` comment lines
/// (the keepalives) are ignored; a `data:` field may span several lines,
/// which join with `\n` in order; the optional `x-hub-signature-256` field
/// covers relays that pass the signature header through as a field.
/// Line-end `\r` is stripped here, so the caller need not.
pub fn parse_sse<S: AsRef<str>>(chunk_lines: &[S]) -> Vec<SseEvent> {
    let mut events = Vec::new();
    let mut event = String::new();
    let mut delivery = String::new();
    let mut signature: Option<String> = None;
    let mut data: Vec<String> = Vec::new();

    fn flush(
        event: &mut String,
        delivery: &mut String,
        signature: &mut Option<String>,
        data: &mut Vec<String>,
        events: &mut Vec<SseEvent>,
    ) {
        if event.is_empty() && delivery.is_empty() && signature.is_none() && data.is_empty() {
            return;
        }
        events.push(SseEvent {
            event: std::mem::take(event),
            delivery: std::mem::take(delivery),
            signature: signature.take(),
            data: std::mem::take(data).join("\n"),
        });
    }

    for line in chunk_lines {
        let line = line.as_ref();
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            flush(
                &mut event,
                &mut delivery,
                &mut signature,
                &mut data,
                &mut events,
            );
            continue;
        }
        // The keepalives start with `:` (snapshot §0) and are ignored.
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => event = value.to_string(),
            "id" => delivery = value.to_string(),
            "data" => data.push(value.to_string()),
            "x-hub-signature-256" => signature = Some(value.to_string()),
            _ => {}
        }
    }
    // A last frame without a trailing blank is still a frame.
    flush(
        &mut event,
        &mut delivery,
        &mut signature,
        &mut data,
        &mut events,
    );
    events
}

// ---------------------------------------------------------------------------
// The webhook event
// ---------------------------------------------------------------------------

/// One webhook event, as the gates see it: the event type, the delivery,
/// the signature header, and the parsed body. Built by
/// [`WebhookEvent::parse`] from an [`SseEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct WebhookEvent {
    /// The event type: `issues`, `issue_comment`, …
    pub event: String,
    /// The delivery GUID (the dedupe key).
    pub delivery: String,
    /// The signature header, when the relay carries one.
    pub signature: Option<String>,
    /// The parsed webhook body, or `None` when the payload is not a JSON
    /// object. Every accessor treats it leniently: a missing piece fails
    /// its gate, fail-closed (snapshot §1's spirit).
    pub body: Option<Value>,
}

impl WebhookEvent {
    /// The webhook event behind an SSE event. A relay like smee.io
    /// forwards the webhook as a parsed JSON envelope
    /// `{"headers": {…}, "body": {…}}` - there the event type, delivery
    /// and signature come from `headers["x-github-event"]`,
    /// `headers["x-github-delivery"]` and `headers["x-hub-signature-256"]`
    /// (falling back to the frame's own fields), and the body is the
    /// envelope's `body`. Any other payload is the webhook body itself.
    pub fn parse(sse: &SseEvent) -> WebhookEvent {
        let data: Option<Value> = serde_json::from_str(&sse.data).ok();
        let envelope = data.as_ref().and_then(|value| {
            let headers = value.get("headers")?;
            let body = value.get("body")?;
            (headers.is_object() && value.as_object().is_some_and(|map| map.len() == 2))
                .then_some((headers, body))
        });
        match envelope {
            Some((headers, body)) => WebhookEvent {
                event: headers
                    .get("x-github-event")
                    .and_then(Value::as_str)
                    .unwrap_or(&sse.event)
                    .to_string(),
                delivery: headers
                    .get("x-github-delivery")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| sse.delivery.clone()),
                signature: headers
                    .get("x-hub-signature-256")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| sse.signature.clone()),
                body: Some(body.clone()),
            },
            None => WebhookEvent {
                event: sse.event.clone(),
                delivery: sse.delivery.clone(),
                signature: sse.signature.clone(),
                body: data,
            },
        }
    }

    /// One dotted path into the body's object tree, or `None` anywhere.
    fn pick(&self, path: &[&str]) -> Option<&Value> {
        let mut value = self.body.as_ref()?;
        for key in path {
            value = value.get(*key)?;
        }
        Some(value)
    }

    /// `repository.full_name`, `owner/name`.
    pub fn repo(&self) -> Option<&str> {
        self.pick(&["repository", "full_name"])
            .and_then(Value::as_str)
    }

    /// The issue's label names (`issue.labels[].name`), when the
    /// payload carries them. The intake routing's `labels` list
    /// matches against these (issue #127) - an issue event carries its
    /// own labels, an `issue_comment` payload carries the labels of
    /// the issue the comment is on.
    pub fn label_names(&self) -> Vec<&str> {
        match self.pick(&["issue", "labels"]).and_then(Value::as_array) {
            Some(labels) => labels
                .iter()
                .filter_map(|label| label.get("name").and_then(Value::as_str))
                .collect(),
            None => Vec::new(),
        }
    }

    /// The comment's GitHub id of an `issue_comment` event, when the
    /// payload carries one - the comment's identity in the intake
    /// registry's event key (issue #127).
    pub fn comment_id(&self) -> Option<u64> {
        self.pick(&["comment", "id"]).and_then(Value::as_u64)
    }

    /// The webhook's action (`opened`, `created`, `labeled`, …).
    pub fn action(&self) -> Option<&str> {
        self.pick(&["action"]).and_then(Value::as_str)
    }

    /// `sender.login` (the gate-4 author).
    pub fn login(&self) -> Option<&str> {
        self.pick(&["sender", "login"]).and_then(Value::as_str)
    }

    /// The issue number of the event body, when present.
    pub fn issue_number(&self) -> Option<u64> {
        self.pick(&["issue", "number"]).and_then(Value::as_u64)
    }

    /// The work item the event is about: `owner/repo#issue`. `None` when
    /// the payload lacks either half - the first gate fails it closed.
    pub fn item(&self) -> Option<ItemRef> {
        let repo = self.repo()?;
        let issue = self.issue_number()?;
        ItemRef::parse(&format!("{repo}#{issue}")).ok()
    }

    /// The comment body of an `issue_comment` event (the marker gate
    /// reads it; snapshot §5).
    pub fn comment_body(&self) -> Option<&str> {
        self.pick(&["comment", "body"]).and_then(Value::as_str)
    }

    /// The sender's GitHub numeric account id (issue #139): the stable
    /// identity the loop guard keys on - the id survives a rename, a
    /// login does not. A numeric string is accepted too; anything else
    /// has no id to key on.
    pub fn sender_id(&self) -> Option<u64> {
        match self.pick(&["sender", "id"]) {
            Some(Value::Number(number)) => number.as_u64(),
            Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
            _ => None,
        }
    }

    /// `sender.type` (`User`, `Bot`, …), when the payload carries it.
    pub fn sender_type(&self) -> Option<&str> {
        self.pick(&["sender", "type"]).and_then(Value::as_str)
    }

    /// The commit hash the payload carries, before normalisation (issue
    /// #139): the first commit-shaped field the payload names - a
    /// `status`'s `sha`, a check run's or suite's `head_sha`, a pull
    /// request's `head.sha`, a comment's `commit_id`, a workflow run's
    /// `head_sha`. `None` when the payload names no commit - issue and
    /// comment events correlate by item, not by commit.
    pub fn commit_seed(&self) -> Option<&str> {
        const PATHS: [&[&str]; 6] = [
            &["sha"],
            &["check_run", "head_sha"],
            &["check_suite", "head_sha"],
            &["pull_request", "head", "sha"],
            &["comment", "commit_id"],
            &["workflow_run", "head_sha"],
        ];
        for path in PATHS {
            match self.pick(path) {
                Some(Value::String(sha)) if !sha.trim().is_empty() => return Some(sha),
                _ => {}
            }
        }
        None
    }
}

/// The relay configuration of a `local.toml` text (issue #40): the
/// `[intake]` table's `relay_url` and `hook_secret`, read where the
/// watcher's `health_urls` table is read. Unknown tables and keys are
/// ignored; a missing table, a missing key, or an empty value - a
/// signature against an empty secret verifies nothing - is no intake,
/// and the caller refuses to run with neither configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntakeConfig {
    /// The smee.io relay URL of the GitHub webhook.
    pub relay_url: String,
    /// The webhook secret, held only here and passed on as a parameter.
    pub hook_secret: String,
}

/// [`IntakeConfig`] out of a `local.toml` text; `None` when the file is
/// broken, the table missing, or either value empty.
pub fn intake_config(text: &str) -> Option<IntakeConfig> {
    #[derive(Debug, Default, Deserialize)]
    struct LocalIntake {
        /// Only the `[intake]` table of the file matters here.
        #[serde(default)]
        intake: IntakeTable,
    }
    #[derive(Debug, Default, Deserialize)]
    struct IntakeTable {
        #[serde(default)]
        relay_url: String,
        #[serde(default)]
        hook_secret: String,
    }
    let table = toml::from_str::<LocalIntake>(text).ok()?.intake;
    let config = IntakeConfig {
        relay_url: table.relay_url.trim().to_string(),
        hook_secret: table.hook_secret.trim().to_string(),
    };
    if config.relay_url.is_empty() || config.hook_secret.is_empty() {
        return None;
    }
    Some(config)
}

// ---------------------------------------------------------------------------
// Signature verification
// ---------------------------------------------------------------------------

type HmacSha256 = Hmac<Sha256>;

/// Verify a `sha256=<hex>` signature header over the exact `body` bytes
/// with `secret` (the issue's `verified` primitive; RFC 4231's vectors fit
/// it directly). The comparison is constant time (via `hmac`'s
/// `verify_slice`). Missing `sha256=` prefix, wrong length, or non-hex
/// characters are all malformed: rejected, fail-closed.
pub fn verify_signature(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Some(digest) = hex_digest(hex) else {
        return false;
    };
    let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
        Ok(mac) => mac,
        // A zero-length HMAC key is (practically) impossible; fail closed.
        Err(_) => return false,
    };
    mac.update(body);
    mac.verify_slice(&digest).is_ok()
}

/// The header [`verify_signature`] accepts for `body`.
pub fn sign(secret: &str, body: &[u8]) -> String {
    let mut out = String::from("sha256=");
    if let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) {
        mac.update(body);
        for byte in mac.finalize().into_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// Verify a signature over a *relayed* event. The relay re-serialises the
/// webhook body, so the original bytes are gone (snapshot §1): first the
/// raw `data` bytes, then the body's four canonical serialisations -
/// compact, with and without sorted keys, with and without ASCII
/// escaping - exactly the four `json.dumps(body, separators=(",", ":"))`
/// shapeshifts the Python accepts.
pub fn verify_signature_relayed(
    secret: &str,
    data: &str,
    body: Option<&Value>,
    header: &str,
) -> bool {
    if verify_signature(secret, data.as_bytes(), header) {
        return true;
    }
    let Some(body) = body else {
        return false;
    };
    let forms = [
        canonical(body, false, false),
        canonical(body, true, false),
        canonical(body, false, true),
        canonical(body, true, true),
    ];
    forms
        .iter()
        .any(|form| verify_signature(secret, form.as_bytes(), header))
}

/// Decode an even-length hex string (any case) to bytes; `None` on any
/// other shape or character.
fn hex_digest(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        bytes.push((hi << 4) | lo);
    }
    Some(bytes)
}

/// The compact JSON of `value`: no spaces, keys in insertion order
/// (`sorted: false`) or ascending order (`sorted: true`), strings left as
/// UTF-8 (`ascii: false`) or ASCII-escaped (`ascii: true`) - the
/// canonical serialisations the relay's signature may have been computed
/// over (snapshot §1).
fn canonical(value: &Value, sorted: bool, ascii: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, value, sorted, ascii);
    out
}

fn write_value(out: &mut String, value: &Value, sorted: bool, ascii: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_string(out, text, ascii),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item, sorted, ascii);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if sorted {
                // Python's `sort_keys` orders by Unicode code point, which
                // is the byte order UTF-8 gives - `str`'s own `Ord`.
                entries.sort_by(|first, second| first.0.cmp(second.0));
            }
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, key, ascii);
                out.push(':');
                write_value(out, value, sorted, ascii);
            }
            out.push('}');
        }
    }
}

/// One JSON string, compact: the short escapes, lowercase `\u00xx` for
/// control characters, and (with `ascii`) lowercase `\uXXXX` - with
/// surrogate pairs above the basic plane - for every non-ASCII character.
fn write_string(out: &mut String, text: &str, ascii: bool) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) < 0x7f => out.push(c),
            c if !ascii => out.push(c),
            c => {
                let code = c as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let code = code - 0x1_0000;
                    let high = 0xd800 + (code >> 10);
                    let low = 0xdc00 + (code & 0x3ff);
                    out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// `job_cancelled` (issue #6191): an admitted job withdrawn at the
/// dispatch boundary before any work started — no agent process, no
/// worktree, branch or pull request, and the job already popped out of
/// the queue so it never lingers as `queued` / pending.
///
/// `span.run` stays `None` on purpose: `view.runs` and run-counting
/// scorecards must never absorb a run that never started. The run id
/// the queue reserved rides as `attrs.run_id` for the audit trail, and
/// `attrs.reason` carries the machine-readable cause the state fold
/// surfaces on `ItemView::cancel_reason`.
pub fn job_cancelled_span(
    job: &IntakeJob,
    run: u64,
    reason: &str,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs_event(&job.event, &job.action, &job.delivery);
    attrs.insert("run_id".into(), json!(run));
    attrs.insert("reason".into(), json!(reason));
    attrs.insert("boundary".into(), json!("dispatch"));
    let event = WebhookEvent {
        event: job.event.clone(),
        delivery: job.delivery.clone(),
        signature: None,
        body: job.payload.clone(),
    };
    if let Some(login) = event.login() {
        attrs.insert("sender".into(), json!(login));
    }
    if let Some(owner) = &job.owner {
        attrs.insert("owner".into(), json!(owner));
    }
    let mut span = intake_span(
        format!("job_cancelled|{}", job.delivery),
        ts,
        Some(job.item.clone()),
        "job_cancelled",
        attrs,
        factory,
    );
    crate::attribution::from_job(&job.item, job.payload.as_ref()).apply_to(&mut span);
    span
}

// ---------------------------------------------------------------------------
// State and the gate pipeline
// ---------------------------------------------------------------------------

/// One admitted run, waiting in the queue for the runner (snapshot §9).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct IntakeJob {
    /// `owner/repo#issue`, the work item the run is about.
    pub item: ItemRef,
    /// The event type that triggered it (`issues`, `issue_comment`).
    pub event: String,
    /// The subscribed action (`opened`, `created`, …).
    pub action: String,
    /// The delivery GUID; the run's audit trail back to the event.
    pub delivery: String,
    /// The enqueue epoch - from `now` (the cooldown's key, snapshot §7).
    pub queued_epoch: f64,
    /// The webhook body the job was queued from (issue #41): the
    /// builder prompt's issue material (title, body, labels,
    /// assignees, the sender's login and any triggering comment) reads
    /// straight off it, exactly as the daemon's prompt builder did.
    /// `None` when the body was not a JSON object - a queued job always
    /// has one (a payload without an item cannot pass the gates).
    pub payload: Option<Value>,
    /// The target's resolved owner (issue #126): the email the factory
    /// speaks - never an opaque account id. `None` when the target
    /// names no owner (or the job was built before the resolution
    /// wired); the queued span carries it as `attrs.owner`, the run
    /// spans inherit it.
    pub owner: Option<String>,
    /// The resolved runner fleet (issue #208): what the job's own
    /// workspace resolved to at enqueue time - the target's explicit
    /// selection, the workspace's own configuration or the labeled
    /// fallback, decided then, stamped on the queued span as
    /// `attrs.runner` (beside `attrs.runner_via` at the edges) and
    /// never silently re-resolved at the dispatch. The dispatch-side
    /// re-validation judges the OWNER's authority (the directory), not
    /// the fleet, so a fleet change never rewrites a queued job's
    /// destination mid queue. `None` only on jobs built before the
    /// resolution wired.
    pub runner: Option<String>,
    /// The requested model (issue #190): the chain entry the job's own
    /// planning resolved at enqueue - the dispatch plan's first entry
    /// (`crate::model_fallback::dispatch` over the factory's models),
    /// canonical: aliases routed off. Decided once, stamped on the
    /// queued span as `attrs.model`, and never re-resolved at the
    /// dispatch (the fleet resolution's #208 shape): a later change of
    /// the workspace default or of the chain rewrites nothing - the
    /// record snapshots what was planned, the folds read the trace,
    /// never live config. `None` when the factory names no resolvable
    /// chain - the queued span carries no `model` at all (the pre-#190
    /// serialisation), never an empty string.
    pub model: Option<String>,
    /// The manual force-start flag (issue #141): the run was invoked by
    /// an operator, not by a gate - the pre-analysis checks never ran
    /// for it, and the enqueue went out with elevated priority. The
    /// automatic path never sets it: every `IntakeJob` the gate
    /// pipeline queues carries `false`.
    pub force_start: bool,
    /// The stage the dispatch enters (issue #200): the entry stage's
    /// key when the line declares stages, empty on the flat queue -
    /// the pre-#200 spelling. The queued span stamps it as
    /// `attrs.stage`; the dispatch resolves the row's capacity
    /// against the live definition, falling back to the snapshot.
    pub stage: String,
    /// The step the job's row is (issue #200): empty at intake - the
    /// dispatch names the step(s) when it fans out - and stamped on
    /// the queued span as `attrs.step` only when set, never an empty
    /// string.
    pub step: String,
}

/// Why a gate skipped the event. Variants in gate order; `as_str` gives
/// the span-attribute name. The full-queue case skips here under the
/// `Admit` umbrella and lands in the trace as its own `queue_full_drop`
/// span kind (snapshot §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The repo is not a factory target, or the payload names no work
    /// item and cannot name one fail-closed.
    RepoNotWatched,
    /// The event type's action is not subscribed (snapshot §4).
    ActionNotSubscribed,
    /// The delivery GUID was seen before (snapshot §2).
    DuplicateDelivery,
    /// The sender is outside `trusted_authors` (ADR-0001 D12: only those
    /// may start or steer work).
    UntrustedAuthor,
    /// The comment carries the daemon's own marker (snapshot §5).
    AgentSelfComment,
    /// The item's cooldown window is still open (snapshot §7).
    Cooldown,
    /// The hourly cap is reached (snapshot §8).
    HourlyCap,
    /// The queue is at capacity; the new job is dropped (snapshot §9).
    QueueFull,
    /// The webhook signature did not verify (snapshot §1): the
    /// transport gate's verdict, fail-closed on a missing header too.
    /// `admit` never returns it - the runner verifies before it admits.
    BadSignature,
    /// The intake routing (issue #127): the event's source is outside
    /// this definition's declared responsibility, so another
    /// definition owns the event. `admit` returns it as its gate 1b.
    NotRouted,
    /// The intake registry (issue #127): another pipeline definition
    /// already claimed the event - the claim edge's verdict, after the
    /// gates passed, before anything is queued. `admit` never returns
    /// it (the registry is an edge: the file side lives in
    /// `spiral_store::intake_claims`).
    ClaimedElsewhere,
    /// The admission ledger (issues #234, #249): the event is already
    /// admitted - a durable record exists under the event's admission
    /// key, whatever its disposition (the failed-acknowledgement one
    /// included) and whatever happened to the job it queued. One
    /// event, at most one run; the ledger refuses the rest.
    AlreadyAdmitted,
    /// The admission ledger cannot account for the event (issue #249):
    /// a ledger that reads or writes not. Queueing would bypass the
    /// durable admission record, so the event drops instead - the
    /// ledger edge's fail-closed verdict, like the registry's.
    AdmissionUnavailable,
    /// The intake registry cannot account for the event (issue #127):
    /// a claim that could not be consulted or recorded, or an event
    /// with no claimable identity. Queuing would bypass the registry,
    /// so the event drops instead. The claim edge's verdict.
    RegistryUnavailable,
    /// The target's owner does not resolve (issue #126): the account
    /// is unknown, inactive, not human, or disconnected - the reason's
    /// detail rides the span's `owner_reason` attribute, the configured
    /// email rides `owner`. The gate is directory-dependent, so the
    /// intake judges it, `admit` does not.
    OwnerUnresolved,
    /// The loop guard (issue #139): the sender is the agent's own
    /// account - the event's author matched the configured stable
    /// account id, identity the guard keys on instead of the display
    /// name. The agent's own action never triggers another run.
    AgentSelfIdentity,
    /// The loop guard (issue #139): the sender is a registered bot
    /// identity - or a `Bot`-typed sender, under the conservative
    /// default. Automation's comments and actions never trigger runs.
    BotIdentity,
    /// The loop guard (issue #139): the item already has
    /// `loop_guard.max_runs_per_item` enqueues inside the count window,
    /// so this one would exceed the per-issue and per-pull-request
    /// ceiling - count-based, in addition to the time-based cooldown.
    RunsPerItem,
    /// The sender is listed in `factory.paused_senders` (issue #6191):
    /// temporarily paused from causing work to start. At enqueue a new
    /// event skips with this reason; at dispatch an already-queued job
    /// is cancelled with it rather than left pending.
    SenderPaused,
    /// The repository slug (issue #225): the payload's
    /// `repository.full_name` is not a valid `owner/name` slug - a
    /// traversal sequence, all dots, an off-alphabet owner among the
    /// causes - so the event is adversarial or foreign to the forge.
    /// The dot-prefixed special repositories (`.github` among them) are
    /// valid; they never land here.
    BadRepoSlug,
    /// The resolved runner fleet refuses the principal (issue #208):
    /// the workspace's resolution landed on a restricted fleet and the
    /// run's owner (the resolved email, issue #126) is
    /// not among its members - or the restricted fleet's resolution
    /// carried no principal at all. Deterministic: the same input
    /// denies with the same reason every time, never a sibling member
    /// or another fleet. The gate is wiring-dependent (the fleet
    /// declarations and the directory both read at the edge), so the
    /// intake judges it, the pure `admit` does not; the fleet and the
    /// failure's reason ride the span's `fleet` and `access_reason`
    /// attributes.
    FleetUnauthorized,
    /// The serialized payload the event queues exceeds the worker
    /// delivery's bound (issue #175): the bytes the runner would hand
    /// its agent - the context envelope is built from this payload -
    /// cross `[delivery_limits]`'s ceiling, and a delivery the worker
    /// cannot take never queues. Deterministic: the same body refuses
    /// every time; the size and the bound ride the skip's span as
    /// `payload_bytes` and `max_payload_bytes`.
    PayloadTooLarge,
    /// The subscription runner's flag is off (issue #162): the event
    /// names a subscription runner the deployment has not opened - the
    /// flag (`SPIRAL_FLAG_SUBSCRIPTION_RUNNER`) gates the whole path at
    /// the intake edge, so the event drops with this reason instead of
    /// queueing a run the dispatch would refuse anyway. Deterministic:
    /// the same flag state refuses every time; one code, `flag_off`,
    /// the same spelling every layer carries.
    SubscriptionRunnerFlagOff,
}

impl SkipReason {
    /// The span attribute spelling: `repo_not_watched`,
    /// `action_not_subscribed`, `duplicate_delivery`, `untrusted_author`,
    /// `agent_self_comment`, `cooldown`, `hourly_cap`, `queue_full`,
    /// `bad_signature`, `not_routed`, `claimed_elsewhere`,
    /// `registry_unavailable`, `owner_unresolved`, `agent_self_identity`,
    /// `bot_identity`, `runs_per_item`, `sender_paused`, `bad_repo_slug`, `already_admitted`,
    /// `admission_unavailable`, `fleet_unauthorized`, `payload_too_large`,
    /// `flag_off`.
    pub fn as_str(&self) -> &'static str {
        match self {
            SkipReason::RepoNotWatched => "repo_not_watched",
            SkipReason::ActionNotSubscribed => "action_not_subscribed",
            SkipReason::DuplicateDelivery => "duplicate_delivery",
            SkipReason::UntrustedAuthor => "untrusted_author",
            SkipReason::AgentSelfComment => "agent_self_comment",
            SkipReason::Cooldown => "cooldown",
            SkipReason::HourlyCap => "hourly_cap",
            SkipReason::QueueFull => "queue_full",
            SkipReason::BadSignature => "bad_signature",
            SkipReason::NotRouted => "not_routed",
            SkipReason::ClaimedElsewhere => "claimed_elsewhere",
            SkipReason::RegistryUnavailable => "registry_unavailable",
            SkipReason::OwnerUnresolved => "owner_unresolved",
            SkipReason::AgentSelfIdentity => "agent_self_identity",
            SkipReason::BotIdentity => "bot_identity",
            SkipReason::RunsPerItem => "runs_per_item",
            SkipReason::SenderPaused => "sender_paused",
            SkipReason::BadRepoSlug => "bad_repo_slug",
            SkipReason::AlreadyAdmitted => "already_admitted",
            SkipReason::AdmissionUnavailable => "admission_unavailable",
            SkipReason::FleetUnauthorized => "fleet_unauthorized",
            SkipReason::PayloadTooLarge => "payload_too_large",
            SkipReason::SubscriptionRunnerFlagOff => "flag_off",
        }
    }

    /// The loop-guard rejections (issue #139) as the guard module's own
    /// reasons - the rejections whose verdict lands as a
    /// `loop_guard_rejection` span, not the generic `skipped` kind.
    pub fn loop_guard_reason(&self) -> Option<crate::loop_guard::GuardReason> {
        match self {
            SkipReason::AgentSelfIdentity => {
                Some(crate::loop_guard::GuardReason::AgentSelfIdentity)
            }
            SkipReason::BotIdentity => Some(crate::loop_guard::GuardReason::BotIdentity),
            SkipReason::RunsPerItem => Some(crate::loop_guard::GuardReason::RunsPerItem),
            _ => None,
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What [`admit`] decided for one event.
// `Queue` carries the event's own webhook body (issue #41's payload) -
// the whole job rides by value through one queue push and one pop, so
// the variant's size is deliberate, not an accident to box away.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Admit {
    /// All gates passed; the run is queued (and spanned as `queued`).
    Queue(IntakeJob),
    /// One gate skipped the event, reason named.
    Skip(SkipReason),
    /// A no-op action (snapshot §6): logged and notified, no run.
    NotifyOnly,
}

/// The intake state (the ledger of the Python daemon, in memory): the
/// delivery first-sight times, the per-item last-enqueue times, the
/// windowed run timestamps, and the FIFO queue.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntakeState {
    /// Delivery GUID → epoch of first sight (snapshot §2); 7-day
    /// retention, pruned on every event seen.
    pub deliveries: HashMap<String, f64>,
    /// Work item → epoch of the last enqueue (snapshot §7).
    pub last_run_by_item: HashMap<ItemRef, f64>,
    /// The enqueue epochs, windowed to the last hour (snapshot §8).
    pub run_timestamps: Vec<f64>,
    /// Work item → the enqueue epochs inside the per-item count window
    /// (issue #139) - the loop guard's count ledger, the count-based
    /// bound on a runaway that the time-based cooldown alone is not.
    pub runs_by_item: HashMap<ItemRef, Vec<f64>>,
    /// The admitted jobs that still wait (snapshot §9), what the capacity
    /// gates count. A host with a runner refreshes this from the runner's
    /// queue before each [`admit`] (issue #4694); nothing here removes a
    /// started job.
    pub queue: VecDeque<IntakeJob>,
    /// Issue #234 (safety layer 2): the DURABLE admission ledger, keyed
    /// by the event's dedupe identity (its delivery GUID) - independent
    /// of a job's lifecycle, so deleting job history cannot erase the
    /// record that prevents the same event from re-queueing. The entry
    /// carries the admission epoch and, for the audit, the item it was
    /// admitted for. Cleared only by the ledger's own prune.
    pub admissions: BTreeMap<String, AdmissionEntry>,
    /// Issue #249: the durable ADMISSION ledger's folded view, keyed by
    /// the event's admission key - the delivery-independent identity
    /// (`crate::admission::admission_key`), one entry whatever relay
    /// carried the event or GUID it rode. The FILE
    /// (`spiral_store::intake_admissions`, `intake/admissions.jsonl`)
    /// is the authority: the intake seeds this map from it at startup
    /// and refolds it on every ledger consult, and the pure gates read
    /// only the map (ADR-0001 D5). A deletion of job history touches
    /// neither the file nor this cache - both outlive everything the
    /// job lifecycle clears.
    pub durable_admissions: BTreeMap<String, LedgerEntry>,
}

/// One durable admission record (issue #234, safety layer 2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmissionEntry {
    /// The admission epoch.
    pub admitted_at: f64,
    /// The work item the event was admitted for.
    pub item: ItemRef,
}

impl IntakeState {
    /// Record a delivery's first sight (snapshot §2: the dedupe gate
    /// counts events that passed it, whichever verdict followed). The
    /// first sight wins a redelivery, and the 7-day retention prunes.
    pub fn record_seen(&mut self, delivery: &str, now: f64) {
        self.deliveries.entry(delivery.to_string()).or_insert(now);
        self.prune_deliveries(now);
    }

    /// Issue #234 (safety layer 2): admits an event into the durable
    /// ledger. Called once per ADMITTED event (not merely seen) - the
    /// entry survives terminal-job deletion, so a delete-then-re-admit
    /// attempt is refused by [`IntakeState::was_admitted`] regardless of
    /// job existence.
    pub fn record_admission(&mut self, delivery: &str, item: &ItemRef, now: f64) {
        self.admissions
            .entry(delivery.to_string())
            .or_insert(AdmissionEntry {
                admitted_at: now,
                item: item.clone(),
            });
    }

    /// Issue #234: whether the durable ledger already holds this event's
    /// admission - checked BEFORE the job-existence dedupe, so terminal
    /// job deletion cannot re-open the admission.
    pub fn was_admitted(&self, delivery: &str) -> bool {
        self.admissions.contains_key(delivery)
    }

    /// Issue #249: fold one ledger entry into the durable view (the
    /// seeded startup view or a consult's re-read). The file is the
    /// authority - this map is the cache the pure gates read.
    pub fn record_durable_entry(&mut self, entry: LedgerEntry) {
        self.durable_admissions.insert(entry.key.clone(), entry);
    }

    /// Issue #249: record the event's admission under its durable key.
    /// First-record-wins over the map too: a re-arrival updates nothing
    /// (the entry's identity, admission epoch and disposition stay the
    /// first record's until a consult's re-read folds the file's
    /// authority through).
    pub fn record_durable_admission(
        &mut self,
        key: &str,
        delivery: Option<&str>,
        item: Option<&str>,
        now: f64,
    ) {
        self.durable_admissions
            .entry(key.to_string())
            .or_insert_with(|| LedgerEntry {
                key: key.to_string(),
                delivery: delivery.map(str::to_string),
                item: item.map(str::to_string),
                run: None,
                admitted_at: now,
                disposition: Disposition::Admitted,
                recency: now,
                admitted_ts: String::new(),
                tag: String::new(),
            });
    }

    /// Issue #249: note the run id the event's job took at enqueue. A
    /// note for a key the map holds not creates the entry - a consumed
    /// event's note can arrive after a seed missed it, and the run is
    /// evidence either way.
    pub fn record_durable_run(&mut self, key: &str, run: u64, now: f64) {
        let entry = self
            .durable_admissions
            .entry(key.to_string())
            .or_insert_with(|| LedgerEntry {
                key: key.to_string(),
                delivery: None,
                item: None,
                run: None,
                admitted_at: now,
                disposition: Disposition::Admitted,
                recency: now,
                admitted_ts: String::new(),
                tag: String::new(),
            });
        entry.run = Some(run);
        entry.recency = now;
    }

    /// Issue #249: note the event job's acknowledgement disposition.
    /// The entry is never removed by a disposition - a
    /// failed-acknowledgement note keeps the event consumed (pitfall
    /// 2), and a later acknowledgement still wins the recency the
    /// compaction reads.
    pub fn record_durable_disposition(&mut self, key: &str, disposition: Disposition, now: f64) {
        let entry = self
            .durable_admissions
            .entry(key.to_string())
            .or_insert_with(|| LedgerEntry {
                key: key.to_string(),
                delivery: None,
                item: None,
                run: None,
                admitted_at: now,
                disposition,
                recency: now,
                admitted_ts: String::new(),
                tag: String::new(),
            });
        entry.disposition = disposition;
        entry.recency = now;
    }

    /// Issue #249: whether the durable ledger views the event as
    /// admitted - every disposition counts (pitfall 2): a
    /// failed-acknowledgement entry refuses re-admission exactly like a
    /// successful one.
    pub fn was_durable_admitted(&self, key: &str) -> bool {
        self.durable_admissions.contains_key(key)
    }

    /// Record a queued run: the delivery seen, the item's last enqueu,
    /// the run timestamp (windowed), the item's count ledger (issue
    /// #139), and the job at the queue's tail.
    pub fn record_queued(&mut self, job: IntakeJob, now: f64) {
        self.record_seen(&job.delivery, now);
        // Issue #234 (safety layer 2): the admitted event's durable record.
        self.record_admission(&job.delivery, &job.item, now);
        self.last_run_by_item.insert(job.item.clone(), now);
        self.run_timestamps.push(now);
        self.run_timestamps
            .retain(|ts| *ts >= now - HOUR_WINDOW && *ts <= now);
        self.runs_by_item
            .entry(job.item.clone())
            .or_default()
            .push(now);
        self.queue.push_back(job);
    }

    /// Issue #169: record a fast-path resolution - every window
    /// `record_queued` feeds except the queue itself. The event counts
    /// (the seen record, the durable admission, the item's cooldown
    /// anchor, the hourly cap and the per-item count ledger): a
    /// resolved-with-no-build event costs the same bookkeeping its
    /// queued sibling would, so cap and cooldown stay honest either
    /// way. The queue gets nothing - a fast-path item is never a
    /// waiting job.
    pub fn record_fast_path(&mut self, delivery: &str, item: &ItemRef, now: f64) {
        self.record_seen(delivery, now);
        // Issue #234 (safety layer 2): the admitted event's durable record.
        self.record_admission(delivery, item, now);
        self.last_run_by_item.insert(item.clone(), now);
        self.run_timestamps.push(now);
        self.run_timestamps
            .retain(|ts| *ts >= now - HOUR_WINDOW && *ts <= now);
        self.runs_by_item.entry(item.clone()).or_default().push(now);
    }

    /// How many enqueues fall inside the window `[now - 3600, now]`
    /// (snapshot §8; all repos together). Timestamps after `now` are
    /// clock skew and count toward neither edge of the window.
    pub fn runs_in_last_hour(&self, now: f64) -> usize {
        self.run_timestamps
            .iter()
            .filter(|ts| *ts >= &(now - HOUR_WINDOW) && *ts <= &now)
            .count()
    }

    /// Seconds the item's cooldown still holds, or `None` when it has
    /// passed (no entry, or the window over). Reads only.
    pub fn cooldown_remaining(
        &self,
        item: &ItemRef,
        now: f64,
        cooldown_seconds: u64,
    ) -> Option<f64> {
        let last = self.last_run_by_item.get(item)?;
        let remaining = cooldown_seconds as f64 - (now - last);
        (remaining > 0.0).then_some(remaining)
    }

    /// The item's enqueues inside its count window (issue #139), read
    /// for the ceiling gate - timestamps after `now` are clock skew and
    /// count toward neither edge.
    pub fn runs_by_item_in_window(&self, item: &ItemRef, now: f64, window_s: u64) -> usize {
        self.runs_by_item
            .get(item)
            .map(|runs| {
                runs.iter()
                    .filter(|ts| **ts >= now - window_s as f64 && **ts <= now)
                    .count()
            })
            .unwrap_or(0)
    }

    /// Drop a per-item count entry older than the item's count window
    /// (issue #139); an item with nothing left keeps no empty ledger.
    /// The edge calls it with the configured window - the state takes
    /// no clock, and the window is the factory's business.
    pub fn prune_runs_by_item(&mut self, now: f64, window_s: u64) {
        let cutoff = now - window_s as f64;
        for runs in self.runs_by_item.values_mut() {
            runs.retain(|ts| *ts >= cutoff);
        }
        self.runs_by_item.retain(|_, runs| !runs.is_empty());
    }

    /// Drop deliveries first seen longer than 7 days ago (snapshot §2).
    pub fn prune_deliveries(&mut self, now: f64) {
        let cutoff = now - DELIVERY_RETENTION;
        self.deliveries.retain(|_, seen| *seen >= cutoff);
    }
}

/// The gate pipeline (the issue's `admit`): apply the gates below in
/// order and return the verdict. Reads only - recording is the caller's, through
/// [`IntakeState::record_queued`] and [`IntakeState::record_seen`]:
///
/// 1. the repository slug itself is valid (issue #225: a refused slug -
///    traversal, all dots, an off-alphabet owner - gets its own reason
///    before anything else runs),
/// 2. the repo is a factory target and the payload names a work item,
/// 3. the event's source is inside the definition's intake routing
///    (issue #127; an absent routing matches all),
/// 4. the action is subscribed,
/// 5. the delivery id was not seen before,
/// 6. the loop guard's author identity (issue #139): the sender's
///    stable account id - a rename-proof identity, never the display
///    login - is neither the agent's own account nor a bot's (under
///    the conservative default, every `Bot`-typed sender),
/// 7. the sender is in `trusted_authors`,
/// 8. an issue comment does not carry the daemon marker,
/// 9. the action is not notify-only,
/// 10. the per-item run-count ceiling is not reached (issue #139),
/// 11. the per-item cooldown has passed,
/// 12. the hourly cap is not reached,
/// 13. the queue is not full,
/// 14. the payload's serialized bytes are inside the worker delivery's
///     bound (issue #175).
pub fn admit(event: &WebhookEvent, state: &IntakeState, factory: &Factory, now: f64) -> Admit {
    // 1. The repository slug (issue #225): a full name the one slug
    //    validator refuses - a traversal sequence, all dots, an
    //    off-alphabet owner - is refused here with its own reason,
    //    before any target match, so an adversarial payload cannot hide
    //    in a repository name and the verdict names the cause.
    if event
        .repo()
        .is_some_and(|repo| crate::repo_slug::parse(repo).is_err())
    {
        return Admit::Skip(SkipReason::BadRepoSlug);
    }

    // 1b. Repo target and work item, fail-closed together: a payload
    //    that names no item is indistinguishable from an unwatched one.
    let item = match (event.repo(), event.item()) {
        (Some(repo), Some(item)) if factory.target(repo).is_some() => item,
        _ => return Admit::Skip(SkipReason::RepoNotWatched),
    };

    // 1c. The intake routing (issue #127): the definition is
    //     responsible for this event's source, or the event is
    //     another definition's to judge.
    if !crate::intake_registry::routing_matches(&factory.intake_routing, event) {
        return Admit::Skip(SkipReason::NotRouted);
    }

    // 2. Subscribed action.
    let action = match event
        .action()
        .filter(|action| is_subscribed(&event.event, action))
    {
        Some(action) => action.to_string(),
        None => return Admit::Skip(SkipReason::ActionNotSubscribed),
    };

    // 3. Delivery dedupe.
    if state.deliveries.contains_key(&event.delivery) {
        return Admit::Skip(SkipReason::DuplicateDelivery);
    }

    // 3.5. Issue #234 (safety layer 2): the DURABLE admission ledger -
    // independent of job lifecycle. A previously-admitted event whose job
    // was deleted is still refused: the terminal history's deletion
    // cannot erase the record that prevents a duplicate run.
    if state.was_admitted(&event.delivery) {
        return Admit::Skip(SkipReason::DuplicateDelivery);
    }

    // 3.6. Issues #234 and #249: the admission ledger's durable view.
    // The event's admission key is its delivery-independent identity
    // with the body's own occurrence fixed onto it, so a redelivery on
    // a fresh GUID - a new relay, a restart having forgotten the GUID
    // window, a user re-delivering - still reads as one consumed event.
    // Every disposition counts (pitfall 2): a failed-acknowledgement
    // entry refuses re-admission exactly like a successful one. A
    // payload that fixes no identity skips the gate (the claim
    // registry's own identity check refuses it later - events are
    // never queued without a claimable identity).
    if let Some(key) = crate::admission::admission_key(event) {
        if state.was_durable_admitted(&key) {
            return Admit::Skip(SkipReason::AlreadyAdmitted);
        }
    }

    // 4. and 5. Sender permission (issue #139's loop-guard author
    //    identity, then ADR-0001 D12's trusted author, plus the
    //    `paused_senders` hold): the ONE predicate the dispatch
    //    boundary also calls (`sender_admission`), so the two looks
    //    can never drift apart.
    if let Err(reason) = sender_admission(&SenderAdmissionInput::from(event), factory) {
        return Admit::Skip(reason);
    }


    // 6. Anti-loop marker (snapshot §5).
    if event.event == "issue_comment"
        && event
            .comment_body()
            .is_some_and(|body| body.contains(DAEMON_MARKER))
    {
        return Admit::Skip(SkipReason::AgentSelfComment);
    }

    // 7. No-op actions: notified, no run (snapshot §6).
    if is_notify_only(&event.event, &action) {
        return Admit::NotifyOnly;
    }

    // 8. The per-item run-count ceiling (issue #139): the count-based
    //    bound beside the time-based cooldown - a runaway whose every
    //    run re-triggers it stops at the configured count inside the
    //    item's count window, whatever the tempo.
    let counts_in_window =
        state.runs_by_item_in_window(&item, now, factory.loop_guard.count_window_seconds);
    if crate::loop_guard::ceiling_rejection(counts_in_window, &factory.loop_guard).is_some() {
        return Admit::Skip(SkipReason::RunsPerItem);
    }

    // 9. Per-item cooldown (snapshot §7): the window since the last
    //    enqueue, not since the run finished.
    let cooldown = factory.budgets.cooldown_seconds as f64;
    if state
        .last_run_by_item
        .get(&item)
        .is_some_and(|last| now - last < cooldown)
    {
        return Admit::Skip(SkipReason::Cooldown);
    }

    // 10. Hourly cap (snapshot §8), all repos together.
    if state.runs_in_last_hour(now) as u64 >= factory.budgets.runs_per_hour {
        return Admit::Skip(SkipReason::HourlyCap);
    }

    // 11. Queue capacity (snapshot §9): full, the new job drops.
    if state.queue.len() as u64 >= factory.budgets.max_pending {
        return Admit::Skip(SkipReason::QueueFull);
    }

    // The entry stage's key (issue #200): the stage every dispatch of
    // a pipeline line enters, empty on the flat queue.
    let entry_stage = factory
        .pipeline
        .stages
        .first()
        .map(|stage| stage.key.clone())
        .unwrap_or_default();

    // 11b. The entry stage's admission limit (issue #200): a line that
    // declares stages admits against stage 0's live capacity - the
    // stage a dispatch enters - while the global ceiling above still
    // applies. Occupancy is the open jobs already queued for the
    // entry stage: the flat queue's own jobs (their stage empty) count
    // there too, because the dispatch re-keys them INTO the entry
    // stage ([`crate::stage_pipeline::PipelineRows::rekey`]).
    if !entry_stage.is_empty() {
        let open = state
            .queue
            .iter()
            .filter(|job| job.stage.is_empty() || job.stage == entry_stage)
            .count() as u64;
        let limit = factory.pipeline.stages[0].limit();
        if open >= limit {
            return Admit::Skip(SkipReason::QueueFull);
        }
    }

    // 12. The worker delivery's bound (issue #175): the payload's
    //     serialized bytes are what the runner would hand its agent -
    //     the context envelope is built from this body - so a payload
    //     over `[delivery_limits]`'s ceiling never queues. The same
    //     bound the runner's delivery gate re-reads at the attempt;
    //     `0` disables it, and a body that serializes not measures
    //     zero (the gates judge whole bytes, never a partial read).
    let limits = crate::delivery_limits::DeliveryLimits::from_factory(factory);
    let payload_bytes = crate::delivery_limits::DeliveryLimits::payload_bytes(event.body.as_ref());
    if limits.payload_exceeds(payload_bytes) {
        return Admit::Skip(SkipReason::PayloadTooLarge);
    }

    Admit::Queue(IntakeJob {
        item,
        event: event.event.clone(),
        action,
        delivery: event.delivery.clone(),
        queued_epoch: now,
        payload: event.body.clone(),
        // An owner-less target needs no resolution; a target with one
        // has it resolved by the intake (the directory-dependent gate)
        // before the job is queued.
        owner: None,
        // The runner resolution (issue #208) happens at the intake
        // edge, where the workspace's own `local.toml` configuration
        // rides: the priority order (the target's explicit selection,
        // the workspace default, the labeled fallback) is judged there,
        // before the job enters the queue - never re-resolved silently
        // at the dispatch.
        runner: None,
        // The requested model (issue #190): the dispatch plan's first
        // entry over the factory's models - canonical, aliases routed
        // off - resolved here, at planning, and carried on the job so
        // the queued span snapshots it. A chain the plan refuses (an
        // empty one) leaves it `None`: the span carries no `model`,
        // never a placeholder.
        model: crate::model_fallback::dispatch(&factory.models)
            .ok()
            .and_then(|plan| {
                crate::model_fallback::models_of_plan(&plan)
                    .into_iter()
                    .next()
            }),
        // The gate pipeline's queue is the automatic path: no manual
        // force-start flag on any job it queues.
        force_start: false,
        // The stage the dispatch enters (issue #200): the entry
        // stage's key when the line declares stages; a flat queue
        // queues the stage-less (empty) spelling, as before.
        stage: entry_stage,
        // The step is the dispatch's to name: intake queues the
        // dispatch itself, not its per-step rows.
        step: String::new(),
    })
}

// ---------------------------------------------------------------------------
// Sender permission predicate (issue #6191): one function, two call sites
// ---------------------------------------------------------------------------

/// The explicit inputs to [`sender_admission`] (issue #6191). Built
/// from the arriving [`WebhookEvent`] at enqueue and from the queued
/// [`IntakeJob`] at dispatch — one struct, one function, both looks.
#[derive(Debug, Clone, Copy)]
pub struct SenderAdmissionInput<'a> {
    /// The event type (`issues`, `issue_comment`, …).
    pub event: &'a str,
    /// The delivery GUID the job was admitted from.
    pub delivery: &'a str,
    /// The webhook body (carries `sender.login`, `sender.id`, …).
    pub body: Option<&'a Value>,
}

impl<'a> From<&'a WebhookEvent> for SenderAdmissionInput<'a> {
    fn from(event: &'a WebhookEvent) -> Self {
        Self {
            event: &event.event,
            delivery: &event.delivery,
            body: event.body.as_ref(),
        }
    }
}

impl<'a> From<&'a IntakeJob> for SenderAdmissionInput<'a> {
    fn from(job: &'a IntakeJob) -> Self {
        Self {
            event: &job.event,
            delivery: &job.delivery,
            body: job.payload.as_ref(),
        }
    }
}

/// Whether a given sender may cause work to start (issue #6191): the
/// sender-permission gates of [`admit`] — gate 4 (the loop guard's
/// author identity, stable by numeric account id: the agent's own
/// account and bot identities never trigger a run) and gate 5
/// (`trusted_authors` membership, ADR-0001 D12), plus the operator's
/// `paused_senders` hold — extracted so enqueue and the dispatch
/// boundary call the identical predicate with the identical inputs.
///
/// Pure and READ-ONLY with respect to budgets by construction: it takes
/// no [`IntakeState`], mutates nothing, and cannot reach the cooldown,
/// hourly-cap, per-item count or queue-capacity accounting. Budget
/// consumption stays the enqueue caller's alone (through
/// [`IntakeState::record_queued`]), so a dispatch-time second look can
/// never double-count a rate limit or reset a cap.
pub fn sender_admission(
    input: &SenderAdmissionInput<'_>,
    factory: &Factory,
) -> Result<(), SkipReason> {
    let event = WebhookEvent {
        event: input.event.to_string(),
        delivery: input.delivery.to_string(),
        signature: None,
        body: input.body.cloned(),
    };
    // Gate 4: author identity (numeric account id, stable across a rename).
    if let Some(reason) = crate::loop_guard::author_rejection(&event, &factory.loop_guard) {
        return Err(reason.as_skip());
    }
    // Gate 5: trusted author — removal from or revocation of trust fails
    // closed here at both call sites.
    let trusted = event
        .login()
        .is_some_and(|login| factory.trusted_authors.iter().any(|name| name == login));
    if !trusted {
        return Err(SkipReason::UntrustedAuthor);
    }
    // Pause: an operator's `paused_senders` hold in `factory.toml`.
    if event
        .login()
        .is_some_and(|login| factory.paused_senders.iter().any(|paused| paused == login))
    {
        return Err(SkipReason::SenderPaused);
    }
    Ok(())
}

/// The dispatch-boundary second look (issue #6191), wrapping the ONE
/// [`sender_admission`] predicate: `Some(reason)` cancels the just-popped
/// `job` before any work starts; `None` lets it dispatch.
///
/// Pure and read-only wrt budgets and locks by construction: it takes no
/// `&mut IntakeState`, touches no queue or store, and cannot consume a
/// rate-limit or cap counter (accounting stays at enqueue via
/// [`IntakeState::record_queued`]). A manual force-start carries the
/// operator's authorization rather than a webhook sender, and
/// `dispatch_revalidate = false` gates the second look off during a
/// rollout. A paused intake capability or a removed target cancels a
/// waiting job visibly instead of leaving it pending.
pub fn dispatch_revalidation_reason(job: &IntakeJob, factory: &Factory) -> Option<String> {
    if job.force_start || !factory.dispatch_revalidate {
        return None;
    }
    if factory.modes.intake != crate::factory::Mode::On {
        return Some("intake_paused".to_string());
    }
    let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
    if factory.target(&repo_full).is_none() {
        return Some(SkipReason::RepoNotWatched.as_str().to_string());
    }
    sender_admission(&SenderAdmissionInput::from(job), factory)
        .err()
        .map(|reason| reason.as_str().to_string())
}

// ---------------------------------------------------------------------------
// Spans
// ---------------------------------------------------------------------------

/// One intake span. `item` rides for the event-level kinds; the stream
/// kinds (`stream_open`, `stream_error`, `stream_recovered`) belong to no
/// item and land in the fleet file (ADR-0001 D4). The `ts` (RFC 3339 UTC)
/// and factory version are the caller's - the core takes no clock.
#[allow(clippy::too_many_arguments)]
fn intake_span(
    raw: String,
    ts: &str,
    item: Option<ItemRef>,
    kind: &str,
    attrs: Map<String, Value>,
    factory: &str,
) -> Span {
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        item,
        None,
        Stage::Intake,
        kind,
        "spiral",
        factory,
        attrs,
    )
}

/// The facts every event-level span carries: event, action, delivery.
fn event_attrs(event: &WebhookEvent) -> Map<String, Value> {
    json!({
        "event": event.event,
        "action": event.action(),
        "delivery": event.delivery,
    })
    .as_object()
    .expect("an object literal")
    .clone()
}

/// The issue's label names a webhook payload carries (`issue.labels`
/// as `[{name: …}, …]`), or an empty list - the same read
/// [`WebhookEvent::label_names`] makes, on the stored body of a job.
pub fn payload_label_names(payload: Option<&Value>) -> Vec<String> {
    let Some(labels) = payload
        .and_then(|payload| payload.get("issue"))
        .and_then(|issue| issue.get("labels"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    labels
        .iter()
        .filter_map(|label| label.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// `event_seen`: the event passed the transport's gates and is of a
/// watched item - one per admitted-or-judged event, before the verdict.
pub fn event_seen_span(event: &WebhookEvent, ts: &str, factory: &str) -> Span {
    let raw = format!(
        "event_seen|{}|{}|{}",
        event.delivery,
        event.event,
        event
            .item()
            .map(|item| item.to_string())
            .unwrap_or_default()
    );
    let mut span = intake_span(
        raw,
        ts,
        event.item(),
        "event_seen",
        event_attrs(event),
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `queued`: the run is enqueued (the cooldown's clock starts here).
pub fn queued_span(job: &IntakeJob, ts: &str, factory: &str) -> Span {
    let mut attrs = event_attrs_event(&job.event, &job.action, &job.delivery);
    attrs.insert("queued_epoch".into(), json!(job.queued_epoch));
    // The owner identity (issue #126): the resolved email rides the
    // queued span - the intake-time spelling the fold and the API later
    // surface. Absent for an owner-less target, never an empty string.
    if let Some(owner) = &job.owner {
        attrs.insert("owner".into(), json!(owner));
    }
    // The queued event's labels (issue #242): the issue's label names
    // the payload carries - the scheduler's priority, group and
    // retry reads ride the admission record. Absent when the payload
    // names none, never an empty list.
    let labels = payload_label_names(job.payload.as_ref());
    if !labels.is_empty() {
        attrs.insert("labels".into(), json!(labels));
    }
    // The resolved runner (issue #208): the fleet the job's own
    // workspace resolved to, decided at enqueue and stamped for every
    // later surface (the queue rows, the scorecards' runner). The edges
    // stamp `runner_via` beside it - the resolution's step, so a
    // changed workspace default lands on the record, never silently.
    if let Some(runner) = job.runner.as_deref().map(str::trim) {
        if !runner.is_empty() {
            attrs.insert("runner".into(), json!(runner));
        }
    }
    // The requested model (issue #190): the chain entry the job's
    // planning resolved at enqueue, decided once and stamped for every
    // later surface (the queue rows, the queue snapshot). A model-less
    // job (no resolvable chain - and every pre-#190 producer) carries
    // no `model` at all: absent, never an empty string.
    if let Some(model) = job.model.as_deref().map(str::trim) {
        if !model.is_empty() {
            attrs.insert("model".into(), json!(model));
        }
    }
    // The stage the dispatch enters (issue #200): the entry stage's
    // key, the board column the queued item waits behind. Absent on
    // the flat queue - the pre-#200 logs serialise exactly as
    // before. The step rides only when set (the dispatch's to
    // name), never an empty string.
    if !job.stage.is_empty() {
        attrs.insert("stage".into(), json!(job.stage));
    }
    if !job.step.is_empty() {
        attrs.insert("step".into(), json!(job.step));
    }
    let mut span = intake_span(
        format!("queued|{}", job.delivery),
        ts,
        Some(job.item.clone()),
        "queued",
        attrs,
        factory,
    );
    crate::attribution::from_job(&job.item, job.payload.as_ref()).apply_to(&mut span);
    span
}

/// `fast_path_resolved` (issue #169): the intake's own answer to an
/// item that asked for no code work - one span, one response, no
/// build job, no run. The span carries the item's classified
/// `intent` (snake_case, exactly [`crate::intent::TaskIntent`]'s
/// spelling) and the `response` the item's comment carried: the
/// fold's state transition and the audit's why-no-build both read
/// from it. Everything else about the event is spelled the way
/// `queued` spells its own - the same event/action/delivery, owner
/// and labels, so the two admissions read side by side.
pub fn fast_path_span(
    job: &IntakeJob,
    intent: crate::intent::TaskIntent,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs_event(&job.event, &job.action, &job.delivery);
    attrs.insert("intent".into(), json!(intent.as_str()));
    attrs.insert("response".into(), json!(intent.response()));
    attrs.insert("queued_epoch".into(), json!(job.queued_epoch));
    // The owner identity (issue #126), as `queued` records it: the
    // resolved email rides the span, absent for an owner-less target,
    // never an empty string.
    if let Some(owner) = &job.owner {
        attrs.insert("owner".into(), json!(owner));
    }
    // The event's labels (issue #242), as `queued` records them.
    let labels = payload_label_names(job.payload.as_ref());
    if !labels.is_empty() {
        attrs.insert("labels".into(), json!(labels));
    }
    let mut span = intake_span(
        format!("fast_path|{}", job.delivery),
        ts,
        Some(job.item.clone()),
        "fast_path_resolved",
        attrs,
        factory,
    );
    crate::attribution::from_job(&job.item, job.payload.as_ref()).apply_to(&mut span);
    span
}

/// `skipped`: one gate said no, `reason` named; `remaining_s` rides only
/// for a cooldown skip (snapshot §7). An event the early gates reject
/// (signature, repo) carries no item and lands in the fleet file.
pub fn skipped_span(
    event: &WebhookEvent,
    reason: SkipReason,
    remaining_s: Option<f64>,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs(event);
    attrs.insert("reason".into(), json!(reason.as_str()));
    if let Some(remaining) = remaining_s {
        attrs.insert("remaining_s".into(), json!(remaining));
    }
    let mut span = intake_span(
        format!("skipped|{}|{}", event.delivery, reason.as_str()),
        ts,
        event.item(),
        "skipped",
        attrs,
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `notify_only`: a no-op action (snapshot §6) - logged and notified.
pub fn notify_only_span(event: &WebhookEvent, ts: &str, factory: &str) -> Span {
    let mut span = intake_span(
        format!("notify_only|{}", event.delivery),
        ts,
        event.item(),
        "notify_only",
        event_attrs(event),
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `skipped` with the claiming definition named (issue #127): the
/// intake registry has the event already claimed by another pipeline
/// definition, so nothing is queued here. The other skip reasons say
/// what a gate refused; this one says who owns the event.
pub fn claimed_elsewhere_span(
    event: &WebhookEvent,
    claiming_definition: &str,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs(event);
    attrs.insert(
        "reason".into(),
        json!(SkipReason::ClaimedElsewhere.as_str()),
    );
    attrs.insert(
        "claiming_definition".into(),
        json!(claiming_definition.to_string()),
    );
    let mut span = intake_span(
        format!(
            "skipped|{}|{}|{}",
            event.delivery,
            SkipReason::ClaimedElsewhere.as_str(),
            claiming_definition
        ),
        ts,
        event.item(),
        "skipped",
        attrs,
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// The guard's verdict (issue #224): what the configured `policy`
/// decided about an event whose item already had a run queued or in
/// flight, and which runs were involved - the contender's id with the
/// state it was seen in (`existing_state`: `in_flight` or `queued`)
/// and, when `replace` retired a waiting run, that run's id.
pub struct ContentionVerdict {
    pub policy: &'static str,
    pub resolution: &'static str,
    pub existing_run: u64,
    pub existing_state: &'static str,
    pub retired_run: Option<u64>,
}

/// `contention` (issue #224): a rerun or reply event arrived while its
/// item's run was already queued or in flight - the guard's verdict
/// span. The configured `policy` and the resolution actually taken are
/// named apart (a `replace` with nothing waiting resolves as
/// `elevated`), and absent run ids are absent attrs - never empty
/// strings.
pub fn contention_span(
    event: &WebhookEvent,
    verdict: &ContentionVerdict,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs(event);
    attrs.insert("policy".into(), json!(verdict.policy));
    attrs.insert("resolution".into(), json!(verdict.resolution));
    attrs.insert("existing_state".into(), json!(verdict.existing_state));
    attrs.insert("existing_run".into(), json!(verdict.existing_run));
    if let Some(run) = verdict.retired_run {
        attrs.insert("retired_run".into(), json!(run));
    }
    let mut span = intake_span(
        format!("contention|{}|{}", event.delivery, verdict.resolution),
        ts,
        event.item(),
        "contention",
        attrs,
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `loop_guard_rejection`: the loop guard said no (issue #139) - its own
/// kind, so the anti-loop verdict reads apart from the ordinary gate
/// skips. The `reason` names the verdict; the author's **stable
/// identity** rides with it - the numeric account id and the payload's
/// type string, whatever the login said. The per-item ceiling's counts
/// (`runs_in_window`, `ceiling`) are the caller's insert, like the
/// owner gate's `owner`.
pub fn loop_guard_rejection_span(
    event: &WebhookEvent,
    reason: crate::loop_guard::GuardReason,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs(event);
    attrs.insert("reason".into(), json!(reason.as_str()));
    attrs.insert("author_id".into(), json!(event.sender_id()));
    attrs.insert("author_kind".into(), json!(event.sender_type()));
    let mut span = intake_span(
        format!(
            "loop_guard_rejection|{}|{}",
            event.delivery,
            reason.as_str()
        ),
        ts,
        event.item(),
        "loop_guard_rejection",
        attrs,
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `unmatched_webhook` (issue #139): the payload names a commit hash the
/// trace store's known commits cannot explain - observed and warned,
/// never silently correlated, never silently dropped. `provided` is the
/// raw spelling the payload carried.
pub fn unmatched_webhook_span(
    event: &WebhookEvent,
    provided: &str,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs(event);
    attrs.insert("provided".into(), json!(provided));
    let mut span = intake_span(
        format!("unmatched_webhook|{}", event.delivery),
        ts,
        event.item(),
        "unmatched_webhook",
        attrs,
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `queue_full_drop`: the run passed every gate but the queue is at
/// capacity, so the new job drops (snapshot §9). Its own kind: the
/// admission worked, the capacity did not.
pub fn queue_full_drop_span(event: &WebhookEvent, ts: &str, factory: &str) -> Span {
    let mut span = intake_span(
        format!("queue_full_drop|{}", event.delivery),
        ts,
        event.item(),
        "queue_full_drop",
        event_attrs(event),
        factory,
    );
    crate::attribution::from_webhook(event).apply_to(&mut span);
    span
}

/// `plugin_denied` (issue #293): a job's target carries plugin and
/// extension references and one of them did not resolve at queue time -
/// the job was denied before anything inserted, one span per failed
/// reference. The failure's class rides the stable `error_class` code
/// beside the plugin's name, its source and, when the failure is about
/// one, the revision pin, the cached identifier or the secret
/// reference; `detail` carries the whole prose, never truncated - the
/// API and the dashboard read the same fields.
pub fn plugin_denied_span(
    item: &ItemRef,
    error: &crate::plugins::PluginError,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("error_class".into(), json!(error.class().code()));
    attrs.insert("plugin".into(), json!(error.plugin()));
    if let Some(source) = error.source() {
        attrs.insert("source".into(), json!(source));
    }
    if let Some(revision) = error.revision() {
        attrs.insert("revision".into(), json!(revision));
    }
    if let Some(cached) = error.cached_as() {
        attrs.insert("cached_as".into(), json!(cached));
    }
    if let Some(secret) = error.secret() {
        attrs.insert("secret".into(), json!(secret));
    }
    attrs.insert("detail".into(), json!(error.to_string()));
    intake_span(
        format!(
            "plugin_denied|{item}|{}|{}|{ts}",
            error.plugin(),
            error.class().code()
        ),
        ts,
        Some(item.clone()),
        "plugin_denied",
        attrs,
        factory,
    )
}

/// `plugin_check` (issue #293): the load-time plugin validation's
/// record - one span for a definition that carries plugins, the
/// checked reference count and every error whole on the attributes.
/// Fleet-level (no item): the definition's own verdict, the same shape
/// `factory_reload_rejected` records its load failures in.
pub fn plugin_check_span(checks: usize, errors: &[String], ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("checks".into(), json!(checks));
    attrs.insert("ok".into(), json!(errors.is_empty()));
    attrs.insert("errors".into(), json!(errors));
    intake_span(
        format!("plugin_check|{ts}"),
        ts,
        None,
        "plugin_check",
        attrs,
        factory,
    )
}

/// `stream_open`: the relay stream opened (a fleet-level span, no item).
pub fn stream_open_span(ts: &str, factory: &str) -> Span {
    intake_span(
        format!("stream_open|{ts}"),
        ts,
        None,
        "stream_open",
        Map::new(),
        factory,
    )
}

/// `stream_error`: the stream broke. `error` is a safe class (an exit
/// code, an error kind) - never the relay URL or the secret.
pub fn stream_error_span(error: &str, ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("error".into(), json!(error));
    intake_span(
        format!("stream_error|{ts}|{error}"),
        ts,
        None,
        "stream_error",
        attrs,
        factory,
    )
}

/// `stream_error` with the classified failure (issue #123): the safe
/// class stays in `error`; the classifier's variant name, the status
/// code and the concise message ride beside it as structured fields -
/// `class`, `status`, `message` - and never a raw body or a relay URL.
pub fn stream_error_classified_span(
    error: &str,
    classified: &crate::error_classification::ClassifiedError,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("error".into(), json!(error));
    for (key, value) in classified.to_attrs() {
        attrs.insert(key, value);
    }
    intake_span(
        format!("stream_error|{ts}|{error}"),
        ts,
        None,
        "stream_error",
        attrs,
        factory,
    )
}

/// `stream_error` with the reconnect the policy chose (issue #4674):
/// the wait as `retry_in`, the consecutive-failure `streak` and the
/// `ladder_step`. The streak is part of the id: the immediate reconnect
/// can lose two sessions within one timestamp second.
pub fn stream_loss_span(
    error: &str,
    classified: &crate::error_classification::ClassifiedError,
    retry_in: u64,
    streak: u64,
    ladder_step: u64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut span = stream_error_classified_span(error, classified, ts, factory);
    span.id = span_id("spiral", &format!("stream_error|{ts}|{error}|{streak}"));
    span.attrs.insert("retry_in".into(), json!(retry_in));
    span.attrs.insert("streak".into(), json!(streak));
    span.attrs.insert("ladder_step".into(), json!(ladder_step));
    span
}

/// How long past its due time a scheduled reconnect still reads as
/// `connecting`; after that nothing is claimed (the intake may be gone).
const RECONNECT_CONNECTING_S: f64 = 60.0;

/// The reconnect the trace says is under way (issue #4674), for the
/// stream health view: `backing_off` while the newest stream loss's wait
/// runs, then `connecting` for a short while. `None` when the newest
/// stream span is an open or a recovery, predates the ladder, or is stale
/// or ahead of the clock.
pub fn stream_reconnect_phase(spans: &[Span], now: f64) -> Option<Value> {
    let is_stream = |span: &&Span| {
        matches!(
            span.kind.as_str(),
            "stream_open" | "stream_error" | "stream_recovered"
        )
    };
    let newest = &spans.iter().filter(is_stream).map(|span| &span.ts).max()?;
    // Stamps are whole seconds and the order within one is not the order
    // of events: the loss with the highest streak is the latest loss.
    let tied = || {
        spans
            .iter()
            .filter(is_stream)
            .filter(|span| &&span.ts == newest)
    };
    let last = tied()
        .filter(|span| span.kind == "stream_error")
        .max_by_key(|span| span.attrs.get("streak").and_then(Value::as_u64))?;
    let retry_in = last.attrs.get("retry_in")?.as_u64()?;
    // An open in the same second as an immediate reconnect followed it. A
    // longer wait cannot share its second with the session it led to.
    if retry_in == 0 && tied().any(|span| span.kind != "stream_error") {
        return None;
    }
    let at = crate::lifecycle::to_epoch_scalar(Some(&json!(last.ts)))?;
    // The stamp is floored to the second, so `at` never leads a sane clock.
    let since = now - at;
    if !(-5.0..=retry_in as f64 + RECONNECT_CONNECTING_S).contains(&since) {
        return None;
    }
    let remaining = (retry_in as f64 - since).clamp(0.0, retry_in as f64);
    Some(json!({
        "phase": if remaining > 0.0 { "backing_off" } else { "connecting" },
        "retry_in": retry_in,
        "remaining_s": remaining.ceil() as u64,
        "streak": last.attrs.get("streak"),
    }))
}

/// `stream_state` (issue #4681): the stream supervisor changed state -
/// `live`, `silent`, `replacing` or `parked`. The caller numbers the
/// stream spans (`seq`), which orders the changes of one second.
pub fn stream_state_span(
    state: &str,
    error: Option<&str>,
    silent_s: f64,
    seq: u64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("state".into(), json!(state));
    attrs.insert("silent_s".into(), json!(silent_s.round()));
    attrs.insert("seq".into(), json!(seq));
    if let Some(error) = error {
        attrs.insert("error".into(), json!(error));
    }
    intake_span(
        format!("stream_state|{ts}|{state}|{seq}"),
        ts,
        None,
        "stream_state",
        attrs,
        factory,
    )
}

/// The supervisor's state the trace says is current, for the stream
/// health view: the newest stream span by `ts`, then `seq`. `None` when
/// that is a loss which did not park: the reconnect phase speaks then.
pub fn stream_supervisor_state(spans: &[Span]) -> Option<Value> {
    let last = spans
        .iter()
        .filter(|span| {
            matches!(
                span.kind.as_str(),
                "stream_state" | "stream_open" | "stream_recovered" | "stream_error"
            )
        })
        .max_by_key(|span| (&span.ts, span.attrs.get("seq").and_then(Value::as_u64)))?;
    let state = match last.kind.as_str() {
        "stream_state" => last.attrs.get("state")?.clone(),
        "stream_error" if last.attrs.contains_key("parked") => json!("parked"),
        "stream_error" => return None,
        _ => json!("live"),
    };
    Some(json!({
        "state": state,
        "since": last.ts,
        "error": last.attrs.get("error"),
    }))
}

/// `stream_recovered`: after a stream error and the reopen, the gap it
/// took, in seconds (the issue's acceptance item). Fleet-level.
pub fn stream_recovered_span(gap_s: f64, ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("gap_s".into(), json!(gap_s));
    intake_span(
        format!("stream_recovered|{ts}"),
        ts,
        None,
        "stream_recovered",
        attrs,
        factory,
    )
}

/// `drain_started` (issue #155): the daemon saw a changed definition and
/// stopped dequeuing - in-flight runs finish, waiting jobs are re-queued
/// with fresh run ids. Fleet-level: `pending` is the waiting jobs' count,
/// `in_flight` the run id still running (or null).
pub fn drain_started_span(pending: usize, in_flight: Option<u64>, ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pending".into(), json!(pending));
    attrs.insert(
        "in_flight".into(),
        in_flight.map(|run| json!(run)).unwrap_or(Value::Null),
    );
    intake_span(
        format!("drain_started|{ts}"),
        ts,
        None,
        "drain_started",
        attrs,
        factory,
    )
}

/// `run_requeued` (issue #155): one waiting job handed from the drained
/// queue to the fresh one, with a fresh run id - `from_run` the old
/// number and `run` the new one, so the fold's run list only ever grows.
pub fn run_requeued_span(
    job: &IntakeJob,
    from_run: u64,
    run: u64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = event_attrs_event(&job.event, &job.action, &job.delivery);
    attrs.insert("from_run".into(), json!(from_run));
    let raw = format!("run_requeued|{}|{from_run}|{run}", job.delivery);
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        Some(job.item.clone()),
        Some(run),
        Stage::Intake,
        "run_requeued",
        "spiral",
        factory,
        attrs,
    )
}

/// `factory_reload_rejected` (issue #155): the changed definition does
/// not load - every problem named, path-qualified (`factory.toml: …`);
/// the daemon keeps its current wiring until the files load. Fleet-level.
pub fn factory_reload_rejected_span(errors: &[String], ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("errors".into(), json!(errors));
    intake_span(
        format!("factory_reload_rejected|{ts}"),
        ts,
        None,
        "factory_reload_rejected",
        attrs,
        factory,
    )
}

/// `factory_reloaded` (issue #155): the changed definition loaded and
/// the daemon switched to it; `version` is the new factory version.
/// Fleet-level.
pub fn factory_reloaded_span(version: &str, ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("version".into(), json!(version));
    intake_span(
        format!("factory_reloaded|{ts}|{version}"),
        ts,
        None,
        "factory_reloaded",
        attrs,
        factory,
    )
}

/// `drain_cleanup` (issue #155): the reload cycle's cleanup sweep -
/// dead git-worktree stubs pruned, the drained queue's in-flight slot
/// released. Fleet-level.
pub fn drain_cleanup_span(worktrees_pruned: usize, ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("worktrees_pruned".into(), json!(worktrees_pruned));
    intake_span(
        format!("drain_cleanup|{ts}"),
        ts,
        None,
        "drain_cleanup",
        attrs,
        factory,
    )
}

/// The event facts for a span keyed by an [`IntakeJob`] (whose `event`
/// and `action` are already plain strings).
fn event_attrs_event(event: &str, action: &str, delivery: &str) -> Map<String, Value> {
    json!({
        "event": event,
        "action": action,
        "delivery": delivery,
    })
    .as_object()
    .expect("an object literal")
    .clone()
}

// ------------------------------------------------------------------ time

/// The RFC 3339 UTC second-precision stamp of a Unix-epoch `now_secs`
/// (pure: the clock read belongs to the caller).
pub fn iso(now_secs: i64) -> String {
    let days = now_secs.div_euclid(86400);
    let secs = now_secs.rem_euclid(86400);
    let ymd = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        ymd.0,
        ymd.1,
        ymd.2,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Days since 1970-01-01 → (y, m, d) (Howard Hinnant's civil calendar).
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
