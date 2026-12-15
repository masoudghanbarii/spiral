//! spiral_core::review — the human review gate (issue #129). A gated
//! target's work item waits between a passed verification and its merge:
//! the fold moves it to [`crate::state::ItemState::ReviewPending`], a
//! human reviewer is assigned, and the merge is only recorded once that
//! reviewer's approval — of the item's **current round token** — is on
//! the trace. Everything here is pure: decisions, staleness, reviewer
//! validation, merge gate verdicts and the round tokens are data-in,
//! data-out; the I/O lives in `spiral-store::review` (the decision
//! ledger) and the ingest/server edges.
//!
//! The moving parts:
//!
//!   - span kinds: a daemon pass appends [`REVIEW_REQUESTED`] when a
//!     gated target's verification passes; the review API appends
//!     [`REVIEW_APPROVED`] / [`REVIEW_REJECTED`] / [`REVIEW_DISMISSED`]
//!     when a human decides; the ingest appends [`MERGE_BLOCKED`] when a
//!     merge arrives while the gate refuses it. All of them carry the
//!     round token in `attrs.token`, source `spiral`, stage Verify (the
//!     gate is verification-adjacent) — and the [`fold`] ignores review
//!     kinds from any other source, so an agent-injected span can never
//!     pose as a review record.
//!   - round tokens ([`round_token`]): `r<N>-<head-sha>` where `N`
//!     counts the item's requests so far. A new push (or a dismissed /
//!     rejected round) yields a new token; an approval of an older token
//!     is stale and never satisfies the gate ([`staleness`]).
//!   - reviewer rules ([`ReviewRules`]): the eligible reviewers and the
//!     humans-with-write-access set from the factory definition. A
//!     reviewer must be a human with write access ([`validate_reviewer`]
//!     — bots by name, and logins outside the write set, are refused),
//!     and a fallback ([`assign_reviewer`] walks past an invalid
//!     primary) answers to the same check.
//!   - release of a merge ([`merge_verdict`]): the pure verdict the
//!     ingest consults before recording a `pr_merged` fact — Allow only
//!     with a live, non-superseded approval of the current token by a
//!     valid reviewer.
//!   - token-scope guards ([`TokenScope`]): the runner leases a
//!     run-scoped token (issue #122's pitfall carries over) — a run
//!     token can never record a review decision or satisfy the merge;
//!     only the merge-level scope can.
//!   - event sanitization ([`sanitize_reemitted`]): a reemitted or
//!     replayed event arrives with its source's attrs — any gate field
//!     it carries (a review decision, an approval verdict, a round
//!     token) is stripped, never trusted: review state comes from
//!     review spans, and review spans come from this module's builders,
//!     written by the daemon pass and the review API only.
//!
//! Like the whole core: no I/O, no clock — time is a parameter.

use crate::factory::Target;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

// ------------------------------------------------------------- span kinds

/// The span kind of the daemon pass that opens a review round.
pub const REVIEW_REQUESTED: &str = "review_requested";
/// The span kind of a human's approval, recorded by the review API.
pub const REVIEW_APPROVED: &str = "review_approved";
/// The span kind of a human's rejection: the work must be rebuilt, so
/// the fold takes the item back to `Building`.
pub const REVIEW_REJECTED: &str = "review_rejected";
/// The span kind of a human's dismissal: the approval is withdrawn, the
/// round is closed, and the next daemon pass opens a fresh one — a
/// dismissal never restores the prior approval.
pub const REVIEW_DISMISSED: &str = "review_dismissed";
/// The span kind the ingest appends when a merged-pr fact arrives while
/// the gate refuses it: the merge is real on GitHub but stays out of the
/// trace until an approval clears the gate on a later pass.
pub const MERGE_BLOCKED: &str = "merge_blocked";

/// The span source every review-record span carries (the daemon pass and
/// the review API); the fold ignores review kinds from other sources.
pub const SOURCE: &str = "spiral";

/// The review-record attrs keys a non-review event may never carry — the
/// fields [`sanitize_reemitted`] strips from reemitted events. A review
/// state only comes from a review span, and a review span only from
/// [`span_review_requested`] and the API's builders.
pub const GATE_ATTR_KEYS: [&str; 3] = ["decision", "reviewer", "review_token"];

// ----------------------------------------------------------- token scopes

/// The permission level of the token a component holds (issue #129
/// pitfall 4). The runner's token is always [`TokenScope::Run`]: it can
/// push a branch and nothing else — never record a review decision,
/// never satisfy the merge. Merge-level actions need
/// [`TokenScope::Merge`], carried by the system (the daemon pass and the
/// review API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// The runner token: push, comment, no reviews, no merges.
    Run,
    /// The system token: records reviews and, with a live approval, the
    /// merge.
    Merge,
}

impl TokenScope {
    /// `true` only for the merge-level scope.
    pub fn can_review_and_merge(self) -> bool {
        matches!(self, TokenScope::Merge)
    }
}

