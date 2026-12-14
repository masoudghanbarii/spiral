//! spiral_core::chat — post-run chat sessions (issue #149). After a work
//! item's run reaches a completed state, the user can open a conversational
//! session bound to that run's context and keep talking to the agent —
//! without re-queuing the item and without mutating its state.
//!
//! Sessions live entirely in the trace store's append-only log (the same
//! philosophy the fold follows: state is computed from spans, never stored):
//!
//!   - [`SESSION_OPENED`] — the session's opening record; `attrs` carry
//!     the `session_id`, the `session_kind` discriminator (`"chat"`) and
//!     the `parent_run` the session is bound to.
//!   - [`SESSION_TURN`] — one conversational exchange (`attrs.step` counts
//!     the session's turns, `attrs.role` names the speaker, `attrs.text`
//!     the (clipped) turn text).
//!   - [`SESSION_CLOSED`] — the session's close (`attrs.reason`).
//!
//! Every span carries `attrs.session_kind = "chat"`, and [`is_chat_span`]
//! is the discrimination key the rest of the pipeline reads: the fold's
//! write barrier ignores every session-marked span for state purposes, so
//! a chat session can never move the work item it talks about
//! ([`crate::state::fold`]). Session kind discrimination for the agent
//! surface is [`profile`]: a chat session gets the conversational prompt
//! and the read-only tool list, an automation session keeps the builder
//! prompt and the full tool list.
//!
//! Step rules ([`validate_chat_steps`], [`restart_plan`]): a chat step is
//! only ever a pipeline's final step, never fires on a scheduled trigger,
//! and a session restart strips the turns already on the trace — the
//! conversation resumes at the first uncompleted step, side effects never
//! replay.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2); the I/O edges (the JSON API that appends these spans)
//! live in `spiral-cli::serve`.

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{fold, ItemState, ItemView};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fmt;

// ------------------------------------------------------------- span kinds

/// The span kind that opens a chat session.
pub const SESSION_OPENED: &str = "chat_session_opened";
/// The span kind of one conversational exchange.
pub const SESSION_TURN: &str = "chat_turn";
/// The span kind that closes a chat session.
pub const SESSION_CLOSED: &str = "chat_session_closed";

/// The span source every session span carries (the JSON API is the only
/// writer today, mirroring the review gate's edges).
pub const SOURCE: &str = "spiral";

// ----------------------------------------------------------------- kinds

/// What a session is, in one discriminator. Every session record on the
/// trace names its kind in `attrs.session_kind`; a span or run record
/// without the field (all the history that predates sessions) reads as
/// [`SessionKind::Automation`] — the default of everything that came
/// before, distinct from [`SessionKind::Chat`] by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionKind {
    /// An automation run's execution session: the builder prompt and the
    /// full tool set, free to move the work item as the pipeline intends.
    #[serde(rename = "automation")]
    Automation,
    /// A post-run conversational session: read-only with respect to the
    /// work item's state, the conversational prompt and the read-only
    /// tool set ([`profile`]).
    #[serde(rename = "chat")]
    Chat,
}

impl SessionKind {
    /// The canonical name (the `attrs.session_kind` spelling).
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Automation => "automation",
            SessionKind::Chat => "chat",
        }
    }

    /// One kind by its canonical name; `None` for anything else.
    pub fn parse(text: &str) -> Option<SessionKind> {
        match text {
            "automation" => Some(SessionKind::Automation),
            "chat" => Some(SessionKind::Chat),
            _ => None,
        }
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// The session kind a record carries: the `attrs.session_kind` field when
/// it names one, [`SessionKind::Automation`] when the field is absent or
/// unreadable — the default of every record that predates sessions.
pub fn session_kind_of(attrs: &Map<String, Value>) -> SessionKind {
    attrs
        .get("session_kind")
        .and_then(Value::as_str)
        .and_then(SessionKind::parse)
        .unwrap_or(SessionKind::Automation)
}

/// Whether a span belongs to a chat session. **The write barrier's key**:
/// every state-writing consumer consults this before a session-marked
/// span may move state ([`crate::state::fold`] ignores the whole kind
/// match for these spans). The field, not the span kind, is the key — so
/// a conversational span can never pose as a pipeline kind and a
/// pipeline-kind span that arrives marked as session-kind is still
/// isolated.
pub fn is_chat_span(span: &Span) -> bool {
    span.attrs.get("session_kind").and_then(Value::as_str) == Some("chat")
}

// ---------------------------------------------------------------- sessions

/// One conversational exchange. `step` counts the session's turns from
/// zero (the record's own order); the trace's turn spans carry the same
/// step index in `attrs.step`, which is what a restart plan reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurn {
    /// The turn's order inside the session (0-based).
    pub step: usize,
    /// Who spoke.
    pub role: TurnRole,
    /// The turn's text, as recorded (clipped at
    /// [`CHAT_TEXT_MAX_CHARS`] by the span builder).
    pub text: String,
    /// The turn span's timestamp.
    pub ts: String,
    /// The turn span's identity (what a restart record names).
    pub span_id: String,
}

/// Who spoke a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnRole {
    /// The user's side of the exchange.
    User,
    /// The agent's side of the exchange.
    Agent,
}

impl TurnRole {
    /// The canonical name.
    pub fn as_str(self) -> &'static str {
        match self {
            TurnRole::User => "user",
            TurnRole::Agent => "agent",
        }
    }

    /// One role by its canonical name; `None` for anything else.
    pub fn parse(text: &str) -> Option<TurnRole> {
        match text {
            "user" => Some(TurnRole::User),
            "agent" => Some(TurnRole::Agent),
            _ => None,
        }
    }
}

/// Where a session is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    /// Open: turns may be appended.
    Active,
    /// Closed: the record is final; no turn and no state change ever
    /// reaches it again (the trace is append-only, the close is the
    /// tombstone).
    Closed,
}

