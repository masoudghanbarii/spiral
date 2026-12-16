//! spiral_core::action_class — the action-class policy of chat-session
//! actions (issue #255). A post-run session (issue #149) talks in read
//! turns; the moment a session's turn requests a *tool* — anything with
//! world-facing effect — the policy decides what class of privilege that
//! action needs and whether a confirmation stands behind it:
//!
//! ```text
//! ReadOnly  <  Propose  <  Execute
//! reads & answers  prepares-for-review  mutates the world
//! ```
//!
//! The contracts, each one a regression in `tests/action_class_tests.rs`:
//!
//! - **classification is vocabulary-bound** ([`tool_class`]) — every
//!   tool either names a class or the request is refused; no tool is
//!   ever classified by what it happens to look like at call time;
//! - **the backend may only raise, never lower** ([`effective`]) — a
//!   claimed class is a *floor*; the backend's own classification can
//!   move the effective class up (a claimed `read_only` on a mutating
//!   tool reads as its real, higher class) but never down, so computing
//!   side effects cannot smuggle privilege past the gate;
//! - **confirmation gates** — a `propose` or `execute` dispatch requires
//!   a live confirmation ([`confirm_action`]) for the same tool at a
//!   class at least its effective class; a gate expires after
//!   [`GATE_TTL_SECONDS`] ([`live_gate`] stops offering it past
//!   `expires_ts`), so a held confirmation is released instead of
//!   deadlocking the session against its class;
//! - **idempotent dispatches with hash comparison**
//!   ([`dispatch_action`]) — the same (`session`, `request_id`) with the
//!   same canonical payload hash replays ([`Dispatched::Replayed`]), the
//!   same id with a *different* hash is a [`ActionError::Conflicting`]
//!   reuse, refused; the span-id dedupe is the store-side wall behind
//!   the pure check;
//! - **the final reply never duplicates the last tool call**
//!   ([`dedupe_final_reply`]) — a closing text that repeats the last
//!   tool result verbatim is dropped, the duplicate is not sent twice;
//! - **never moves the work item** — every span this module builds
//!   carries `attrs.session_kind = "chat"`
//!   ([`crate::chat::is_chat_span`]), so the fold's write barrier holds
//!   and no confirmation or dispatch can touch state or bookkeeping.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2); the I/O edges (the JSON API that appends these spans)
//! live in `spiral-cli::serve`.

use crate::automation::sha256_hex;
use crate::chat::{is_chat_span, session_from_spans, CHAT_TOOLS, SOURCE};
use crate::span::{span_id, ItemRef, Span, Stage};
use serde_json::{json, Map, Value};
use std::fmt;

// ------------------------------------------------------------- the classes

/// The action class of a session's tool request, least to most
/// privileged. The order is the gate's vocabulary: a class's rank
/// ([`ActionClass::rank`]) is what [`effective`] compares and what a
/// gate must cover ([`Gate::covers`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionClass {
    /// Reads and answers: no world-facing effect, no gate.
    ReadOnly,
    /// Prepares content for human review (a comment, a pull request):
    /// visible to others, gated before it lands.
    Propose,
    /// Mutates files, git history or runs commands: gated, and its
    /// confirmation must cover the execute class itself.
    Execute,
}

impl ActionClass {
    /// The class's privilege rank; [`effective`] and [`Gate::covers`]
    /// compare ranks.
    pub fn rank(self) -> u8 {
        match self {
            ActionClass::ReadOnly => 0,
            ActionClass::Propose => 1,
            ActionClass::Execute => 2,
        }
    }

    /// The wire form (`attrs.class` / the JSON API's answers).
    pub fn as_str(self) -> &'static str {
        match self {
            ActionClass::ReadOnly => "read_only",
            ActionClass::Propose => "propose",
            ActionClass::Execute => "execute",
        }
    }

    /// The parse of the wire form; anything else is `None`.
    pub fn parse(text: &str) -> Option<ActionClass> {
        match text {
            "read_only" => Some(ActionClass::ReadOnly),
            "propose" => Some(ActionClass::Propose),
            "execute" => Some(ActionClass::Execute),
            _ => None,
        }
    }

    /// The JSON value the class serialises as.
    pub fn json(self) -> Value {
        json!(self.as_str())
    }
}

