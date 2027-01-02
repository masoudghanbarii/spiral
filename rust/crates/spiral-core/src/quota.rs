//! spiral_core::quota - the quota-aware step retry with checkpoint and
//! requeue (issue #158). A run whose model fallback chain walked its
//! end with nothing started may have failed on a transient provider
//! quota refusal: the attempt's own words carry the class (the
//! error taxonomy's quota markers) and the provider's reset window.
//! Instead of failing the item - and discarding the work its
//! worktree already holds - the runner checkpoints the run:
//!
//!   - a [`RetryCheckpoint`] record opens under the store home (the
//!     durable half, the mirror of a checkpoint record) with the
//!     capture the issue names - the attempt number the budget
//!     reads, the completed steps the walk tried and the worktree
//!     the partial work lives in;
//!   - one `quota_wait` span lands on the trail (the fold's one-gate
//!     move, `Building` → `AwaitingInput`, beside the pause's own
//!     `run_finished` - the public status is the checkpoint pause,
//!     so every #160 surface reads it without change);
//!   - the run's slot releases (the queue simply runs the next job)
//!     and the serve loop parks the job until the retry-at instant,
//!     requeueing it then with a `{"quota_resume": {"token": …}}`
//!     payload;
//!   - the retried run reuses the record's worktree and resumes the
//!     prompt - the committed work still in the tree, nothing
//!     restarting from scratch.
//!
//! The pause honours a hard, configurable maximum (the factory's
//! `[budgets] retries_per_item`, carried on the runner config) and
//! validates its own metadata before
//! acting: the retry-at must sit inside a sane horizon and the
//! record must still be open at the retry's dispatch - a cancelled
//! or expired wait never dispatches. Every refusal - budget,
//! horizon, unknown token, an already-closed wait - is a typed
//! [`Refusal`], never a silent loop.
//!
//! The signal itself: [`QuotaExhausted`] - the provider identifier
//! and the parsed reset hint the attempt's words named (the attempt
//! number the budget reads is decided at the pause itself, where the
//! lineage is known, and lives on the record). Detected with
//! [`crate::error_classification`]'s quota markers over the
//! attempt's bounded output text.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2); the clock's epoch rides the calls that need it.

use crate::error_classification::quota_marker_in;
use crate::quota_hold::HoldResume;
use crate::runner::runner_span;
use crate::span::{span_id, ItemRef, Span};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The retry checkpoint record schema this build reads. A file
/// stamped otherwise is never reinterpreted (the fail-closed
/// precedents: the rotation's SCHEMA, the checkpoint record's).
pub const SCHEMA: u64 = 1;

/// The record's token prefix - the mirror of a checkpoint's `cp-`.
pub const TOKEN_PREFIX: &str = "qr-";

/// The span kinds the quota pause's record speaks (issue #158) -
/// the checkpoint spans' one-kind-four-states shape: the wait (the
/// pause, item `Building` → `AwaitingInput`), the resume
/// (`AwaitingInput` → `Building`) and the cancelled / expired end
/// (`AwaitingInput` → `Failed`).
pub const WAIT_KIND: &str = "quota_wait";
pub const RESUMED_KIND: &str = "quota_resumed";
pub const CANCELLED_KIND: &str = "quota_cancelled";
pub const EXPIRED_KIND: &str = "quota_expired";
/// Another run of the item started while the wait was armed (issue
/// #4686): the resume is invalid, and this span records why.
pub const SUPERSEDED_KIND: &str = "quota_superseded";

/// The window a pause waits, in seconds, when the attempt's output
/// named no reset hint: a quarter-hour of grace, the default
/// backoff the issue names.
pub const DEFAULT_WAIT_SECONDS: u64 = 900;

/// The horizon a retry-at may not pass: a parsed reset hint beyond
/// a day ahead is absurd metadata - the pause is refused and the run
/// fails with the clear error the issue names, never a loop on a
/// bogus window.
pub const MAX_WAIT_SECONDS: u64 = 86_400;

/// The grace the pause's deadline carries beyond its reset (issue
/// #158): a wait the window's end left open gets half an hour more -
/// the sweep's expiry reads past it - so a retry whose dispatch raced
/// the clock never expires under its own requeue.
pub const WAIT_GRACE_SECONDS: u64 = 1_800;

/// The payload key a requeued retry job carries its token on -
/// the machine contract the resume validation reads.
pub const RESUME_KEY: &str = "quota_resume";

