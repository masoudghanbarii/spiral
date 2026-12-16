//! spiral_core::review_history — the review-history reconciliation
//! (issue #204). Webhook-delivered review events cannot be trusted as the
//! sole source of truth for a pull request's reviewer state: a review can
//! be deleted, dismissed, or simply not returned by a lookup, and a stale
//! recorded `CHANGES_REQUESTED` / `DISMISSED` fact must never permanently
//! block verification of a newer, valid approval. The authoritative
//! reviewer decision comes from the pull request's fetched review history,
//! *paginated in ascending submission order* — the API's own order, never
//! webhook arrival order (which is arbitrary and can invert the actual
//! decision sequence).
//!
//! The moving parts (all pure: data-in, data-out; the I/O lives in the
//! `spiral-exec` adapters):
//!
//!   - [`ReviewSubmission`], one review of the fetched history: reviewer,
//!     state (gh's lowercase vocabulary), submission id and submission
//!     time.
//!   - [`fold_submissions`], the fold over the fetched history: reviews
//!     are ordered by submission id ascending, the latest submission per
//!     reviewer wins, and the aggregate decision reads `approved` only
//!     when the history supports an approval (a standing request from any
//!     reviewer vetoes it).
//!   - [`reconcile`], the hint reconciliation (issue #204 pitfall 2):
//!     recorded review events are hints only. A hint the fetched history
//!     does not corroborate is stale — dropped, never a veto. A vanished
//!     event can therefore never block an approval the history supports.
//!   - [`ReviewFold::unknown`], the authoritative no-information result of
//!     a failed lookup (a 404, a killed call, any read failure): the
//!     decision is unknown — never an approval, never a block — and the
//!     callers route it to the existing retry/park path.
//!   - [`span_review_snapshot`], the snapshot as a span on the work item's
//!     trace (source `spiral`, stage Verify): PR number, the folded
//!     decision, the latest submission per reviewer, the run that
//!     collected it and the count of dropped hints — the state fold's
//!     reviewer-decision input ([`crate::state::ItemView::
//!     reviewer_decision`]).
//!   - [`reconcile_spans`], the gate's corroboration step over one item's
//!     spans: negative review-gate records (rejected / dismissed) that a
//!     *fresher* fetched history does not corroborate are dropped before
//!     the merge gate folds its verdict — and a failed lookup's unknown
//!     snapshot corroborates nothing.
//!
//! Like the whole core: no I/O, no clock — time is a parameter.

use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

// ------------------------------------------------------------- constants

/// The span kind of a collected review snapshot (issue #204).
pub const REVIEW_SNAPSHOT: &str = "review_snapshot";

/// The snapshot decision: the fetched history supports an approval.
pub const APPROVED: &str = "approved";
/// The snapshot decision: a reviewer's latest submission asks for changes.
pub const CHANGES_REQUESTED: &str = "changes_requested";
/// The snapshot decision: no reviewer stands either way (no reviews, or
/// only comments and dismissals).
pub const NO_DECISION: &str = "none";
/// The snapshot decision of a failed lookup (never approval, never block).
pub const UNKNOWN: &str = "unknown";

/// gh's review state: an existing review was dismissed (the recorded
/// `review_dismissed` hint's corroborating word).
pub const DISMISSED: &str = "dismissed";

/// The span source every snapshot spans (the same `spiral` source the
/// review gate's records carry).
pub const SOURCE: &str = "spiral";

// ---------------------------------------------------------------- history

/// One review of a pull request's fetched history (issue #204): gh's
/// lowercased state, the reviewer's login, the submission id (the API's
/// ascending order) and the submission time as gh reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSubmission {
    /// The reviewer's login (empty when the API carries none).
    pub reviewer: String,
    /// gh's lowercase review state (`approved`, `changes_requested`,
    /// `dismissed`, `commented`, …).
    pub state: String,
    /// The review's id on GitHub — the submission order.
    pub submission: u64,
    /// When the review was submitted (RFC 3339, as gh reported it; empty
    /// when unreported).
    pub submitted_at: String,
}