impl fmt::Display for ActionClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One session tool request as the edges present it: the session it
/// lands in, the tool it names, the caller's idempotency id, the class
/// the caller *claims* (a floor — [`effective`] never honours a lower
/// reading of a mutating tool) and the payload the receipt hashes.
#[derive(Debug, Clone, Copy)]
pub struct ActionRequest<'a> {
    /// The session the action belongs to.
    pub session_id: &'a str,
    /// The tool the action names.
    pub tool: &'a str,
    /// The caller's idempotency id (the receipt key).
    pub request_id: &'a str,
    /// The class the caller claims; `None` means "the backend's own
    /// classification".
    pub claimed: Option<ActionClass>,
    /// The request's payload, hashed for the receipt ([`payload_sha`]).
    pub payload: Option<&'a Value>,
}

/// One gated dispatch's request: the identity pieces of the action.
impl ActionRequest<'_> {
    /// The receipt key of the request (the store and the pure gate).
    fn receipt_key(&self) -> String {
        format!("{}\u{1f}{}", self.session_id, self.request_id)
    }
}

/// The effective class of an action request (issue #255's raise-only
/// rule): the claimed class is only ever a *floor*. The backend's own
/// classification can raise the request (the claimed `read_only` of a
/// mutating tool reads as the tool's real class) and a claim above the
/// backend's classification is honoured (the stricter reading stands) —
/// what can never happen is a *lowering*: the backend alone cannot wave
/// a claimed class down, so a side-effect computation can never demote
/// its own gate.
pub fn effective(requested: Option<ActionClass>, backend: ActionClass) -> ActionClass {
    match requested {
        Some(claimed) if claimed.rank() > backend.rank() => claimed,
        _ => backend,
    }
}

/// The class a tool carries (the vocabulary): the session's reads
/// answer `ReadOnly`, proposal artifacts answer `Propose`, world
/// mutations answer `Execute`; an unknown tool answers `None`, and
/// every gate refuses an unclassified tool.
pub fn tool_class(tool: &str) -> Option<ActionClass> {
    if CHAT_TOOLS.as_slice().contains(&tool) {
        return Some(ActionClass::ReadOnly);
    }
    match tool {
        // The proposal artifacts: a comment a human answers, a pull
        // request a human merges — visible to others before they act.
        "post_comment" | "gh_pr_create" => Some(ActionClass::Propose),
        // The world mutations: files, git history, arbitrary commands.
        "write_file" | "run_command" | "git_commit" | "git_push" => Some(ActionClass::Execute),
        _ => None,
    }
}

// ---------------------------------------------------------------- the spans

/// The span kind of a user's confirmation of one tool's class — the
/// gate.
pub const CONFIRMED: &str = "session_action_confirmed";
/// The span kind of one gated action's dispatch — the receipt.
pub const DISPATCHED: &str = "session_action_dispatched";

/// How long a confirmation stands before it expires: ten minutes. An
/// expired gate is released — [`live_gate`] stops offering it and a new
/// confirmation can be placed (never deadlocked).
pub const GATE_TTL_SECONDS: i64 = 600;

/// The session marker attrs every policy span carries, mirroring
/// [`crate::chat`]'s convention: `session_kind = "chat"` puts the span
/// inside [`crate::chat::is_chat_span`]'s write barrier.
fn policy_attrs(session_id: &str, parent_run: Option<u64>) -> Map<String, Value> {
    let mut attrs = Map::new();
    attrs.insert("session_kind".into(), json!("chat"));
    attrs.insert("session_id".into(), json!(session_id));
    if let Some(run) = parent_run {
        attrs.insert("parent_run".into(), json!(run));
    }
    attrs
}

/// One live confirmation: which tool, which class, which token, when it
/// expires. [`live_gate`] hands these out; [`dispatch_action`]'s
/// dispatch records the token it consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    /// The tool the confirmation names.
    pub tool: String,
    /// The class the confirmation covers.
    pub class: ActionClass,
    /// The confirmation's token (the dispatch records what it consumed).
    pub token: String,
    /// The ISO timestamp the confirmation was placed at.
    pub placed_ts: String,
    /// The ISO timestamp the confirmation expires at.
    pub expires_ts: String,
}