/// One chat session, as rebuilt from the trace ([`sessions_from_spans`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSession {
    /// The session's identity (16 hex, [`session_id`]).
    pub session_id: String,
    /// The work item the session talks about.
    pub item: Option<ItemRef>,
    /// The run the session is bound to. `parent_run` drives the
    /// completion gate and the context; the session's own spans carry it
    /// in `attrs`, never in the span's `run` field — a chat session is
    /// no pipeline run and never touches the run bookkeeping.
    pub parent_run: Option<u64>,
    /// The kind discriminator.
    pub kind: SessionKind,
    /// The lifecycle state.
    pub state: SessionState,
    /// When the session opened.
    pub opened_ts: String,
    /// When the session closed, once it did.
    pub closed_ts: Option<String>,
    /// Why the session closed, once it did.
    pub close_reason: Option<String>,
    /// The conversation, in step order (the recorded trace order).
    pub turns: Vec<ChatTurn>,
}

impl ChatSession {
    /// The count of recorded turns (the next turn's step index).
    pub fn next_step(&self) -> usize {
        self.turns.len()
    }
}

/// The timestamp cap on a recorded turn text. Conversational, not
/// archival: a longer turn is clipped with the runner's truncation note.
pub const CHAT_TEXT_MAX_CHARS: usize = 8_000;

/// The session identity: the FNV-1a id of `source` "chat-session" over
/// `owner/repo#issue`, one `0x1f`, the `parent_run`, one `0x1f`, the
/// opening timestamp, one `0x1f` and the caller's `nonce` — 16 lowercase
/// hex, valid as a span id, so the store's span-id dedupe is the
/// session-open idempotency key: a replayed open request is a
/// [`Duplicate`](crate::store append) append, not a second session.
pub fn session_id(item: &ItemRef, parent_run: u64, opened_ts: &str, nonce: &str) -> String {
    span_id(
        "chat-session",
        &format!("{item}\u{1f}{parent_run}\u{1f}{opened_ts}\u{1f}{nonce}"),
    )
}

/// The opening timestamp, the turn count and the role are the span id's
/// material: same inputs, same id, one record (the store's dedupe).
fn step_id(item: &ItemRef, session_id: &str, step: usize, role: TurnRole, ts: &str) -> String {
    span_id(
        "chat-turn",
        &format!(
            "{item}\u{1f}{session_id}\u{1f}{step}\u{1f}{}\u{1f}{ts}",
            role.as_str()
        ),
    )
}

/// The clipped turn text (the runner's `_clip` shape: strip the ends, a
/// longer text is cut with the truncation note).
fn clip(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() > limit {
        let mut cut: String = text.chars().take(limit).collect();
        cut.push_str("\n...(truncated)");
        cut
    } else {
        text.to_string()
    }
}

/// The session marker attrs every session span carries.
fn session_attrs(
    kind: SessionKind,
    session_id: &str,
    parent_run: Option<u64>,
) -> Map<String, Value> {
    let mut attrs = Map::new();
    attrs.insert("session_kind".into(), json!(kind.as_str()));
    attrs.insert("session_id".into(), json!(session_id));
    if let Some(run) = parent_run {
        attrs.insert("parent_run".into(), json!(run));
    }
    attrs
}

/// The identity material every span of one chat session shares: the
/// item the session talks about, the session id, the parent run and the
/// factory version. The span constructors take `this` (by value —
/// cheap, two refs, a number and a static str) plus the
/// span-specific fields, which keeps every constructor inside the
/// seven-argument comfort zone while the session identity stays named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSpans<'a> {
    /// The work item the session talks about.
    pub item: &'a ItemRef,
    /// The session's identity (`session_id`).
    pub session_id: &'a str,
    /// The run the session is bound to.
    pub parent_run: u64,
    /// The factory version the spans record.
    pub factory: &'a str,
}

impl<'a> SessionSpans<'a> {
    /// A handle on one session's span identity.
    pub fn new(
        item: &'a ItemRef,
        session_id: &'a str,
        parent_run: u64,
        factory: &'a str,
    ) -> SessionSpans<'a> {
        SessionSpans {
            item,
            session_id,
            parent_run,
            factory,
        }
    }

    /// The opening span of the session; its span id **is** the session
    /// id, so the store's span-id dedupe is the open's idempotency.
    pub fn opened(&self, ts: &str) -> Span {
        Span::new(
            self.session_id.to_string(),
            ts.into(),
            Some(self.item.clone()),
            // No `run`: a session span is not a pipeline run record — the
            // fold's run bookkeeping (`view.runs`) never sees it.
            None,
            Stage::Improve,
            SESSION_OPENED,
            SOURCE,
            self.factory,
            session_attrs(SessionKind::Chat, self.session_id, Some(self.parent_run)),
        )
    }

    /// The close span of the session (the tombstone).
    pub fn closed(&self, ts: &str, reason: &str) -> Span {
        let mut attrs = session_attrs(SessionKind::Chat, self.session_id, Some(self.parent_run));
        attrs.insert("reason".into(), json!(clip(reason, 200)));
        Span::new(
            span_id(
                "chat-close",
                &format!("{}\u{1f}{ts}\u{1f}{reason}", self.session_id),
            ),
            ts.into(),
            Some(self.item.clone()),
            None,
            Stage::Improve,
            SESSION_CLOSED,
            SOURCE,
            self.factory,
            attrs,
        )
    }

    /// One turn span of the session: `attrs.step`, `attrs.role` and the
    /// (clipped) `attrs.text` of the exchange.
    pub fn turn(&self, step: usize, role: TurnRole, text: &str, ts: &str) -> Span {
        let mut attrs = session_attrs(SessionKind::Chat, self.session_id, Some(self.parent_run));
        attrs.insert("step".into(), json!(step));
        attrs.insert("role".into(), json!(role.as_str()));
        attrs.insert("text".into(), json!(clip(text, CHAT_TEXT_MAX_CHARS)));
        Span::new(
            step_id(self.item, self.session_id, step, role, ts),
            ts.into(),
            Some(self.item.clone()),
            None,
            Stage::Improve,
            SESSION_TURN,
            SOURCE,
            self.factory,
            attrs,
        )
    }
}