/// The payload key that cancels a wait (issue #158, the operator's
/// move: the mirror of a checkpoint's `cancel_checkpoint`).
pub const CANCEL_KEY: &str = "cancel_quota";

/// The quota exhaustion signal a provider's refusal carries
/// (issue #158): the model and provider the attempt ran, the marker
/// that named the class, and the reset hint parsed from the
/// attempt's own words (`None` - the caller's default backoff
/// applies). The retry attempt number the budget reads is decided
/// at the pause itself - where the resume's lineage is known - and
/// rides the record, not the signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaExhausted {
    /// The chain entry the attempt ran (the raw `provider/model`).
    pub model: String,
    /// The provider the entry names - the prefix before its `/`,
    /// the whole entry without one.
    pub provider: String,
    /// The marker that named the class (the taxonomy's word, never
    /// a raw credential-shaped transcript echo).
    pub marker: &'static str,
    /// The reset hint the attempt's words named, in seconds
    /// (`None` - the default backoff applies).
    pub reset_hint_seconds: Option<u64>,
}

impl QuotaExhausted {
    /// The window the pause honours for this signal: the parsed
    /// hint, or the default backoff.
    pub fn wait_seconds(&self) -> u64 {
        self.reset_hint_seconds.unwrap_or(DEFAULT_WAIT_SECONDS)
    }
}

/// The quota signal an attempt's (bounded) output carries, or
/// `None` - the probe the chain-walk's failure branch reads. Pure
/// text: the provider's own words, not the daemon's, decide the
/// class. The provider is read off the entry, the hint off the
/// bounded text.
pub fn probe(text: &str, model: &str) -> Option<QuotaExhausted> {
    let marker = quota_marker_in(text)?;
    Some(QuotaExhausted {
        model: model.to_string(),
        provider: provider_of(model).to_string(),
        marker,
        reset_hint_seconds: parse_reset_hint(text),
    })
}

/// The provider an entry names: the prefix before its `/`, the whole
/// entry without one (`"ollama-cloud/glm"` reads `ollama-cloud`).
pub fn provider_of(model: &str) -> &str {
    model.split('/').next().unwrap_or(model)
}

/// The reset hint an attempt's output names, in seconds, or `None` -
/// a small, bounded scan of the phrasings provider refusals spell:
/// `try again in 45s`, `retry after 2m`, `reset in 5 minutes`,
/// `quota resets in 1h`. Never a full clock grammar: anything the
/// scan cannot prove leaves `None`, the default backoff applies.
pub fn parse_reset_hint(text: &str) -> Option<u64> {
    const LABELS: [&str; 5] = [
        "try again in",
        "retry after",
        "retry in",
        "resets in",
        "reset in",
    ];
    let lowered = text.to_lowercase();
    for label in LABELS {
        for start in lowercase_windows(&lowered, label) {
            if let Some(seconds) = parse_duration_after(&lowered[start + label.len()..]) {
                return Some(seconds);
            }
        }
    }
    None
}

/// The byte windows where `needle` occurs in `haystack` - plain
/// slice compares, never regex machinery.
fn lowercase_windows<'a>(haystack: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let needle = needle.as_bytes();
    let bytes = haystack.as_bytes();
    (0..(bytes.len() + 1).saturating_sub(needle.len()))
        .filter(move |start| &bytes[*start..*start + needle.len()] == needle)
}

/// The duration one label's tail names: a number and a unit after
/// bounded whitespace - `s`, `m`, `h` as bare letters or the words
/// `sec`, `min`, `hour`/`hrs` in the shapes refusals state.
/// `None` when the tail names none.
fn parse_duration_after(tail: &str) -> Option<u64> {
    let bytes = tail.as_bytes();
    let mut index = 0;
    let mut digits_start = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_digit() {
            digits_start = Some(index);
            break;
        }
        if !byte.is_ascii_whitespace() {
            return None;
        }
        index += 1;
    }
    let start = digits_start?;
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    let number: u64 = tail.get(start..end)?.parse().ok()?;
    let mut unit = end;
    if bytes.get(unit) == Some(&b' ') {
        unit += 1;
    }
    let multiplier = if bytes.get(unit) == Some(&b's') {
        1
    } else if bytes.get(unit) == Some(&b'm') {
        60
    } else if bytes.get(unit) == Some(&b'h') {
        3_600
    } else if tail.get(unit..)?.starts_with("sec") {
        1
    } else if tail.get(unit..)?.starts_with("min") {
        60
    } else if tail.get(unit..)?.starts_with("hour") || tail.get(unit..)?.starts_with("hr") {
        3_600
    } else {
        return None;
    };
    number.checked_mul(multiplier)
}