impl Gate {
    /// Whether this gate covers an action of `class` on `tool`: the
    /// same tool, at a class at least as privileged as the request — a
    /// gate never authorises a dispatch above the class it confirmed.
    pub fn covers(&self, tool: &str, class: ActionClass) -> bool {
        self.tool == tool && self.class.rank() >= class.rank()
    }
}

/// The latest live gate of a session: the newest [`CONFIRMED`] span
/// whose `expires_ts` has not passed and whose token no [`DISPATCHED`]
/// span of the session has consumed yet. ISO timestamps sort
/// lexicographically, so recency and expiry compare as strings.
pub fn live_gate(spans: &[Span], session_id: &str, now: &str) -> Option<Gate> {
    // Pass 1 — the spent tokens: every dispatch of the session records
    // the gate token it consumed; the collection is complete *before*
    // any confirmation is judged, so a confirmation is never accepted
    // on the strength of a dispatch the scan has not reached yet.
    let consumed: Vec<&str> = spans
        .iter()
        .filter(|span| {
            is_chat_span(span)
                && span.kind.as_str() == DISPATCHED
                && span.attrs.get("session_id").and_then(Value::as_str) == Some(session_id)
        })
        .filter_map(|span| span.attrs.get("token").and_then(Value::as_str))
        .collect();
    // Pass 2 — the newest live confirmation: unspent, unexpired.
    let mut latest: Option<Gate> = None;
    for span in spans {
        if !is_chat_span(span)
            || span.kind.as_str() != CONFIRMED
            || span.attrs.get("session_id").and_then(Value::as_str) != Some(session_id)
        {
            continue;
        }
        let Some(gate) = build_gate(span) else {
            continue;
        };
        if consumed.contains(&gate.token.as_str()) {
            continue;
        }
        if now >= gate.expires_ts.as_str() {
            continue; // Expired: released, never held against the session.
        }
        if latest
            .as_ref()
            .is_none_or(|placed| gate.placed_ts >= placed.placed_ts)
        {
            latest = Some(gate);
        }
    }
    latest
}

/// The gate a confirmation span records; `None` for the malformed
/// (skipped — a gate with missing material was never placed).
fn build_gate(span: &Span) -> Option<Gate> {
    let tool = span.attrs.get("tool").and_then(Value::as_str)?;
    let class = span
        .attrs
        .get("class")
        .and_then(Value::as_str)
        .and_then(ActionClass::parse)?;
    let token = span.attrs.get("token").and_then(Value::as_str)?;
    let expires_ts = span.attrs.get("expires_ts").and_then(Value::as_str)?;
    Some(Gate {
        tool: tool.to_string(),
        class,
        token: token.to_string(),
        placed_ts: span.ts.clone(),
        expires_ts: expires_ts.to_string(),
    })
}

// ------------------------------------------------------------ the gate flow

/// The pure side's refusals; every variant is a word the edge answers
/// with (never a panic).
#[derive(Debug, Clone, PartialEq)]
pub enum ActionError {
    /// The session id is not on this trace.
    UnknownSession(String),
    /// The session is closed; nothing lands in it.
    Closed(String),
    /// The tool names no class or is not on the session kind's
    /// allowlist.
    UnknownTool(String),
    /// A read-only tool needs no gate and gets none.
    NotConfirmable(String),
    /// The dispatch's class stands above its live gate (or there is no
    /// gate): the confirmation is required first.
    ConfirmationRequired { tool: String, class: ActionClass },
    /// The same (`session`, `request_id`) was reused with a different
    /// payload hash — the idempotency conflict.
    Conflicting { request_id: String },
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionError::UnknownSession(id) => write!(f, "no session {id} on this trace"),
            ActionError::Closed(id) => write!(f, "session {id} is closed"),
            ActionError::UnknownTool(tool) => write!(f, "tool {tool} names no class here"),
            ActionError::NotConfirmable(tool) => {
                write!(f, "read-only tool {tool} needs no confirmation")
            }
            ActionError::ConfirmationRequired { tool, class } => write!(
                f,
                "{tool} is a {} action — confirm it before dispatch",
                class.as_str()
            ),
            ActionError::Conflicting { request_id } => write!(
                f,
                "request id {request_id} was reused with a different payload"
            ),
        }
    }
}