/// Every chat session the spans record, in step order. The open span
/// starts the record, turns attach by `session_id`, the close finishes
/// it; a duplicated open (the store's span-id dedupe guarantees this is
/// a replay, never a second session) attaches to the first record. Turn
/// spans sort by `(step, ts)` inside the session: the recorded order is
/// the conversation's order.
///
/// The rebuild is **order-independent**: the store's item read returns
/// the spans sorted by `(ts, id)` (F2), so a close (or a turn) written
/// in the same ISO second as its open can come back *before* the open
/// whose id sorts larger. Pass one registers every open; pass two
/// attaches the turns and closes — a close never reads as an orphan
/// just because its bytes sorted first.
pub fn sessions_from_spans(spans: &[Span]) -> Vec<ChatSession> {
    // Pass 1: the sessions themselves, in first-open order.
    let mut order: Vec<String> = Vec::new();
    let mut sessions: std::collections::HashMap<String, ChatSession> =
        std::collections::HashMap::new();
    for span in spans {
        if !is_chat_span(span) || span.kind.as_str() != SESSION_OPENED {
            continue;
        }
        let Some(session_id) = attr_text(span, "session_id") else {
            continue;
        };
        if sessions.contains_key(&session_id) {
            continue; // The deduped replay of the same open: the first stands.
        }
        let kind = match attr_text(span, "session_kind")
            .as_deref()
            .and_then(SessionKind::parse)
        {
            Some(kind) => kind,
            None => continue,
        };
        order.push(session_id.clone());
        sessions.insert(
            session_id.clone(),
            ChatSession {
                session_id: session_id.clone(),
                item: span.item.clone(),
                parent_run: attr_u64(span, "parent_run"),
                kind,
                state: SessionState::Active,
                opened_ts: span.ts.clone(),
                closed_ts: None,
                close_reason: None,
                turns: Vec::new(),
            },
        );
    }
    // Pass 2: the conversation's turns and the tombstones.
    for span in spans {
        if !is_chat_span(span) {
            continue;
        }
        let Some(session_id) = attr_text(span, "session_id") else {
            continue;
        };
        match span.kind.as_str() {
            SESSION_TURN => {
                let Some(session) = sessions.get_mut(&session_id) else {
                    continue;
                };
                let step = attr_u64(span, "step").unwrap_or(0) as usize;
                let Some(role) = attr_text(span, "role").as_deref().and_then(TurnRole::parse)
                else {
                    continue;
                };
                let text = attr_text(span, "text").unwrap_or_default();
                session.turns.push(ChatTurn {
                    step,
                    role,
                    text,
                    ts: span.ts.clone(),
                    span_id: span.id.clone(),
                });
            }
            SESSION_CLOSED => {
                let Some(session) = sessions.get_mut(&session_id) else {
                    continue;
                };
                session.state = SessionState::Closed;
                session.closed_ts = Some(span.ts.clone());
                session.close_reason = attr_text(span, "reason");
            }
            _ => {}
        }
    }
    let mut list: Vec<ChatSession> = order.iter().filter_map(|id| sessions.remove(id)).collect();
    for session in &mut list {
        session
            .turns
            .sort_by(|a, b| a.step.cmp(&b.step).then_with(|| a.ts.cmp(&b.ts)));
    }
    list
}

/// One session by id, as the spans record it.
pub fn session_from_spans(spans: &[Span], session_id: &str) -> Option<ChatSession> {
    sessions_from_spans(spans)
        .into_iter()
        .find(|session| session.session_id == session_id)
}

fn attr_text(span: &Span, key: &str) -> Option<String> {
    span.attrs
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn attr_u64(span: &Span, key: &str) -> Option<u64> {
    match span.attrs.get(key) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

// ------------------------------------------------------------- lifecycle

/// Why an open was refused (`open_session`).
#[derive(Debug, Clone, PartialEq)]
pub enum OpenError {
    /// The parent run number never appears on the item's trace: nothing
    /// to bind the session to.
    ParentRunUnknown {
        /// The refused run number.
        run: u64,
    },
    /// The parent run (the item's folded state) is still in flight or
    /// queued — sessions attach to completed work only.
    RunInFlight {
        /// The run number.
        run: u64,
        /// The state that is not completed yet.
        state: Option<ItemState>,
    },
    /// A chat session is already open on the same (item, parent run):
    /// close it before opening a fresh one, the dedupe the pitfall
    /// asks for.
    Duplicate {
        /// The session that is already open.
        session_id: String,
    },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::ParentRunUnknown { run } => {
                write!(f, "run {run} is not on this item's trace")
            }
            OpenError::RunInFlight { run, state } => match state {
                Some(state) => write!(
                    f,
                    "run {run}: the item is still {:?} — sessions attach to completed runs",
                    state
                ),
                None => write!(
                    f,
                    "run {run}: the item has no folded state yet — sessions attach to completed runs"
                ),
            },
            OpenError::Duplicate { session_id } => {
                write!(f, "a chat session is already open ({session_id}) — close it first")
            }
        }
    }
}

impl std::error::Error for OpenError {}

/// The gate's shape (issue #149): the completed states sessions attach
/// to, as the item states the fold reaches when a run finishes its work.
/// In-flight or queued work (`Seen`, `Queued`, `Building`, `Verifying`,
/// `ReviewPending`, and the no-state-yet fold) refuses; every completed
/// exit the fold produces — `Merged`, `Released`, `Live`, `Closed`,
/// `Answered`, `Failed`, `Parked`, `RolledBack` — opens.
pub fn run_is_completed(view: &ItemView) -> bool {
    matches!(
        view.state,
        Some(
            ItemState::Merged
                | ItemState::Released
                | ItemState::Live
                | ItemState::Closed
                | ItemState::Answered
                | ItemState::Failed
                | ItemState::Parked
                | ItemState::RolledBack
        )
    )
}

/// The opening of a session: the record and the span to append.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionOpened {
    /// The rebuilt session record.
    pub session: ChatSession,
    /// The opening span (what the caller appends).
    pub span: Span,
}