/// The scope the agent runner leases (issue #122): run-level, always.
pub const RUNNER_TOKEN_SCOPE: TokenScope = TokenScope::Run;

// ----------------------------------------------------------- reviewer rules

/// The reviewer rules a gated target enforces (issue #129): the eligible
/// reviewer pool and the humans-with-write-access set. Both come off the
/// factory definition — the `[[target]]` `reviewers` list (assignment
/// order: the head is the primary, the next valid login is the
/// fallback) and the factory's `trusted_authors` (the write access every
/// reviewer, primary or fallback, must carry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewRules {
    /// The eligible reviewer logins, primary first.
    pub reviewers: Vec<String>,
    /// The logins with write access; a reviewer outside this set is not
    /// a valid reviewer.
    pub write_users: Vec<String>,
}

impl ReviewRules {
    /// The rules of `target`'s review gate: the target's reviewer pool
    /// and the factory-wide trusted authors (the write access every
    /// reviewer, primary or fallback, must carry). `None` when the gate
    /// is off for the target — then nothing in the pipeline changes.
    pub fn for_target(target: &Target, trusted_authors: &[String]) -> Option<ReviewRules> {
        if !target.human_review {
            return None;
        }
        Some(ReviewRules {
            reviewers: target.reviewers.clone(),
            write_users: trusted_authors.to_vec(),
        })
    }

    /// Whether `login` is a human with write access (issue #129): on the
    /// write set (factory-trusted authors), and never a bot — a `[bot]`
    /// login is machine vocabulary by convention, whatever the write set
    /// says about it.
    pub fn is_valid_reviewer(&self, login: &str) -> bool {
        let login = login.trim();
        !login.is_empty()
            && !login.to_ascii_lowercase().ends_with("[bot]")
            && !login.eq_ignore_ascii_case("app/spiral")
            && self
                .write_users
                .iter()
                .any(|user| user.trim().eq_ignore_ascii_case(login))
    }

    /// The first valid reviewer of the pool (one call covers primary and
    /// fallback alike: walk the list — the second valid login is the
    /// fallback one).
    pub fn assign_reviewer(&self) -> Option<String> {
        self.reviewers
            .iter()
            .map(String::as_str)
            .find(|login| self.is_valid_reviewer(login))
            .map(str::to_string)
    }

    /// The fallback reviewer: the first valid login after `primary`.
    pub fn assign_fallback(&self, primary: &str) -> Option<String> {
        let mut past = self
            .reviewers
            .iter()
            .skip_while(|candidate| candidate.trim().eq_ignore_ascii_case(primary.trim()));
        past.find_map(|login| {
            if self.is_valid_reviewer(login) {
                Some(login.clone())
            } else {
                None
            }
        })
    }
}

// ------------------------------------------------------------- round tokens

/// The round token of a fresh review round: `r<N>-<sha>` — the Nth
/// request the item's trace has seen (`spans` of one item), tied to the
/// head SHA. Two rounds never share a token, so an approval is always
/// about one exact request.
pub fn round_token(spans: &[Span], sha: &str) -> String {
    let rounds = spans
        .iter()
        .filter(|span| span.source == SOURCE && span.kind == REVIEW_REQUESTED)
        .count();
    format!("r{}-{sha}", rounds + 1)
}

/// The current round's token: the token of the item's newest
/// [`REVIEW_REQUESTED`] span; `None` while no round is open.
pub fn current_token(spans: &[Span]) -> Option<String> {
    spans
        .iter()
        .rfind(|span| span.source == SOURCE && span.kind == REVIEW_REQUESTED)
        .and_then(|span| attr_str(span, "token"))
}

/// Why a decision cannot be recorded (issue #129's staleness checks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleReason {
    /// The decision names a token no open round carries (an old round:
    /// the item moved on — a new push, or a fresh round after a
    /// dismissal).
    UnknownRound,
    /// The decision carries no token at all.
    MissingToken,
}

/// The staleness of a decision carrying `token` about the trace of one
/// item: `Err(reason)` when the token does not equal the current round's
/// token — the unique-index-and-state-check pair the issue asks for —
/// or `Ok` when it is the current one. The store layer enforces the
/// (item, token) uniqueness; this check enforces freshness.
pub fn staleness(spans: &[Span], token: &str) -> Result<(), StaleReason> {
    if token.trim().is_empty() {
        return Err(StaleReason::MissingToken);
    }
    match current_token(spans) {
        Some(current) if current == token => Ok(()),
        Some(_) => Err(StaleReason::UnknownRound),
        None => Err(StaleReason::UnknownRound),
    }
}

// --------------------------------------------------------------- decisions

/// The human decision the review API records (issue #129).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Approve the round: the gate lets the merge through.
    Approve,
    /// Reject the round: the work goes back to the builder.
    Reject,
    /// Withdraw the round's approval (a reviewer dismissed their own
    /// review): no fallback to any prior approval, the round is closed.
    Dismiss,
}