// ------------------------------------------------------------- record

/// The pause's lifecycle, spelled snake_case - `closed` statuses name
/// why the wait ended; only `open` resumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryStatus {
    /// Waiting out the quota window.
    Open,
    /// The window passed and the requeued retry ran.
    Resumed,
    /// The wait was cancelled (the operator's span, not the sweep).
    Cancelled,
    /// The deadline passed with the wait still open.
    Expired,
    /// Another run of the item replaced the paused one (issue #4686).
    Superseded,
}

/// Where the results a resume delivered stand (issue #4686). Present
/// only on a record whose resume was handed held results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Handover {
    /// The resumed run has them and has not finished. Seen by the sweep,
    /// which runs between runs, it means the run was lost.
    InFlight,
    /// The resumed run ended and its results have their outcome.
    Settled,
}

/// The decisions a job was queued with (issue #4686): a resume from the
/// record keeps its owner, fleet, model and stage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobPins {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stage: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub step: String,
}

impl JobPins {
    pub fn of(job: &crate::intake::IntakeJob) -> Self {
        JobPins {
            owner: job.owner.clone(),
            runner: job.runner.clone(),
            model: job.model.clone(),
            stage: job.stage.clone(),
            step: job.step.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == JobPins::default()
    }
}

/// `serde(default)` for [`RetryCheckpoint::reset_known`]: a record
/// written before the field named its reset like any other.
fn known() -> bool {
    true
}

/// One quota pause's durable checkpoint (issue #158) - one JSON
/// document under `<home>/retry/<token>.json` (the checkpoint
/// record's layout: directories `0700`, files `0600` - ADR-0001 D12).
///
/// The record carries what the resume needs the way the issue names
/// it: the attempt number the budget reads, the model/provider/marker
/// the trail renders, the completed steps the walk tried (`tried`),
/// the original job's worktree - the partial work the retry keeps -
/// and the two windows the wait honours: the reset (when the retry
/// dispatches) and the deadline (when the sweep gives up).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetryCheckpoint {
    /// The record's [`SCHEMA`] stamp.
    pub schema: u64,
    /// The checkpoint's token - the key the retry and the cancel
    /// speak.
    pub token: String,
    /// The paused work item, `owner/repo#issue`.
    pub item: String,
    /// The run that paused.
    pub run: u64,
    /// The quota pause's number for this lineage (1-based; the
    /// budget the `[budgets]` maximum reads).
    pub attempt: u64,
    /// The model whose attempt named the quota.
    pub model: String,
    /// The provider the entry names.
    pub provider: String,
    /// The credential the run used (issue #5051), `None` for the host's
    /// own sign-in. With the provider it names the account whose window
    /// this is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The marker that named the class.
    pub marker: String,
    /// The chain's completed steps, the walk's `tried` - display
    /// name and exit code, the context the resume carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<String>,
    /// The worktree the run worked in - the retry reuses it, the
    /// committed work still there (absent when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The paused job's queued payload (issue #158): the snapshot the
    /// sweep's durable requeue reads after a restart - the issue
    /// material the prompt renders rides it exactly as it did the
    /// first time. `None` when the pause holds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    /// The wait's window in seconds (the record's mirror of the
    /// parsed hint or the default).
    pub wait_seconds: u64,
    /// The retry-at's human spelling (RFC3339).
    pub reset_at: String,
    /// The retry-at's epoch - the dispatch's pure compare.
    pub reset_at_epoch: f64,
    /// The deadline's human spelling - the wait past the deadline
    /// expires (the sweep, or a too-late retry).
    pub deadline: String,
    /// The deadline's epoch the pure compare reads.
    pub deadline_epoch: f64,
    /// The wait's lifecycle.
    pub status: RetryStatus,
    /// The pause's opening stamp (RFC3339).
    pub created_at: String,
    /// The wait's closing stamp: the resume, the cancel or the
    /// expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// Whether the provider named the reset (issue #4686). `false` is a
    /// pause on a limit with no known end: `reset_at` is then only the
    /// next probe.
    #[serde(default = "known", skip_serializing_if = "Clone::clone")]
    pub reset_known: bool,
    /// The wait this run was itself resumed from (issue #4686): results
    /// delivered to a run that paused again belong to this wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<String>,
    /// `[holds] resume` as read when the pause armed (issue #4686).
    #[serde(default, skip_serializing_if = "HoldResume::is_auto")]
    pub hold_resume: HoldResume,
    /// The window passed and the held results wait for an operator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_confirmation: bool,
    /// When an operator confirmed the delivery (`spiral holds confirm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<String>,
    /// When an operator asked for the wait's end (`spiral holds cancel`).
    /// The runner ends it, so the comment and the release happen once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_requested_at: Option<String>,
    /// What the paused job was queued with, for a resume the record alone
    /// requeues.
    #[serde(default, skip_serializing_if = "JobPins::is_empty")]
    pub job: JobPins,
    /// Where the results this wait's resume delivered stand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<Handover>,
}

