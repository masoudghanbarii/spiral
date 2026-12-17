//! spiral_core::task_chat — the persistent per-task chat policy (issue
//! #187). Where [`crate::chat`] carries the post-run chat *sessions*
//! (issue #149), this module carries the **per-task conversation** on
//! live work items: a durable message log keyed by the work item, a
//! message that names a command classified and gated by policy, and the
//! run-lifecycle bookkeeping that ties the thread's requests to live
//! runs so no request acts on stale or finished state.
//!
//! The rules the issue pins, each one a regression in
//! `tests/task_chat_tests.rs`:
//!
//! - **classification is computed once at intake and only ever
//!   raised** ([`LifecycleClass::merge`], [`raise_class`]) — the
//!   backend's recomputation may make the recorded class more
//!   restrictive, never less, so a side-effect computation cannot lower
//!   its own gate (pitfall 1). Unknown verbs read as the most
//!   restrictive class: an unrecognized request asks before it acts.
//! - **request ids are content-addressed** ([`intake_request`]) — the
//!   full payload hashes ([`crate::action_class::payload_sha`]); the
//!   same id with the same hash is the duplicate verdict (idempotent,
//!   never re-executed), the same id with a different hash is a
//!   conflict, refused (pitfall 2).
//! - **base versions gate the state artifact** — the store module's
//!   write reads the artifact's current version, compares it against
//!   the caller's expected version and conflicts instead of
//!   overwriting (pitfall 3: no silent clobber) — the regression lives
//!   in `spiral-store`'s `chat_store_tests.rs`.
//! - **questions expire** ([`review_questions`]) — a bot-initiated
//!   question holds its pending answer until it expires; the expiry
//!   releases the hold and the run resumes in the recorded fallback
//!   state, never deadlocking (pitfall 4).
//! - **run commands bind and revalidate at execution time**
//!   ([`bind`], [`revalidate`]) — a run-affecting command names one
//!   run and is refused against a run that has already reached a
//!   terminal state; the execution-time revalidation recomputes the
//!   status out of the **latest** spans, so the enqueue-time check
//!   never stands alone (pitfall 5).
//! - **final replies dedupe** ([`final_reply_once`], through
//!   [`crate::action_class::dedupe_final_reply`]) — a closing reply
//!   that repeats the last tool call's output records one message, not
//!   two (pitfall 6).
//!
//! The timeline: every chat entry also folds into the work item's
//! trace as one span ([`message_span`]) carrying
//! `attrs.session_kind = "chat"` — [`crate::chat::is_chat_span`] and
//! the fold's chat write barrier keep the conversation from ever
//! moving the work item it talks about, while its history still rides
//! the trace timeline beside the run spans. The executed commands
//! themselves (a confirmed `park`, a confirmed `retry`) append the
//! fold's own transition kinds (`parked`, `retry_initiated`) with the
//! chat provenance on attrs — a policy-checked action executed under
//! confirmation is a real state move, recorded as one.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2); the I/O edges live in `spiral-store`'s
//! `chat_store` and `spiral-cli::serve`.

use crate::action_class::{dedupe_final_reply, payload_sha};
use crate::chat::SOURCE;
use crate::span::{span_id, Span, Stage};
use crate::stage_history::{run_statuses, RunStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;

// ------------------------------------------------------- lifecycle classes

/// The lifecycle class of a chat-driven request (issue #187), declared
/// least to most restrictive so the derived `Ord` reads the same
/// direction. Distinct from [`crate::action_class::ActionClass`] (the
/// post-run session's tool gate, issue #255): this ladder speaks the
/// per-task thread's run lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleClass {
    /// A read-only observation: reads the work item, changes nothing.
    Observe,
    /// A mutation of local (thread-side) state — notes, tags, drafts.
    /// Never a run, never a world effect.
    Mutate,
    /// A run-affecting command (cancel, retry, park, rerun): binds to
    /// a run, revalidates at execution and owes its confirmation.
    RunCommand,
}

