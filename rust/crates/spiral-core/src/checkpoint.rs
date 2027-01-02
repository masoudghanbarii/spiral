//! spiral_core::checkpoint - the mid-step human input checkpoint
//! (issue #160). A running agent step can stop and wait for a human:
//! the runner sees the agent's `.spiral-status` mark `checkpoint` (and
//! the sibling `.spiral-checkpoint` request file), records the pause
//! (`checkpoint` span, item `AwaitingInput`), releases its runner slot
//! the queue simply runs the next job - and persists a
//! [`CheckpointRecord`] under the store home so any later pass
//! (a webhook reply, a comment, an operator) can hand the answer back
//! and the work resumes from the recorded position.
//!
//! The record is the one durable shape: the token an answer speaks,
//! the question the agent asked, the position it paused at, the
//! worktree it worked in, and the optional deadline the pause honours
//! the deadline sweep (or a too-late resume) fails an item still
//! pausing past it, the anti-forever-pause contract.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2); the clock's epoch rides the calls that need it.

use crate::span::{span_id, ItemRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The checkpoint record schema this build reads. A file stamped
/// otherwise is never reinterpreted (the fail-closed precedents: the
/// rotation's SCHEMA, the hooks ledger's).
pub const SCHEMA: u64 = 1;

/// The pause request the agent writes beside its mark: the question it
/// needs answered, the position it paused at and the optional pause
/// timeout in seconds the runner turns into the record's deadline
/// (absent is no deadline - the operator stays contract-bound, never
/// the clock).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckpointRequest {
    /// The question the agent asked - the words the report comment
    /// names.
    pub question: String,
    /// Where in the task the pause landed (the agent's own words) -
    /// the prompt the resume names.
    pub position: String,
    /// Optional pause window in seconds; past it the pause expires
    /// (the sweep, or a too-late resume), never waits forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
}

/// The resume request an answer carries: the token (the record's key)
/// and the human's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeRequest {
    /// The checkpoint's token, exactly as it was minted.
    pub token: String,
    /// The human's answer.
    pub answer: String,
}

/// The record's lifecycle, spelled snake_case - `closed` statuses name
/// why the pause ended; only `open` is resumeable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointStatus {
    /// Waiting for the human's input.
    Open,
    /// The answer arrived and the resume ran.
    Resumed,
    /// The pause was cancelled (the operator's span, not the sweep).
    Cancelled,
    /// The deadline passed with the pause still open.
    Expired,
}

/// One pause's durable record, one JSON document under
/// `<home>/checkpoints/<token>.json` (the checkpoint store's layout:
/// directories `0700`, files `0600` - ADR-0001 D12).
///
/// The constructor takes the deadline as the caller-stamped pair -
/// the RFC3339 human spelling and its epoch - because the RFC3339
/// arithmetic lives by the clock helpers (the I/O layers'); the pure
/// core only carries and compares the epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    /// The record's [`SCHEMA`] stamp.
    pub schema: u64,
    /// The checkpoint's token - the key the answer speaks.
    pub token: String,
    /// The paused work item, `owner/repo#issue`.
    pub item: String,
    /// The run that paused.
    pub run: u64,
    /// The agent's question.
    pub question: String,
    /// The agent's recorded position.
    pub position: String,
    /// The worktree the run worked in - the resume reuses it, the
    /// committed work still there (absent when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The deadline's human spelling or `None` (no deadline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    /// The deadline's epoch the pure compare reads - the machine half
    /// of [`deadline`](Self::deadline), computed once at the pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_epoch: Option<f64>,
    /// The pause's lifecycle.
    pub status: CheckpointStatus,
    /// The human's answer, carried from the resume request through the
    /// record - the trail's copy of what the run received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// The pause's opening stamp (RFC3339).
    pub created_at: String,
    /// The pause's closing stamp: the resume, the cancel or the
    /// expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

impl CheckpointRecord {
    /// A fresh open record - the pause just recorded. The deadline
    /// (when the request carried a `timeout_s`) is now + the window,
    /// the pair the caller rendered. The record carries the epoch
    /// always and the human spelling beside it.
    pub fn open(
        item: &ItemRef,
        run: u64,
        token: String,
        request: &CheckpointRequest,
        now: &str,
        worktree: Option<String>,
        deadline: Option<(String, f64)>,
    ) -> Self {
        CheckpointRecord {
            schema: SCHEMA,
            token,
            item: item.to_string(),
            run,
            question: request.question.trim().to_string(),
            position: request.position.trim().to_string(),
            worktree,
            deadline: deadline.as_ref().map(|(human, _)| human.clone()),
            deadline_epoch: deadline.as_ref().map(|(_, epoch)| *epoch),
            status: CheckpointStatus::Open,
            answer: None,
            created_at: now.to_string(),
            ended_at: None,
        }
    }