impl ReviewSubmission {
    /// One review from the API's JSON shape the way a test names it.
    pub fn new(reviewer: impl Into<String>, state: impl Into<String>, submission: u64) -> Self {
        ReviewSubmission {
            reviewer: reviewer.into(),
            state: state.into(),
            submission,
            submitted_at: String::new(),
        }
    }
}

/// One reviewer's latest submission after the fold: the authoritative
/// word the history carries about that reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerLatest {
    /// The reviewer's login.
    pub reviewer: String,
    /// gh's lowercase review state.
    pub state: String,
    /// The submission id that produced the state.
    pub submission: u64,
}

/// One recorded review decision folded as a hint (issue #204): the
/// locally recorded (webhook-or-ledger) spelling of what a reviewer last
/// did. Hints corroborate or go stale; they never create decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewHint {
    /// The reviewer's login.
    pub reviewer: String,
    /// The hint's lowercase state (`changes_requested`, `dismissed`).
    pub state: String,
}

/// `true` when the count is zero — the fold's serialisation omits an
/// empty drop count (a `0` reads back from the default).
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// The fold over a pull request's fetched review history (issue #204):
/// the aggregate decision, the latest submission per reviewer and the
/// hints reconciliation dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFold {
    /// `approved` | `changes_requested` | `none` | `unknown` — the
    /// authoritative reviewer decision, derived from the fetched history
    /// in submission order.
    pub decision: String,
    /// The latest submission per reviewer, in the history's order.
    pub latest: Vec<ReviewerLatest>,
    /// How many recorded hints the reconciliation dropped as stale.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_hints: usize,
}

impl ReviewFold {
    /// The fold of a failed lookup (a 404, any read failure): the
    /// decision is unknown. It confirms nothing — never an approval,
    /// never a block — and corroborates no hint.
    pub fn unknown() -> ReviewFold {
        ReviewFold {
            decision: UNKNOWN.to_string(),
            latest: Vec::new(),
            dropped_hints: 0,
        }
    }

    /// `true` when no fetch failure stands this decision against: an
    /// unknown fold is a failed lookup, never evidence.
    pub fn known(&self) -> bool {
        self.decision != UNKNOWN
    }

    /// The latest word the fold carries about `reviewer`.
    pub fn latest_of(&self, reviewer: &str) -> Option<&ReviewerLatest> {
        self.latest
            .iter()
            .find(|entry| entry.reviewer.eq_ignore_ascii_case(reviewer.trim()))
    }
}

/// The aggregate decision ([`APPROVED`] | [`CHANGES_REQUESTED`] |
/// [`NO_DECISION`]) of the latest submissions ([`ReviewFold::latest`]):
/// an approval the history supports — at least one reviewer's latest
/// submission approves, and no reviewer's latest submission stands a
/// request — names the decision; a standing request is the other named
/// state; everything else is none.
pub fn aggregate(latest: &[ReviewerLatest]) -> String {
    let mut approved = false;
    let mut request = false;
    for entry in latest {
        match entry.state.as_str() {
            "approved" => approved = true,
            "changes_requested" => request = true,
            _ => {}
        }
    }
    if approved && !request {
        APPROVED.to_string()
    } else if request {
        CHANGES_REQUESTED.to_string()
    } else {
        NO_DECISION.to_string()
    }
}

/// Fold a pull request's fetched review history into one authoritative
/// decision (issue #204): the submissions are ordered by submission id
/// ascending — the paginated history's own order, never webhook arrival
/// order — and the latest submission per reviewer wins the fold. The
/// aggregate reads the survivors ([`aggregate`]). An unknown-state
/// submission (`PENDING` and friends) can never win an approval.
pub fn fold_submissions(submissions: &[ReviewSubmission]) -> ReviewFold {
    // Ascending submission order, stably: the id is the API's submission
    // order, so a caller's arbitrary arrival order folds identically.
    let mut ordered: Vec<&ReviewSubmission> = submissions.iter().collect();
    ordered.sort_by_key(|submission| submission.submission);
    let mut latest: Vec<ReviewerLatest> = Vec::new();
    for submission in ordered {
        if submission.state.eq_ignore_ascii_case("pending") {
            continue;
        }
        // Latest submission per reviewer wins (same login, any case).
        if let Some(slot) = latest.iter_mut().find(|entry| {
            entry
                .reviewer
                .eq_ignore_ascii_case(submission.reviewer.trim())
        }) {
            slot.state = submission.state.clone();
            slot.submission = submission.submission;
        } else {
            latest.push(ReviewerLatest {
                reviewer: submission.reviewer.clone(),
                state: submission.state.clone(),
                submission: submission.submission,
            });
        }
    }
    ReviewFold {
        decision: aggregate(&latest),
        latest,
        dropped_hints: 0,
    }
}