impl LifecycleClass {
    /// The restriction rank [`LifecycleClass::merge`] compares.
    pub fn rank(self) -> u8 {
        match self {
            LifecycleClass::Observe => 0,
            LifecycleClass::Mutate => 1,
            LifecycleClass::RunCommand => 2,
        }
    }

    /// The wire form (`attrs.class` on the timeline span, the JSON
    /// API's `class` field, the ledger's stored value).
    pub fn as_str(self) -> &'static str {
        match self {
            LifecycleClass::Observe => "observe",
            LifecycleClass::Mutate => "mutate",
            LifecycleClass::RunCommand => "run_command",
        }
    }

    /// The parse of the wire form; anything else is `None`.
    pub fn parse(text: &str) -> Option<LifecycleClass> {
        match text {
            "observe" => Some(LifecycleClass::Observe),
            "mutate" => Some(LifecycleClass::Mutate),
            "run_command" => Some(LifecycleClass::RunCommand),
            _ => None,
        }
    }

    /// The JSON value the class serialises as.
    pub fn json(self) -> Value {
        json!(self.as_str())
    }

    /// The only merge a recorded class ever sees ([`LifecycleClass::merge`]):
    /// takes the **more restrictive** of the recorded and the
    /// recomputed value. A recorded class is never lowered (pitfall 1):
    /// a backend recomputation raises it or leaves it alone, and no
    /// derived side-effect logic sees a lower value.
    pub fn merge(recorded: LifecycleClass, recomputed: LifecycleClass) -> LifecycleClass {
        if recomputed.rank() > recorded.rank() {
            recomputed
        } else {
            recorded
        }
    }
}

/// The verbs that read as [`LifecycleClass::Observe`]: observations a
/// thread carries out without confirmation. A leading `/` or trailing
/// punctuation is tolerated.
pub const OBSERVE_VERBS: [&str; 12] = [
    "show",
    "list",
    "status",
    "state",
    "describe",
    "view",
    "summary",
    "timeline",
    "logs",
    "trace",
    "score",
    "scorecards",
];

/// The verbs that mutate local state — [`LifecycleClass::Mutate`].
pub const MUTATE_VERBS: [&str; 10] = [
    "note", "annotate", "set", "tag", "save", "store", "write", "draft", "rename", "label",
];

/// The verbs that affect a run — [`LifecycleClass::RunCommand`].
pub const RUN_COMMAND_VERBS: [&str; 10] = [
    "retry", "rerun", "restart", "requeue", "cancel", "stop", "pause", "resume", "park", "force",
];

/// The first word of an action text, normalized: a leading `/`
/// dropped, trailing punctuation trimmed, lower-cased. `None` for an
/// empty word.
pub fn action_verb(text: &str) -> Option<String> {
    let head = text.split_whitespace().next()?;
    let word = head
        .trim_start_matches('/')
        .trim_matches(|c: char| "!.,:;?".contains(c))
        .trim()
        .to_ascii_lowercase();
    (!word.is_empty()).then_some(word)
}

/// The run number a request's action text targets: the number right
/// after a `run` (or `/run`) token, any case, trailing punctuation
/// forgiven ("cancel run 7", "/retry run 6,"). The last mention wins;
/// a text naming no run answers [`None`] — the binding then asks the
/// caller for its run (or refuses). The body's explicit `run` always
/// wins over this read at the API edge.
pub fn target_run(text: &str) -> Option<u64> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut target: Option<u64> = None;
    for (index, word) in words.iter().enumerate() {
        let bare = word.trim_start_matches('/');
        let bare = bare.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if !bare.eq_ignore_ascii_case("run") {
            continue;
        }
        if let Some(next) = words.get(index + 1) {
            let number = next.trim_matches(|c: char| !c.is_ascii_digit());
            if let Ok(run) = number.parse::<u64>() {
                target = Some(run);
            }
        }
    }
    target
}