impl RetryCheckpoint {
    /// A fresh open record - the pause just recorded. The windows
    /// ride as the caller-stamped pairs - the RFC3339 spelling and
    /// its epoch - the way the checkpoint record takes its deadline:
    /// the RFC3339 arithmetic lives by the I/O layers' clock helpers,
    /// the pure core only carries and compares epochs.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        item: &ItemRef,
        run: u64,
        token: String,
        attempt: u64,
        signal: &QuotaExhausted,
        tried: &[String],
        worktree: Option<String>,
        payload: Option<Value>,
        wait_seconds: u64,
        reset_at: (String, f64),
        deadline: (String, f64),
        now: &str,
    ) -> Self {
        RetryCheckpoint {
            schema: SCHEMA,
            token,
            item: item.to_string(),
            run,
            attempt,
            model: signal.model.clone(),
            provider: signal.provider.clone(),
            account: None,
            marker: signal.marker.to_string(),
            tried: tried.to_vec(),
            worktree,
            payload,
            wait_seconds,
            reset_at: reset_at.0,
            reset_at_epoch: reset_at.1,
            deadline: deadline.0,
            deadline_epoch: deadline.1,
            status: RetryStatus::Open,
            created_at: now.to_string(),
            ended_at: None,
            reset_known: signal.reset_hint_seconds.is_some(),
            resumed_from: None,
            hold_resume: HoldResume::Auto,
            awaiting_confirmation: false,
            confirmed_at: None,
            cancel_requested_at: None,
            job: JobPins::default(),
            handover: None,
        }
    }

    /// The wait's end, stamped: the status set and the closing stamp
    /// the store rewrite the runner does is this one mutable move.
    pub fn close(&mut self, status: RetryStatus, now: &str) {
        self.status = status;
        self.ended_at = Some(now.to_string());
    }

    /// The token a quota pause mints: the FNV-1a id of the item,
    /// run and stamp - stable per record, unique enough per item
    /// (the span-id's digest, prefixed [`TOKEN_PREFIX`]).
    pub fn mint_token(item: &ItemRef, run: u64, now: &str) -> String {
        format!(
            "{TOKEN_PREFIX}{}",
            span_id("quota", &format!("{item}-run-{run}-{now}"))
        )
    }

    /// Takes the account's window (issue #5051): when another open wait
    /// on the same provider and account knows a later reset, or a reset
    /// this one was not told, this wait ends when that one does.
    pub fn join_window(&mut self, waits: &[RetryCheckpoint], now_epoch: f64) {
        let shared = waits
            .iter()
            .filter(|other| {
                other.token != self.token
                    && other.status == RetryStatus::Open
                    && other.reset_known
                    && other.reset_at_epoch > now_epoch
                    && other.provider == self.provider
                    && other.account == self.account
            })
            .max_by(|a, b| a.reset_at_epoch.total_cmp(&b.reset_at_epoch));
        let Some(shared) = shared else {
            return;
        };
        if self.reset_known && self.reset_at_epoch >= shared.reset_at_epoch {
            return;
        }
        self.wait_seconds = (shared.reset_at_epoch - now_epoch).ceil() as u64;
        self.reset_at.clone_from(&shared.reset_at);
        self.reset_at_epoch = shared.reset_at_epoch;
        self.deadline.clone_from(&shared.deadline);
        self.deadline_epoch = shared.deadline_epoch;
        self.reset_known = true;
    }

    /// The wait's expiry, at `now_epoch` - an open pause past its
    /// deadline. The closed statuses outrank the clock: their
    /// refusal names the ending.
    pub fn past_deadline(&self, now_epoch: f64) -> bool {
        self.status == RetryStatus::Open && now_epoch >= self.deadline_epoch
    }

    /// The same record with one payload set (issue #158): the
    /// test-side convenience the runner's own store writes never
    /// need - a copy the sweep's requeue reads.
    #[must_use]
    pub fn payload_set(mut self, payload: serde_json::Value) -> Self {
        self.payload = Some(payload);
        self
    }
}

