//! spiral_core::retry - the operator retry of a failed run (issue #115,
//! ADR-0001 D2). A run that reaches the failed state had no user-facing
//! way back into the loop; the retry is the mutation that re-queues it:
//!
//!   - [`plan`], the pure check: the item's spans say whether a retry may
//!     start, and why not when it may not - a run still in flight
//!     (collision), an item neither failed nor parked for a CLI update, or a run
//!     whose root `run_started` span is gone (the restart signal would
//!     fail silently);
//!   - [`RetryStatus`], the button state: whether a retry is allowed
//!     right now, and, after one was submitted, whether the new attempt
//!     has linked yet (a `run_started` span after the retry span) - the
//!     linkage probe that keeps the button honest;
//!   - [`RETRY_KIND`], the span kind the server appends on a successful
//!     retry - a new span linked to the same work item, never a rewrite
//!     of the failed run's history (the store is append-only).
//!
//! Since issue #174 the retry also carries steering: the span's attrs
//! may name [`FOLLOW_UP_ATTR`] - the operator's follow-up message - and
//! the serving half reads it back into the next attempt's prompt:
//!
//!   - [`pickup`], whether a retry span is still un-served (no later
//!     `run_started` or `queued` names it served) - the cross-process
//!     queue ticket, the same shape `force_start::pickup` gives;
//!   - [`job`], the queue entry an un-served pickup becomes - the same
//!     work item, normal priority, the follow-up riding its payload;
//!   - [`queued_span`], the enqueue's own serve marker, carrying the
//!     retry's facts (`of_run`, note, follow-up) onto the trace.
//!
//! The fold (`state::fold`) reads the appended span: a `retry_initiated`
//! after a failed run re-queues the item, so a later attempt (the
//! daemon's or the loop's) drives it again, and every span of the
//! original failure stays readable in place.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The clock-shaped double-submit guard is the server's
//! edge concern (`spiral-cli::serve` owns it); the core only sees the
//! spans.

use crate::intake::IntakeJob;
use crate::lifecycle;
use crate::scorecard::{classify_outcome, Outcome};
use crate::span::{span_id, ItemRef, Span, Stage};
use crate::stage_history::{run_statuses, RunStatus};
use crate::state::{fold, ItemState};
use serde::Serialize;
use serde_json::Value;

/// The span kind the server appends on a successful retry (issue #115).
/// The kind is open (ADR-0001 D4); the state fold maps it: a failed
/// item re-queues, any other state stays as it is.
pub const RETRY_KIND: &str = "retry_initiated";

/// The `attrs` key carrying the failed run the retry restarts.
pub const OF_RUN_ATTR: &str = "of_run";

/// The `attrs` key carrying the operator's follow-up steering (issue
/// #174): the message a rerun carries so the next attempt receives it
/// beside the original work item, never instead of it. The retry span
/// carries it from the API body, the serve marker and the run's own
/// `run_started` span inherit it, and the prompt renders it as its own
/// block.
pub const FOLLOW_UP_ATTR: &str = "follow_up";

/// The scorecard outcome one run status reads as (issue #217): the
/// same class vocabulary spelled at the run-status layer, so the retry
/// decision consults `classify_outcome` - the single source of truth -
/// instead of string-comparing a bare `failed`. The mapping is exact
/// per status.
fn outcome_of(status: RunStatus) -> Outcome {
    match status {
        RunStatus::InFlight => Outcome::InFlight,
        RunStatus::Success => Outcome::Answered,
        RunStatus::Interrupted => Outcome::Interrupted,
        RunStatus::Split => Outcome::Split,
        RunStatus::NoChangeNeeded => Outcome::NoChangeNeeded,
        RunStatus::Checkpoint => Outcome::Checkpoint,
        RunStatus::Failed => Outcome::Failed,
    }
}

/// The scorecard outcome one run status reads as (issue #217): the
/// Whether a run status is a real failure - the retry path's
/// production call site of the classifier (issue #217): a failed run
/// may restart, a non-failure stop (interrupted, split, no-change
/// needed) may not - "did a run fail?" is the classifier's answer, and
/// the retry decision is exactly a consumer of it.
fn is_failure_status(status: RunStatus) -> bool {
    classify_outcome(outcome_of(status)).is_failure
}

