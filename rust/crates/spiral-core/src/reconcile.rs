//! spiral_core::reconcile - the task-lifecycle reconciliation layer (issue
//! #258). The factory's GitHub facts normally arrive driven by runs and
//! webhooks; whenever the two sides drift anyway - an event the host never
//! delivered, an approval the tracker never saw, a repository that went
//! away - this module is the pure half of the answer: given Spiral's
//! tracked rows and the host's authoritative reads, decide what the next
//! pass must record, bounded and idempotently, and never confuse a lost
//! read for a fact.
//!
//! The pieces:
//!
//!   - **PR reconciliation** - [`TrackedPr`], [`HostPr`], [`RowError`] and
//!     [`reconcile_prs`]: every tracked open-PR row is read back from the
//!     host; a merged one records the merge, a closed one records the
//!     close, and an **unreachable** one (a deleted repository or pull
//!     request, a failed read) becomes an [`PrAction::Error`] - never a
//!     silent closure. Rows in terminal states are skipped (idempotent),
//!     the pass takes at most [`PR_RECONCILE_LIMIT`] rows (bounded), and
//!     the caller runs the pass under `spiral_store`'s refresh lock
//!     ([`crate::capabilities::RefreshLock`]'s file-backed twin) so
//!     concurrent replicas never double-process one pass.
//!   - **Review-event reconciliation** - [`HostReview`],
//!     [`host_review_verdict`], [`preexisting_decision`]: the host's
//!     review history is the authority read in **submission order**; a
//!     read that failed (GitHub can 404 reviews it once served) is
//!     [`HostReviewVerdict::Unknown`] - it never counts as an approval -
//!     and the newest deciding event stands, so a stale recorded event
//!     never blocks a newer valid approval from being recognized.
//!   - **Mergeability readiness** - [`readiness_from_merge_state`]: the
//!     visual indicator derives from the host's live mergeability, not
//!     from any recorded (per-force stale) state.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The I/O sits with the callers: `spiral-exec` reads the
//! host and appends the spans; the lock lives in `spiral-store`.

use crate::review::Decision;
use crate::span::{ItemRef, Span};
use crate::state::ItemState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ------------------------------------------------------------------ bounds

/// The most tracked open-PR rows one reconciliation pass reads (issue
/// #258: bounded - page and cap per run, so a large tracker cannot make
/// one pass unbounded). The rest is deferred to the next pass.
pub const PR_RECONCILE_LIMIT: usize = 25;

// -------------------------------------------------------- PR reconciliation

/// The state of one pull request on the Git host, as the reconciliation
/// read answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPrState {
    /// Open (or draft, or still running checks) - nothing new.
    Open,
    /// Closed unmerged - the merge will never come.
    Closed,
    /// Merged - the one fact a lost webhook can hide.
    Merged,
}

impl HostPrState {
    /// The parse of the host's state spelling (`open`, `closed`,
    /// `merged`); unknown spellings answer `None` - the row is left
    /// alone rather than guessed about.
    #[must_use]
    pub fn parse(text: &str) -> Option<HostPrState> {
        match text.trim().to_ascii_lowercase().as_str() {
            "open" => Some(HostPrState::Open),
            "closed" => Some(HostPrState::Closed),
            "merged" => Some(HostPrState::Merged),
            _ => None,
        }
    }

    /// The lowercase spelling spans carry.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HostPrState::Open => "open",
            HostPrState::Closed => "closed",
            HostPrState::Merged => "merged",
        }
    }
}

/// One pull request as the host's reconciliation read returned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPr {
    /// The pull request number.
    pub number: u64,
    /// The host's state.
    pub state: HostPrState,
    /// The head SHA, when the read carried one.
    pub head_sha: Option<String>,
    /// When the pull request merged, for merged ones.
    pub merged_at: Option<String>,
    /// When the pull request closed, for closed-unmerged ones.
    pub closed_at: Option<String>,
}