impl Decision {
    /// The lowercase spelling the API body and the decision ledger use.
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
            Decision::Dismiss => "dismiss",
        }
    }

    /// The parse of the API body's `decision` string.
    pub fn parse(text: &str) -> Option<Decision> {
        match text.trim() {
            "approve" => Some(Decision::Approve),
            "reject" => Some(Decision::Reject),
            "dismiss" => Some(Decision::Dismiss),
            _ => None,
        }
    }

    /// The span kind the decision records as.
    pub fn span_kind(self) -> &'static str {
        match self {
            Decision::Approve => REVIEW_APPROVED,
            Decision::Reject => REVIEW_REJECTED,
            Decision::Dismiss => REVIEW_DISMISSED,
        }
    }
}

/// One recorded review decision (issue #129's data model), as the
/// decision ledger and the fold agree on it: item, reviewer, decision,
/// timestamp, round token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDecision {
    /// The work item the decision is about, string form.
    pub item: String,
    /// The reviewer who decided (a validated human, always).
    pub reviewer: String,
    /// `approve` | `reject` | `dismiss`.
    pub decision: String,
    /// The RFC 3339 UTC stamp of the decision.
    pub ts: String,
    /// The supersession-check token: the round the decision answers.
    pub token: String,
    /// Whether a later dismissal superseded this decision. A superseded
    /// approval never satisfies the gate again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
}

/// Why a decision record was refused (issue #129's edge cases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordError {
    /// The (item, token) pair is already recorded — the issue's unique
    /// index: a round is decided once.
    Duplicate,
    /// The decision's token is not the current round's (stale).
    Stale(StaleReason),
    /// The named reviewer fails validation (a bot, or no write access).
    ReviewerInvalid(&'static str),
    /// A run-scoped token may not record decisions (privilege trap).
    Scope,
    /// The writer holds no unexpired lease (fencing, issue #129).
    Fenced,
    /// The gate has no open round: nothing to decide on.
    NoRound,
}

/// Validate a decision at the gate (the pure half of the review API,
/// issue #129 steps 4–5): the caller's scope, the reviewer, and the
/// token freshness. `Ok(())` clears every check.
#[allow(clippy::too_many_arguments)]
pub fn validate_decision(
    spans: &[Span],
    item: &str,
    reviewer: &str,
    decision: Decision,
    token: &str,
    rules: Option<&ReviewRules>,
    scope: TokenScope,
    existing: &[ReviewDecision],
) -> Result<(), RecordError> {
    if !scope.can_review_and_merge() {
        return Err(RecordError::Scope);
    }
    let Some(rules) = rules else {
        return Err(RecordError::NoRound);
    };
    // The gate has nothing to decide on without a round in the trace:
    // distinguishable from a stale token (an old round's token) — the
    // API spells the former 404, the latter 409.
    if current_token(spans).is_none() {
        return Err(RecordError::NoRound);
    }
    let what = match decision {
        Decision::Approve | Decision::Reject => "reviewer",
        // A reviewer may withdraw their own review; the same human is
        // still the actor, so the validation is identical.
        Decision::Dismiss => "reviewer",
    };
    if !rules.is_valid_reviewer(reviewer) {
        return Err(RecordError::ReviewerInvalid(what));
    }
    staleness(spans, token).map_err(RecordError::Stale)?;
    if existing
        .iter()
        .any(|record| record.item == item && record.token == token && !record.superseded)
    {
        return Err(RecordError::Duplicate);
    }
    Ok(())
}

/// Mark every earlier decision of `item` superseded (issue #129
/// pitfall 2): a dismissal closes the whole round — the prior approvals
/// must never be restorable. Returns the updated records. Idempotent.
pub fn supersede_decisions(records: &[ReviewDecision], item: &str) -> Vec<ReviewDecision> {
    records
        .iter()
        .map(|record| {
            let mut record = record.clone();
            if record.item == item {
                record.superseded = true;
            }
            record
        })
        .collect()
}

// --------------------------------------------------------------- reemitted events

/// Strip the gate fields from a reemitted or replayed event's attrs
/// (issue #129 pitfall 6): an event's own record may name a reviewer, a
/// decision or a round token — none of it is trusted, and carrying it
/// into the store could pose as review state. Returns the attrs with the
/// gate keys removed (nested or not: only top-level keys are stripped —
/// a replayed event is one layer) and the names that were removed, so
/// the caller can report the strip.
pub fn sanitize_reemitted(attrs: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut clean = attrs.clone();
    let mut removed = Vec::new();
    for key in GATE_ATTR_KEYS {
        if clean.remove(key).is_some() {
            removed.push((*key).to_string());
        }
    }
    (clean, removed)
}

/// `true` when `span` is a review-record span this module owns (the
/// source check the fold and the readers share).
pub fn is_review_span(span: &Span) -> bool {
    span.source == SOURCE
        && matches!(
            span.kind.as_str(),
            REVIEW_REQUESTED | REVIEW_APPROVED | REVIEW_REJECTED | REVIEW_DISMISSED
        )
}