/// One chat request's lifecycle class, from its action verb. An empty
/// or unrecognized verb reads as [`LifecycleClass::RunCommand`] — the
/// safe default: an unrecognized request asks before it acts. Computed
/// **at intake**, before any effect, and only ever
/// [`LifecycleClass::merge`]d afterwards.
pub fn classify_action(text: &str) -> LifecycleClass {
    match action_verb(text).as_deref() {
        Some(word) if OBSERVE_VERBS.contains(&word) => LifecycleClass::Observe,
        Some(word) if MUTATE_VERBS.contains(&word) => LifecycleClass::Mutate,
        _ => LifecycleClass::RunCommand,
    }
}

/// Whether the message text *names* one of the known action verbs — a
/// plain conversational message ("what happened in run 4?") records
/// without founding a typed request.
pub fn names_action(text: &str) -> bool {
    match action_verb(text) {
        Some(word) => {
            OBSERVE_VERBS.contains(&word.as_str())
                || MUTATE_VERBS.contains(&word.as_str())
                || RUN_COMMAND_VERBS.contains(&word.as_str())
        }
        None => false,
    }
}

/// The backend-side recomputation, raise-only ([`LifecycleClass::merge`]):
/// recompute the class from the action text and merge into the
/// recorded value. Returns the effective class. The regression
/// (handoff step 2): recording `Observe` then recomputing
/// `RunCommand` raises to `RunCommand`; recomputing a **lower** class
/// leaves the recorded one standing — pitfall 1 of the issue cannot
/// occur.
pub fn raise_class(recorded: LifecycleClass, action_text: &str) -> LifecycleClass {
    LifecycleClass::merge(recorded, classify_action(action_text))
}

// ------------------------------------------------------------ confirmation

/// The per-class confirmation policy of the thread (issue #187): which
/// lifecycle class owes a recorded confirmation before execution. The
/// shipped policy: an observation executes at once; a mutation and a
/// run command confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub confirm_observe: bool,
    pub confirm_mutate: bool,
    pub confirm_run_command: bool,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            confirm_observe: false,
            confirm_mutate: true,
            confirm_run_command: true,
        }
    }
}

impl Policy {
    /// Does this class owe a confirmation under this policy? The gate
    /// reads the **effective** class — the recorded one, raised by any
    /// later recomputation ([`raise_class`]) — never a recomputation
    /// alone.
    pub fn needs_confirmation(&self, class: LifecycleClass) -> bool {
        match class {
            LifecycleClass::Observe => self.confirm_observe,
            LifecycleClass::Mutate => self.confirm_mutate,
            LifecycleClass::RunCommand => self.confirm_run_command,
        }
    }
}

// ------------------------------------------------------------------ requests

/// The status of one lifecycle request in the thread's ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    /// Intake recorded the request; it awaits its confirmation (per
    /// [`Policy`]) or its immediate execution (an observation).
    Pending,
    Confirmed,
    Executed,
    Denied,
}

impl RequestStatus {
    /// The JSON API's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            RequestStatus::Pending => "pending",
            RequestStatus::Confirmed => "confirmed",
            RequestStatus::Executed => "executed",
            RequestStatus::Denied => "denied",
        }
    }
}

/// One typed request in the thread's ledger (issue #187): the stable
/// request id, the full payload's hash, the class recorded at intake
/// (only ever raised), the run the command binds to and the lifecycle
/// status. Persisted with the state artifact; a restart replays it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LifecycleRecord {
    /// The stable request id (client-supplied or
    /// [`derived_request_id`]).
    pub request_id: String,
    /// The action text the classifier saw.
    pub action: String,
    /// The full payload's canonical hash — the id's fingerprint.
    pub payload_sha: String,
    /// The class recorded at intake; never lowered.
    pub class: LifecycleClass,
    /// The run the command binds to (`None` for the other classes).
    pub run: Option<u64>,
    /// The lifecycle status.
    pub status: RequestStatus,
    /// The intake timestamp, RFC 3339 UTC.
    pub created_ts: String,
}

