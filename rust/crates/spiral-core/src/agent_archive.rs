//! spiral_core::agent_archive — the agent run's guarded archival path
//! (issue #2115). A run may put a work item it created away: the same
//! `archived` span the operator's board appends (issue #189), produced
//! by a run instead, and subject to the guards this module holds in one
//! pure [`plan`]:
//!
//!   - the capability ladder first: the factory `[modes]`
//!     `agent_archive` key is off (refuse: 403), shadow (evaluate
//!     every guard, record the decision in the response, append
//!     nothing) or on (evaluate the guards and archive);
//!   - the body gate: a literal `confirm: true` and the caller's run
//!     (the item's own provenance answers "creator", never trust the
//!     body alone);
//!   - the result restriction: the only terminal result an archival
//!     request may name is `archived` — anything else is a bad
//!     request, never a silent substitution;
//!   - the ownership guard: only the run that created the task may
//!     archive it (provenance's `created_by_run`, issue #113); a
//!     different caller is forbidden, an unknown creator forbidden;
//!   - the idle-work guards, evaluated inside the row lock the server
//!     holds: an active run (the newest run has no terminal record),
//!     an open pull request (a `pr_opened` no merge moved past) or an
//!     in-flight stage (`queued`/`planning`/`building`/`verifying`)
//!     block the archival with a conflict;
//!   - the already-archived item is a conflict, the operator board's
//!     own wording.
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2);
//! the time rides in as a parameter. The server (`spiral_cli::serve`)
//! owns the row lock, the double-submit window and the store writes.

use crate::archive::CONFIRM_ATTR;
use crate::factory::Mode;
use crate::span::{ItemRef, Span};
use crate::stage_history::{latest_run_status, RunStatus};
use crate::state::{fold, ItemState};

/// The `attrs` key carrying the requesting run (`caller_run`, the
/// stage-move spelling the audit trail already speaks).
pub const CALLER_RUN_ATTR: &str = "caller_run";
/// The `attrs` key naming the requested terminal result. The archival
/// accepts only `archived`.
pub const RESULT_ATTR: &str = "result";
/// The `attrs` key provenance rides: the run that created the task
/// (issue #113, the span field spelling).
pub const CALLER_RUN_PROVENANCE_ATTR: &str = "created_by_run";
/// The `attrs` key marking the archival as the agent-run path's own,
/// so the audit trail tells the run's archival from the operator's.
pub const AGENT_ARCHIVE_ATTR: &str = "agent_archive";
/// The literal the attribute carries.
pub const AGENT_ARCHIVE_VALUE: &str = "run";
/// The only result the archival accepts.
pub const RESULT_ARCHIVED: &str = "archived";
/// The `attrs` key carrying the requester's words (an archived item's
/// timeline reads them back).
pub const REASON_ATTR: &str = "reason";

/// Why an agent archival was refused (issue #2115). The codes are the
/// API's `reason` spellings; [`Refusal::http`] names the error class
/// the response carries (400 / 403 / 409).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The literal `confirm: true` did not ride the body.
    Unconfirmed,
    /// The caller named no run (or not a number).
    MissingCaller,
    /// The requested result is not `archived`.
    BadResult { requested: String },
    /// The `agent_archive` capability mode is off.
    ModeOff,
    /// The caller is not the run that created the task.
    Ownership { creator: Option<u64> },
    /// There is work in flight this archival must not yank under.
    Idle { reason: IdleReason },
    /// The operator board already archived the item un-restored.
    AlreadyArchived,
}

/// The idle-work guard that refused, each its own `reason` spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleReason {
    /// The newest run is still in flight.
    ActiveRun,
    /// A pull request is open (never moved past the merge).
    OpenPr,
    /// The item sits in an in-flight stage (queued, planning,
    /// building or verifying).
    InFlightStage,
}

impl IdleReason {
    pub fn code(self) -> &'static str {
        match self {
            IdleReason::ActiveRun => "active_run",
            IdleReason::OpenPr => "open_pr",
            IdleReason::InFlightStage => "in_flight_stage",
        }
    }

    pub fn message(self) -> String {
        match self {
            IdleReason::ActiveRun => {
                "the work item has an active run — only idle work may be archived".to_string()
            }
            IdleReason::OpenPr => {
                "the work item has an open pull request — only idle work may be archived"
                    .to_string()
            }
            IdleReason::InFlightStage => {
                "the work item is in an in-flight stage — only idle work may be archived"
                    .to_string()
            }
        }
    }
}