/// One tracked row: Spiral's record of an open pull request - the work
/// item, the number and the folded state the tracker currently holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedPr {
    /// The work item.
    pub item: ItemRef,
    /// The tracked pull request number.
    pub pr: u64,
    /// The item's folded state at planning time.
    pub state: ItemState,
}

/// Why one row's host read has no authoritative answer (issue #258: a
/// deleted repository or pull request, a failed read). **Never** a
/// closure: a row the host cannot answer for waits for a later pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowError {
    /// The read could not happen (network, auth, deleted repository) or
    /// the host answered it is gone.
    Unreachable(String),
}

/// What one row's reconciliation says (issue #258). `Error` rows are
/// reported, never transitioned; the others name the span the pass must
/// append (the pass stamps them with the host timestamps of the fact).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrAction {
    /// Nothing: the host says open, or the row was already settled.
    Keep,
    /// The host says merged: record the `pr_merged` fact.
    RecordMerge,
    /// The host says closed (unmerged): record the row's closure fact
    /// (the caller's close span) so the row settles terminal.
    RecordClose,
    /// The read could not be made authoritative: report, do not
    /// transition.
    Error(String),
}

/// The decision of one row against its host read (issue #258): the pure
/// core [`reconcile_prs`] walks.
pub fn row_decision(row: &TrackedPr, read: Result<HostPr, RowError>) -> PrAction {
    // A row past its merge is done: its spans already say so - skip,
    // idempotent (already-closed rows never reprocess).
    if !is_pr_candidate(Some(row.state)) {
        return PrAction::Keep;
    }
    let host = match read {
        Ok(host) => host,
        Err(RowError::Unreachable(reason)) => return PrAction::Error(reason),
    };
    if host.number != row.pr {
        return PrAction::Error(format!(
            "the host answered #{}, the tracker tracks #{}",
            host.number, row.pr
        ));
    }
    match host.state {
        // Open on both sides: nothing moved, append nothing (the pass's
        // repeats are dropped by span id anyway, but this keeps the row
        // out of the work entirely).
        HostPrState::Open => PrAction::Keep,
        // The fact a lost webhook hides: record the merge with the host
        // time of the merge, not the pass time.
        HostPrState::Merged => PrAction::RecordMerge,
        // Closed unmerged: the tracker keeps waiting for a merge that
        // will never come - record the close so the row settles.
        HostPrState::Closed => PrAction::RecordClose,
    }
}

/// Whether `state` is a state an open pull request can still move from
/// (the same candidate set the GitHub ingest applies): the terminal and
/// side-exit states are skipped, idempotent.
#[must_use]
pub fn is_pr_candidate(state: Option<ItemState>) -> bool {
    matches!(
        state,
        Some(
            ItemState::Building
                | ItemState::Verifying
                | ItemState::ReviewPending
                | ItemState::Seen
                | ItemState::Queued
        )
    )
}

/// The reconciliation of one pass (issue #258), in counts: what the pass
/// will record, what it could not answer, what was skipped as already
/// settled and what waits for the next pass (the per-pass cap).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrPlan {
    /// Rows the pass looked at (candidates within the cap).
    pub considered: usize,
    /// `RecordMerge` decisions.
    pub merges: usize,
    /// `RecordClose` decisions.
    pub closes: usize,
    /// Errors: rows the host could not answer authoritatively. They are
    /// counted, not transitioned - never closures.
    pub errors: usize,
    /// Terminal rows skipped before any read: the idempotency guard -
    /// an already-settled row is never reprocessed.
    pub already_terminal: usize,
    /// Candidate rows beyond [`PR_RECONCILE_LIMIT`], left to the next pass.
    pub deferred: usize,
    /// Candidate rows the host said are still open - nothing to record.
    pub still_open: usize,
}