/// The request id → record map the state artifact carries and a
/// restart replays.
pub type RequestLedger = BTreeMap<String, LifecycleRecord>;

/// The server-side request id when the thread carries none: derived
/// from the item and the payload's canonical hash, so a resend of the
/// same request rides one id across restarts.
pub fn derived_request_id(item: &str, payload: &Value) -> String {
    let named = json!({ "item": item, "payload": payload });
    format!("chat-req-{}", payload_sha(Some(&named)))
}

/// What the request id's first sighting of a payload says to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Intake {
    /// New request: the record to store.
    New(LifecycleRecord),
    /// The id is already in the ledger **with the same payload hash**
    /// — the duplicate verdict: idempotent, never re-executed.
    Duplicate(LifecycleRecord),
    /// The id carries a **different** payload — refused: a retried
    /// request must not execute different work under an id that
    /// already ran (pitfall 2).
    Conflict {
        recorded_sha: String,
        payload_sha: String,
    },
}

/// The intake step (issue #187): hash the full payload
/// ([`payload_sha`]), look the id up in the ledger, classify the
/// action once, record. The class is computed from the action text
/// **here**, before any effect; the recorded status starts
/// [`RequestStatus::Pending`] — only the confirm/execute/deny edges
/// move it, never a re-intake.
pub fn intake_request(
    ledger: &mut RequestLedger,
    request_id: &str,
    action: &str,
    payload: Option<&Value>,
    run: Option<u64>,
    created_ts: &str,
) -> Intake {
    let sha = payload_sha(payload);
    if let Some(recorded) = ledger.get(request_id) {
        return if recorded.payload_sha == sha {
            Intake::Duplicate(recorded.clone())
        } else {
            Intake::Conflict {
                recorded_sha: recorded.payload_sha.clone(),
                payload_sha: sha,
            }
        };
    }
    let record = LifecycleRecord {
        request_id: request_id.to_string(),
        action: action.to_string(),
        payload_sha: sha,
        class: classify_action(action),
        run,
        status: RequestStatus::Pending,
        created_ts: created_ts.to_string(),
    };
    ledger.insert(request_id.to_string(), record.clone());
    Intake::New(record)
}

// ------------------------------------------------------------- run bindings

/// What a run-affecting command does to its run, in the lifecycle's
/// own verbs: a **live action** (cancel, stop, pause, park …) acts on
/// an in-flight run and refuses one already terminal; a
/// **resubmission** (retry, rerun, requeue …) re-queues a finished run
/// and refuses one still in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingMode {
    LiveAction,
    Resubmission,
}

/// The verb-to-mode map of the shipped surface: the re-queue verbs
/// read as [`BindingMode::Resubmission`], everything else an
/// in-flight action.
pub fn binding_mode(verb: &str) -> BindingMode {
    match verb {
        "retry" | "rerun" | "restart" | "requeue" => BindingMode::Resubmission,
        _ => BindingMode::LiveAction,
    }
}

/// A run-affecting command's binding to one run (issue #187):
/// created at intake, revalidated against the latest spans at
/// execution time — both checks stand, never only the enqueue-time one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunBinding {
    pub run: u64,
}

/// Why a run binding could not stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingRefusal {
    /// A run-affecting command named no run. It does not guess.
    MissingRun,
    /// The named run is unknown to the item's spans (no span ever
    /// carried it) — nothing to act on.
    UnknownRun { run: u64 },
    /// A live action against a run that has already reached a
    /// terminal state (any readable finish of any spelling).
    TerminalRun { run: u64 },
    /// A resubmission against a run that has no finish yet (still in
    /// flight, or never seen).
    RunInFlight { run: u64 },
}