/// The recorded decisions of one item, read back from its spans in trace
/// order — the ledger rows the API's duplicate check and the readers
/// consult. Supersession is computed, not stored: a decision whose token
/// later carries a rejection or a dismissal reads superseded (pitfall 2 —
/// a dismissed review is never restorable).
pub fn decisions_from_spans(spans: &[Span], item: &str) -> Vec<ReviewDecision> {
    let mut decisions: Vec<ReviewDecision> = Vec::new();
    for span in spans {
        if span.source != SOURCE {
            continue;
        }
        if span.kind == REVIEW_REQUESTED {
            // A fresh round supersedes every earlier decision of the
            // item: its records can no longer satisfy any gate.
            for record in &mut decisions {
                record.superseded = true;
            }
            continue;
        }
        if !matches!(
            span.kind.as_str(),
            REVIEW_APPROVED | REVIEW_REJECTED | REVIEW_DISMISSED
        ) {
            continue;
        }
        let decision = span
            .attrs
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let token = attr_str(span, "token").unwrap_or_default();
        if matches!(span.kind.as_str(), REVIEW_REJECTED | REVIEW_DISMISSED) {
            // A rejection or a dismissal closes its round (pitfall 2):
            // every earlier decision of the same token reads superseded —
            // an approval of a closed round satisfies nothing, ever.
            for record in &mut decisions {
                if record.token == token {
                    record.superseded = true;
                }
            }
        }
        decisions.push(ReviewDecision {
            item: item.to_string(),
            reviewer: attr_str(span, "reviewer").unwrap_or_default(),
            decision,
            ts: span.ts.clone(),
            token,
            superseded: false,
        });
    }
    decisions
}

/// Whether the newest `verdict` span about `sha` accepted the work (`pass`
/// or `skipped`) — the moment the gate is interested in (issue #129): a
/// passed verification of the head SHA, with no newer verdict.
pub fn verification_passed(spans: &[Span], sha: &str) -> bool {
    spans
        .iter()
        .rfind(|span| {
            span.kind == "verdict" && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
        })
        .and_then(verdict_overall)
        .is_some_and(|overall| overall == "pass" || overall == "skipped")
}

/// The latest verdict span's overall string, via the shared
/// [`crate::verify::verdict_from_span`] reader (`None` when unreadable).
fn verdict_overall(span: &Span) -> Option<String> {
    crate::verify::verdict_from_span(span).map(|verdict| verdict.overall.as_str().to_string())
}

// ---------------------------------------------------------------- the gate

/// Why the gate refuses a merge (issue #129). The message is a stable
/// class — it rides the [`MERGE_BLOCKED`] span's `attrs.reason` and the
/// API's errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    /// Issue #146 (merge confidence): the pull request's head SHA diverged
    /// from the commit that passed verification — unreviewed output would
    /// merge. The run parks.
    CommitDiverged,
    /// The gate is on, the verification passed, but no round is open
    /// yet (the request lands on the same pass, after this check).
    NotRequested,
    /// The current round has no approval at all.
    NotApproved,
    /// An approval exists but a later rejection or dismissal closed the
    /// round: the approval is stale by the token check — and no record
    /// of the round satisfies anything.
    ApprovalSuperseded,
    /// The approving reviewer is not a valid human with write access.
    ReviewerInvalid,
    /// Issue #237: the newest verification cycle ended with the verdict's
    /// commit status unpublished (a refused status write parked the
    /// item) — no `spiral/verify` status covers the merge candidate, so
    /// the platform's required check and the gate cannot vouch for it.
    Unpublished,
}

impl BlockReason {
    /// The stable reason string the spans and the API carry.
    pub fn as_str(self) -> &'static str {
        match self {
            BlockReason::NotRequested => "review_not_requested",
            BlockReason::NotApproved => "review_not_approved",
            BlockReason::ApprovalSuperseded => "review_approval_superseded",
            BlockReason::ReviewerInvalid => "reviewer_invalid",
            BlockReason::CommitDiverged => "merge_commit_diverged",
            BlockReason::Unpublished => "verify_status_unpublished",
        }
    }
}

/// The gate's verdict on recording a merged-pr fact (issue #129):
/// `Allow` records `pr_merged` exactly as an ungated target would;
/// `Block(reason)` records [`MERGE_BLOCKED`].
///
/// FACTORY-DOC: merge semantics (issue #230's comment-drift trap). The
/// facts below are the canonical contract of [`merge_verdict`]; the
/// comments in `factory.toml`'s `[target]` block must mirror them, and
/// `scripts/tests/factory_comments_test.sh` fails the build when either
/// side drifts. A backticked token is the machine-checked name: it must
/// appear in `factory.toml`'s comments and in its anchor file (a rename
/// must update both).
/// FACTORY-DOC:fact: gated merges (human_review on) wait for a live, non-superseded approval of the current round token by a valid human reviewer before any `pr_merged` fact is recorded (the `ReviewPending` state)
/// FACTORY-DOC:fact: an ungated target records `pr_merged` exactly as before, with no review round
/// FACTORY-DOC:fact: a refused merge records a `merge_blocked` span instead of a `pr_merged` fact
/// FACTORY-DOC:fact: turning the gate on requires `reviewers` to list at least one person, or `validate` errors
/// FACTORY-DOC:anchors: pr_merged=rust/crates/spiral-core/src/app.rs ReviewPending=rust/crates/spiral-core/src/state.rs merge_blocked=rust/crates/spiral-core/src/review.rs reviewers=rust/crates/spiral-core/src/factory.rs validate=rust/crates/spiral-core/src/factory.rs
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The gate lets the merge through.
    Allow,
    /// The gate refuses: the reason says why.
    Block(BlockReason),
}