/// Reconcile the recorded hints against a fetched fold (issue #204): a
/// hint is stale when the fold's latest word about its reviewer is not
/// the hint's own state — the recorded event no longer appears in the
/// history, so it is dropped, never a veto, never an approval. An unknown
/// fold (a failed lookup) corroborates nothing: no hint is dropped on it.
pub fn reconcile(folded: &ReviewFold, hints: &[ReviewHint]) -> ReviewFold {
    let mut folded = folded.clone();
    if !folded.known() {
        return folded;
    }
    folded.dropped_hints = hints
        .iter()
        .filter(|hint| {
            folded
                .latest_of(&hint.reviewer)
                .is_none_or(|entry| !entry.state.eq_ignore_ascii_case(&hint.state))
        })
        .count();
    folded
}

// ----------------------------------------------------------------- spans

/// The [`REVIEW_SNAPSHOT`] span of one collected fold (issue #204): source
/// [`SOURCE`], stage Verify, `attrs.pr` `attrs.decision` `attrs.reviewers`
/// (the latest submission per reviewer) `attrs.run` (the collecting run,
/// when one exists) `attrs.hints_dropped`. The span's `ts` is the
/// fetched-at. The id folds the fold's content, so an unchanged history
/// re-appended lands once (the store drops repeats by id).
pub fn span_review_snapshot(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    pr: u64,
    run: Option<u64>,
    folded: &ReviewFold,
) -> Span {
    let reviewers: Vec<Value> = folded
        .latest
        .iter()
        .map(|entry| {
            json!({
                "reviewer": entry.reviewer,
                "state": entry.state,
                "submission": entry.submission,
            })
        })
        .collect();
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(pr));
    attrs.insert("decision".into(), json!(folded.decision));
    attrs.insert("reviewers".into(), Value::Array(reviewers));
    if let Some(run) = run {
        attrs.insert("run".into(), json!(run));
    }
    attrs.insert("hints_dropped".into(), json!(folded.dropped_hints));
    Span::new(
        span_id(SOURCE, &id_seed(item, pr, folded)),
        ts.to_string(),
        Some(item.clone()),
        run,
        Stage::Verify,
        REVIEW_SNAPSHOT,
        SOURCE,
        factory_version,
        attrs,
    )
}

/// The snapshot's id seed: item, PR and the fold's content — the same
/// history read twice lands once.
fn id_seed(item: &ItemRef, pr: u64, folded: &ReviewFold) -> String {
    let content = folded
        .latest
        .iter()
        .map(|entry| format!("{}:{}:{}", entry.reviewer, entry.state, entry.submission))
        .collect::<Vec<_>>()
        .join("|");
    format!("review_snapshot:{item}:{pr}:{}:{content}", folded.decision)
}