/// Open a chat session on `item`'s completed run `parent_run`. The gate
/// reads the item's own spans: the fold must have reached a completed
/// state, the parent run must be on the item's trace, and no chat
/// session may already be open on the same (item, parent run). `ts` is
/// the edge's now and `nonce` its idempotency salt — the opening span's
/// id *is* the session id (`session_id`), derived from `(item,
/// parent_run, ts, nonce)`, so a replayed open request lands on the
/// store's span-id dedupe, not a second session, while a *fresh* open
/// (a prior session was closed) gets a distinct id for free.
pub fn open_session(
    spans: &[Span],
    item: &ItemRef,
    parent_run: u64,
    ts: &str,
    nonce: &str,
    factory: &str,
) -> Result<SessionOpened, OpenError> {
    let view = fold(spans);
    if !spans.iter().any(|span| span.run == Some(parent_run)) {
        return Err(OpenError::ParentRunUnknown { run: parent_run });
    }
    if !run_is_completed(&view) {
        return Err(OpenError::RunInFlight {
            run: parent_run,
            state: view.state,
        });
    }
    let existing = sessions_from_spans(spans).into_iter().find(|session| {
        session.kind == SessionKind::Chat
            && session.state == SessionState::Active
            && session.parent_run == Some(parent_run)
    });
    if let Some(existing) = existing {
        return Err(OpenError::Duplicate {
            session_id: existing.session_id,
        });
    }
    let id = session_id(item, parent_run, ts, nonce);
    let spans = SessionSpans::new(item, &id, parent_run, factory);
    let span = spans.opened(ts);
    let session = ChatSession {
        session_id: id.clone(),
        item: Some(item.clone()),
        parent_run: Some(parent_run),
        kind: SessionKind::Chat,
        state: SessionState::Active,
        opened_ts: ts.to_string(),
        closed_ts: None,
        close_reason: None,
        turns: Vec::new(),
    };
    Ok(SessionOpened { session, span })
}

/// Why a turn or a close was refused.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionError {
    /// The id is not on the item's trace.
    UnknownSession(String),
    /// The session is closed; nothing more lands in it.
    Closed(String),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::UnknownSession(id) => write!(f, "no session {id} on this trace"),
            SessionError::Closed(id) => write!(f, "session {id} is closed"),
        }
    }
}

impl std::error::Error for SessionError {}

/// One turn for a session (the conversation continues): the session must
/// exist and be active; the step index is the record's turn count. `ts`
/// is the edge's now (the turn span's timestamp, part of its span id).
/// The returned span is what the caller appends.
pub fn append_turn(
    spans: &[Span],
    session_id: &str,
    role: TurnRole,
    text: &str,
    ts: &str,
    factory: &str,
) -> Result<Span, SessionError> {
    let session = session_from_spans(spans, session_id)
        .ok_or_else(|| SessionError::UnknownSession(session_id.to_string()))?;
    if session.state == SessionState::Closed {
        return Err(SessionError::Closed(session_id.to_string()));
    }
    let item = session
        .item
        .clone()
        .expect("a recorded session always carries its item");
    let parent_run = session.parent_run.unwrap_or(0);
    let spans = SessionSpans::new(&item, session_id, parent_run, factory);
    Ok(spans.turn(session.next_step(), role, text, ts))
}

/// The close span for a session (the tombstone): the session must exist
/// and be active. Closing a closed session is refused — the first close
/// stands, the append-only record never rewrites it. `ts` is the edge's
/// now; it rides the close span's id, so a replayed close is a dedupe,
/// not a second tombstone.
pub fn close_session(
    spans: &[Span],
    session_id: &str,
    reason: &str,
    ts: &str,
    factory: &str,
) -> Result<Span, SessionError> {
    let session = session_from_spans(spans, session_id)
        .ok_or_else(|| SessionError::UnknownSession(session_id.to_string()))?;
    if session.state == SessionState::Closed {
        return Err(SessionError::Closed(session_id.to_string()));
    }
    let item = session
        .item
        .clone()
        .expect("a recorded session always carries its item");
    let parent_run = session.parent_run.unwrap_or(0);
    let spans = SessionSpans::new(&item, session_id, parent_run, factory);
    Ok(spans.closed(ts, reason))
}

// -------------------------------------------------------- discrimination

/// The read-only tool set a conversational session runs under: reads,
/// search, questions and answers — no file writes, no git operations, no
/// PR creation, nothing that moves the work item's state.
pub const CHAT_TOOLS: [&str; 6] = [
    "read_issue",
    "read_trace",
    "read_run_log",
    "search",
    "ask_user",
    "reply",
];

/// The full tool set an automation session runs under: the builder's
/// working tools. A chat session's allowlist is a subset of no concern
/// except safety: none of these may appear in a chat profile.
pub const AUTOMATION_TOOLS: [&str; 6] = [
    "write_file",
    "run_command",
    "git_commit",
    "git_push",
    "gh_pr_create",
    "post_comment",
];

/// The conversational system prompt: the session may read and reason,
/// must never act on the pipeline — the prompt the fold's write barrier
/// enforces from the other side.
pub const CHAT_SYSTEM_PROMPT: &str = "You are in a post-run chat session, bound to one completed \
run of one work item. You may read the item's issue, trace, run logs and answer the user's \
questions about the run. You are read-only with respect to the work item's state: you must \
not re-queue the item, change its status, open or modify pull requests, commit, push or \
otherwise mutate the repository or the trace store. Answer conversationally.";

/// The discriminated agent surface of one session kind
/// (issue #149's pitfall): what the runner would dispatch a session's
/// turns under — the system prompt and the tool allowlist. The
/// automation kind carries the builder's prompt and the full tool set;
/// the chat kind carries [`CHAT_SYSTEM_PROMPT`] and [`CHAT_TOOLS`]
/// only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProfile {
    /// The session kind this profile serves.
    pub kind: SessionKind,
    /// The system prompt the session's turns run under.
    pub prompt: String,
    /// The tool allowlist.
    pub tools: Vec<String>,
    /// Whether the profile is read-only with respect to the work item's
    /// state (the chat kind only, by construction).
    pub read_only: bool,
}