/// Why a retry may not start right now (issue #115's known pitfalls).
/// The codes are the API's `reason` spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The failed run's root span (its `run_started`) is missing, or the
    /// item's trace is empty - the source event is no longer available,
    /// and emitting the restart signal would fail silently.
    RootMissing { reason: String },
    /// The work item already has a run in flight - a retry would collide
    /// with the live attempt (the queued state is the same check: the
    /// fold never shows `queued` while a run is unfinished).
    AttemptInFlight { run: u64 },
    /// The item is not in the failed state - retries restart failed
    /// runs, nothing else.
    NotFailed { state: Option<String> },
}

impl Rejection {
    /// The snake_case spelling the API response carries as `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Rejection::RootMissing { .. } => "root_event_missing",
            Rejection::AttemptInFlight { .. } => "attempt_in_flight",
            Rejection::NotFailed { .. } => "not_failed",
        }
    }

    /// The operator-facing one-liner the API response carries as
    /// `message`; every word explains, never blames.
    pub fn message(&self) -> String {
        match self {
            Rejection::RootMissing { reason } => {
                format!("the failed run's source event is not available: {reason}")
            }
            Rejection::AttemptInFlight { run } => {
                format!("run {run} is still in flight - a retry would collide with it")
            }
            Rejection::NotFailed { state: None } => {
                "the work item has no lifecycle state yet - there is no failed \
                 run to restart"
                    .to_string()
            }
            Rejection::NotFailed { state: Some(state) } => format!(
                "the work item is in the {state} state - retries restart \
                 failed runs only"
            ),
        }
    }
}

/// What a permitted retry would restart: the failed run's number and its
/// finish timestamp (echoed into the retry span's attrs for the trail).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPlan {
    /// The failed run the retry restarts.
    pub of_run: u64,
    /// The failed run's `run_finished` `ts`, when the spans carry one.
    pub failed_ts: Option<String>,
}

/// The pure retry check (issue #115): may this work item's failed run be
/// restarted, given exactly the spans the store holds?
///
/// The `spans` slice is one item's trace in store order (`ts`, then
/// `id`). The checks, in the issue's guard order:
///
///   1. an empty trace means the root event is gone ([`Rejection::RootMissing`]);
///   2. any run without a finish yet is a live attempt - a retry would
///      collide ([`Rejection::AttemptInFlight`]), and is why the fold's
///      `queued` read of the state is not enough on its own;
///   3. the item's state must be `failed` (from [`fold`]) - the last
///      failed run's number is what the retry restarts
///      ([`Rejection::NotFailed`] otherwise);
///   4. that failed run must still carry its own root `run_started`
///      span, or the restart would issue into nothing
///      ([`Rejection::RootMissing`]).
pub fn plan(spans: &[Span]) -> Result<RetryPlan, Rejection> {
    if spans.is_empty() {
        return Err(Rejection::RootMissing {
            reason: "the work item's trace is empty - no stored root event".to_string(),
        });
    }
    // A park for an agent CLI update (issue #5060) is retried too. Its
    // run is over, though its finish is fleet-level and not in this trace,
    // and no run has started since or there would be no card.
    if fold(spans).state == Some(ItemState::Parked) && crate::cli_version::card(spans).is_some() {
        let park = spans
            .iter()
            .rev()
            .find(|span| span.kind == crate::cli_version::UPDATE_KIND);
        if let Some((Some(of_run), ts)) = park.map(|span| (span.run, span.ts.clone())) {
            return Ok(RetryPlan {
                of_run,
                failed_ts: Some(ts),
            });
        }
    }
    // Every run number the spans carry, with each run's status.
    let statuses = run_statuses(spans);
    // Pitfall: a retry colliding with an in-flight attempt. Any run the
    // spans opened and never finished blocks the retry; the newest one
    // names the collision.
    if let Some((&run, _)) = statuses
        .iter()
        .rev()
        .find(|(_, status)| **status == RunStatus::InFlight)
    {
        return Err(Rejection::AttemptInFlight { run });
    }
    // The item must be failed; the retry restarts the failed run.
    let view = fold(spans);
    // A blocked item with no timed wait retries like a failed one (issue
    // #5188); a waiting one resumes by itself.
    let refused = view.state == Some(ItemState::Blocked) && view.quota_pause.is_none();
    if view.state != Some(ItemState::Failed) && !refused {
        let spelled = view
            .state
            .and_then(|state| serde_json::to_value(state).ok())
            .and_then(|value| value.as_str().map(str::to_string));
        return Err(Rejection::NotFailed { state: spelled });
    }
    // The failed run to restart: the most recent failure in store order
    // (each run's status comes from its latest finish, the same reading
    // `stage_history::run_status` makes). A failed run is a *finished*
    // one - an unfinished latest run was already refused above.
    let statuses = run_statuses(spans);
    let mut last_failed: Option<(u64, Option<String>)> = None;
    for span in spans {
        if span.kind == "run_finished" {
            if let Some(run) = span.run {
                // The classifier (issue #217): the candidate must be a
                // real failure - the non-failure stops (interrupted,
                // split, no-change-needed) never restart.
                if is_failure_status(statuses.get(&run).copied().unwrap_or(RunStatus::InFlight)) {
                    last_failed = Some((run, Some(span.ts.clone())));
                }
            }
        }
    }
    let Some((of_run, failed_ts)) = last_failed else {
        // State spelled failed with no failed finish on file: the fold's
        // source state is unreadable as a restartable failure.
        return Err(Rejection::RootMissing {
            reason: "no failed run's finish span is on file".to_string(),
        });
    };
    // Pitfall: the root event missing. The failed run's `run_started`
    // span must still exist - a restart issued from a finish line alone
    // would fail silently and the operator would get no feedback.
    let rooted = spans
        .iter()
        .any(|span| span.run == Some(of_run) && span.kind == "run_started");
    if !rooted {
        return Err(Rejection::RootMissing {
            reason: format!(
                "run {of_run}'s run_started span is not in the trace - the \
                 source event of the failed attempt is gone"
            ),
        });
    }
    Ok(RetryPlan { of_run, failed_ts })
}