/// The [`ReviewFold`] a [`REVIEW_SNAPSHOT`] span carries (`None` for any
/// other kind or source): the decision, the latest submissions and the
/// dropped-hint count, read back from the attrs.
pub fn fold_from_span(span: &Span) -> Option<ReviewFold> {
    if span.source != SOURCE || span.kind != REVIEW_SNAPSHOT {
        return None;
    }
    let decision = span.attrs.get("decision")?.as_str()?.to_string();
    let latest: Vec<ReviewerLatest> = span
        .attrs
        .get("reviewers")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    Some(ReviewerLatest {
                        reviewer: entry.get("reviewer")?.as_str()?.to_string(),
                        state: entry.get("state")?.as_str()?.to_string(),
                        submission: entry.get("submission")?.as_u64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let dropped_hints = span
        .attrs
        .get("hints_dropped")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    Some(ReviewFold {
        decision,
        latest,
        dropped_hints,
    })
}

/// The newest known-decision snapshot ([`fold_from_span`] without
/// [`UNKNOWN`]) in `spans` order — the fold the gate corroborates from.
/// A failed lookup's unknown snapshot corroborates nothing, and no
/// snapshot at all leaves the recorded state exactly as it is.
fn newest_known_snapshot(spans: &[Span]) -> Option<((usize, &Span), ReviewFold)> {
    let mut best: Option<((usize, &Span), ReviewFold)> = None;
    for (index, span) in spans.iter().enumerate() {
        let Some(folded) = fold_from_span(span) else {
            continue;
        };
        if !folded.known() {
            continue;
        }
        // The freshest read: same ts key later in the append order wins;
        // an unusable ts only fills an empty slot.
        let newer = match &best {
            None => true,
            Some(((best_index, best_span), _)) => {
                let _ = best_index;
                match (span.ts_key(), best_span.ts_key()) {
                    (Some(key), Some(prev)) => key >= prev,
                    (Some(_), None) => true,
                    (None, _) => false,
                }
            }
        };
        if newer {
            best = Some(((index, span), folded));
        }
    }
    best
}

/// The negative review-gate kinds the corroboration reads: the recorded
/// vetoes a fresher history may contradict.
const NEGATIVE_KINDS: [(&str, &str); 2] = [
    // (span kind, the fold state that would corroborate it)
    (crate::review::REVIEW_REJECTED, "changes_requested"),
    (crate::review::REVIEW_DISMISSED, "dismissed"),
];

/// Reconcile one item's spans for the gate (issue #204 at the merge gate):
/// negative review-gate records — `review_rejected` / `review_dismissed`
/// from [`SOURCE`] — that the newest known snapshot does *not* corroborate
/// are stale: dropped from the returned spans, never a veto of an approval
/// the fetched history supports. A record must also be older than the
/// snapshot that refutes it (a fetch that ran before the record cannot see
/// it, so it corroborates nothing either way); that is the ts-key order.
/// Everything else rides unchanged; with no snapshot on the trace (or a
/// failed lookup's unknown one) the spans come back exactly as they went
/// in.
///
/// Only negative records are ever dropped: corroboration removes vanished
/// vetoes, it cannot fabricate an approval. The returned pair carries the
/// reconciled spans (same order) and the count of drops.
pub fn reconcile_spans(spans: &[Span]) -> (Vec<Span>, usize) {
    let Some(((snapshot_index, _), folded)) = newest_known_snapshot(spans) else {
        return (spans.to_vec(), 0);
    };
    let mut kept = Vec::with_capacity(spans.len());
    let mut dropped = 0;
    for (index, span) in spans.iter().enumerate() {
        if stale_negative(span, &folded)
            // The fold's fetch ran after the record landed (ts order; a
            // fetch that ran before the record cannot see it, so it
            // corroborates nothing either way — never a drop).
            && index < snapshot_index
            && ts_older_than(span, &spans[snapshot_index])
        {
            dropped += 1;
            continue;
        }
        kept.push(span.clone());
    }
    (kept, dropped)
}

/// Whether a review-decision span is a stale negative per `folded`: a
/// [`SOURCE`]-sourcing `review_rejected` / `review_dismissed` record whose
/// reviewer's latest fetched word is not the record's own state — the
/// recorded event no longer appears in the history.
fn stale_negative(span: &Span, folded: &ReviewFold) -> bool {
    if span.source != SOURCE {
        return false;
    }
    let Some((_, state)) = NEGATIVE_KINDS.iter().find(|(kind, _)| span.kind == *kind) else {
        return false;
    };
    let Some(reviewer) = span.attrs.get("reviewer").and_then(Value::as_str) else {
        return false;
    };
    folded
        .latest_of(reviewer)
        .is_none_or(|entry| !entry.state.eq_ignore_ascii_case(state))
}

/// `true` when `later`'s ts sorts after `earlier`'s (an unusable ts is
/// never after).
fn ts_older_than(earlier: &Span, later: &Span) -> bool {
    match (earlier.ts_key(), later.ts_key()) {
        (Some(old), Some(new)) => old < new,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{span_review_decision, span_review_requested};

    const ITEM: &str = "octo/sp#9";

    fn item() -> ItemRef {
        match ITEM.parse() {
            Ok(parsed) => parsed,
            Err(err) => panic!("a valid item ref: {err}"),
        }
    }

    fn sub(reviewer: &str, state: &str, submission: u64) -> ReviewSubmission {
        ReviewSubmission::new(reviewer, state, submission)
    }

    fn snapshot(ts: &str, fold: &ReviewFold, pr: u64) -> Span {
        span_review_snapshot(ts, &item(), "fac0", pr, None, fold)
    }

    fn decision_span(kind: &str, reviewer: &str, ts: &str) -> Span {
        let decision = match kind {
            crate::review::REVIEW_APPROVED => crate::review::Decision::Approve,
            crate::review::REVIEW_REJECTED => crate::review::Decision::Reject,
            _ => crate::review::Decision::Dismiss,
        };
        assert_eq!(decision.span_kind(), kind, "the kind matches the decision");
        span_review_decision(ts, &item(), "fac0", decision, reviewer, "tok")
    }

    // ------------------------------------------------- fold_submissions

    #[test]
    fn latest_submission_per_reviewer_wins_the_fold() {
        let folded = fold_submissions(&[
            sub("maya", "changes_requested", 1),
            sub("maya", "approved", 7),
            sub("sam", "commented", 4),
        ]);
        assert_eq!(folded.decision, APPROVED);
        assert_eq!(folded.latest.len(), 2);
        assert_eq!(
            folded.latest_of("maya").map(|e| e.state.as_str()),
            Some("approved")
        );
        assert_eq!(folded.latest_of("maya").map(|e| e.submission), Some(7));
        assert_eq!(
            folded.latest_of("SAM").map(|e| e.state.as_str()),
            Some("commented")
        );
    }

    #[test]
    fn a_standing_request_from_any_reviewer_vetoes_the_approval() {
        let folded = fold_submissions(&[
            sub("maya", "approved", 1),
            sub("sam", "changes_requested", 5),
        ]);
        assert_eq!(folded.decision, CHANGES_REQUESTED);
        // The other direction, arrival irrelevant (regression 2: webhook
        // arrival order invariance — submission order, ascending, wins).
        let shuffled = fold_submissions(&[
            sub("sam", "changes_requested", 5),
            sub("maya", "approved", 1),
        ]);
        assert_eq!(shuffled.decision, CHANGES_REQUESTED);
        // And the stale rejection can never outlive a newer approval
        // (regression 1 at the fold: the submission id orders the fold,
        // the arrival order does not).
        let later_approval = fold_submissions(&[
            sub("sam", "changes_requested", 3),
            sub("sam", "approved", 9),
        ]);
        assert_eq!(later_approval.decision, APPROVED);
    }

    #[test]
    fn no_reviews_fold_to_none_and_a_pending_can_never_approve() {
        assert_eq!(fold_submissions(&[]).decision, NO_DECISION);
        assert_eq!(
            fold_submissions(&[sub("maya", "commented", 2)]).decision,
            NO_DECISION
        );
        assert_eq!(
            fold_submissions(&[sub("maya", "dismissed", 2)]).decision,
            NO_DECISION
        );
        let pending = fold_submissions(&[sub("maya", "PENDING", 2), sub("maya", "approved", 6)]);
        assert_eq!(
            pending.decision, APPROVED,
            "the pending never wins, the real one does"
        );
        let pending_only = fold_submissions(&[sub("maya", "PENDING", 2)]);
        assert_eq!(
            pending_only.decision, NO_DECISION,
            "a pending alone approves nothing"
        );
    }

    // ------------------------------------------------------- reconcile

    #[test]
    fn a_hint_the_history_does_not_corroborate_is_dropped() {
        let folded = reconcile(
            &fold_submissions(&[sub("maya", "approved", 7)]),
            &[ReviewHint {
                reviewer: "maya".into(),
                state: "changes_requested".into(),
            }],
        );
        assert_eq!(folded.decision, APPROVED);
        assert_eq!(folded.dropped_hints, 1, "the stale recorded veto went");
    }

    #[test]
    fn a_hint_the_history_corroborates_stays_and_an_unknown_drops_nothing() {
        let kept = reconcile(
            &fold_submissions(&[sub("maya", "changes_requested", 7)]),
            &[ReviewHint {
                reviewer: "maya".into(),
                state: "changes_requested".into(),
            }],
        );
        assert_eq!(kept.dropped_hints, 0);
        // Regression 3's fold half: a failed lookup folds unknown.
        assert_eq!(ReviewFold::unknown().decision, UNKNOWN);
        let unknown = reconcile(
            &ReviewFold::unknown(),
            &[ReviewHint {
                reviewer: "maya".into(),
                state: "changes_requested".into(),
            }],
        );
        assert_eq!(
            unknown.dropped_hints, 0,
            "an unknown corroborates nothing: no drop"
        );
        assert!(!unknown.known());
    }

    // -------------------------------------------------- snapshot spans

    #[test]
    fn a_snapshot_span_round_trips_through_the_fold_reader() {
        let fold = reconcile(
            &fold_submissions(&[sub("maya", "approved", 7)]),
            &[ReviewHint {
                reviewer: "maya".into(),
                state: "changes_requested".into(),
            }],
        );
        let span = snapshot("2026-12-16T10:00:00Z", &fold, 12);
        assert_eq!(span.source, SOURCE);
        assert_eq!(span.kind, REVIEW_SNAPSHOT);
        assert_eq!(span.stage, crate::span::Stage::Verify);
        assert_eq!(
            span.attrs.get("pr").and_then(serde_json::Value::as_u64),
            Some(12)
        );
        let read = match fold_from_span(&span) {
            Some(read) => read,
            None => panic!("the snapshot reads back"),
        };
        assert_eq!(read, fold);
        assert_eq!(read.decision, APPROVED);
        assert_eq!(read.dropped_hints, 1);
        // A repeat of the same history is the same span id: the store
        // drops it, a changed history lands once more.
        assert_eq!(snapshot("2026-12-16T11:00:00Z", &fold, 12).id, span.id);
        let changed = snapshot(
            "2026-12-16T11:00:00Z",
            &fold_submissions(&[sub("maya", "approved", 8)]),
            12,
        );
        assert_ne!(changed.id, span.id);
    }

    #[test]
    fn an_other_sourced_or_other_kind_span_reads_no_fold() {
        let fold = fold_submissions(&[sub("maya", "approved", 7)]);
        let mut span = snapshot("2026-12-16T10:00:00Z", &fold, 12);
        span.source = "agent".into();
        assert!(fold_from_span(&span).is_none(), "a foreign source is inert");
        span.source = SOURCE.into();
        span.kind = "verdict".into();
        assert!(fold_from_span(&span).is_none());
    }

    // ------------------------------------------------- reconcile_spans

    fn round(ts: &str) -> Span {
        span_review_requested(ts, &item(), "fac0", "abc0123", "maya", "tok")
    }

    fn fold_with(subs: &[ReviewSubmission]) -> ReviewFold {
        fold_submissions(subs)
    }

    #[test]
    fn a_stale_recorded_rejection_the_history_contradicts_is_reconciled_out() {
        // Regression 1, end to end: the recorded rejection said veto (and
        // closed the round, superseding everything of the token), the
        // fetched submission-ordered history says the reviewer's latest
        // word is approval — the record goes, the approval recorded after
        // it stands, the gate allows.
        let spans = vec![
            round("2026-12-16T09:00:00Z"),
            decision_span(
                crate::review::REVIEW_REJECTED,
                "maya",
                "2026-12-16T09:30:00Z",
            ),
            decision_span(
                crate::review::REVIEW_APPROVED,
                "maya",
                "2026-12-16T09:45:00Z",
            ),
            snapshot(
                "2026-12-16T10:00:00Z",
                &fold_with(&[sub("maya", "approved", 7)]),
                12,
            ),
        ];
        let (reconciled, dropped) = reconcile_spans(&spans);
        assert_eq!(dropped, 1);
        assert!(
            reconciled
                .iter()
                .all(|span| span.kind != crate::review::REVIEW_REJECTED),
            "the stale veto left the gate's spans"
        );
        assert_eq!(reconciled.len(), 3, "the round, the approval, the snapshot");
        // The gate's verdict on the reconciled spans: the approval of the
        // round's token is live — allowed, never blocked by the record
        // the history refutes.
        let rules = crate::review::ReviewRules {
            reviewers: vec!["maya".into()],
            write_users: vec!["maya".into()],
        };
        assert_eq!(
            crate::review::merge_verdict(&reconciled, Some(&rules)),
            crate::review::Verdict::Allow
        );
        // The unreconciled spans block the same gate: the recorded veto
        // closed the round — exactly the web-hint veto the issue bans.
        assert_ne!(
            crate::review::merge_verdict(&spans, Some(&rules)),
            crate::review::Verdict::Allow
        );
    }

    #[test]
    fn a_recorded_veto_the_history_still_stands_by_is_kept() {
        let spans = vec![
            round("2026-12-16T09:00:00Z"),
            decision_span(
                crate::review::REVIEW_REJECTED,
                "maya",
                "2026-12-16T09:30:00Z",
            ),
            snapshot(
                "2026-12-16T10:00:00Z",
                &fold_with(&[sub("maya", "changes_requested", 9)]),
                12,
            ),
        ];
        let (reconciled, dropped) = reconcile_spans(&spans);
        assert_eq!(dropped, 0);
        assert_eq!(reconciled.len(), 3);
    }

    #[test]
    fn no_snapshot_or_an_unknown_snapshot_corroborates_nothing() {
        let with_none = vec![
            round("2026-12-16T09:00:00Z"),
            decision_span(
                crate::review::REVIEW_DISMISSED,
                "maya",
                "2026-12-16T09:30:00Z",
            ),
        ];
        let (reconciled, dropped) = reconcile_spans(&with_none);
        assert_eq!(dropped, 0);
        assert_eq!(reconciled.len(), 2, "no snapshot: the spans ride whole");
        // A failed lookup's unknown snapshot is never evidence.
        let with_unknown = vec![
            decision_span(
                crate::review::REVIEW_REJECTED,
                "maya",
                "2026-12-16T09:30:00Z",
            ),
            snapshot("2026-12-16T10:00:00Z", &ReviewFold::unknown(), 12),
        ];
        let (reconciled, dropped) = reconcile_spans(&with_unknown);
        assert_eq!(dropped, 0);
        assert_eq!(reconciled.len(), 2);
    }

    #[test]
    fn a_record_newer_than_the_fetched_snapshot_is_never_dropped() {
        // The fetch ran before the record landed: it cannot see the
        // record, so it corroborates nothing — the record stays (a fresh
        // fetch will judge it).
        let spans = vec![
            snapshot(
                "2026-12-16T10:00:00Z",
                &fold_with(&[sub("maya", "approved", 7)]),
                12,
            ),
            decision_span(
                crate::review::REVIEW_REJECTED,
                "maya",
                "2026-12-16T11:00:00Z",
            ),
        ];
        let (reconciled, dropped) = reconcile_spans(&spans);
        assert_eq!(dropped, 0);
        assert_eq!(reconciled.len(), 2);
    }

    #[test]
    fn the_unknown_snapshot_record_is_inert_but_kept_in_the_span_list() {
        // Regression 3's record half: a failed lookup writes one unknown
        // snapshot (dedupes across repeats by id) and the gate never
        // treats it as either approval or block; the reconciliation
        // passes the record through untouched.
        let unknown_one = snapshot("2026-12-16T10:00:00Z", &ReviewFold::unknown(), 12);
        let unknown_repeat = snapshot("2026-12-16T11:00:00Z", &ReviewFold::unknown(), 12);
        assert_eq!(
            unknown_repeat.id, unknown_one.id,
            "an unchanged failure dedupes"
        );
        let spans = vec![unknown_repeat.clone()];
        let (reconciled, dropped) = reconcile_spans(&spans);
        assert_eq!(dropped, 0);
        assert_eq!(reconciled, vec![unknown_repeat]);
    }
}
