//! Review tests (issue #129) — the human review gate's cross-module
//! regressions, over the same pure surfaces the daemon and the API use:
//!
//!   - the fold: `review_requested` holds the item in `ReviewPending`
//!     (with the round's reviewer and token on the view), `review_rejected`
//!     sends it back to `Building`, an approval or a dismissal leaves it
//!     pending, a `merge_blocked` span moves nothing, and a `pr_merged`
//!     after a request still folds to `Merged`;
//!   - the (item, token) unique index: a repeated decision of one round
//!     builds the very same span id — the store's dedupe makes the race
//!     a no-op — while a different decision is a different span;
//!   - the round bookkeeping: tokens count the requests (never reusing
//!     one), `round_open_for` closes with the first decision, and a
//!     fresh SHA gets a fresh round;
//!   - the verification read: the gate opens on a passed (or skipped)
//!     verdict of the head SHA, never on a failed one or a newer failure;
//!   - the decision validation end to end: no round, an invalid reviewer,
//!     a stale token, a duplicate record, and the run-scoped token that
//!     may never write a review (the privilege trap the issue calls out);
//!   - the merge gate refusing a real merge it cannot validate, and
//!     letting an approved one through.

use serde_json::{json, Value};
use spiral_core::decide::{VERIFIER_UNAVAILABLE, VERIFY_STATUS_UNPUBLISHED};
use spiral_core::review::{
    current_token, decisions_from_spans, is_review_span, merge_gate, merge_verdict, reviewed_sha,
    round_open_for, round_token, span_merge_blocked, span_review_decision, span_review_requested,
    staleness, status_publish_parked, validate_decision, BlockReason, Decision, RecordError,
    ReviewRules, StaleReason, TokenScope, Verdict as GateVerdict, SOURCE,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

const ITEM: &str = "octo/sp#7";
const TRUSTED: [&str; 2] = ["ada", "grace"];

/// One `spiral`-sourced span of one item (the source review state uses).
fn span(ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id(SOURCE, &format!("{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(ITEM.parse().unwrap()),
        None,
        Stage::Verify,
        kind,
        SOURCE,
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The rules of a gated target: two trusted authors, both reviewers.
fn rules() -> ReviewRules {
    ReviewRules {
        reviewers: vec!["ada".into(), "grace".into()],
        write_users: TRUSTED.iter().map(|s| s.to_string()).collect(),
    }
}

/// A passed verification of `sha` (the verdict span the ingest pass
/// reads, issue #24's shape).
fn verdict(ts: &str, sha: &str, overall: &str) -> Span {
    span(ts, "verdict", json!({"sha": sha, "overall": overall}))
}

#[test]
fn a_request_holds_the_item_in_review_pending() {
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &ITEM.parse().unwrap(),
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let view = fold(std::slice::from_ref(&round));
    assert_eq!(view.state, Some(ItemState::ReviewPending));
    assert_eq!(view.reviewer.as_deref(), Some("ada"));
    assert_eq!(view.review_token.as_deref(), Some("r1-abc1234d"));
}

#[test]
fn a_rejection_sends_the_work_back_to_the_builder() {
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &ITEM.parse().unwrap(),
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let reject = span_review_decision(
        "2026-12-10T11:00:00Z",
        &ITEM.parse().unwrap(),
        "3fa9c1e2b7d0",
        Decision::Reject,
        "ada",
        "r1-abc1234d",
    );
    let view = fold(&[round, reject]);
    assert_eq!(view.state, Some(ItemState::Building));
}

#[test]
fn an_approval_and_a_dismissal_hold_the_item_pending() {
    let item = ITEM.parse().unwrap();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let decide = |decision: Decision| {
        span_review_decision(
            "2026-12-10T11:00:00Z",
            &item,
            "3fa9c1e2b7d0",
            decision,
            "ada",
            "r1-abc1234d",
        )
    };
    assert_eq!(
        fold(&[round.clone(), decide(Decision::Approve)]).state,
        Some(ItemState::ReviewPending),
        "an approval waits for the merge the next pass records"
    );
    assert_eq!(
        fold(&[round, decide(Decision::Dismiss)]).state,
        Some(ItemState::ReviewPending),
        "a dismissal waits for the fresh round the next pass opens"
    );
}

#[test]
fn a_merge_block_moves_nothing_and_a_later_merge_still_lands() {
    let item = ITEM.parse().unwrap();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let blocked = span_merge_blocked(
        "2026-12-10T12:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        5,
        "abc1234d",
        BlockReason::NotApproved,
    );
    assert_eq!(
        fold(&[round.clone(), blocked]).state,
        Some(ItemState::ReviewPending),
        "the block records the refusal, the fold stays review-pending"
    );
    // The merged-pr fact arrives after a live approval — and folds to
    // `Merged`, whatever the block's earlier rejection of the same SHA
    // looked like: the trace order governs.
    let approve = span_review_decision(
        "2026-12-10T13:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let merged = span(
        "2026-12-10T14:00:00Z",
        "pr_merged",
        json!({"pr": 5, "sha": "abc1234d"}),
    );
    assert_eq!(
        fold(&[round, approve, merged]).state,
        Some(ItemState::Merged)
    );
}

/// The (item, token) unique index, without the store: a repeat of one
/// decision builds the same span id, so the store dedupes the race into
/// one stored span; a different decision stays a distinct span.
#[test]
fn one_round_decides_once_and_the_span_ids_agree() {
    let item = ITEM.parse().unwrap();
    let first = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let repeat = span_review_decision(
        "2026-12-10T11:30:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let other = span_review_decision(
        "2026-12-10T12:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Dismiss,
        "ada",
        "r1-abc1234d",
    );
    assert_eq!(first.id, repeat.id, "the same (item, token) collides");
    assert_ne!(first.id, other.id, "a different decision is a new span");
    // The block id is deterministic too (the ingest pass dedupes it the
    // same way, one refusal recorded per (item, pr, reason)).
    let block = |ts: &str| {
        span_merge_blocked(
            ts,
            &item,
            "3fa9c1e2b7d0",
            5,
            "abc1234d",
            BlockReason::NotApproved,
        )
    };
    assert_eq!(
        block("2026-12-10T12:00:00Z").id,
        block("2026-12-10T13:00:00Z").id
    );
}

#[test]
fn round_tokens_count_requests_and_rounds_close_with_a_decision() {
    let item = ITEM.parse().unwrap();
    let first = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    assert_eq!(first.attrs["token"], json!("r1-abc1234d"));
    let approve = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let undecided = vec![first.clone()];
    assert!(
        round_open_for(&undecided, "abc1234d"),
        "an undecided round stays open (the pass must not re-request)"
    );
    assert_eq!(current_token(&undecided), Some("r1-abc1234d".into()));
    // A decision closes the round — the approval satisfies it, the
    // dismissal empties it; the next pass re-requests a closed round,
    // and the fresh request's token counts one more (never reusing r1).
    let closed = span_review_decision(
        "2026-12-10T12:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Dismiss,
        "ada",
        "r1-abc1234d",
    );
    let after = vec![first.clone(), approve, closed.clone()];
    assert!(!round_open_for(&after, "abc1234d"));
    assert_eq!(round_token(&after, "abc1234d"), "r2-abc1234d");
    // Another SHA is another round target: the stale round never opens
    // a fresh SHA's slot.
    assert!(!round_open_for(&[first, closed], "def000ab"));
}

#[test]
fn the_gate_opens_on_a_passed_verification_only() {
    // The verification read the daemon's round-opening consults: the
    // newest verdict about the head SHA says `pass`.
    let spans = vec![verdict("2026-12-10T09:00:00Z", "abc1234d", "pass")];
    assert!(spiral_core::review::verification_passed(&spans, "abc1234d"));
}

#[test]
fn a_failed_or_newer_failing_verification_never_opens_the_gate() {
    // A newer failure overrides an older pass; a pass of another SHA is
    // not this SHA's.
    let failing = vec![
        verdict("2026-12-10T09:00:00Z", "abc1234d", "pass"),
        verdict("2026-12-10T09:30:00Z", "abc1234d", "fail"),
    ];
    let other_sha = vec![verdict("2026-12-10T09:00:00Z", "def000ab", "pass")];
    let skipped = vec![verdict("2026-12-10T09:00:00Z", "abc1234d", "skipped")];
    assert!(!spiral_core::review::verification_passed(
        &failing, "abc1234d"
    ));
    assert!(!spiral_core::review::verification_passed(
        &other_sha, "abc1234d"
    ));
    // `skipped` is the honest no-criteria verdict: the gate may open.
    assert!(spiral_core::review::verification_passed(
        &skipped, "abc1234d"
    ));
}

#[test]
fn the_decision_validation_refuses_the_issue_pitfalls() {
    let item_text = ITEM;
    let item = ITEM.parse().unwrap();
    let good = rules();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    // No round in the trace at all.
    assert_eq!(
        validate_decision(
            &[],
            item_text,
            "ada",
            Decision::Approve,
            "r1-abc1234d",
            Some(&good),
            TokenScope::Merge,
            &[],
        ),
        Err(RecordError::NoRound)
    );
    // A bot reviewer with write access is still not a human.
    let bot_rules = ReviewRules {
        reviewers: vec!["ci[bot]".into()],
        write_users: vec!["ci[bot]".into()],
    };
    assert!(matches!(
        validate_decision(
            std::slice::from_ref(&round),
            item_text,
            "ci[bot]",
            Decision::Approve,
            "r1-abc1234d",
            Some(&bot_rules),
            TokenScope::Merge,
            &[],
        )
        .unwrap_err(),
        RecordError::ReviewerInvalid(_)
    ));
    // A stale token: the round moved on (or the token is missing).
    assert_eq!(
        validate_decision(
            std::slice::from_ref(&round),
            item_text,
            "ada",
            Decision::Approve,
            "r0-old",
            Some(&good),
            TokenScope::Merge,
            &[],
        ),
        Err(RecordError::Stale(StaleReason::UnknownRound))
    );
    assert!(matches!(
        validate_decision(
            std::slice::from_ref(&round),
            item_text,
            "ada",
            Decision::Approve,
            "",
            Some(&good),
            TokenScope::Merge,
            &[]
        ),
        Err(RecordError::Stale(StaleReason::MissingToken))
    ));
    // The runner scope may never record a decision (pitfall 4): the
    // privilege trap the API's 403 guards.
    assert_eq!(
        validate_decision(
            std::slice::from_ref(&round),
            item_text,
            "ada",
            Decision::Approve,
            "r1-abc1234d",
            Some(&good),
            TokenScope::Run,
            &[],
        ),
        Err(RecordError::Scope)
    );
    let _ = round; // the request above moves only clones
}

#[test]
fn a_recorded_decision_blocks_the_same_tokens_second_write() {
    let item_text = ITEM;
    let item = ITEM.parse().unwrap();
    let good = rules();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let approve = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let existing = decisions_from_spans(&[round.clone(), approve.clone()], item_text);
    assert_eq!(existing.len(), 1);
    assert!(!existing[0].superseded);
    // The round decided once: any second write about the same token is
    // the unique index's duplicate — whatever the second writer hoped.
    assert_eq!(
        validate_decision(
            &[round, approve],
            item_text,
            "ada",
            Decision::Approve,
            "r1-abc1234d",
            Some(&good),
            TokenScope::Merge,
            &existing,
        ),
        Err(RecordError::Duplicate)
    );
    // The ledger rows carry the shape the fold and the readers agree on.
    assert_eq!(existing[0].decision, "approve");
    assert_eq!(existing[0].token, "r1-abc1234d");
}

#[test]
fn the_gate_refuses_a_merge_and_allows_an_approved_one() {
    let item = ITEM.parse().unwrap();
    let good = rules();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    assert_eq!(
        merge_verdict(std::slice::from_ref(&round), Some(&good)),
        GateVerdict::Block(BlockReason::NotApproved)
    );
    let approve = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    assert_eq!(
        merge_verdict(&[round, approve], Some(&good)),
        GateVerdict::Allow
    );
}

#[test]
fn an_approval_superseded_by_a_rejection_never_satisfies_the_gate() {
    let item = ITEM.parse().unwrap();
    let good = rules();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let approve = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let reject = span_review_decision(
        "2026-12-10T12:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Reject,
        "ada",
        "r1-abc1234d",
    );
    // The merge verdict sees the closed round...
    assert_eq!(
        merge_verdict(
            &[round.clone(), approve.clone(), reject.clone()],
            Some(&good)
        ),
        GateVerdict::Block(BlockReason::ApprovalSuperseded)
    );
    // ...and the ledger rows mark the swallowed approval superseded
    // (pitfall 2: the approved token is never restorable).
    let records = decisions_from_spans(&[round, approve, reject], ITEM);
    assert!(records[0].superseded);
    assert_eq!(records[1].decision, "reject");
    assert!(!records[1].superseded);
}

#[test]
fn a_dismissal_closes_the_rounds_records_too() {
    let item = ITEM.parse().unwrap();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    let approve = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    let dismiss = span_review_decision(
        "2026-12-10T12:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Dismiss,
        "ada",
        "r1-abc1234d",
    );
    let records = decisions_from_spans(&[round, approve, dismiss], ITEM);
    assert!(records[0].superseded, "the dismissed approval");
    assert_eq!(records[1].decision, "dismiss");
    assert!(!records[1].superseded);
}

#[test]
fn the_gate_never_fires_on_a_foreign_sources_review_span() {
    // A `review_requested` from another writer (spoofed or a shared
    // vocabulary) is not review state: no fold, no gate, no ledger.
    let spoof = span(
        "2026-12-10T10:00:00Z",
        "review_requested",
        json!({
            "sha": "abc1234d", "reviewer": "ada", "token": "r1-abc1234d"
        }),
    );
    let spoofed = Span {
        source: "daemon".into(),
        ..spoof.clone()
    };
    assert!(!is_review_span(&spoofed));
    assert_eq!(fold(std::slice::from_ref(&spoofed)).state, None);
    assert_eq!(
        merge_verdict(std::slice::from_ref(&spoofed), Some(&rules())),
        GateVerdict::Block(BlockReason::NotRequested),
        "the gate counts only its own source"
    );
}

#[test]
fn the_staleness_helper_agrees_with_the_token_reader() {
    let item = ITEM.parse().unwrap();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    assert_eq!(staleness(&[round], "r1-abc1234d"), Ok(()));
    assert_eq!(
        staleness(
            &[span(
                "2026-12-10T10:00:00Z",
                "review_requested",
                json!({"token": "r1-abc1234d"})
            )],
            "r9-zzz"
        ),
        Err(StaleReason::UnknownRound)
    );
    assert_eq!(staleness(&[], ""), Err(StaleReason::MissingToken));
}

#[test]
fn round_verdict_reports_the_open_round_the_dashboard_reads() {
    let item = ITEM.parse().unwrap();
    let round = span_review_requested(
        "2026-12-10T10:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        "abc1234d",
        "ada",
        "r1-abc1234d",
    );
    // With no decision recorded, the round is undecided.
    assert_eq!(
        merge_verdict(std::slice::from_ref(&round), Some(&rules())),
        GateVerdict::Block(BlockReason::NotApproved)
    );
    let approve = span_review_decision(
        "2026-12-10T11:00:00Z",
        &item,
        "3fa9c1e2b7d0",
        Decision::Approve,
        "ada",
        "r1-abc1234d",
    );
    assert_eq!(
        merge_verdict(&[round, approve], Some(&rules())),
        GateVerdict::Allow
    );
    let _ = Value::Null; // the json import anchors the row shapes above
}

// ── the publish gate (issue #237) ─────────────────────────────────────────

/// The reviewed commit of an item: the newest `verdict` span's SHA — the
/// exact commit the verifier judged — with the newest `ci_completed`
/// fact as the fallback while no verdict exists yet.
#[test]
fn reviewed_sha_reads_the_newest_verdict_then_the_newest_ci_fact() {
    let item = ITEM.parse().unwrap();
    assert_eq!(reviewed_sha(&[], &item), None, "no evidence, no answer");

    let ci_only = vec![
        span(
            "2026-12-10T09:00:00Z",
            "ci_completed",
            json!({"sha": "aaa111"}),
        ),
        span(
            "2026-12-10T10:00:00Z",
            "ci_completed",
            json!({"sha": "bbb222"}),
        ),
    ];
    assert_eq!(
        reviewed_sha(&ci_only, &item),
        Some(String::from("bbb222")),
        "no verdict yet: the newest CI fact is the best known cover"
    );

    let with_verdict = vec![
        span(
            "2026-12-10T09:00:00Z",
            "ci_completed",
            json!({"sha": "bbb222"}),
        ),
        verdict("2026-12-10T10:00:00Z", "aaa111", "pass"),
    ];
    assert_eq!(
        reviewed_sha(&with_verdict, &item),
        Some(String::from("aaa111")),
        "a verdict outranks CI: the verifier's judged commit comes first"
    );
}

/// A verdict without a readable sha is skipped (the CI fallback holds),
/// and another item's evidence never answers for this one.
#[test]
fn reviewed_sha_skips_unreadable_and_foreign_evidence() {
    let item: ItemRef = ITEM.parse().unwrap();
    // This item's own evidence: a sha-less verdict (nothing to read),
    // then its CI fact — the fallback answers.
    let ours = vec![
        span(
            "2026-12-10T09:00:00Z",
            "verdict",
            json!({"overall": "pass"}),
        ),
        span(
            "2026-12-10T09:50:00Z",
            "ci_completed",
            json!({"sha": "ccc333"}),
        ),
    ]
    .into_iter()
    .map(|mut span| {
        span.item = Some(item.clone());
        span
    })
    .collect::<Vec<_>>();
    assert_eq!(
        reviewed_sha(&ours, &item),
        Some(String::from("ccc333")),
        "the sha-less verdict is skipped; the CI fact answers"
    );

    // Another item's verdict (and its CI) never answers for ITEM —
    // the `span` fixture stamps ITEM, so the foreign rows carry #8.
    let other: ItemRef = "octo/sp#8".parse().unwrap();
    let foreign = vec![verdict("2026-12-10T09:30:00Z", "zzz999", "pass")]
        .into_iter()
        .map(|mut span| {
            span.item = Some(other.clone());
            span
        })
        .collect::<Vec<_>>();
    assert_eq!(reviewed_sha(&foreign, &item), None);
}

/// The unpublished-status park reads only the gate's own note, only on
/// the newest cycle: a later verdict clears the hold, a different park
/// note never matches, and a foreign-source parked span is no gate
/// record.
#[test]
fn status_publish_parked_reads_its_own_note_and_only_the_newest_cycle() {
    let item = ITEM.parse().unwrap();
    let park = |ts: &str, note: &str, source: &str| Span {
        source: source.into(),
        ..span(ts, "parked", json!({"sha": "aaa111", "note": note}))
    };
    let held = vec![
        verdict("2026-12-10T09:00:00Z", "aaa111", "pass"),
        park("2026-12-10T10:00:00Z", VERIFY_STATUS_UNPUBLISHED, SOURCE),
    ];
    assert!(
        status_publish_parked(&held, &item),
        "the newest cycle ended with the verdict's status unpublished"
    );

    let cleared = vec![
        park("2026-12-10T10:00:00Z", VERIFY_STATUS_UNPUBLISHED, SOURCE),
        verdict("2026-12-10T11:00:00Z", "aaa111", "pass"),
    ];
    assert!(
        !status_publish_parked(&cleared, &item),
        "the next cycle's verdict clears the hold"
    );

    let other_note = vec![park("2026-12-10T10:00:00Z", VERIFIER_UNAVAILABLE, SOURCE)];
    assert!(
        !status_publish_parked(&other_note, &item),
        "a different park (verifier unavailable) is the #29 hold, not this one"
    );

    let spoofed = vec![park(
        "2026-12-10T10:00:00Z",
        VERIFY_STATUS_UNPUBLISHED,
        "daemon",
    )];
    assert!(
        !status_publish_parked(&spoofed, &item),
        "a foreign-source parked span is never the gate's hold"
    );
}

/// The merge gate of #237: judged on the SHA the verifier *reviewed* —
/// not the live head the CI happened to cover last — and blocked while
/// the verdict's status write is parked unpublished.
#[test]
fn merge_gate_judges_the_reviewed_sha_and_the_published_status() {
    let item = ITEM.parse().unwrap();
    // The stale-verdict hole (the issue's scenario): the verifier passed
    // `aaa111`, a push landed `bbb222`, and the builder-side CI covered
    // `bbb222` — the old `(ci_completed, head)` pair allowed the merge
    // of a commit no verifier ever judged.
    let stale = vec![
        span(
            "2026-12-10T09:00:00Z",
            "pr_opened",
            json!({"pr": 5, "sha": "aaa111"}),
        ),
        span(
            "2026-12-10T10:00:00Z",
            "ci_completed",
            json!({"pr": 5, "sha": "bbb222", "conclusion": "success"}),
        ),
        verdict("2026-12-10T09:30:00Z", "aaa111", "pass"),
    ];
    assert_eq!(
        merge_gate(&stale, &item, None, Some("bbb222")),
        GateVerdict::Block(BlockReason::CommitDiverged),
        "the head moved past the reviewed SHA: no unreviewed output lands"
    );

    // The fix's other half: the verdict is of the head, but its status
    // write was refused and the item sits parked — no published
    // `spiral/verify` status, no merge.
    let unpublished = vec![
        verdict("2026-12-10T10:00:00Z", "aaa111", "pass"),
        span(
            "2026-12-10T11:00:00Z",
            "parked",
            json!({"sha": "aaa111", "note": VERIFY_STATUS_UNPUBLISHED}),
        ),
    ];
    assert_eq!(
        merge_gate(&unpublished, &item, None, Some("aaa111")),
        GateVerdict::Block(BlockReason::Unpublished),
        "a verdict whose status never went out holds the merge too"
    );

    // The reviewed SHA matches the merge candidate, nothing parked: the
    // merge passes (rules None here — the review verdict layers on top).
    let aligned = vec![verdict("2026-12-10T10:00:00Z", "aaa111", "pass")];
    assert_eq!(
        merge_gate(&aligned, &item, None, Some("aaa111")),
        GateVerdict::Allow
    );
}

/// The unpublished reason serialises for the spans and the board.
#[test]
fn unpublished_reason_serialises() {
    assert_eq!(
        BlockReason::Unpublished.as_str(),
        "verify_status_unpublished"
    );
}