/// The retry button's state (issue #115), folded out of the same spans
/// the API serves: whether a retry is allowed right now (and if not, the
/// same [`Rejection`] code [`plan`] would reject with), plus the
/// linkage probe - after a retry was submitted, has a later
/// `run_started` span linked the new attempt? The button (and the API's
/// `retry` field) stays disabled until the linked attempt terminates,
/// because the fold re-queues the item on the appended span and the
/// `failed` state only returns when the new attempt itself fails.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RetryStatus {
    /// A retry may start now (`plan` accepts the spans).
    pub allowed: bool,
    /// [`Rejection::code`] spelling when not allowed; `""` when allowed.
    pub reason: String,
    /// A retry span exists and no later run started - the queued attempt
    /// has not been picked up yet.
    pub pending: bool,
    /// The failed run the retry restarts, when one is on file.
    pub of_run: Option<u64>,
    /// The new attempt's run id once linked (a `run_started` span after
    /// the latest retry span).
    pub attempt_run: Option<u64>,
}

/// The pure status read behind the API's `retry` field and the
/// dashboard's button state (issue #115).
pub fn status(spans: &[Span]) -> RetryStatus {
    let rejection = plan(spans).err();
    // Linkage probe: the last retry span, then any later `run_started`.
    let retry_at = spans.iter().rposition(|span| span.kind == RETRY_KIND);
    let (attempt_run, pending) = match retry_at {
        Some(at) => {
            let linked = spans[at + 1..]
                .iter()
                .find(|span| span.kind == "run_started");
            match linked {
                Some(span) => (span.run, false),
                None => (None, true),
            }
        }
        None => (None, false),
    };
    let of_run = plan(spans)
        .ok()
        .map(|plan| plan.of_run)
        .or_else(|| last_failed_run(spans));
    match rejection {
        None => RetryStatus {
            allowed: true,
            reason: String::new(),
            pending: false,
            of_run,
            attempt_run: None,
        },
        Some(rejection) => RetryStatus {
            allowed: false,
            reason: rejection.code().to_string(),
            pending,
            of_run,
            attempt_run,
        },
    }
}

/// The retry still owed to the operator (issue #174): the item's latest
/// `retry_initiated` span while no later span says the queue served it -
/// a `run_started` (the attempt picked it up) or a `queued` (the
/// reconcile's own serve marker, the way the runner's reconcile writes
/// it) both answer. This is the intake-side reconcile's pickup key: the
/// invocation surfaces (the dashboard button, the API) only ever append
/// the span; the runner queue lives in the intake process, so the span
/// is the cross-process queue ticket, and this read is what turns it
/// into one queue entry for the failed attempt's rerun. Idempotent by
/// construction: as soon as any consumer records the pickup, the `Some`
/// goes away.
pub fn pickup(spans: &[Span]) -> Option<&Span> {
    let at = spans.iter().rposition(|span| span.kind == RETRY_KIND)?;
    let rest = &spans[at + 1..];
    let served = rest
        .iter()
        .any(|span| span.kind == "run_started" || span.kind == "queued");
    (!served).then_some(&spans[at])
}