/// Reconcile `rows` against the host through `read` (one host read per
/// row), bounded by `limit` rows per call. Terminal rows are skipped
/// without a read (idempotent); the first `limit` candidates are read
/// (the rest deferred, first come first served in `rows` order); an
/// unreachable read becomes an error on the plan, never a closure.
pub fn reconcile_prs(
    rows: &[TrackedPr],
    mut read: impl FnMut(&TrackedPr) -> Result<HostPr, RowError>,
    limit: usize,
) -> (PrPlan, Vec<(TrackedPr, PrAction)>) {
    let mut plan = PrPlan::default();
    let mut decisions = Vec::new();
    let mut candidates = 0usize;
    for row in rows {
        if !is_pr_candidate(Some(row.state)) {
            plan.already_terminal += 1;
            continue;
        }
        candidates += 1;
        if candidates > limit {
            plan.deferred += 1;
            continue;
        }
        plan.considered += 1;
        let action = row_decision(row, read(row));
        match &action {
            PrAction::Keep => plan.still_open += 1,
            PrAction::RecordMerge => plan.merges += 1,
            PrAction::RecordClose => plan.closes += 1,
            PrAction::Error(_) => plan.errors += 1,
        }
        decisions.push((row.clone(), action));
    }
    (plan, decisions)
}

// ------------------------------------------------------ review reconciliation

/// One review as the Git host's full history answers it (issue #258): a
/// review's deciding state, who cast it, and the submission time the
/// **host** ordered the events by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HostReview {
    /// The host's review id.
    pub id: String,
    /// The reviewer's login.
    pub reviewer: String,
    /// The review's state: `approved`, `changes_requested`,
    /// `dismissed`, `commented`.
    pub state: String,
    /// The submission time (RFC 3339), the host's own ordering.
    pub submitted_at: String,
}

/// The reconciled verdict of one pull request's review history (issue
/// #258): the newest deciding event, in submission order, by an
/// eligible human.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostReviewVerdict {
    /// The newest deciding event is an approval by a valid human
    /// reviewer: the attribution login.
    Approved(String),
    /// The newest deciding event refuses or closed: the host's word
    /// (`changes_requested`, `dismissed`, none deciding).
    NotApproved(&'static str),
    /// The host history could not be read (GitHub 404s reviews it once
    /// served, the call failed): **never** an approval - nothing stands
    /// on a lost read, the recorded trace keeps its say.
    Unknown,
}

/// The reconciled verdict of a host review history (issue #258). `host`
/// is `None` exactly when the read failed - the unknown verdict, and
/// never an approval. The reviews are ordered by **submission time** -
/// the host's own order, not the arrival order of the events a webhook
/// happened to deliver - and the newest deciding review by an eligible
/// human reviewer stands, so a stale recorded event cannot block a
/// newer valid approval: the recorded history is re-derived, not
/// accumulated.
///
/// `after` (a lower bound in the same RFC 3339 spelling) filters to
/// events submitted strictly after it - the events of the current
/// round; omit it to reconcile the whole history (the pre-existing
/// state's read at automation start).
pub fn host_review_verdict(
    host: Option<&[HostReview]>,
    rules: &crate::review::ReviewRules,
    after: Option<&str>,
) -> HostReviewVerdict {
    let Some(reviews) = host else {
        // A failed read is a lost read: the answer is "nothing
        // authoritative" - never an approval, ever (issue #258).
        return HostReviewVerdict::Unknown;
    };
    // Submission order: the host's timestamps, stable - ties keep the
    // list order (the host answered one order; the reconciliation never
    // invents a different one).
    let mut ordered: Vec<&HostReview> = reviews
        .iter()
        .filter(|review| {
            after
                .map(|bound| epoch_of(&review.submitted_at) > epoch_of(bound))
                .unwrap_or(true)
        })
        .collect();
    ordered.sort_by_key(|review| review_epoch(&review.submitted_at));
    let mut verdict = HostReviewVerdict::NotApproved("no_deciding_review");
    // The walk keeps the last deciding event of the filtered history:
    // non-deciding reviews (comments, bot casts) never overwrite.
    for review in ordered {
        if !rules.is_valid_reviewer(&review.reviewer) {
            // A bot or an outside login says nothing the gate can hear.
            continue;
        }
        match review.state.trim().to_ascii_lowercase().as_str() {
            "approved" => verdict = HostReviewVerdict::Approved(review.reviewer.clone()),
            "changes_requested" => verdict = HostReviewVerdict::NotApproved("changes_requested"),
            "dismissed" => verdict = HostReviewVerdict::NotApproved("dismissed"),
            // `commented` and unknown states do not decide.
            _ => {}
        }
    }
    verdict
}