    /// The pause's end, stamped: the status set, the answer carried
    /// (the resume's), and the closing stamp - the store rewrite the
    /// runner does is this one mutable move.
    pub fn close(&mut self, status: CheckpointStatus, answer: Option<&str>, now: &str) {
        self.status = status;
        if let Some(answer) = answer {
            self.answer = Some(answer.to_string());
        }
        self.ended_at = Some(now.to_string());
    }

    /// The token a pause mints: the FNV-1a id of the item, run and
    /// stamp - stable per record, unique enough per item (the
    /// span-id's digest, prefixed `cp-`).
    pub fn mint_token(item: &ItemRef, run: u64, now: &str) -> String {
        format!(
            "cp-{}",
            span_id("checkpoint", &format!("{item}-run-{run}-{now}"))
        )
    }

    /// The question, or a spare wording when the request file was
    /// unreadable - fail-open, like the marks: an unreadable request
    /// never blocks the pause.
    pub fn question_spelling(&self) -> &str {
        if self.question.is_empty() {
            "(the agent named no question - read the transcript)"
        } else {
            &self.question
        }
    }

    /// The position, or the same spare wording when the agent named
    /// none.
    pub fn position_spelling(&self) -> &str {
        if self.position.is_empty() {
            "(the agent named no position - read the transcript)"
        } else {
            &self.position
        }
    }
}

/// Why a resume request is refused (issue #160): the pure compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Refusal {
    /// The token names no record.
    UnknownToken,
    /// The pause was cancelled - a cancelled step does not resume.
    Cancelled,
    /// The pause already resumed - a second answer never double-runs.
    AlreadyResumed,
    /// The pause's deadline passed - expired pauses do not resume.
    Expired,
}

impl Refusal {
    /// The stable code the denial span carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::UnknownToken => "checkpoint_unknown",
            Refusal::Cancelled => "checkpoint_cancelled",
            Refusal::AlreadyResumed => "checkpoint_resumed",
            Refusal::Expired => "checkpoint_expired",
        }
    }
}

/// Whether a resume of `record` is refused at `now_epoch`. A token
/// with no record refuses unknown; an open, fresh record is the
/// go-ahead (`None`).
pub fn resume_refusal(record: Option<&CheckpointRecord>, now_epoch: f64) -> Option<Refusal> {
    let Some(record) = record else {
        return Some(Refusal::UnknownToken);
    };
    match record.status {
        CheckpointStatus::Cancelled => Some(Refusal::Cancelled),
        CheckpointStatus::Resumed => Some(Refusal::AlreadyResumed),
        CheckpointStatus::Expired => Some(Refusal::Expired),
        CheckpointStatus::Open => {
            if past_deadline(record, now_epoch) {
                Some(Refusal::Expired)
            } else {
                None
            }
        }
    }
}

/// Whether the pause's deadline has passed at `now_epoch` - an open
/// pause past its deadline. Pure: the epoch compare. A closed record
/// (resumed, cancelled, expired) is never the deadline's business -
/// its refusal names the ending, the status outranks the clock.
pub fn past_deadline(record: &CheckpointRecord, now_epoch: f64) -> bool {
    record.status == CheckpointStatus::Open
        // Answered in time (issue #4982): the resume may run late.
        && record.answer.is_none()
        && record
            .deadline_epoch
            .is_some_and(|deadline| now_epoch >= deadline)
}

/// The resume request a queue job's webhook-shaped payload carries, or
/// `None` - read the same shape the intake speaks (`{"resume": {"token",
/// "answer"}}` on the payload; a payload without it starts fresh).
pub fn resume_request(payload: Option<&Value>) -> Option<ResumeRequest> {
    let payload = payload?;
    serde_json::from_value(payload.get("resume")?.clone()).ok()
}

/// The cancel request a queue job's webhook-shaped payload carries, or
/// `None` - `{"cancel_checkpoint": "cp-…"}` names the pause to end
/// (the operator's move, issue #160). A payload without it is no
/// cancel.
pub fn cancel_request(payload: Option<&Value>) -> Option<&str> {
    payload
        .and_then(|payload| payload.get("cancel_checkpoint"))
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .map(|token| token.trim())
}
