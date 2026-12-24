//! Acceptance tests for the mid-step human input checkpoint's pure
//! module (issue #160): the token mint, the record's open/close, the
//! refusal grammar (unknown, cancelled, already-resumed, expired),
//! the deadline compare and the payload request readers. I/O stays in
//! the store's tests; the fold's `AwaitingInput` moves are the state
//! tests'.

use spiral_core::checkpoint::{
    cancel_request, past_deadline, resume_refusal, resume_request, CheckpointRecord,
    CheckpointRequest, CheckpointStatus, Refusal,
};
use spiral_core::span::ItemRef;

const ITEM: &str = "masoudghanbarii/spiral#160";

fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

fn request() -> CheckpointRequest {
    CheckpointRequest {
        question: "Which branch should this land on?".into(),
        position: "after the fold arms".into(),
        timeout_s: Some(3600),
    }
}

/// The record's constructor: an open record carrying the request's
/// words, the worktree, and the caller-rendered deadline pair.
#[test]
fn an_open_record_carries_the_request_and_the_deadline() {
    let record = CheckpointRecord::open(
        &item(),
        7,
        "cp-tok".into(),
        &request(),
        "2026-12-10T21:00:00Z",
        Some("spiral-run-7".into()),
        Some(("2026-12-10T22:00:00Z".into(), 3_600.0)),
    );
    assert_eq!(record.status, CheckpointStatus::Open);
    assert_eq!(record.token, "cp-tok");
    assert_eq!(record.item, ITEM);
    assert_eq!(record.run, 7);
    assert_eq!(record.question, request().question);
    assert_eq!(record.position, request().position);
    assert_eq!(record.deadline.as_deref(), Some("2026-12-10T22:00:00Z"));
    assert_eq!(record.deadline_epoch, Some(3_600.0));
    assert_eq!(record.answer, None);
    assert_eq!(record.ended_at, None);
    assert!(record.question_spelling().contains("branch"));
    assert!(record.position_spelling().contains("fold"));
}

/// A request without a timeout names no deadline — the pause waits
/// until the resume, the operator never the clock.
#[test]
fn a_request_without_a_timeout_names_no_deadline() {
    let no_timeout = CheckpointRequest {
        question: "q".into(),
        position: "p".into(),
        timeout_s: None,
    };
    let record = CheckpointRecord::open(&item(), 7, "cp-tok".into(), &no_timeout, "x", None, None);
    assert_eq!(record.deadline, None);
    assert_eq!(record.deadline_epoch, None);
    // The pure compare: an undated pause is never past a deadline.
    assert!(!past_deadline(&record, 1.0e12));
    assert_eq!(resume_refusal(Some(&record), 1.0e12), None);
}

/// The record's close stamps the ending: the status, the resume's
/// answer and the closing time. The last close reads — the record
/// names the ending that landed.
#[test]
fn a_close_stamps_the_status_the_answer_and_the_end() {
    let mut record =
        CheckpointRecord::open(&item(), 7, "cp-tok".into(), &request(), "now0", None, None);
    record.close(CheckpointStatus::Resumed, Some("the fold arms"), "now1");
    assert_eq!(record.status, CheckpointStatus::Resumed);
    assert_eq!(record.answer.as_deref(), Some("the fold arms"));
    assert_eq!(record.ended_at.as_deref(), Some("now1"));
    record.close(CheckpointStatus::Expired, None, "now2");
    assert_eq!(record.status, CheckpointStatus::Expired);
    assert_eq!(record.ended_at.as_deref(), Some("now2"));
}

/// The spare wordings: an unreadable request pauses with spare words,
/// the comment and the resume prompt name them instead of nothing.
#[test]
fn the_spare_wordings_name_an_unreadable_request() {
    let empty = CheckpointRequest::default();
    let record = CheckpointRecord::open(&item(), 7, "cp-tok".into(), &empty, "x", None, None);
    assert!(record.question_spelling().contains("no question"));
    assert!(record.position_spelling().contains("no position"));
    let filled = CheckpointRecord::open(&item(), 7, "cp-tok".into(), &request(), "x", None, None);
    assert_eq!(filled.question_spelling(), request().question);
}

/// The refusal grammar (issue #160): a resumable pause is open and
/// fresh — every other status refuses; a token with no record refuses
/// unknown.
#[test]
fn the_refusal_grammar_refuses_every_non_fresh_pause() {
    let fresh = CheckpointRecord::open(&item(), 7, "cp-tok".into(), &request(), "now0", None, None);
    assert_eq!(resume_refusal(Some(&fresh), 5.0), None);

    let mut resumed = fresh.clone();
    resumed.close(CheckpointStatus::Resumed, Some("a"), "now1");
    assert_eq!(
        resume_refusal(Some(&resumed), 5.0),
        Some(Refusal::AlreadyResumed)
    );

    let mut cancelled = fresh.clone();
    cancelled.close(CheckpointStatus::Cancelled, None, "now1");
    assert_eq!(
        resume_refusal(Some(&cancelled), 5.0),
        Some(Refusal::Cancelled)
    );

    let mut expired = fresh;
    expired.close(CheckpointStatus::Expired, None, "now1");
    assert_eq!(resume_refusal(Some(&expired), 5.0), Some(Refusal::Expired));

    assert_eq!(resume_refusal(None, 5.0), Some(Refusal::UnknownToken));
    // The refusal codes the denial spans carry are stable.
    assert_eq!(Refusal::UnknownToken.as_str(), "checkpoint_unknown");
    assert_eq!(Refusal::Cancelled.as_str(), "checkpoint_cancelled");
    assert_eq!(Refusal::AlreadyResumed.as_str(), "checkpoint_resumed");
    assert_eq!(Refusal::Expired.as_str(), "checkpoint_expired");
}