/// The explicit decision automation start owes a pre-existing approval
/// (issue #258): when the automation initializes against a pull request
/// that already carries one, the eligible approval is **recorded as an
/// explicit decision** - never silently dropped, never taken as its own
/// record. `None`: pre-existing state, but of a non-approving kind (the
/// caller records nothing; the round opens and the gate waits on its
/// own terms).
pub fn preexisting_decision(
    host: Option<&[HostReview]>,
    rules: &crate::review::ReviewRules,
) -> Option<Decision> {
    match host_review_verdict(host, rules, None) {
        HostReviewVerdict::Approved(_) => Some(Decision::Approve),
        HostReviewVerdict::NotApproved(_) | HostReviewVerdict::Unknown => None,
    }
}

/// The reviewer a pre-existing approval name, when its reconciliation
/// says one stands (the caller stamps the recording span with it).
pub fn preexisting_reviewer(
    host: Option<&[HostReview]>,
    rules: &crate::review::ReviewRules,
) -> Option<String> {
    match host_review_verdict(host, rules, None) {
        HostReviewVerdict::Approved(reviewer) => Some(reviewer),
        _ => None,
    }
}

fn epoch_of(ts: &str) -> i64 {
    review_epoch(ts).unwrap_or(i64::MIN)
}

fn review_epoch(ts: &str) -> Option<i64> {
    crate::watch::ts_epoch(ts)
}

// ---------------------------------------------------------- mergeability

/// The visual readiness indicator (issue #258), derived from the host's
/// **live** mergeability - never from a recorded state, which is stale
/// the moment it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// Live mergeability says the merge would go through now.
    Ready,
    /// Live mergeability says it would not: the reason word.
    NotReady(&'static str),
    /// No live answer (the read carried nothing): an indicator may say
    /// "unknown", never "green".
    Unknown,
}

impl Readiness {
    /// The one word the listing carries: `ready`, `unknown`, or why not.
    pub fn word(self) -> &'static str {
        match self {
            Readiness::Ready => "ready",
            Readiness::NotReady(why) => why,
            Readiness::Unknown => "unknown",
        }
    }
}

/// The span the ingest pass writes when a pull request's head or
/// mergeability reads differently than last time (issue #5135).
pub const PR_OBSERVED: &str = "pr_observed";

/// A listing row's pull request summary (issue #5135): a cached hint, never
/// the live truth. `observed_at` is when this head and mergeability were
/// first read so. Without an observation, or once merged, mergeability is
/// `unknown`; the number is carried either way.
pub fn pr_summary(spans: &[Span], number: u64, head: Option<&str>) -> Value {
    let of = |kind: &str| {
        spans.iter().rev().find(|span| {
            span.kind == kind && span.attrs.get("pr").and_then(Value::as_u64) == Some(number)
        })
    };
    let seen = of(PR_OBSERVED);
    let attr = |key: &str| seen.and_then(|span| span.attrs.get(key)?.as_str());
    let mergeability = match of("pr_merged") {
        Some(_) => None,
        None => attr("mergeability"),
    };
    let mut summary = json!({
        "number": number,
        "mergeability": mergeability.unwrap_or("unknown"),
    });
    if let Some(head) = attr("sha").or(head) {
        summary["head_sha"] = json!(head);
    }
    if let Some(span) = seen {
        summary["observed_at"] = json!(span.ts);
    }
    summary
}