/// The merge verdict over one item's spans, with `rules: None` meaning
/// the gate is off for this target (backward compatibility — an
/// ungated target merges exactly as before, without a round).
///
/// The verdict reads a live approval as: the newest [`REVIEW_REQUESTED`]
/// round's token, an [`REVIEW_APPROVED`] span carrying that token after
/// the request, whose reviewer validates against the rules, with no
/// [`REVIEW_REJECTED`] / [`REVIEW_DISMISSED`] span of the same token
/// after the approval. Anything else is one of the block reasons.
/// Issue #146 (merge confidence): the merge gate verifies the EXACT commit
/// — the pull request's head must match the SHA that passed verification
/// (`verified_sha`; `None` skips the check when the feed carries no sha).
pub fn merge_verdict_checked(
    spans: &[Span],
    rules: Option<&ReviewRules>,
    verified_sha: Option<&str>,
    merge_sha: Option<&str>,
) -> Verdict {
    if let (Some(verified), Some(actual)) = (verified_sha, merge_sha) {
        if !verified.is_empty() && !actual.is_empty() && verified != actual {
            return Verdict::Block(BlockReason::CommitDiverged);
        }
    }
    merge_verdict(spans, rules)
}

/// The commit the verifier last reviewed (issue #237): the newest
/// `verdict` span for the item carries the exact SHA it judged
/// (`attrs.sha`, written by [`crate::verify::verdict_span`]). With no
/// verdict yet, the newest `ci_completed` span's SHA is the best known
/// cover — an item whose first verification has not produced a verdict
/// still keeps the #146 CI-level guard. Ties fall to store order: a
/// later span is the newer verdict.
pub fn reviewed_sha(spans: &[Span], item: &ItemRef) -> Option<String> {
    let matches_item = |span: &Span| span.item.as_ref() == Some(item);
    let span_sha = |span: &Span| -> Option<String> {
        span.attrs
            .get("sha")
            .and_then(Value::as_str)
            .filter(|sha| !sha.is_empty())
            .map(str::to_string)
    };
    if let Some(sha) = spans
        .iter()
        .rev()
        .find(|span| span.kind == "verdict" && matches_item(span))
        .and_then(span_sha)
    {
        return Some(sha);
    }
    spans
        .iter()
        .rev()
        .find(|span| span.kind == "ci_completed" && matches_item(span))
        .and_then(span_sha)
}

/// Whether the item's newest verification cycle ended unpublished
/// (issue #237): a `spiral`-sourced `parked` span carrying
/// [`crate::decide::VERIFY_STATUS_UNPUBLISHED`] — the verdict's commit
/// status write was refused — with no later `verdict` span for the
/// item. The next cycle's verdict clears the marker; the retry/budget
/// parks carry different notes and never match, and a foreign-source
/// `parked` span can never pose as the gate's hold (the review kinds'
/// source rule).
pub fn status_publish_parked(spans: &[Span], item: &ItemRef) -> bool {
    let Some(parked) = spans.iter().rposition(|span| {
        span.kind == "parked"
            && span.source == SOURCE
            && span.item.as_ref() == Some(item)
            && span.attrs.get("note").and_then(Value::as_str)
                == Some(crate::decide::VERIFY_STATUS_UNPUBLISHED)
    }) else {
        return false;
    };
    !spans[parked + 1..]
        .iter()
        .any(|span| span.kind == "verdict" && span.item.as_ref() == Some(item))
}

/// The merge gate of the daemon's merge step (issue #237), over one
/// item's spans: [`merge_verdict_checked`] on the SHA the verifier
/// *reviewed* ([`reviewed_sha`], never the live head), then the
/// unpublished-status guard ([`status_publish_parked`]). A diverged head
/// or an unpublished verdict both block: the platform holds the merge
/// when branch protection requires `spiral/verify` (the operator's
/// factory-definition duty), and the gate refuses the `pr_merged` fact
/// when the trace cannot vouch for the merge candidate at all.
pub fn merge_gate(
    spans: &[Span],
    item: &ItemRef,
    rules: Option<&ReviewRules>,
    merge_sha: Option<&str>,
) -> Verdict {
    let verified = reviewed_sha(spans, item);
    match merge_verdict_checked(spans, rules, verified.as_deref(), merge_sha) {
        Verdict::Block(reason) => return Verdict::Block(reason),
        Verdict::Allow => {}
    }
    if status_publish_parked(spans, item) {
        Verdict::Block(BlockReason::Unpublished)
    } else {
        Verdict::Allow
    }
}