/// Why a quota resume or a quota pause is refused (issue #158): the
/// pure compare - every refusal is a typed, named value, never a
/// silent loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Refusal {
    /// The token names no record.
    UnknownToken,
    /// The wait was cancelled - a cancelled pause does not resume.
    Cancelled,
    /// The wait already resumed - a second retry never double-runs.
    AlreadyResumed,
    /// The pause's deadline passed - expired waits do not resume.
    Expired,
    /// Another run of the item replaced the paused one (issue #4686).
    Superseded,
    /// The pause's lineage attempts pass the `[budgets]` maximum -
    /// the hard retry cap says no more waits for this lineage.
    Budget,
    /// The parsed reset hint names an absurd horizon - the pause is
    /// refused, the run fails with the clear error the issue names.
    Horizon,
}

impl Refusal {
    /// The stable code the denial span carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::UnknownToken => "quota_unknown",
            Refusal::Cancelled => "quota_cancelled",
            Refusal::AlreadyResumed => "quota_resumed",
            Refusal::Expired => "quota_expired",
            Refusal::Superseded => "quota_superseded",
            Refusal::Budget => "quota_budget_exhausted",
            Refusal::Horizon => "quota_horizon",
        }
    }
}

/// The pause this signal asks for, allowed (`Ok(the window)`) or
/// refused: the window sits in the sane horizon - a hint of zero or
/// of anything beyond [`MAX_WAIT_SECONDS`] is bad metadata, refused
/// (the issue's contract: fail the job with the clear error, never
/// loop); no hint takes the default backoff.
pub fn plan(signal: &QuotaExhausted) -> Result<u64, Refusal> {
    if let Some(hint) = signal.reset_hint_seconds {
        if hint == 0 || hint > MAX_WAIT_SECONDS {
            return Err(Refusal::Horizon);
        }
    }
    let wait = signal.wait_seconds();
    if wait > MAX_WAIT_SECONDS {
        return Err(Refusal::Horizon);
    }
    Ok(wait)
}

/// Whether a pause of this lineage number is refused at
/// `max_retries` (the `[budgets]` maximum): the attempt is 1-based -
/// the first pause is 1; anything past the maximum is
/// [`Refusal::Budget`]. Pure: the budget compare.
pub fn budget_refusal(attempt: u64, max_retries: u64) -> Option<Refusal> {
    (attempt > max_retries).then_some(Refusal::Budget)
}

/// Whether a resume of `record` is refused at `now_epoch`. A token
/// with no record refuses unknown; an open, fresh record is the
/// go-ahead (`` `None` ``). Pure: the record and the clock.
pub fn resume_refusal(record: Option<&RetryCheckpoint>, now_epoch: f64) -> Option<Refusal> {
    let Some(record) = record else {
        return Some(Refusal::UnknownToken);
    };
    match record.status {
        RetryStatus::Cancelled => Some(Refusal::Cancelled),
        RetryStatus::Resumed => Some(Refusal::AlreadyResumed),
        RetryStatus::Expired => Some(Refusal::Expired),
        RetryStatus::Superseded => Some(Refusal::Superseded),
        RetryStatus::Open => {
            if record.past_deadline(now_epoch) {
                Some(Refusal::Expired)
            } else {
                None
            }
        }
    }
}

/// The resume request a requeued retry job's payload carries, or
/// `None` - the same shape the intake speaks
/// (`{"quota_resume": {"token": "qr-…"}}` on the payload; a payload
/// without it starts fresh).
pub fn resume_request(payload: Option<&Value>) -> Option<&str> {
    payload
        .and_then(|payload| payload.get(RESUME_KEY))
        .and_then(|resume| resume.get("token"))
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .map(str::trim)
}

/// The cancel request a queue job's webhook-shaped payload carries,
/// or `None` - `{"cancel_quota": "qr-…"}` names the wait to end
/// (the operator's move, the mirror of a checkpoint's
/// `cancel_checkpoint`). A payload without it is no cancel.
pub fn cancel_request(payload: Option<&Value>) -> Option<&str> {
    payload
        .and_then(|payload| payload.get(CANCEL_KEY))
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .map(str::trim)
}