impl BindingRefusal {
    /// The JSON API error code for this refusal.
    pub fn code(self) -> &'static str {
        match self {
            BindingRefusal::MissingRun => "binding_missing_run",
            BindingRefusal::UnknownRun { .. } => "run_unknown",
            BindingRefusal::TerminalRun { .. } => "run_terminal",
            BindingRefusal::RunInFlight { .. } => "run_in_flight",
        }
    }
}

impl fmt::Display for BindingRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BindingRefusal::MissingRun => {
                f.write_str("the run-affecting command names no run to bind to")
            }
            BindingRefusal::UnknownRun { run } => {
                write!(f, "run {run} is not a run of this work item")
            }
            BindingRefusal::TerminalRun { run } => {
                write!(f, "run {run} has already reached a terminal state")
            }
            BindingRefusal::RunInFlight { run } => {
                write!(
                    f,
                    "run {run} has not finished — there is nothing to resubmit"
                )
            }
        }
    }
}

impl std::error::Error for BindingRefusal {}

/// One run's status out of the item's spans — the same fold the stage
/// view reads ([`run_statuses`]); a run no span carries reads as
/// `None`.
pub fn run_status_of(spans: &[Span], run: u64) -> Option<RunStatus> {
    // A run is known once any span carries it (a `run_finished` or
    // any span with the run number).
    if !spans.iter().any(|span| span.run == Some(run)) {
        return None;
    }
    run_statuses(spans).get(&run).copied()
}

/// Bind a run-affecting command to the run it names (issue #187,
/// handoff step 6): the enqueue-time check. A live action refuses a
/// run already terminal; a resubmission refuses a run still in
/// flight. The check repeats at execution time
/// ([`revalidate`]) — the enqueue-time check never stands alone.
pub fn bind(
    spans: &[Span],
    run: Option<u64>,
    mode: BindingMode,
) -> Result<RunBinding, BindingRefusal> {
    let run = run.ok_or(BindingRefusal::MissingRun)?;
    let status = run_status_of(spans, run);
    // A run no span carries is refused outright for a live action —
    // nothing to act on; a resubmission reads the same absence as "no
    // finish yet" ([`BindingRefusal::RunInFlight`], the check below).
    if status.is_none() && mode == BindingMode::LiveAction {
        return Err(BindingRefusal::UnknownRun { run });
    }
    check_state(status, run, mode)?;
    Ok(RunBinding { run })
}

fn check_state(
    status: Option<RunStatus>,
    run: u64,
    mode: BindingMode,
) -> Result<(), BindingRefusal> {
    match (status, mode) {
        (None, BindingMode::LiveAction) => Err(BindingRefusal::UnknownRun { run }),
        (None, BindingMode::Resubmission)
        | (Some(RunStatus::InFlight), BindingMode::Resubmission) => {
            Err(BindingRefusal::RunInFlight { run })
        }
        (Some(RunStatus::InFlight), BindingMode::LiveAction) => Ok(()),
        (Some(_), BindingMode::LiveAction) => Err(BindingRefusal::TerminalRun { run }),
        (Some(_), BindingMode::Resubmission) => Ok(()),
    }
}

/// The execution-time revalidation (issue #187, pitfall 5): recompute
/// the bound run's status out of the **latest** spans and enforce the
/// same mode rule the bind made — a live action against a run that
/// has since finished is refused here, a resubmission against a run
/// that is somehow not finished too. The regression (handoff step 6):
/// enqueue a cancel, complete the run, execute the binding — the
/// rejection names the terminal state.
pub fn revalidate(
    spans: &[Span],
    binding: &RunBinding,
    mode: BindingMode,
) -> Result<(), BindingRefusal> {
    check_state(run_status_of(spans, binding.run), binding.run, mode)
}

// --------------------------------------------------------------- questions