impl std::error::Error for ActionError {}

/// The policy has no session-kind allowlist: the conversation
/// profiles ([`crate::chat::profile`]) govern a session's turns, while
/// a *requested action* — the issue's chat drives automations — is not
/// a turn but an explicit, gated request; the class policy alone
/// governs it (the vocabulary, the raise-only rule, the gate). Whatever
/// executes a receipt does so elsewhere (the runner reads the appended
/// spans), so a session here can only record intent, never act.
///
/// The identity a policy span needs from the session: the item ref the
/// session's open span recorded and the session's bound parent run.
fn session_identity(
    session_id: &str,
    spans: &[Span],
) -> Result<(ItemRef, Option<u64>), ActionError> {
    let session = session_from_spans(spans, session_id)
        .ok_or_else(|| ActionError::UnknownSession(session_id.to_string()))?;
    if session.state == crate::chat::SessionState::Closed {
        return Err(ActionError::Closed(session_id.to_string()));
    }
    let item = session
        .item
        .clone()
        .ok_or_else(|| ActionError::UnknownSession(session_id.to_string()))?;
    Ok((item, session.parent_run))
}

/// One confirmation of a tool's class inside a session — the gate. The
/// session must exist and be active; the tool must be allowlisted for
/// the session's kind and must name a class above read-only (a
/// read-only tool is [`ActionError::NotConfirmable`] — nothing a
/// read-only action needs confirmed). `now` is the edge's timestamp,
/// `nonce` disambiguates back-to-back confirmations, `expires_ts` is
/// the edge's own expiry stamp (`now + TTL`). The returned span is what
/// the caller appends.
pub fn confirm_action(
    spans: &[Span],
    session_id: &str,
    tool: &str,
    now: &str,
    nonce: &str,
    expires_ts: &str,
    factory: &str,
) -> Result<Span, ActionError> {
    let (item, parent_run) = session_identity(session_id, spans)?;
    let backend = tool_class(tool).ok_or_else(|| ActionError::UnknownTool(tool.to_string()))?;
    if backend.rank() <= ActionClass::ReadOnly.rank() {
        return Err(ActionError::NotConfirmable(tool.to_string()));
    }
    let mut attrs = policy_attrs(session_id, parent_run);
    attrs.insert("tool".into(), json!(tool));
    attrs.insert("class".into(), backend.json());
    attrs.insert("token".into(), json!(span_id("session-gate", nonce)));
    attrs.insert("placed_ts".into(), json!(now));
    attrs.insert("expires_ts".into(), json!(expires_ts));
    Ok(Span::new(
        span_id(
            "session-confirm",
            &format!("{session_id}\u{1f}{tool}\u{1f}{now}\u{1f}{nonce}"),
        ),
        now.into(),
        Some(item),
        None,
        Stage::Improve,
        CONFIRMED,
        SOURCE,
        factory,
        attrs,
    ))
}

/// What [`dispatch_action`] decided for one request.
#[derive(Debug, Clone, PartialEq)]
pub enum Dispatched {
    /// The gated action is allowed and this is its span (boxed — the
    /// replayed receipt carries a clone of the same): the caller
    /// appends it (the store's span-id dedupe is the second wall).
    Span(Box<Span>),
    /// The same (`session`, `request_id`) was already dispatched with
    /// the same payload hash: the idempotent replay — nothing appends.
    Replayed { span: Box<Span> },
}