impl Refusal {
    /// The snake_case spelling the API response carries as `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Unconfirmed => "unconfirmed",
            Refusal::MissingCaller => "missing_caller",
            Refusal::BadResult { .. } => "bad_result",
            Refusal::ModeOff => "capability_off",
            Refusal::Ownership { .. } => "ownership",
            Refusal::Idle { reason } => reason.code(),
            Refusal::AlreadyArchived => "already_archived",
        }
    }

    /// The HTTP status the server answers with. The classes the issue
    /// names: a wrong request is 400, a refusal of the caller is 403,
    /// a refusal from the item's own state is 409.
    pub fn http(&self) -> u16 {
        match self {
            Refusal::Unconfirmed | Refusal::MissingCaller | Refusal::BadResult { .. } => 400,
            Refusal::ModeOff | Refusal::Ownership { .. } => 403,
            Refusal::Idle { .. } | Refusal::AlreadyArchived => 409,
        }
    }

    /// The human sentence the API response carries as `message`.
    pub fn message(&self) -> String {
        match self {
            Refusal::Unconfirmed => {
                "the archival request must carry a literal confirmation — \"confirm\": true"
                    .to_string()
            }
            Refusal::MissingCaller => {
                "the archival request must name the requesting run — \"run\": <number>".to_string()
            }
            Refusal::BadResult { requested } => format!(
                "the archival result may only be \"{RESULT_ARCHIVED}\", not \"{requested}\""
            ),
            Refusal::ModeOff => "the agent_archive capability is off — the factory does not allow \
                 agent runs to archive work items"
                .to_string(),
            Refusal::Ownership { creator } => match creator {
                Some(run) => format!(
                    "the work item was created by run {run} — only the creating run may archive it"
                ),
                None => "the work item has no recorded creator — only an item a run created \
                      may be archived by a run"
                    .to_string(),
            },
            Refusal::Idle { reason } => reason.message(),
            Refusal::AlreadyArchived => {
                "the work item is already archived — restore it first to change it".to_string()
            }
        }
    }
}

/// The plan's answer, the response's own words: the resulting state and
/// whether the decision was taken in shadow (evaluated, not taken).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// The state the fold answers after the archival span — always
    /// `archived` (the result restriction is the plan's own).
    pub state: ItemState,
    /// True when the capability is shadow: the guards were evaluated
    /// and the decision reached, the trace was appended to by nobody
    /// (the server appends nothing on a shadow decision).
    pub shadow: bool,
}

/// A pull request counts open when one was opened and nothing moved
/// the item past the merge — `merged`, `released`, `live` or their
/// terminal descendants.
fn open_pr(state: Option<ItemState>, pr: Option<u64>) -> bool {
    let merged_past = state.is_some_and(|state| {
        matches!(
            state,
            ItemState::Merged | ItemState::Released | ItemState::Live | ItemState::Closed
        )
    });
    pr.is_some() && !merged_past
}

/// Is `state` one of the fold's in-flight stages — the states a queue
/// row or a run occupies before anything terminal?
fn in_flight_stage(state: Option<ItemState>) -> bool {
    state.is_some_and(|state| {
        matches!(
            state,
            ItemState::Queued | ItemState::Planning | ItemState::Building | ItemState::Verifying
        )
    })
}

/// The pure guarded check (issue #2115): the item's spans, the caller's
/// run and the body's words say whether the archival may be appended
/// right now. Every guard names its own refusal; the plan answers the
/// state the fold will hold (`archived`) and whether the decision was
/// taken in shadow (the trace stays untouched either way — appending
/// is the server's job, under the row lock).
pub fn plan(
    spans: &[Span],
    caller_run: Option<u64>,
    requested_result: Option<&str>,
    confirm: bool,
    mode: Mode,
) -> Result<Decision, Refusal> {
    // The capability ladder first, exactly like every other mode gate:
    // nothing else is evaluated when the factory does not allow the
    // capability at all.
    match mode {
        Mode::Off => return Err(Refusal::ModeOff),
        Mode::Shadow => {
            // Shadow evaluates every guard (the on path, below) and
            // answers the decision without the caller mutating
            // anything. A shadow refusal is still a refusal.
            let decision = evaluate(spans, caller_run, requested_result, confirm)?;
            return Ok(Decision {
                state: decision,
                shadow: true,
            });
        }
        Mode::On => {}
    }
    let state = evaluate(spans, caller_run, requested_result, confirm)?;
    Ok(Decision {
        state,
        shadow: false,
    })
}