/// The follow-up text one retry span carries (issue #174), trimmed and
/// never empty - the attrs read the API body's `follow_up`.
pub fn follow_up_of(span: &Span) -> Option<String> {
    span.attrs
        .get(FOLLOW_UP_ATTR)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// The queue entry one un-served [`pickup`] becomes (issue #174): the
/// failed run's rerun is a normal queue job - no elevated priority, the
/// same work item (never a new one), no manual flag. The `payload` is
/// the prompt material the serving half built for the rerun (the
/// issue's webhook shape - title, body, state, author, URL - with the
/// follow-up riding its own key), so the next attempt receives the
/// original work item's context alongside the steering text; `None`
/// renders the prompt the way an empty payload always has. The delivery
/// is the retry span's own id - unique per invocation, so the dispatch
/// turn-taking sees one event per request.
#[must_use]
pub fn job(item: &ItemRef, retry_span: &Span, payload: Option<Value>, epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item.clone(),
        event: "retry".into(),
        action: "retry".into(),
        delivery: retry_span.id.clone(),
        queued_epoch: epoch,
        payload,
        owner: None,
        runner: None,
        // The requested model (issue #190): the retry path has no
        // factory context here - the exec edge stamps the dispatch
        // chain's first entry on the queued span.
        model: None,
        force_start: false,
        // A retry re-enters the queue stage-less: the pipeline retry
        // ([`crate::stage_pipeline::retry_step`]) re-opens the failed
        // step's row in place; the queue-level retry is the flat path.
        stage: String::new(),
        step: String::new(),
    }
}

/// The enqueue's own record of the retry serve (issue #174): kind
/// `queued`, on the same work item, carrying the run number the queue
/// assigned and the retry's own facts beside the auto path's queued
/// epoch - `of_run` (the failed run restarted), the note and the
/// follow-up from the retry span. This span is also the pickup's served
/// marker: once the reconcile has written it, the same ticket reads
/// served forever, and an intake restart (queue memory lost) re-serves
/// only a ticket whose job never started.
///
/// The stamp is the one subtlety (the force-start serve marker's rule):
/// trace readers order canonically by `ts`, then `id` - and ids are
/// opaque hashes, so a marker stamped in the same second as its ticket
/// could canonically sort *before* it and read back unserved forever.
/// The stamp therefore always moves at least one whole second past the
/// retry span's own stamp - strictly after, whichever of the reconcile
/// clock and the request clock ran later.
#[must_use]
pub fn queued_span(item: &ItemRef, run: u64, retry_span: &Span, epoch: f64, factory: &str) -> Span {
    let retry_epoch =
        lifecycle::to_epoch_scalar(Some(&serde_json::json!(retry_span.ts))).unwrap_or(0.0);
    let epoch = epoch.max(retry_epoch) + 1.0;
    let mut attrs = serde_json::Map::new();
    attrs.insert("queued_epoch".into(), serde_json::json!(epoch));
    attrs.insert("event".into(), serde_json::json!("retry"));
    attrs.insert("action".into(), serde_json::json!("retry"));
    attrs.insert("run".into(), serde_json::json!(run));
    for key in [OF_RUN_ATTR, "note", FOLLOW_UP_ATTR] {
        if let Some(value) = retry_span.attrs.get(key) {
            attrs.insert(key.into(), value.clone());
        }
    }
    Span::new(
        span_id("spiral", &format!("queued|retry:{}", retry_span.id)),
        lifecycle::iso(Some(epoch)).unwrap_or_else(|| format!("{epoch}")),
        Some(item.clone()),
        None,
        Stage::Intake,
        "queued",
        "spiral",
        factory,
        attrs,
    )
}

/// The most recent failed run in store order (the [`plan`] fallback the
/// status echoes), when one is on file.
fn last_failed_run(spans: &[Span]) -> Option<u64> {
    let statuses = run_statuses(spans);
    let mut last: Option<u64> = None;
    for span in spans {
        if let Some(run) = span.run {
            // The classifier (issue #217): same call site shape as
            // `plan` - only a real failure is the retry's target run.
            if is_failure_status(statuses.get(&run).copied().unwrap_or(RunStatus::InFlight)) {
                last = Some(run);
            }
        }
    }
    last
}