/// The requeue job the sweep builds from a still-due open record
/// (issue #158, the restart half): the pause's payload rides again -
/// the issue material intact - stamped with the token the resume
/// speaks, the same rebuild the retry path's [`crate::retry::job`]
/// makes. Pure: job data out, no queue touched.
#[must_use]
pub fn requeue_job(record: &RetryCheckpoint, epoch: f64) -> Option<crate::intake::IntakeJob> {
    let item = record.item.parse::<ItemRef>().ok()?;
    let mut payload = record
        .payload
        .clone()
        .unwrap_or_else(|| serde_json::json!({"item": item.to_string()}));
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            RESUME_KEY.into(),
            serde_json::json!({"token": record.token}),
        );
    } else {
        payload = serde_json::json!({RESUME_KEY: {"token": record.token}});
    }
    Some(crate::intake::IntakeJob {
        item,
        event: "retry".into(),
        action: "requeue".into(),
        delivery: record.token.clone(),
        queued_epoch: epoch,
        payload: Some(payload),
        owner: record.job.owner.clone(),
        runner: record.job.runner.clone(),
        model: record.job.model.clone(),
        force_start: false,
        stage: record.job.stage.clone(),
        step: record.job.step.clone(),
    })
}

// -------------------------------------------------------------- spans

/// The `quota_wait` span (issue #158): the pause's own trail - the
/// fold's one-gate move `Building` → `AwaitingInput`, beside the
/// pause's public `run_finished` (the status is the checkpoint
/// pause's, so every #160 surface reads it). The attrs carry the
/// record's face: the token, the model and provider that named the
/// quota, the attempt of the lineage, the marker, the completed
/// steps the walk tried, the worktree the retry reuses and the two
/// windows the wait honours.
pub fn wait_span(
    item: &ItemRef,
    run: u64,
    record: &RetryCheckpoint,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(record.token));
    attrs.insert("model".into(), json!(record.model));
    attrs.insert("provider".into(), json!(record.provider));
    attrs.insert("attempt".into(), json!(record.attempt));
    attrs.insert("marker".into(), json!(record.marker));
    attrs.insert("wait_seconds".into(), json!(record.wait_seconds));
    attrs.insert("reset_at".into(), json!(record.reset_at));
    attrs.insert("deadline".into(), json!(record.deadline));
    if !record.reset_known {
        attrs.insert("reset_known".into(), json!(false));
    }
    if let Some(from) = record.resumed_from.as_deref() {
        attrs.insert("resumed_from".into(), json!(from));
    }
    if !record.tried.is_empty() {
        attrs.insert("tried".into(), json!(record.tried));
    }
    if let Some(worktree) = record.worktree.as_deref() {
        attrs.insert("worktree".into(), json!(worktree));
    }
    runner_span(
        format!("{WAIT_KIND}:{}", record.token),
        ts,
        Some(item.clone()),
        Some(run),
        WAIT_KIND,
        attrs,
        factory_version,
    )
}

/// The `quota_resumed` span (issue #158): the window passed - the
/// requeued retry's dispatch, the record closing `resumed` ahead of
/// the run's start. A resumed item moves back to `Building` on this
/// span alone (one-gate, only from `AwaitingInput`).
pub fn resumed_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    attempt: u64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    attrs.insert("attempt".into(), json!(attempt));
    runner_span(
        format!("{RESUMED_KIND}:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        RESUMED_KIND,
        attrs,
        factory_version,
    )
}

/// The `quota_cancelled` span (issue #158): the wait ended
/// cancelled - a cancelled wait does not resume, the item fails in
/// place (the gates' precedent, only from `AwaitingInput`).
pub fn cancelled_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    runner_span(
        format!("{CANCELLED_KIND}:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        CANCELLED_KIND,
        attrs,
        factory_version,
    )
}

/// The `quota_expired` span (issue #158): the wait's deadline passed
/// while it stayed open - the sweep (or a too-late retry) records
/// it, the anti-zombie contract's failure shape, only from
/// `AwaitingInput`.
pub fn expired_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    runner_span(
        format!("{EXPIRED_KIND}:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        EXPIRED_KIND,
        attrs,
        factory_version,
    )
}