/// A bot-initiated question holding one pending answer (issue #187).
/// The hold is live until answered or expired — the expiry is not
/// optional: a past-expiry hold releases itself and the run resumes
/// in the recorded fallback state, never deadlocking (pitfall 4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingQuestion {
    /// The question's id (the log entry id that asked it).
    pub question_id: String,
    /// What the question asks.
    pub prompt: String,
    /// When the question was asked, RFC 3339 UTC.
    pub asked_ts: String,
    /// The absolute expiry, unix seconds. A question raised at or
    /// past its expiry is born expired.
    pub expires_at: f64,
    /// The run the question holds, if it holds one.
    pub run: Option<u64>,
    /// The fallback the run resumes with when the question expires
    /// unanswered.
    pub fallback: String,
}

/// What one expiry pass did: the holds released and the runs that
/// resumed with their recorded fallbacks — the caller records the
/// trail.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuestionReview {
    pub released: Vec<String>,
    pub resumed: Vec<(Option<u64>, String)>,
}

/// Release every expired question's hold (issue #187, pitfall 4): a
/// question whose expiry has passed leaves the held-answer table, the
/// review reports it, and the run resumes with the question's
/// fallback. Unexpired questions stay held. Idempotent: a released
/// question is gone from the table, so re-running the pass releases
/// nothing new.
pub fn review_questions(questions: &mut Vec<PendingQuestion>, now: f64) -> QuestionReview {
    let mut review = QuestionReview::default();
    let mut kept = Vec::with_capacity(questions.len());
    for question in questions.drain(..) {
        if question.expires_at <= now {
            review.released.push(question.question_id.clone());
            review.resumed.push((question.run, question.fallback));
        } else {
            kept.push(question);
        }
    }
    *questions = kept;
    review
}

// -------------------------------------------------------------------- reply

/// The final-reply dedup (issue #187, pitfall 6), through
/// [`crate::action_class::dedupe_final_reply`]: a closing reply that
/// repeats the run's last tool call's output verbatim is suppressed —
/// the thread records **one** final reply, not two. `None` means
/// suppressed (the tool call's line already carries the words); the
/// `Some` text is the reply to record, trimmed. An empty closing is
/// not a reply and suppresses nothing.
pub fn final_reply_once(last_tool_output: Option<&str>, closing: &str) -> Option<String> {
    dedupe_final_reply(last_tool_output, closing)
}

// ------------------------------------------------------------- observations