/// The deadline compare: an open pause past its deadline is past; the
/// closed pause is the status's business, never the clock's.
#[test]
fn the_deadline_compare_reads_an_open_pause_past_itself() {
    let mut open = CheckpointRecord::open(
        &item(),
        7,
        "cp-tok".into(),
        &request(),
        "now0",
        None,
        Some(("late".to_string(), 1_000.0)),
    );
    assert!(!past_deadline(&open, 999.0));
    assert!(past_deadline(&open, 1_000.0));
    assert!(past_deadline(&open, 1_001.0));
    // An open pause past its deadline refuses the resume with the
    // expiry — a too-late answer never double-runs.
    assert_eq!(resume_refusal(Some(&open), 1_001.0), Some(Refusal::Expired));
    // The closed pause: the status outranks the clock.
    open.close(CheckpointStatus::Resumed, Some("a"), "now1");
    assert!(!past_deadline(&open, 2_000.0));
    assert_eq!(
        resume_refusal(Some(&open), 2_000.0),
        Some(Refusal::AlreadyResumed)
    );
}

/// The token mint: two pauses of the same run at different stamps
/// mint different tokens; the same pause mints the same token. The
/// token carries the `cp-` prefix the store's filename reads.
#[test]
fn the_token_mint_is_deterministic_per_pause() {
    let first = CheckpointRecord::mint_token(&item(), 7, "2026-12-10T21:00:00Z");
    let same = CheckpointRecord::mint_token(&item(), 7, "2026-12-10T21:00:00Z");
    let later = CheckpointRecord::mint_token(&item(), 7, "2026-12-10T21:05:00Z");
    let other_run = CheckpointRecord::mint_token(&item(), 8, "2026-12-10T21:00:00Z");
    assert_eq!(first, same);
    assert_ne!(first, later);
    assert_ne!(first, other_run);
    assert!(first.starts_with("cp-"), "{first}");
}

/// The resume request a payload carries: `{"resume": {"token",
/// "answer"}}` reads; a payload without it or with the wrong shape is
/// no request.
#[test]
fn the_resume_request_reads_the_webhook_payload() {
    let payload: serde_json::Value = serde_json::json!({
        "resume": {"token": "cp-tok", "answer": "the fold arms"}
    });
    assert_eq!(
        resume_request(Some(&payload)),
        Some(spiral_core::checkpoint::ResumeRequest {
            token: "cp-tok".into(),
            answer: "the fold arms".into(),
        })
    );
    let empty = serde_json::json!({"other": 1});
    assert_eq!(resume_request(Some(&empty)), None);
    let malformed = serde_json::json!({"resume": {"token": 3}});
    assert_eq!(resume_request(Some(&malformed)), None);
    assert_eq!(resume_request(None), None);
}

/// The cancel request a payload carries: `{"cancel_checkpoint":
/// "cp-…"}` reads; absent, empty or not a string is no cancel.
#[test]
fn the_cancel_request_reads_the_webhook_payload() {
    let payload: serde_json::Value = serde_json::json!({"cancel_checkpoint": " cp-tok "});
    assert_eq!(cancel_request(Some(&payload)), Some("cp-tok"));
    let empty: serde_json::Value = serde_json::json!({"cancel_checkpoint": "  "});
    assert_eq!(cancel_request(Some(&empty)), None);
    let not_a_token: serde_json::Value = serde_json::json!({"cancel_checkpoint": 3});
    assert_eq!(cancel_request(Some(&not_a_token)), None);
    assert_eq!(cancel_request(None), None);
}

/// The request file's shape: question, position, optional timeout.
/// A malformed file reads no request (the fail-open), a missing
/// `timeout_s` reads as no deadline, and the schema stamp serialises
/// so a future reader can refuse this build's files.
#[test]
fn the_request_and_record_shapes_serialise() {
    let pause_request = request();
    let spare: CheckpointRequest = serde_json::from_str(r#"{"question": "q", "position": "p"}"#)
        .expect("the timeout's absence reads");
    assert_eq!(spare.timeout_s, None);

    let record = CheckpointRecord::open(
        &item(),
        7,
        "cp-tok".into(),
        &pause_request,
        "now0",
        None,
        None,
    );
    let body = serde_json::to_string(&record).expect("the record serialises");
    let read: CheckpointRecord = serde_json::from_str(&body).expect("the record reads back");
    assert_eq!(read, record);
    assert!(
        body.contains(r#""schema":1"#) || body.contains(r#""schema": 1"#),
        "{body}"
    );
}