pub fn merge_verdict(spans: &[Span], rules: Option<&ReviewRules>) -> Verdict {
    let Some(rules) = rules else {
        return Verdict::Allow;
    };
    let rounds: Vec<&Span> = spans
        .iter()
        .filter(|span| span.source == SOURCE && span.kind == REVIEW_REQUESTED)
        .collect();
    let Some(round) = rounds.last().copied() else {
        return Verdict::Block(BlockReason::NotRequested);
    };
    let Some(token) = attr_str(round, "token") else {
        return Verdict::Block(BlockReason::NotRequested);
    };
    // The round's events, after the request, in trace order.
    let after = spans
        .iter()
        .position(|span| span.id == round.id)
        .map(|pos| &spans[pos + 1..])
        .unwrap_or(&[]);
    let approval = after.iter().find(|span| {
        span.source == SOURCE
            && span.kind == REVIEW_APPROVED
            && attr_str(span, "token").as_deref() == Some(token.as_str())
    });
    let Some(approval) = approval else {
        return Verdict::Block(BlockReason::NotApproved);
    };
    let closed = after.iter().any(|span| {
        span.source == SOURCE
            && matches!(span.kind.as_str(), REVIEW_REJECTED | REVIEW_DISMISSED)
            && attr_str(span, "token").as_deref() == Some(token.as_str())
    });
    if closed {
        return Verdict::Block(BlockReason::ApprovalSuperseded);
    }
    let reviewer = attr_str(approval, "reviewer").unwrap_or_default();
    if !rules.is_valid_reviewer(&reviewer) {
        return Verdict::Block(BlockReason::ReviewerInvalid);
    }
    Verdict::Allow
}

/// Whether an open review round for `sha` already exists whose fate is
/// undecided (no approval, no rejection, no dismissal): the daemon pass
/// must not double-request it. A satisfied or a closed round is *not*
/// open — a closed round re-requests (a new token) on the next pass.
pub fn round_open_for(spans: &[Span], sha: &str) -> bool {
    let rounds: Vec<&Span> = spans
        .iter()
        .filter(|span| span.source == SOURCE && span.kind == REVIEW_REQUESTED)
        .collect();
    let Some(round) = rounds.last().copied() else {
        return false;
    };
    let Some(round_sha) = attr_str(round, "sha") else {
        return false;
    };
    if !round_sha.is_empty() && round_sha == sha {
        // The newest round is about this head SHA: open when it has no
        // approval, rejection or dismissal after it yet.
        let after = spans
            .iter()
            .position(|span| span.id == round.id)
            .map(|pos| &spans[pos + 1..])
            .unwrap_or(&[]);
        !after.iter().any(|span| {
            span.source == SOURCE
                && matches!(
                    span.kind.as_str(),
                    REVIEW_APPROVED | REVIEW_REJECTED | REVIEW_DISMISSED
                )
        })
    } else {
        false
    }
}

/// An attribute string of `span` (the attr readers live here so every
/// kind reads the same way).
fn attr_str(span: &Span, key: &str) -> Option<String> {
    span.attrs
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

// ------------------------------------------------------------------ spans

/// One review-record span as the trace stores it (source [`SOURCE`],
/// stage Verify, factory-stamped). `id` dedupes: the same record
/// appended twice lands once.
fn review_span(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    kind: &str,
    seed: &str,
    attrs: Vec<(&str, Value)>,
) -> Span {
    Span::new(
        span_id(SOURCE, seed),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        kind,
        SOURCE,
        factory_version,
        attrs_of(&attrs),
    )
}

fn attrs_of(extra: &[(&str, Value)]) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in extra {
        map.insert((*key).to_string(), value.clone());
    }
    map
}

/// The [`REVIEW_REQUESTED`] span the daemon pass appends when a gated
/// target's verification passed: the round opens with `reviewer` (a
/// validated human), the head SHA, and the round token.
pub fn span_review_requested(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    sha: &str,
    reviewer: &str,
    token: &str,
) -> Span {
    let id_seed = format!("review_requested:{item}:{token}");
    review_span(
        ts,
        item,
        factory_version,
        REVIEW_REQUESTED,
        &id_seed,
        vec![
            ("sha", json!(sha)),
            ("reviewer", json!(reviewer)),
            ("token", json!(token)),
        ],
    )
}