impl SessionProfile {
    /// Whether the profile may run a tool: members only, an empty
    /// allowlist denies everything.
    pub fn may_run_tool(&self, tool: &str) -> bool {
        self.tools.iter().any(|allowed| allowed == tool)
    }
}

/// The profile of one session kind against the automation kind's
/// (builder) prompt: the discrimination the runner and the tool
/// selection consult before a session dispatches anything.
pub fn profile(kind: SessionKind, builder_prompt: &str) -> SessionProfile {
    match kind {
        SessionKind::Automation => SessionProfile {
            kind,
            prompt: builder_prompt.to_string(),
            tools: AUTOMATION_TOOLS.iter().map(|s| s.to_string()).collect(),
            read_only: false,
        },
        SessionKind::Chat => SessionProfile {
            kind,
            prompt: CHAT_SYSTEM_PROMPT.to_string(),
            tools: CHAT_TOOLS.iter().map(|s| s.to_string()).collect(),
            read_only: true,
        },
    }
}

// ----------------------------------------------------------------- steps

/// What drives a step in an automation definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepContext {
    /// Fired by an integration event.
    Event,
    /// Fired by hand.
    Manual,
    /// Fired on a schedule.
    Scheduled,
}

/// One step of an automation definition's step list, as the chat
/// validation reads it. Holds an owned name, so it is `Clone` but not
/// `Copy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDef {
    /// The step's name.
    pub name: String,
    /// The session kind the step dispatches.
    pub kind: SessionKind,
    /// What drives the step.
    pub context: StepContext,
}

impl StepDef {
    /// One automation step, in some context.
    pub fn new(name: &str, kind: SessionKind, context: StepContext) -> StepDef {
        StepDef {
            name: name.to_string(),
            kind,
            context,
        }
    }
}

/// Why a step list was refused (`validate_chat_steps`).
#[derive(Debug, Clone, PartialEq)]
pub enum ChatStepError {
    /// A chat step is not the list's final step: a session that is
    /// meant to hand a conversation onward must hand it to nothing.
    ChatNotFinal {
        /// The offending step's index.
        index: usize,
        /// The list's length.
        total: usize,
    },
    /// A chat step fires on a scheduled trigger: sessions belong to
    /// hands, never to clocks.
    ChatOnScheduled {
        /// The offending step's name.
        name: String,
    },
}

impl fmt::Display for ChatStepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChatStepError::ChatNotFinal { index, total } => {
                write!(
                    f,
                    "step {index} is a chat step but not final ({total} steps)"
                )
            }
            ChatStepError::ChatOnScheduled { name } => {
                write!(
                    f,
                    "scheduled step {name:?} must not dispatch a chat session"
                )
            }
        }
    }
}

impl std::error::Error for ChatStepError {}