/// Derive the readiness from one live mergeability read (issue #258).
/// `checks_failed` is the pass's own rollup read - a failed check set
/// the host has not folded into its merge state yet still refuses the
/// indicator.
pub fn readiness_from_merge_state(
    mergeable: Option<bool>,
    merge_state: Option<&str>,
    checks_failed: bool,
) -> Readiness {
    if checks_failed {
        return Readiness::NotReady("checks_failed");
    }
    match (mergeable, merge_state) {
        (Some(false), _) => Readiness::NotReady("not_mergeable"),
        (Some(true), Some(state)) => match state.trim().to_ascii_lowercase().as_str() {
            "clean" => Readiness::Ready,
            "unstable" => Readiness::NotReady("checks_unstable"),
            "blocked" => Readiness::NotReady("blocked"),
            "dirty" => Readiness::NotReady("conflicts"),
            "draft" => Readiness::NotReady("draft"),
            "behind" => Readiness::NotReady("behind"),
            "unknown" => Readiness::Unknown,
            "has_hooks" => Readiness::NotReady("hooks"),
            _ => Readiness::Unknown,
        },
        (Some(true), None) => Readiness::Ready,
        _ => Readiness::Unknown,
    }
}

// ------------------------------------------------------------------ JSON

/// The plan as the pass's JSON report rides it.
pub fn plan_json(plan: &PrPlan) -> Value {
    json!({
        "considered": plan.considered,
        "merges": plan.merges,
        "closes": plan.closes,
        "errors": plan.errors,
        "already_terminal": plan.already_terminal,
        "deferred": plan.deferred,
        "still_open": plan.still_open,
    })
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(n: u64) -> ItemRef {
        ItemRef {
            owner: "octo".into(),
            repo: "app".into(),
            issue: n,
        }
    }

    fn row(issue: u64, pr: u64, state: ItemState) -> TrackedPr {
        TrackedPr {
            item: item(issue),
            pr,
            state,
        }
    }

    fn host_open(pr: u64) -> Result<HostPr, RowError> {
        Ok(HostPr {
            number: pr,
            state: HostPrState::Open,
            head_sha: Some("cafe".into()),
            merged_at: None,
            closed_at: None,
        })
    }

    fn host_merged(pr: u64) -> Result<HostPr, RowError> {
        Ok(HostPr {
            number: pr,
            state: HostPrState::Merged,
            head_sha: Some("cafe".into()),
            merged_at: Some("2026-12-13T10:00:00Z".into()),
            closed_at: None,
        })
    }

    fn host_closed(pr: u64) -> Result<HostPr, RowError> {
        Ok(HostPr {
            number: pr,
            state: HostPrState::Closed,
            head_sha: Some("cafe".into()),
            merged_at: None,
            closed_at: Some("2026-12-13T10:00:00Z".into()),
        })
    }

    fn rules() -> crate::review::ReviewRules {
        crate::review::ReviewRules {
            reviewers: vec!["masoudghanbarii".into()],
            write_users: vec!["masoudghanbarii".into()],
        }
    }

    fn review(id: &str, reviewer: &str, state: &str, at: &str) -> HostReview {
        HostReview {
            id: id.into(),
            reviewer: reviewer.into(),
            state: state.into(),
            submitted_at: at.into(),
        }
    }

    // --------------------------------------------------- PR reconcile

    #[test]
    fn a_merged_row_the_webhook_lost_will_record_the_merge() {
        let rows = vec![row(1, 10, ItemState::Verifying)];
        let (plan, decisions) = reconcile_prs(&rows, |_| host_merged(10), PR_RECONCILE_LIMIT);
        assert_eq!(plan.merges, 1);
        assert_eq!(plan.already_terminal, 0);
        assert_eq!(decisions, vec![(rows[0].clone(), PrAction::RecordMerge)]);
    }

    #[test]
    fn terminal_rows_are_skipped_unchanged_and_are_not_read() {
        // Merged, released, closed, failed: none of them is read (the
        // closure reads stay zero) - the idempotency guarantee.
        let rows = vec![
            row(1, 10, ItemState::Merged),
            row(2, 20, ItemState::Released),
            row(3, 30, ItemState::Closed),
            row(4, 40, ItemState::Failed),
            row(5, 50, ItemState::Verifying),
        ];
        let mut reads = 0usize;
        let (plan, decisions) = reconcile_prs(
            &rows,
            |r| {
                reads += 1;
                host_open(r.pr)
            },
            PR_RECONCILE_LIMIT,
        );
        assert_eq!(reads, 1, "only the verifying row is read");
        assert_eq!(plan.already_terminal, 4);
        assert_eq!(plan.considered, 1);
        assert_eq!(decisions.len(), 1);
        assert!(matches!(decisions[0].1, PrAction::Keep));
    }

    #[test]
    fn a_closing_row_that_cannot_be_read_is_an_error_not_a_closure() {
        // The deleted-repository case (issue #258): the read says the
        // row is unreachable. The plan records an error and NEVER a
        // close - the row waits for a later pass.
        let rows = vec![row(1, 10, ItemState::Verifying)];
        let (plan, decisions) = reconcile_prs(
            &rows,
            |_| Err(RowError::Unreachable("the repository is gone".into())),
            PR_RECONCILE_LIMIT,
        );
        assert_eq!(plan.errors, 1);
        assert_eq!(plan.closes, 0);
        assert_eq!(
            decisions,
            vec![(
                rows[0].clone(),
                PrAction::Error("the repository is gone".into())
            )]
        );
    }

    #[test]
    fn the_pass_is_bounded_by_the_limit_and_defers_the_rest() {
        let rows: Vec<TrackedPr> = (1_u64..=30)
            .map(|n| row(n, n * 10, ItemState::Verifying))
            .collect();
        let (plan, _) = reconcile_prs(&rows, |r| host_open(r.pr), PR_RECONCILE_LIMIT);
        assert_eq!(plan.considered, PR_RECONCILE_LIMIT);
        assert_eq!(plan.deferred, 5);
        // A second pass with a fresh limit covers them.
        let (plan_two, _) = reconcile_prs(&rows, |r| host_open(r.pr), 100);
        assert_eq!(plan_two.considered, 30);
        assert_eq!(plan_two.deferred, 0);
    }

    #[test]
    fn a_closed_unmerged_row_records_the_close() {
        let rows = vec![row(1, 10, ItemState::Verifying)];
        let (plan, decisions) = reconcile_prs(&rows, |_| host_closed(10), PR_RECONCILE_LIMIT);
        assert_eq!(plan.closes, 1);
        assert_eq!(decisions[0].1, PrAction::RecordClose);
    }

    #[test]
    fn an_open_row_appends_nothing_but_is_counted() {
        let rows = vec![row(1, 10, ItemState::Verifying)];
        let (plan, decisions) = reconcile_prs(&rows, |_| host_open(10), PR_RECONCILE_LIMIT);
        assert_eq!(
            plan,
            PrPlan {
                considered: 1,
                still_open: 1,
                ..PrPlan::default()
            }
        );
        assert_eq!(decisions, vec![(rows[0].clone(), PrAction::Keep)]);
    }

    #[test]
    fn a_host_answer_about_another_pr_is_an_error() {
        let rows = vec![row(1, 10, ItemState::Verifying)];
        let (plan, decisions) = reconcile_prs(&rows, |_| host_merged(11), PR_RECONCILE_LIMIT);
        assert_eq!(plan.errors, 1);
        assert!(matches!(decisions[0].1, PrAction::Error(_)));
    }

    #[test]
    fn the_host_state_parse_accepts_the_three_spellings_only() {
        assert_eq!(HostPrState::parse("open"), Some(HostPrState::Open));
        assert_eq!(HostPrState::parse("MERGED"), Some(HostPrState::Merged));
        assert_eq!(HostPrState::parse("closed"), Some(HostPrState::Closed));
        assert_eq!(HostPrState::parse("reopened"), None);
    }

    // -------------------------------------------------- review reconcile

    #[test]
    fn a_failed_host_read_is_never_an_approval() {
        // The 404 case (issue #258): the read failed - the verdict is
        // Unknown, never Approved. The gate keeps its recorded say.
        assert_eq!(
            host_review_verdict(None, &rules(), None),
            HostReviewVerdict::Unknown
        );
        assert_eq!(preexisting_decision(None, &rules()), None);
        assert_eq!(preexisting_reviewer(None, &rules()), None);
    }

    #[test]
    fn the_newest_deciding_event_stands_in_submission_order() {
        // A stale recorded rejection must not block a newer valid
        // approval: walk by submission time, last deciding event wins.
        let host = vec![
            review(
                "v1",
                "masoudghanbarii",
                "changes_requested",
                "2026-12-13T09:00:00Z",
            ),
            review("v2", "masoudghanbarii", "approved", "2026-12-13T10:00:00Z"),
        ];
        assert_eq!(
            host_review_verdict(Some(&host), &rules(), None),
            HostReviewVerdict::Approved("masoudghanbarii".into())
        );
        // And reversed lists order the same: the times decide, not the
        // arrival order of the stored rows.
        let reversed = vec![host[1].clone(), host[0].clone()];
        assert_eq!(
            host_review_verdict(Some(&reversed), &rules(), None),
            HostReviewVerdict::Approved("masoudghanbarii".into())
        );
    }

    #[test]
    fn a_newer_changes_requested_refuses_what_an_older_approval_gave() {
        let host = vec![
            review("v1", "masoudghanbarii", "approved", "2026-12-13T09:00:00Z"),
            review(
                "v2",
                "masoudghanbarii",
                "changes_requested",
                "2026-12-13T10:00:00Z",
            ),
        ];
        assert_eq!(
            host_review_verdict(Some(&host), &rules(), None),
            HostReviewVerdict::NotApproved("changes_requested")
        );
    }

    #[test]
    fn bot_reviews_never_decide() {
        let host = vec![review(
            "v1",
            "spiral[bot]",
            "approved",
            "2026-12-13T10:00:00Z",
        )];
        assert_eq!(
            host_review_verdict(Some(&host), &rules(), None),
            HostReviewVerdict::NotApproved("no_deciding_review")
        );
    }

    #[test]
    fn comments_never_decide_the_round() {
        let host = vec![
            review("v1", "masoudghanbarii", "approved", "2026-12-13T09:00:00Z"),
            review("v2", "masoudghanbarii", "commented", "2026-12-13T10:00:00Z"),
        ];
        assert_eq!(
            host_review_verdict(Some(&host), &rules(), None),
            HostReviewVerdict::Approved("masoudghanbarii".into())
        );
    }

    #[test]
    fn the_round_bound_filters_to_what_came_after_it() {
        // Round opened at 09:30: its reconciliation sees the 10:00
        // approval, never the 09:00 one (the pre-existing state's word
        // stays out of the live round).
        let host = vec![
            review(
                "v1",
                "masoudghanbarii",
                "changes_requested",
                "2026-12-13T09:00:00Z",
            ),
            review("v2", "masoudghanbarii", "approved", "2026-12-13T10:00:00Z"),
        ];
        assert_eq!(
            host_review_verdict(Some(&host), &rules(), Some("2026-12-13T09:30:00Z")),
            HostReviewVerdict::Approved("masoudghanbarii".into())
        );
        let stale = vec![review(
            "v1",
            "masoudghanbarii",
            "changes_requested",
            "2026-12-13T09:00:00Z",
        )];
        assert_eq!(
            host_review_verdict(Some(&stale), &rules(), Some("2026-12-13T09:30:00Z")),
            HostReviewVerdict::NotApproved("no_deciding_review")
        );
    }

    #[test]
    fn a_preexisting_approval_records_explicitly_instead_of_silently() {
        // Automation start against a PR that already carries an
        // approval: the decision is explicit (issue #258), with the
        // reviewer the approval named.
        let host = vec![review(
            "v1",
            "masoudghanbarii",
            "approved",
            "2026-12-13T09:00:00Z",
        )];
        assert_eq!(
            preexisting_decision(Some(&host), &rules()),
            Some(Decision::Approve)
        );
        assert_eq!(
            preexisting_reviewer(Some(&host), &rules()).as_deref(),
            Some("masoudghanbarii")
        );
    }

    #[test]
    fn a_preexisting_refusal_records_nothing() {
        let host = vec![review(
            "v1",
            "masoudghanbarii",
            "changes_requested",
            "2026-12-13T09:00:00Z",
        )];
        assert_eq!(preexisting_decision(Some(&host), &rules()), None);
    }

    // -------------------------------------------------------- readiness

    #[test]
    fn the_summary_keeps_the_number_and_vouches_only_for_what_was_read() {
        let span = |kind: &str, attrs: Value| {
            Span::new(
                kind.to_string(),
                "2026-12-11T01:00:00Z".to_string(),
                None,
                None,
                crate::span::Stage::Verify,
                kind,
                "test",
                "test",
                attrs.as_object().cloned().unwrap_or_default(),
            )
        };
        // Never read, as on an older host: unknown, with no time of reading.
        assert_eq!(
            pr_summary(&[], 5, Some("a1")),
            json!({"number": 5, "head_sha": "a1", "mergeability": "unknown"})
        );
        let mut spans = vec![span(
            PR_OBSERVED,
            json!({"pr": 5, "sha": "b2", "mergeability": "ready"}),
        )];
        assert_eq!(
            pr_summary(&spans, 5, Some("a1")),
            json!({"number": 5, "head_sha": "b2", "mergeability": "ready",
                "observed_at": "2026-12-11T01:00:00Z"})
        );
        // Another pull request's reading is not this one's.
        assert_eq!(pr_summary(&spans, 6, None)["mergeability"], "unknown");
        spans.push(span("pr_merged", json!({"pr": 5})));
        assert_eq!(pr_summary(&spans, 5, None)["mergeability"], "unknown");
    }

    #[test]
    fn readiness_follows_the_live_mergeability() {
        assert_eq!(
            readiness_from_merge_state(Some(true), Some("clean"), false),
            Readiness::Ready
        );
        assert_eq!(
            readiness_from_merge_state(Some(false), Some("dirty"), false),
            Readiness::NotReady("not_mergeable")
        );
        assert_eq!(
            readiness_from_merge_state(Some(true), Some("blocked"), false),
            Readiness::NotReady("blocked")
        );
        assert_eq!(
            readiness_from_merge_state(Some(true), Some("unstable"), false),
            Readiness::NotReady("checks_unstable")
        );
        assert_eq!(
            readiness_from_merge_state(Some(true), Some("dirty"), false),
            Readiness::NotReady("conflicts")
        );
        assert_eq!(
            readiness_from_merge_state(Some(true), Some("draft"), false),
            Readiness::NotReady("draft")
        );
        // A lost read is unknown, never green.
        assert_eq!(
            readiness_from_merge_state(None, None, false),
            Readiness::Unknown
        );
        // The pass's own failure read refuses even a clean host state.
        assert_eq!(
            readiness_from_merge_state(Some(true), Some("clean"), true),
            Readiness::NotReady("checks_failed")
        );
        assert_eq!(
            readiness_from_merge_state(Some(true), None, false),
            Readiness::Ready
        );
    }

    #[test]
    fn the_plan_json_names_every_count() {
        let value = plan_json(&PrPlan {
            considered: 2,
            merges: 1,
            closes: 1,
            errors: 3,
            already_terminal: 4,
            deferred: 5,
            still_open: 0,
        });
        assert_eq!(value["considered"], json!(2));
        assert_eq!(value["merges"], json!(1));
        assert_eq!(value["closes"], json!(1));
        assert_eq!(value["errors"], json!(3));
        assert_eq!(value["already_terminal"], json!(4));
        assert_eq!(value["deferred"], json!(5));
        assert_eq!(value["still_open"], json!(0));
    }
}