/// The guards, shared by on and shadow: order is body shape → result
/// restriction → the item's own state (archived, idle, ownership).
fn evaluate(
    spans: &[Span],
    caller_run: Option<u64>,
    requested_result: Option<&str>,
    confirm: bool,
) -> Result<ItemState, Refusal> {
    if !confirm {
        return Err(Refusal::Unconfirmed);
    }
    let Some(run) = caller_run else {
        return Err(Refusal::MissingCaller);
    };
    if let Some(requested) = requested_result {
        if requested != RESULT_ARCHIVED {
            return Err(Refusal::BadResult {
                requested: requested.into(),
            });
        }
    }
    let view = fold(spans);
    if view.archived {
        return Err(Refusal::AlreadyArchived);
    }
    // The ownership guard: the run that created the task is the only
    // run that may archive it. The provenance stamp (issue #113)
    // answers; an item no run created has no agent-run archival.
    if view.created_by_run != Some(run) {
        return Err(Refusal::Ownership {
            creator: view.created_by_run,
        });
    }
    // The idle-work guards, in escalation order: the active run, then
    // the open pull request, then the item's stage itself.
    if let Some((_, status)) = latest_run_status(spans) {
        if matches!(status, RunStatus::InFlight) {
            return Err(Refusal::Idle {
                reason: IdleReason::ActiveRun,
            });
        }
    }
    if open_pr(view.state, view.pr) {
        return Err(Refusal::Idle {
            reason: IdleReason::OpenPr,
        });
    }
    if in_flight_stage(view.state) {
        return Err(Refusal::Idle {
            reason: IdleReason::InFlightStage,
        });
    }
    Ok(ItemState::Archived)
}

/// The archival span (issue #2115): the operator board's `archived`
/// span (issue #189) produced by a run — `spiral`-sourced, run stage,
/// the run's identity and the literal confirmation riding the attrs,
/// so every surface treats the record exactly as it treats the
/// operator's own. The factory version is the caller's (the server
/// stamps the loaded definition's; `unknown` when none is loaded).
#[must_use]
pub fn agent_archive_span(item: &ItemRef, ts: f64, caller_run: u64, reason: Option<&str>) -> Span {
    agent_archive_span_for(item, ts, caller_run, reason, "unknown")
}

/// The archival span with an explicit factory version — the server's
/// own spelling: the loaded definition's version stamp rides the
/// record, so the audit trail names the definition the guards ran
/// under.
#[must_use]
pub fn agent_archive_span_for(
    item: &ItemRef,
    ts: f64,
    caller_run: u64,
    reason: Option<&str>,
    factory: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert(CONFIRM_ATTR.into(), serde_json::Value::Bool(true));
    attrs.insert(
        AGENT_ARCHIVE_ATTR.into(),
        serde_json::Value::String(AGENT_ARCHIVE_VALUE.into()),
    );
    attrs.insert(
        CALLER_RUN_ATTR.into(),
        serde_json::Value::Number(caller_run.into()),
    );
    if let Some(reason) = reason.map(str::trim).filter(|name| !name.is_empty()) {
        attrs.insert(
            REASON_ATTR.into(),
            serde_json::json!(reason.chars().take(200).collect::<String>()),
        );
    }
    Span::new(
        crate::span::span_id("spiral", &format!("agent-archive:{item}:{ts}")),
        crate::lifecycle::iso(Some(ts)).unwrap_or_else(|| format!("{ts}")),
        Some(item.clone()),
        None,
        crate::span::Stage::Run,
        crate::archive::ARCHIVE_KIND,
        "spiral",
        factory.to_string(),
        attrs,
    )
}