/// The `quota_superseded` span (issue #4686): run `replaced_by` of the
/// same item started while the wait was armed, so the resume it armed is
/// invalid. The fold moves no state on it - the new run already did.
pub fn superseded_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    replaced_by: u64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    attrs.insert("reason".into(), json!("parent_run_replaced"));
    attrs.insert("replaced_by".into(), json!(replaced_by));
    runner_span(
        format!("{SUPERSEDED_KIND}:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        SUPERSEDED_KIND,
        attrs,
        factory_version,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(hint: Option<u64>) -> QuotaExhausted {
        QuotaExhausted {
            model: "ollama-cloud/glm".into(),
            provider: "ollama-cloud".into(),
            marker: "insufficient_quota",
            reset_hint_seconds: hint,
        }
    }

    fn record(hint: Option<u64>, status: RetryStatus) -> RetryCheckpoint {
        let item = "owner/repo#7".parse::<ItemRef>().unwrap();
        let wait = plan(&signal(hint)).unwrap();
        let mut record = RetryCheckpoint::open(
            &item,
            3,
            "qr-test".into(),
            1,
            &signal(hint),
            &["glm:1".into()],
            Some("wt".into()),
            None,
            wait,
            ("2030-01-01T00:30:00Z".into(), 1_893_453_000.0),
            ("2030-01-01T01:00:00Z".into(), 1_893_454_800.0),
            "2030-01-01T00:00:00Z",
        );
        record.status = status;
        record
    }

    #[test]
    fn detects_the_marker_and_the_provider() {
        let probe = probe(
            "Error: insufficient_quota - your usage limit was reached, \
             please try again in 32m",
            "ollama-cloud/glm",
        )
        .expect("the marker");
        assert_eq!(probe.provider, "ollama-cloud");
        assert_eq!(probe.marker, "insufficient_quota");
        assert_eq!(probe.reset_hint_seconds, Some(1_920));
        assert_eq!(probe.wait_seconds(), 1_920);
    }

    #[test]
    fn no_marker_no_signal() {
        assert!(probe("connection refused", "llamacpp/qwq").is_none());
    }

    #[test]
    fn hint_parse_spells_the_units() {
        assert_eq!(parse_reset_hint("please try again in 20s"), Some(20));
        assert_eq!(parse_reset_hint("retry after 5 minutes"), Some(300));
        assert_eq!(parse_reset_hint("retry after 2m"), Some(120));
        assert_eq!(parse_reset_hint("quota resets in 1h"), Some(3_600));
        assert_eq!(parse_reset_hint("window resets in 2 hrs"), Some(7_200));
        assert_eq!(parse_reset_hint("try again in a bit"), None);
        assert_eq!(parse_reset_hint("no numbers here"), None);
    }

    #[test]
    fn plan_honours_the_horizon() {
        assert_eq!(plan(&signal(None)), Ok(DEFAULT_WAIT_SECONDS));
        assert_eq!(plan(&signal(Some(30))), Ok(30));
        // A hint beyond the horizon is absurd: refused, never waited
        // out.
        assert_eq!(
            plan(&signal(Some(MAX_WAIT_SECONDS + 1))),
            Err(Refusal::Horizon)
        );
        // A zero hint is no wait - the default applies.
        assert_eq!(plan(&signal(Some(0))), Err(Refusal::Horizon));
    }

    #[test]
    fn budget_refuses_past_the_maximum() {
        assert_eq!(budget_refusal(1, 2), None);
        assert_eq!(budget_refusal(2, 2), None);
        assert_eq!(budget_refusal(3, 2), Some(Refusal::Budget));
        assert_eq!(budget_refusal(1, 0), Some(Refusal::Budget));
    }

    #[test]
    fn resume_refusal_moves_with_the_status_and_deadline() {
        let open = record(None, RetryStatus::Open);
        assert_eq!(resume_refusal(None, 0.0), Some(Refusal::UnknownToken));
        // The reset (00:30) is inside the wait; resume before it is
        // the go-ahead.
        assert_eq!(resume_refusal(Some(&open), 1_893_452_000.0), None);
        // The deadline (01:00) expired with the pause open: refused.
        assert_eq!(
            resume_refusal(Some(&open), 1_893_454_900.0),
            Some(Refusal::Expired)
        );
        assert_eq!(
            resume_refusal(Some(&record(None, RetryStatus::Resumed)), 1_893_452_000.0),
            Some(Refusal::AlreadyResumed)
        );
        assert_eq!(
            resume_refusal(Some(&record(None, RetryStatus::Cancelled)), 1_893_452_000.0),
            Some(Refusal::Cancelled)
        );
        assert_eq!(
            resume_refusal(Some(&record(None, RetryStatus::Expired)), 0.0),
            Some(Refusal::Expired)
        );
    }

    #[test]
    fn a_wait_takes_the_window_its_account_knows() {
        let now = 1_893_450_000.0;
        let known = record(Some(600), RetryStatus::Open);
        let mut blind = record(None, RetryStatus::Open);
        blind.token = "qr-blind".into();
        blind.reset_at_epoch = now + 10.0;

        let mut joined = blind.clone();
        joined.join_window(std::slice::from_ref(&known), now);
        assert_eq!(joined.reset_at_epoch, known.reset_at_epoch);
        assert_eq!(joined.deadline_epoch, known.deadline_epoch);
        assert_eq!(joined.wait_seconds, 3_000);
        assert!(joined.reset_known);

        // Another account, provider, a closed or a passed window, or a
        // window nobody was told: the wait keeps its own.
        let mut other_account = known.clone();
        other_account.account = Some("second".into());
        let mut other_provider = known.clone();
        other_provider.provider = "llamacpp".into();
        let mut closed = known.clone();
        closed.status = RetryStatus::Resumed;
        let mut passed = known.clone();
        passed.reset_at_epoch = now;
        let mut unknown = known.clone();
        unknown.reset_known = false;
        let mut alone = blind.clone();
        alone.join_window(
            &[other_account, other_provider, closed, passed, unknown],
            now,
        );
        assert_eq!(alone, blind);

        // A later reset of its own stands.
        let mut later = known.clone();
        later.token = "qr-later".into();
        later.reset_at_epoch += 60.0;
        let kept = later.clone();
        later.join_window(&[known], now);
        assert_eq!(later, kept);
    }

    #[test]
    fn record_round_trips_through_the_store_shape() {
        let record = record(Some(45), RetryStatus::Open);
        let text = serde_json::to_string(&record).unwrap();
        let read: RetryCheckpoint = serde_json::from_str(&text).unwrap();
        assert_eq!(read, record);
        assert_eq!(read.schema, SCHEMA);
        assert_eq!(read.token, "qr-test");
    }

    #[test]
    fn token_prefix_mints() {
        let item = "owner/repo#7".parse::<ItemRef>().unwrap();
        let token = RetryCheckpoint::mint_token(&item, 9, "2030-01-01T00:00:00Z");
        assert!(token.starts_with(TOKEN_PREFIX));
        // Stable per record: the same inputs mint the same token.
        let again = RetryCheckpoint::mint_token(&item, 9, "2030-01-01T00:00:00Z");
        assert_eq!(token, again);
    }

    #[test]
    fn the_payloads_speak_the_tokens() {
        let payload = serde_json::json!({"quota_resume": {"token": " qr-abc "}});
        assert_eq!(resume_request(Some(&payload)), Some("qr-abc"));
        assert_eq!(resume_request(None), None);
        assert_eq!(
            resume_request(Some(&serde_json::json!({"quota_resume": {}}))),
            None
        );
        assert_eq!(
            cancel_request(Some(&serde_json::json!({"cancel_quota": " qr-abc "}))),
            Some("qr-abc")
        );
        assert_eq!(cancel_request(Some(&serde_json::json!({}))), None);
    }

    #[test]
    fn the_requeue_job_rides_the_record() {
        let now_epoch = 1_893_453_100.0;
        // A record with no stored payload: the job carries the item
        // and the resume request it stamps.
        let record = record(Some(600), RetryStatus::Open);
        let job = requeue_job(&record, now_epoch).expect("the job");
        assert_eq!(job.item.to_string(), "owner/repo#7");
        assert_eq!(job.event, "retry");
        assert_eq!(job.queued_epoch, now_epoch);
        let payload = job.payload.expect("the payload");
        assert_eq!(
            payload,
            serde_json::json!({
                "item": "owner/repo#7",
                "quota_resume": {"token": "qr-test"},
            })
        );
        // A record with a stored payload: the object is kept verbatim,
        // the resume request stamped beside it.
        let job = requeue_job(
            &record.payload_set(serde_json::json!({"item": "owner/repo#7", "keep": true})),
            now_epoch,
        )
        .expect("the job");
        assert_eq!(
            job.payload.expect("the payload"),
            serde_json::json!({
                "item": "owner/repo#7",
                "keep": true,
                "quota_resume": {"token": "qr-test"},
            })
        );
    }

    #[test]
    fn the_requeue_job_refuses_an_unparseable_item() {
        let mut record = record(Some(600), RetryStatus::Open);
        record.item = "not an item".into();
        assert!(requeue_job(&record, 0.0).is_none());
    }
}