/// The span one human decision records (`approve` / `reject` /
/// `dismiss`) — the review API appends it. The id carries **no** reviewer:
/// one round is decided once (the (item, token) unique index), so a
/// concurrent or repeated write of the same kind lands as the same id and
/// the store dedupes it — the first write wins, the loser is a no-op.
pub fn span_review_decision(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    decision: Decision,
    reviewer: &str,
    token: &str,
) -> Span {
    let id_seed = format!("{}:{item}:{token}", decision.span_kind());
    review_span(
        ts,
        item,
        factory_version,
        decision.span_kind(),
        &id_seed,
        vec![
            ("decision", json!(decision.as_str())),
            ("reviewer", json!(reviewer)),
            ("token", json!(token)),
        ],
    )
}

/// The [`MERGE_BLOCKED`] span the ingest appends when a merged-pr fact
/// arrives while the gate refuses it: the merge is real, the trace says
/// why the item still waits.
pub fn span_merge_blocked(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    pr: u64,
    sha: &str,
    reason: BlockReason,
) -> Span {
    let id_seed = format!("merge_blocked:{item}:{pr}:{}", reason.as_str());
    Span::new(
        span_id(SOURCE, &id_seed),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Merge,
        MERGE_BLOCKED,
        SOURCE,
        factory_version,
        attrs_of(&[
            ("pr", json!(pr)),
            ("sha", json!(sha)),
            ("reason", json!(reason.as_str())),
        ]),
    )
}

