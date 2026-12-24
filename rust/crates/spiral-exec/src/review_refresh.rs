//! spiral_exec::review_refresh — the review-history reconciliation's two
//! execution points (issue #204). The fetched review history is the
//! authoritative reviewer decision; the webhook-recorded review events
//! are hints only; a failed lookup is an unknown decision that routes to
//! the retry path, never to approval or a block.
//!
//!   - [`collect_snapshot`], the verify stage's read (wired into
//!     [`crate::executor`]'s `run_verifier`): one fold of the pull
//!     request's paginated, submission-ordered review history, the
//!     recorded negative hints reconciled against it, one
//!     `review_snapshot` span appended to the item's trace for the state
//!     fold. A failed lookup records the unknown fold — never an
//!     approval, never a gate verdict.
//!   - [`refresh_task_reviewer_state`], the background refresh after a
//!     run completes (wired into [`crate::runner`]'s `run_one`): the
//!     same read for the item's task-level reviewer state — the decision
//!     lives in the task's trace (the state fold reads it), not just in
//!     one run's output. The snapshot span's id folds its content, so an
//!     unchanged history re-read appends nothing.
//!
//! Like every execution edge: an I/O miss is a logged no-op, never a
//! stopped pass.

use crate::github::GitHub;
use spiral_core::review::{REVIEW_DISMISSED, REVIEW_REJECTED};
use spiral_core::review_history::{self, ReviewFold, ReviewHint};
use spiral_core::span::{ItemRef, Span};
use spiral_store::trace::TraceStore;

/// The item's recorded negative review hints (issue #204): the
/// `spiral`-sourced `review_rejected` / `review_dismissed` spans the
/// webhook-delivered decisions left. Hints corroborate or go stale; they
/// never create a decision.
fn recorded_hints(spans: &[Span]) -> Vec<ReviewHint> {
    spans
        .iter()
        .filter(|span| span.source == review_history::SOURCE)
        .filter_map(|span| {
            let state = match span.kind.as_str() {
                REVIEW_REJECTED => "changes_requested",
                REVIEW_DISMISSED => "dismissed",
                _ => return None,
            };
            Some(ReviewHint {
                reviewer: span
                    .attrs
                    .get("reviewer")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                state: state.to_string(),
            })
        })
        .collect()
}

/// The fold of one lookup of `pr`'s review history, hints reconciled: a
/// successful read folds in ascending submission order (the API's own
/// order); a failed read is the unknown fold — corroborates nothing,
/// routes to retry, never an approval or block.
fn fold_lookup(gh: &dyn GitHub, repo: &str, pr: u64, hints: &[ReviewHint]) -> ReviewFold {
    let folded = match gh.pr_reviews(repo, pr) {
        Ok(submissions) => spiral_core::review_history::fold_submissions(&submissions),
        Err(_) => ReviewFold::unknown(),
    };
    spiral_core::review_history::reconcile(&folded, hints)
}

/// One review-history read (issue #204): the item, the repo and pull
/// request, the run that triggered it when one exists, and the span's
/// clock and factory version — everything besides the store and the
/// GitHub adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotContext<'a> {
    /// The work item the snapshot lands in.
    pub item: &'a ItemRef,
    /// The `owner/repo` the pull request lives in.
    pub repo: &'a str,
    /// The pull request whose review history is folded.
    pub pr: u64,
    /// The run the read serves, when one does (the background refresh
    /// stamps its run; the verify stage's read is item-scoped).
    pub run: Option<u64>,
    /// The read's wall-clock instant (the span's ts).
    pub now: &'a str,
    /// The factory version the span carries.
    pub factory_version: &'a str,
}

/// The verify stage's review snapshot (issue #204): fold the pull
/// request's review history, reconcile the recorded hints, append the
/// `review_snapshot` span the state fold reads. A failed lookup appends
/// the unknown snapshot (dedupes by id across repeats); everything here
/// is an observation — the verifier's own verdict is untouched either
/// way.
pub fn collect_snapshot(store: &TraceStore, gh: &dyn GitHub, read: &SnapshotContext<'_>) {
    let spans = store.read_item(read.item).spans;
    let hints = recorded_hints(&spans);
    let folded = fold_lookup(gh, read.repo, read.pr, &hints);
    let span = review_history::span_review_snapshot(
        read.now,
        read.item,
        read.factory_version,
        read.pr,
        read.run,
        &folded,
    );
    if let Err(e) = store.append(&span) {
        eprintln!("spiral executor: could not append {} span: {e}", span.kind);
    }
}

/// The background refresh after a run completes (issue #204): the
/// task-level reviewer decision re-read from the review history. The
/// item's pull request comes off its own trace (the newest PR-numbered
/// span's `attrs.pr`); no pull request, no refresh. The run number rides
/// the span when one exists. A failed lookup records unknown — the id
/// dedupes, so an unchanging failure writes once.
pub fn refresh_task_reviewer_state(
    store: &TraceStore,
    gh: &dyn GitHub,
    item: &ItemRef,
    repo: &str,
    run: Option<u64>,
    now: &str,
    factory_version: &str,
) {
    let Some(pr) = task_pr(store, item) else {
        return;
    };
    collect_snapshot(
        store,
        gh,
        &SnapshotContext {
            item,
            repo,
            pr,
            run,
            now,
            factory_version,
        },
    );
}

/// The pull request the item's trace carries (the newest PR-numbered
/// span wins); `None` when the item has no pull request yet — the
/// refresh has nothing to read.
fn task_pr(store: &TraceStore, item: &ItemRef) -> Option<u64> {
    store.read_item(item).spans.iter().rev().find_map(|span| {
        span.attrs
            .get("pr")
            .and_then(serde_json::Value::as_u64)
            .filter(|pr| *pr > 0)
    })
}