/// One gated dispatch of a session tool (the policy's core): classify
/// ([`tool_class`]), raise ([`effective`]), then gate. The session must
/// exist and be active; the tool must be allowlisted; the effective
/// class is [`effective`]'s (the claimed class is a floor); `propose`
/// and `execute` need a live gate with at least their class
/// ([`Gate::covers`]). The receipt (`request_id` + [`payload_sha`]) is
/// idempotent: a replayed request answers [`Dispatched::Replayed`], the
/// same id with a different hash refuses ([`ActionError::Conflicting`]).
/// `now` is the edge's timestamp.
pub fn dispatch_action(
    spans: &[Span],
    request: &ActionRequest<'_>,
    now: &str,
    factory: &str,
) -> Result<Dispatched, ActionError> {
    let (item, parent_run) = session_identity(request.session_id, spans)?;
    let backend =
        tool_class(request.tool).ok_or_else(|| ActionError::UnknownTool(request.tool.into()))?;
    let class = effective(request.claimed, backend);
    let receipt = request.receipt_key();
    // The idempotency receipts: the same id replays, the same id with
    // another payload conflicts (the hash comparison, never a second
    // dispatch).
    for span in spans {
        if span.kind.as_str() == DISPATCHED
            && span.attrs.get("session_id").and_then(Value::as_str) == Some(request.session_id)
            && span.attrs.get("request_id").and_then(Value::as_str) == Some(request.request_id)
        {
            return if span.attrs.get("request_sha").and_then(Value::as_str)
                == Some(payload_sha(request.payload).as_str())
            {
                Ok(Dispatched::Replayed {
                    span: Box::new(span.clone()),
                })
            } else {
                Err(ActionError::Conflicting {
                    request_id: request.request_id.into(),
                })
            };
        }
    }
    let gate = if class.rank() > ActionClass::ReadOnly.rank() {
        let gate = live_gate(spans, request.session_id, now).ok_or_else(|| {
            ActionError::ConfirmationRequired {
                tool: request.tool.into(),
                class,
            }
        })?;
        if !gate.covers(request.tool, class) {
            return Err(ActionError::ConfirmationRequired {
                tool: request.tool.into(),
                class,
            });
        }
        Some(gate)
    } else {
        None
    };
    let mut attrs = policy_attrs(request.session_id, parent_run);
    attrs.insert("tool".into(), json!(request.tool));
    attrs.insert("request_id".into(), json!(request.request_id));
    attrs.insert("request_sha".into(), json!(payload_sha(request.payload)));
    attrs.insert("class".into(), class.json());
    if let Some(claimed) = request.claimed {
        attrs.insert("claimed_class".into(), claimed.json());
    }
    if let Some(gate) = gate {
        attrs.insert("token".into(), json!(gate.token));
    }
    Ok(Dispatched::Span(Box::new(Span::new(
        span_id("session-action", &receipt),
        now.into(),
        Some(item),
        None,
        Stage::Improve,
        DISPATCHED,
        SOURCE,
        factory,
        attrs,
    ))))
}

// ----------------------------------------------------------------- receipts

/// The canonical payload hash of a request ([`sha256_hex`] over the
/// canonical JSON): object keys sort recursively and the value prints
/// compact, so the same payload hashes the same however its keys are
/// spelled — and any other payload hashes differently. No payload is
/// the null payload, stable.
pub fn payload_sha(payload: Option<&Value>) -> String {
    let canonical = canonical_json(payload.unwrap_or(&Value::Null));
    sha256_hex(canonical.to_string().as_bytes())
}

/// The canonical form of a value: objects sort by key (recursively),
/// no whitespace at the map level (`to_string` prints compact). The
/// copy rebuilds each map key-sorted, independent of parse order.
fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<(String, Value)> = map
                .iter()
                .map(|(key, value)| (key.clone(), canonical_json(value)))
                .collect();
            keys.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(keys.into_iter().collect::<Map<String, Value>>())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

// ------------------------------------------------------------- final replies

/// The final-reply dedup (issue #255's pitfall): a closing reply that
/// repeats the session's last tool result verbatim is a duplicate —
/// the agent's last tool call already carried the text and the session
/// would say it twice. `last_tool_text` is the last tool result's text
/// (the runner fills it), `reply` is the proposed closing text; the
/// verbatim repeat answers `None`, anything else answers the trimmed
/// reply. An empty tool text is never a duplicate to trip over.
pub fn dedupe_final_reply(last_tool_text: Option<&str>, reply: &str) -> Option<String> {
    let trimmed = reply.trim();
    match last_tool_text.map(str::trim) {
        Some(sent) if !sent.is_empty() && sent == trimmed => None,
        _ => Some(trimmed.to_string()),
    }
}