// -------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base_span(kind: &str, attrs: Vec<(&str, Value)>, source: &str) -> Span {
        Span::new(
            span_id(source, kind),
            "2026-12-13T10:00:00Z".to_string(),
            Some(ItemRef::parse("octo/sp#1").unwrap()),
            None,
            Stage::Verify,
            kind,
            source,
            "fv",
            attrs_of(&attrs),
        )
    }

    // The tests below build spans directly; only the pure verdicts are
    // exercised here — the store and the API live in their crates.

    #[test]
    fn the_gate_off_allows_everything() {
        let spans = Vec::new();
        assert_eq!(merge_verdict(&spans, None), Verdict::Allow);
    }

    #[test]
    fn the_gate_without_a_request_blocks() {
        let spans = Vec::new();
        assert!(
            matches!(
                merge_verdict(&spans, Some(&rules())),
                Verdict::Block(BlockReason::NotRequested)
            ),
            "no round: the merge waits"
        );
    }

    #[test]
    fn an_open_round_without_an_approval_blocks_the_merge() {
        let sha = "cafe01";
        let spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        assert_eq!(
            merge_verdict(&spans, Some(&rules())),
            Verdict::Block(BlockReason::NotApproved)
        );
    }

    #[test]
    fn an_approval_of_the_current_round_allows_the_merge() {
        let sha = "cafe01";
        let rules = rules();
        // An approval carrying the current round's token, by a valid
        // human: the gate allows the merge.
        let spans = vec![
            request_span(sha, "r1-cafe01", "masoudghanbarii"),
            with_reviewer(
                base_span(
                    REVIEW_APPROVED,
                    vec![
                        ("token", json!("r1-cafe01")),
                        ("decision", json!("approve")),
                    ],
                    SOURCE,
                ),
                "masoudghanbarii",
            ),
        ];
        let verdict = merge_verdict(&spans, Some(&rules));
        assert!(matches!(verdict, Verdict::Allow), "verdict: {verdict:?}");
    }

    #[test]
    fn an_approval_of_a_stale_round_never_allows_the_merge() {
        let sha = "cafe01";
        let rules = rules();
        // Round 1 closed (dismissed), round 2 open: the r1 approval must
        // not satisfy the gate (issue #129 pitfall 1).
        let mut spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        spans.push(with_reviewer(
            base_span(
                REVIEW_APPROVED,
                vec![
                    ("token", json!("r1-cafe01")),
                    ("decision", json!("approve")),
                ],
                SOURCE,
            ),
            "masoudghanbarii",
        ));
        spans.push(base_span(
            REVIEW_DISMISSED,
            vec![
                ("token", json!("r1-cafe01")),
                ("decision", json!("dismiss")),
            ],
            SOURCE,
        ));
        spans.push(request_span(sha, "r2-cafe01", "masoudghanbarii"));
        assert_eq!(
            merge_verdict(&spans, Some(&rules)),
            Verdict::Block(BlockReason::NotApproved),
            "the stale approval stays stale"
        );
    }

    #[test]
    fn a_dismissed_approval_closes_the_round() {
        let sha = "cafe01";
        let rules = rules();
        let mut spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        spans.push(with_reviewer(
            base_span(
                REVIEW_APPROVED,
                vec![
                    ("token", json!("r1-cafe01")),
                    ("decision", json!("approve")),
                ],
                SOURCE,
            ),
            "masoudghanbarii",
        ));
        spans.push(base_span(
            REVIEW_DISMISSED,
            vec![
                ("token", json!("r1-cafe01")),
                ("decision", json!("dismiss")),
            ],
            SOURCE,
        ));
        assert_eq!(
            merge_verdict(&spans, Some(&rules)),
            Verdict::Block(BlockReason::ApprovalSuperseded),
            "the dismissal superseded the approval"
        );
    }

    #[test]
    fn a_bot_approval_never_allows_the_merge() {
        let sha = "cafe01";
        let rules = rules();
        let mut spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        spans.push(with_reviewer(
            base_span(
                REVIEW_APPROVED,
                vec![
                    ("token", json!("r1-cafe01")),
                    ("decision", json!("approve")),
                ],
                SOURCE,
            ),
            "octoapp[bot]",
        ));
        assert_eq!(
            merge_verdict(&spans, Some(&rules)),
            Verdict::Block(BlockReason::ReviewerInvalid),
            "a bot is not a reviewer"
        );
    }

    #[test]
    fn a_review_span_of_a_foreign_source_is_not_review_state() {
        // An agent-injected `review_approved` from the daemon source can
        // never open the gate.
        let sha = "cafe01";
        let rules = rules();
        let mut spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        spans.push(with_reviewer(
            base_span(
                REVIEW_APPROVED,
                vec![
                    ("token", json!("r1-cafe01")),
                    ("decision", json!("approve")),
                ],
                "daemon",
            ),
            "masoudghanbarii",
        ));
        assert_eq!(
            merge_verdict(&spans, Some(&rules)),
            Verdict::Block(BlockReason::NotApproved)
        );
    }

    #[test]
    fn the_sanitizer_strips_the_gate_fields_from_a_reemitted_event() {
        let mut attrs = Map::new();
        attrs.insert("kind_marker".to_string(), json!("x"));
        attrs.insert("reviewer".to_string(), json!("spoof"));
        attrs.insert("decision".to_string(), json!("approve"));
        attrs.insert("review_token".to_string(), json!("r1-x"));
        let (clean, removed) = sanitize_reemitted(&attrs);
        assert_eq!(removed.len(), 3);
        assert!(!clean.contains_key("reviewer"));
        assert!(!clean.contains_key("decision"));
        assert!(!clean.contains_key("review_token"));
    }

    #[test]
    fn the_fallback_walker_skips_an_invalid_primary() {
        let mut rules = rules();
        // The head of the pool is a bot; the valid human is the fallback.
        rules.reviewers = vec!["octoapp[bot]".to_string(), "masoudghanbarii".to_string()];
        assert_eq!(
            rules.assign_reviewer().as_deref(),
            Some("masoudghanbarii"),
            "the assignment walks to the first valid login"
        );
    }

    #[test]
    fn a_reviewer_outside_the_write_set_is_invalid() {
        let rules = ReviewRules {
            reviewers: vec!["stranger".to_string()],
            write_users: vec!["masoudghanbarii".to_string()],
        };
        assert!(!rules.is_valid_reviewer("stranger"));
        assert!(rules.assign_reviewer().is_none());
    }

    #[test]
    fn the_staleness_check_rejects_a_mismatched_token() {
        let sha = "cafe01";
        let spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        assert!(staleness(&spans, "r1-cafe01").is_ok());
        assert!(
            matches!(
                staleness(&spans, "r2-cafe01"),
                Err(StaleReason::UnknownRound)
            ),
            "an old round is stale"
        );
        assert!(matches!(
            staleness(&spans, ""),
            Err(StaleReason::MissingToken)
        ));
    }

    #[test]
    fn the_decision_validation_rejects_the_known_pitfalls() {
        let sha = "cafe01";
        let mut spans = vec![request_span(sha, "r1-cafe01", "masoudghanbarii")];
        spans.push(with_reviewer(
            base_span(
                REVIEW_REQUESTED,
                vec![("sha", json!("aabb")), ("token", json!("r2-aabb"))],
                SOURCE,
            ),
            "masoudghanbarii",
        ));
        // The write set validates; a run-scoped scope can never decide.
        let rules = rules();
        let verdict = validate_decision(
            &spans,
            "octo/sp#1",
            "masoudghanbarii",
            Decision::Approve,
            "r1-cafe01",
            Some(&rules),
            TokenScope::Run,
            &[],
        );
        assert!(
            matches!(verdict, Err(RecordError::Scope)),
            "a runner token never reviews"
        );
        // The unknown round is stale.
        let verdict = validate_decision(
            &spans,
            "octo/sp#1",
            "masoudghanbarii",
            Decision::Approve,
            "r1-cafe01",
            Some(&rules),
            TokenScope::Merge,
            &[],
        );
        assert!(matches!(verdict, Err(RecordError::Stale(_))));
    }

    fn rules() -> ReviewRules {
        ReviewRules {
            reviewers: vec!["masoudghanbarii".to_string()],
            write_users: vec!["masoudghanbarii".to_string()],
        }
    }

    fn with_reviewer(mut span: Span, reviewer: &str) -> Span {
        span.attrs.insert("reviewer".to_string(), json!(reviewer));
        span
    }

    fn request_span(sha: &str, token: &str, reviewer: &str) -> Span {
        with_reviewer(
            base_span(
                REVIEW_REQUESTED,
                vec![("sha", json!(sha)), ("token", json!(token))],
                SOURCE,
            ),
            reviewer,
        )
    }
}