/// The step rules (issue #149's pitfall): a chat step's place in an
/// automation definition validates only as the definition's *final*
/// step, and chat steps never fire on a scheduled trigger. An
/// automation step list with a chat step in the middle (there is
/// nothing for that conversation to hand to) or on a clock refused.
pub fn validate_chat_steps(steps: &[StepDef]) -> Result<(), ChatStepError> {
    let last = steps.len().checked_sub(1);
    for (index, step) in steps.iter().enumerate() {
        if step.kind == SessionKind::Chat {
            if step.context == StepContext::Scheduled {
                return Err(ChatStepError::ChatOnScheduled {
                    name: step.name.clone(),
                });
            }
            if Some(index) != last {
                return Err(ChatStepError::ChatNotFinal {
                    index,
                    total: steps.len(),
                });
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- restart

/// The restart plan of one session ([`restart_plan`]): the steps the
/// recorded trace already completed (their turn span ids, the
/// side-effect identity) and the step indices still pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPlan {
    /// The session the plan restarts.
    pub session_id: String,
    /// The completed steps: `(step index, turn span id)` — the replay
    /// the restart strips.
    pub completed: Vec<(usize, String)>,
    /// The step indices the restart still runs, in order, starting at
    /// the first uncompleted step.
    pub pending: Vec<usize>,
}

/// The restart of a session after a crash or disconnect (issue #149's
/// pitfall): the turns already on the trace are completed steps, never
/// replayed — the plan names the steps from the record's turn count up
/// to the resuming side's `expected_steps` (the turn span ids double as
/// the dedup identity: a turn already recorded is skipped, its span id
/// makes a re-send of the same turn land on the store's span-id
/// dedupe). `None` for a session the spans do not record.
pub fn restart_plan(
    spans: &[Span],
    session_id: &str,
    expected_steps: usize,
) -> Option<RestartPlan> {
    let session = session_from_spans(spans, session_id)?;
    let completed = session
        .turns
        .iter()
        .map(|turn| (turn.step, turn.span_id.clone()))
        .collect();
    let done_len = session.turns.len();
    let pending: Vec<usize> = (done_len..std::cmp::max(expected_steps, done_len))
        .filter(|step| !session.turns.iter().any(|turn| turn.step == *step))
        .collect();
    Some(RestartPlan {
        session_id: session_id.to_string(),
        completed,
        pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::span_id;

    const ITEM: &str = "masoudghanbarii/spiral#149";

    fn item() -> ItemRef {
        ITEM.parse().unwrap()
    }

    fn work_span(ts: &str, run: Option<u64>, kind: &str, attrs: Value) -> Span {
        Span::new(
            span_id("daemon", &format!("{ts}{kind}{run:?}")),
            ts.into(),
            Some(item()),
            run,
            Stage::Run,
            kind,
            "daemon",
            "test-factory",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// A completed run's trail, the shape the fold reads.
    fn finished_run(run: u64, status: &str, ts: &str) -> Vec<Span> {
        vec![
            work_span("2026-12-14T09:00:00Z", Some(run), "run_started", json!({})),
            work_span(ts, Some(run), "run_finished", json!({"status": status})),
        ]
    }

    fn session_span(ts: &str, kind: &str, session_id: &str, attrs: Value) -> Span {
        let mut map = json!({
            "session_kind": "chat",
            "session_id": session_id,
            "parent_run": 7,
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        for (key, value) in attrs.as_object().cloned().unwrap_or_default() {
            map.insert(key, value);
        }
        Span::new(
            span_id("spiral", &format!("{ts}{kind}{session_id}")),
            ts.into(),
            Some(item()),
            None,
            Stage::Improve,
            kind,
            "spiral",
            "test-factory",
            map,
        )
    }

    fn open_run_terminal() -> Vec<Span> {
        finished_run(7, "success", "2026-12-14T09:10:00Z")
    }

    #[test]
    fn a_session_opens_on_a_completed_run_only() {
        // The regression (acceptance 2): the terminal states open,
        // in-flight and queued refuse.
        let spans = open_run_terminal();
        let opened = open_session(&spans, &item(), 7, "2026-12-14T10:00:00Z", "t0", "spiral")
            .expect("completed run opens");
        assert_eq!(opened.session.parent_run, Some(7));
        assert_eq!(opened.session.kind, SessionKind::Chat);
        assert_eq!(opened.session.state, SessionState::Active);
        assert!(is_chat_span(&opened.span));
        assert_eq!(opened.span.kind, SESSION_OPENED);
        assert_eq!(
            opened.span.attrs.get("session_id"),
            Some(&json!(opened.session.session_id))
        );
        assert_eq!(opened.span.run, None, "a session span never names a run");

        // Queued: the fold has no state yet beyond seen.
        assert_eq!(
            open_session(&[], &item(), 7, "2026-12-14T10:00:00Z", "t1", "spiral"),
            Err(OpenError::ParentRunUnknown { run: 7 })
        );
        let in_flight = vec![work_span(
            "2026-12-14T09:00:00Z",
            Some(7),
            "run_started",
            json!({}),
        )];
        assert_eq!(
            open_session(
                &in_flight,
                &item(),
                7,
                "2026-12-14T10:00:00Z",
                "t2",
                "spiral"
            ),
            Err(OpenError::RunInFlight {
                run: 7,
                state: Some(ItemState::Building)
            })
        );
        // A failed run is a completed exit: it opens too.
        let failed = finished_run(7, "failed", "2026-12-14T09:10:00Z");
        assert!(open_session(&failed, &item(), 7, "2026-12-14T10:00:00Z", "t3", "spiral").is_ok());
    }

    #[test]
    fn the_fold_write_barrier_ignores_every_chat_span() {
        // The regression (acceptance 2): a chat session that "triggers a
        // state transition" — its spans carry the pipeline kinds —
        // cannot move the work item's state.
        let base = open_run_terminal();
        let opened = open_session(&base, &item(), 7, "2026-12-14T10:00:00Z", "t4", "spiral")
            .expect("session opens");
        let sid = opened.session.session_id.clone();
        let attrs = json!({"session_kind": "chat", "session_id": sid, "parent_run": 7});
        let smuggled = Span::new(
            span_id("spiral", "smuggled-queue"),
            "2026-12-14T10:00:00Z".into(),
            Some(item()),
            // Even with the run field set the span is session-scoped:
            None,
            Stage::Run,
            "queued", // A pipeline kind: re-queues the item.
            "spiral",
            "test-factory",
            attrs.as_object().cloned().unwrap_or_default(),
        );
        let pr_opened = Span::new(
            span_id("spiral", "smuggled-pr"),
            "2026-12-14T10:05:00Z".into(),
            Some(item()),
            None,
            Stage::Verify,
            "pr_opened",
            "spiral",
            "test-factory",
            json!({"session_kind": "chat", "session_id": sid, "pr": 3})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        let mut folded = base.clone();
        folded.push(smuggled);
        folded.push(pr_opened);
        let view = fold(&folded);
        assert_eq!(
            view.state,
            Some(ItemState::Answered),
            "the chat session moved nothing"
        );
        assert_eq!(view.pr, None, "a chat span's pr never reaches the view");
        // The kind itself names a pipeline kind, so the barrier — the
        // session_kind attr — is what holds. And without the kind
        // marker the same span *does* move the item: the barrier is the
        // session kind, not a kind list.
        let unmarked = Span::new(
            span_id("spiral", "unmarked-queue"),
            "2026-12-14T11:00:00Z".into(),
            Some(item()),
            Some(7),
            Stage::Run,
            "queued",
            "spiral",
            "test-factory",
            Map::new(),
        );
        let mut marked = base.clone();
        marked.push(unmarked);
        assert_eq!(
            fold(&marked).state,
            Some(ItemState::Queued),
            "unmarked spans still fold"
        );
    }

    #[test]
    fn sessions_rebuild_from_the_trace_in_step_order() {
        let base = open_run_terminal();
        let sid = "aaaaaaaaaaaaaaaa";
        let mut spans = base.clone();
        spans.push(session_span(
            "2026-12-14T10:00:00Z",
            SESSION_OPENED,
            sid,
            json!({}),
        ));
        spans.push(session_span(
            "2026-12-14T10:01:00Z",
            SESSION_TURN,
            sid,
            json!({"step": 0, "role": "user", "text": "why did the verifier fail?"}),
        ));
        spans.push(session_span(
            "2026-12-14T10:02:00Z",
            SESSION_TURN,
            sid,
            json!({"step": 1, "role": "agent", "text": "one criterion was unmet."}),
        ));
        spans.push(session_span(
            "2026-12-14T10:03:00Z",
            SESSION_CLOSED,
            sid,
            json!({"reason": "user closed the session"}),
        ));
        let sessions = sessions_from_spans(&spans);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.session_id, sid);
        assert_eq!(session.item, Some(item()));
        assert_eq!(session.parent_run, Some(7));
        assert_eq!(session.state, SessionState::Closed);
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].step, 0);
        assert_eq!(session.turns[0].role, TurnRole::User);
        assert_eq!(session.turns[1].role, TurnRole::Agent);
        assert_eq!(
            session.close_reason.as_deref(),
            Some("user closed the session")
        );
        assert_eq!(session_from_spans(&spans, sid), Some(session.clone()));
        assert_eq!(session_from_spans(&spans, "bbbbbbbbbbbbbbbb"), None);
    }

    #[test]
    fn turns_and_closes_validate_against_the_record() {
        let base = open_run_terminal();
        let opened = open_session(&base, &item(), 7, "2026-12-14T10:00:00Z", "t4", "spiral")
            .expect("session opens");
        let sid = opened.session.session_id.clone();
        let mut spans = base.clone();
        spans.push(opened.span.clone());
        let turn = append_turn(
            &spans,
            &sid,
            TurnRole::User,
            "a follow-up question",
            "2026-12-14T10:01:00Z",
            "spiral",
        )
        .expect("turn");
        assert_eq!(turn.attrs.get("step"), Some(&json!(0u64)));
        assert_eq!(turn.attrs.get("parent_run"), Some(&json!(7u64)));
        spans.push(turn);
        let reply = append_turn(
            &spans,
            &sid,
            TurnRole::Agent,
            "an answer",
            "2026-12-14T10:02:00Z",
            "spiral",
        )
        .expect("turn");
        assert_eq!(reply.attrs.get("step"), Some(&json!(1u64)));
        // The text is clipped, never widened.
        let long = append_turn(
            &spans,
            &sid,
            TurnRole::User,
            &"x".repeat(CHAT_TEXT_MAX_CHARS + 10),
            "2026-12-14T10:03:00Z",
            "spiral",
        )
        .expect("turn");
        assert!(long.attrs["text"]
            .as_str()
            .unwrap()
            .contains("...(truncated)"));
        // Unknown and closed sessions refuse.
        assert_eq!(
            append_turn(
                &spans,
                "bbbbbbbbbbbbbbbb",
                TurnRole::User,
                "hi",
                "2026-12-14T10:03:00Z",
                "spiral"
            ),
            Err(SessionError::UnknownSession("bbbbbbbbbbbbbbbb".into()))
        );
        let close =
            close_session(&spans, &sid, "done", "2026-12-14T10:05:00Z", "spiral").expect("close");
        spans.push(close);
        assert_eq!(
            append_turn(
                &spans,
                &sid,
                TurnRole::User,
                "late",
                "2026-12-14T10:04:00Z",
                "spiral"
            ),
            Err(SessionError::Closed(sid.clone()))
        );
        assert_eq!(
            close_session(&spans, &sid, "again", "2026-12-14T10:06:00Z", "spiral"),
            Err(SessionError::Closed(sid.clone()))
        );
    }

    #[test]
    fn the_same_work_item_dedupes_a_second_open_session() {
        // The regression (acceptance 6, dedup): a second open while the
        // first session still stands is refused; after an explicit
        // close, a fresh session opens with a distinct id.
        let base = open_run_terminal();
        let first = open_session(&base, &item(), 7, "2026-12-14T10:00:00Z", "t5", "spiral")
            .expect("first session");
        let mut spans = base.clone();
        spans.push(first.span.clone());
        assert_eq!(
            open_session(&spans, &item(), 7, "2026-12-14T10:05:00Z", "t6", "spiral"),
            Err(OpenError::Duplicate {
                session_id: first.session.session_id.clone()
            })
        );
        let close = close_session(
            &spans,
            &first.session.session_id,
            "closed before reopen",
            "2026-12-14T10:05:30Z",
            "spiral",
        )
        .expect("close");
        spans.push(close);
        // The timestamp rides the item's last activity, which the close
        // span now set; the identity nonce is the caller's escape when
        // two sessions want the same ts (the store dedupes by span id).
        let spans_with_close = spans;
        let second = open_session(
            &spans_with_close,
            &item(),
            7,
            "2026-12-14T10:06:00Z",
            "t7",
            "spiral",
        )
        .expect("fresh session after close");
        assert_ne!(second.session.session_id, first.session.session_id);
    }

    #[test]
    fn chat_and_automation_profiles_discriminate() {
        // The regression (acceptance 3): the kinds read different
        // prompts and different tool sets; a chat profile cannot run a
        // mutating tool.
        let builder_prompt = "# Builder prompt\nthe automation prompt";
        let chat = profile(SessionKind::Chat, builder_prompt);
        let automation = profile(SessionKind::Automation, builder_prompt);
        assert_ne!(chat.prompt, automation.prompt);
        assert_ne!(chat.tools, automation.tools);
        assert_eq!(chat.prompt, CHAT_SYSTEM_PROMPT);
        assert_eq!(automation.prompt, builder_prompt);
        assert!(chat.read_only);
        assert!(!automation.read_only);
        for tool in AUTOMATION_TOOLS {
            assert!(!chat.may_run_tool(tool), "chat runs {tool}");
            assert!(automation.may_run_tool(tool));
        }
        for tool in CHAT_TOOLS {
            assert!(chat.may_run_tool(tool));
        }
        assert!(!chat.may_run_tool("anything-else"));
    }

    #[test]
    fn step_validation_requires_chat_final_and_hand_fired() {
        // The regression (acceptance 4): chat is final only, never
        // scheduled.
        let manual = validate_chat_steps(&[
            StepDef::new("build", SessionKind::Automation, StepContext::Event),
            StepDef::new("post-run chat", SessionKind::Chat, StepContext::Manual),
        ]);
        assert_eq!(manual, Ok(()));
        let mid = validate_chat_steps(&[
            StepDef::new("chat", SessionKind::Chat, StepContext::Manual),
            StepDef::new("build", SessionKind::Automation, StepContext::Event),
        ]);
        assert_eq!(mid, Err(ChatStepError::ChatNotFinal { index: 0, total: 2 }));
        let scheduled = validate_chat_steps(&[
            StepDef::new("build", SessionKind::Automation, StepContext::Event),
            StepDef::new("nightly chat", SessionKind::Chat, StepContext::Scheduled),
        ]);
        assert_eq!(
            scheduled,
            Err(ChatStepError::ChatOnScheduled {
                name: "nightly chat".into()
            })
        );
        // No chat steps in a list: every automation list as before.
        assert_eq!(Ok(()), validate_chat_steps(&[]));
    }

    #[test]
    fn the_restart_plan_strips_completed_turns() {
        // The regression (acceptance 5): an interrupted, part-recorded
        // session restarts at the first uncompleted step; the completed
        // turns' span ids are named, a re-send of one lands on the
        // store's span-id dedupe.
        let base = open_run_terminal();
        let sid = "aaaaaaaaaaaaaaaa";
        let mut spans = base.clone();
        spans.push(session_span(
            "2026-12-14T10:00:00Z",
            SESSION_OPENED,
            sid,
            json!({}),
        ));
        spans.push(session_span(
            "2026-12-14T10:01:00Z",
            SESSION_TURN,
            sid,
            json!({"step": 0, "role": "user", "text": "one"}),
        ));
        spans.push(session_span(
            "2026-12-14T10:02:00Z",
            SESSION_TURN,
            sid,
            json!({"step": 1, "role": "agent", "text": "two"}),
        ));
        let plan = restart_plan(&spans, sid, 4).expect("a recorded session");
        assert_eq!(plan.session_id, sid);
        assert_eq!(
            plan.completed
                .iter()
                .map(|(step, _)| *step)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(plan.completed[0].1, spans[3].id, "the turn's span id");
        assert_eq!(plan.pending, vec![2, 3], "only the uncompleted steps");
        assert_eq!(restart_plan(&spans, "bbbbbbbbbbbbbbbb", 4), None);
        // Nothing expected beyond the record: nothing pending.
        let caught_up = restart_plan(&spans, sid, 2).expect("a recorded session");
        assert!(caught_up.pending.is_empty());
    }

    #[test]
    fn concurrent_sessions_stay_independent_on_one_item() {
        // The regression (acceptance 6, isolation): two sessions on the
        // same item (two parent runs) keep independent turns, and no
        // session's activity moves the item's folded state.
        let mut spans = finished_run(7, "success", "2026-12-14T09:10:00Z");
        spans.extend(finished_run(8, "success", "2026-12-14T09:20:00Z"));
        let first = open_session(&spans, &item(), 7, "2026-12-14T10:00:00Z", "t8", "spiral")
            .expect("first session");
        let second = open_session(&spans, &item(), 8, "2026-12-14T10:00:00Z", "t9", "spiral")
            .expect("second session");
        spans.push(first.span.clone());
        spans.push(second.span.clone());
        spans.push(
            append_turn(
                &spans,
                &first.session.session_id,
                TurnRole::User,
                "for run 7",
                "2026-12-14T10:01:00Z",
                "spiral",
            )
            .unwrap(),
        );
        let second_turn = append_turn(
            &spans,
            &second.session.session_id,
            TurnRole::User,
            "for run 8",
            "2026-12-14T10:02:00Z",
            "spiral",
        )
        .unwrap();
        assert_eq!(
            second_turn.attrs.get("step"),
            Some(&json!(0u64)),
            "the second session counts its own turns"
        );
        spans.push(second_turn);
        let rebuilt = sessions_from_spans(&spans);
        assert_eq!(rebuilt.len(), 2);
        assert_eq!(rebuilt[0].turns.len(), 1);
        assert_eq!(rebuilt[1].turns.len(), 1);
        assert!(
            rebuilt[0].turns[0].text.contains("for run 7")
                && rebuilt[1].turns[0].text.contains("for run 8"),
            "turns land in their own session"
        );
        assert_eq!(
            fold(&spans).state,
            Some(ItemState::Answered),
            "chat activity over both sessions leaves the state"
        );
    }

    #[test]
    fn the_rebuild_is_order_independent() {
        // The store's item read sorts spans by (ts, id) — a close or a
        // turn written in the same ISO second as its open can come back
        // before the open whose id sorts larger. The rebuild must not
        // care.
        let base = open_run_terminal();
        let sid = "aaaaaaaaaaaaaaaa";
        let opened = session_span("2026-12-14T10:00:00Z", SESSION_OPENED, sid, json!({}));
        let turn = session_span(
            "2026-12-14T10:00:05Z",
            SESSION_TURN,
            sid,
            json!({"step": 0, "role": "user", "text": "one"}),
        );
        let closed = session_span(
            "2026-12-14T10:00:09Z",
            SESSION_CLOSED,
            sid,
            json!({"reason": "done"}),
        );
        let mut spans = base.clone();
        spans.push(turn.clone());
        spans.push(closed.clone());
        spans.push(opened.clone());
        let rebuilt = sessions_from_spans(&spans);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].state, SessionState::Closed, "the close landed");
        assert_eq!(rebuilt[0].turns.len(), 1, "the turn landed");
        assert_eq!(rebuilt[0].close_reason.as_deref(), Some("done"));
        // And the natural order agrees, record for record.
        let mut natural = base.clone();
        natural.extend(vec![opened, turn, closed]);
        assert_eq!(sessions_from_spans(&natural), rebuilt);
    }

    #[test]
    fn the_session_id_is_stable_and_spans_are_valid() {
        let one = session_id(&item(), 7, "2026-12-14T09:10:00Z", "");
        let two = session_id(&item(), 7, "2026-12-14T09:10:00Z", "");
        let other = session_id(&item(), 8, "2026-12-14T09:10:00Z", "");
        let salted = session_id(&item(), 7, "2026-12-14T09:10:00Z", "n1");
        assert_eq!(one, two);
        assert_ne!(one, other);
        assert_ne!(one, salted, "the nonce salts the identity");
        assert!(crate::span::is_hex_id(&one));
        let item = item();
        let spans = SessionSpans::new(&item, &one, 7, "test");
        let span = spans.opened("2026-12-14T10:00:00Z");
        assert!(span.validate().is_ok());
    }
}