/// The observation reply ([`LifecycleClass::Observe`] requests
/// execute at once): one deterministic summary of the work item's
/// folded state and its runs' readable statuses. No clock, no I/O —
/// the same spans fold the same words.
pub fn observe_reply(spans: &[Span]) -> String {
    let view = crate::state::fold(spans);
    let state = view
        .state
        .map(|state| state.event_name().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let runs = if view.runs.is_empty() {
        "no runs".to_string()
    } else {
        let statuses = run_statuses(spans);
        view.runs
            .iter()
            .map(|run| {
                let word = match statuses.get(run) {
                    Some(status) => status_word(*status),
                    None => "in_flight",
                };
                format!("run {run}: {word}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let pr = view.pr.map_or_else(String::new, |pr| format!(", pr {pr}"));
    format!("observation: state {state}, {runs}{pr}")
}

/// The readable word a [`RunStatus`] carries in the observation.
fn status_word(status: RunStatus) -> &'static str {
    match status {
        RunStatus::InFlight => "in_flight",
        RunStatus::Success => "success",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Split => "split",
        RunStatus::NoChangeNeeded => "no_change_needed",
        RunStatus::Checkpoint => "checkpoint",
        RunStatus::Failed => "failed",
    }
}

// -------------------------------------------------------------------- spans

/// The trace span kind a task-chat entry folds into the work item's
/// timeline (issue #187): the conversation rides the item's trace
/// beside the run spans.
pub const CHAT_MESSAGE_KIND: &str = "chat_message";

/// The timeline-span attribute the entry's kind rides under
/// (`message`, `request`, `confirmation`, `answer`, `system`,
/// `executed`).
pub const ATTR_MESSAGE_KIND: &str = "message_kind";

/// The timeline-span attribute the request id rides under.
pub const ATTR_REQUEST_ID: &str = "request_id";

/// The timeline-span attribute the lifecycle class rides under.
pub const ATTR_CLASS: &str = "class";

/// The timeline-span attribute the bound run rides under (a bound run
/// rides attrs, never the span's `run` field — the conversation is no
/// pipeline run and never touches the run bookkeeping).
pub const ATTR_BOUND_RUN: &str = "bound_run";

/// The cap on a timeline-recorded message body (conversational, not
/// archival — the chat log holds the full text).
pub const TIMELINE_BODY_MAX_CHARS: usize = 2_000;

/// The timeline-recorded body: trimmed, and cut (with the truncation
/// note) past [`TIMELINE_BODY_MAX_CHARS`] — the same clip shape the
/// session spans carry.
pub fn timeline_body(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() > TIMELINE_BODY_MAX_CHARS {
        let mut cut: String = text.chars().take(TIMELINE_BODY_MAX_CHARS).collect();
        cut.push_str("\n...(truncated)");
        cut
    } else {
        text.to_string()
    }
}

/// One timeline span for a task-chat entry (issue #187): the span id
/// derives from the entry's id, so a re-recorded (deduped) entry
/// folds once, and `attrs.session_kind = "chat"` holds the fold's
/// write barrier — the conversation never moves the work item it
/// talks about (the state fold skips every chat span
/// wholesale). `message_kind` is the entry's kind word; `body` is the
/// (optional) text the timeline records, clipped to
/// [`TIMELINE_BODY_MAX_CHARS`]; `attrs` carries the extras
/// (`request_id`, `class`, `bound_run` …).
#[allow(clippy::too_many_arguments)]
pub fn message_span(
    factory: &str,
    item: &crate::span::ItemRef,
    entry_id: &str,
    ts: &str,
    author: &str,
    identity: Option<&str>,
    message_kind: &str,
    body: Option<&str>,
    attrs: serde_json::Map<String, Value>,
) -> Span {
    let mut attrs = attrs;
    attrs.insert("session_kind".into(), json!("chat"));
    attrs.insert(ATTR_MESSAGE_KIND.into(), json!(message_kind));
    attrs.insert("author".into(), json!(author));
    if let Some(identity) = identity {
        attrs.insert("identity".into(), json!(identity));
    }
    if let Some(body) = body {
        attrs.insert("text".into(), json!(timeline_body(body)));
    }
    Span::new(
        span_id("task-chat", entry_id),
        ts.to_string(),
        Some(item.clone()),
        None, // the bound run rides attrs; the span is no run record
        Stage::Run,
        CHAT_MESSAGE_KIND,
        SOURCE,
        factory,
        attrs,
    )
}

/// The durable log entry id of a plain thread message: stable per
/// (item, author, kind, body, ts, nonce) — the nonce (a counter or
/// tick, the edge's choice) keeps two genuinely identical messages
/// distinct while a *re-send* of the same call still lands on the
/// same id.
pub fn message_entry_id(
    item: &str,
    author: &str,
    message_kind: &str,
    body: &str,
    ts: &str,
    nonce: &str,
) -> String {
    span_id(
        "task-chat-entry",
        &format!("{item}\u{1f}{author}\u{1f}{message_kind}\u{1f}{body}\u{1f}{ts}\u{1f}{nonce}"),
    )
}

/// The durable log entry id of a request-ledger transition: stable
/// per (request id, transition) — a replayed intake, confirmation or
/// execution folds the same timeline span once.
pub fn request_entry_id(request_id: &str, transition: &str) -> String {
    span_id("task-chat-req", &format!("{request_id}\u{1f}{transition}"))
}
