//! spiral_core::decide - the pure decision half of the reactor loop
//! (ADR-0001 D5, issue #26, V2). `spiral run` ingests and folds; here the
//! folded [`ItemView`]s become the [`Action`]s the executor performs, and
//! each acting capability's [`Mode`] is resolved from its evidence
//! (ADR-0001 D10: shadow before on, promoted by evidence).
//!
//! [`decide`] is the fold-to-actions step it describes:
//!
//! ```text
//! next_actions = decide(state, factory, now)   spiral-core (this module)
//! effects      = execute(next_actions)         spiral-exec
//! ```
//!
//! [`effective_mode`] is the D10 promotion rule as a pure function; it
//! reads the evidence spans (`action_shadow` / `contradiction`) of one
//! capability and returns the mode the executor acts under. A
//! `contradiction` span demotes a promoted capability back to shadow.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::factory::{Factory, Mode};
use crate::span::{ItemRef, Span};
use crate::state::{ItemState, ItemView};
use crate::verify::{
    criteria_from_span, feedback_comment, park_comment, unavailable_park_comment,
    verdict_from_span, Overall, DAEMON_MARKER,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;

/// The commit-status context spiral sets while a pull request is being
/// verified (ADR-0001 D6.4). The builder-side CI holds a merge while this
/// status is pending; the verifier's verdict completes it (V3).
pub const VERIFY_CONTEXT: &str = "spiral/verify";

/// The description of the pending status (issue #26): set when a pull
/// request opens, completed by the verifier's verdict later.
pub const VERIFY_DESCRIPTION: &str = "waiting for verification";

/// The note a parked item carries when the verifier could not judge it
/// at all - the D6 error path's side exit (issue #29): three unusable
/// verdicts (or an abandoned verifier action) for one SHA park the item.
pub const VERIFIER_UNAVAILABLE: &str = "verifier unavailable";

/// The note a parked item carries when its verification verdict's commit
/// status could not be published - the status write was refused
/// (issue #237). The executor parks on the refused write; the merge gate
/// reads the note back: a verdict whose status never went out holds the
/// merge, so an unpublishable verdict can never wave a merge through.
pub const VERIFY_STATUS_UNPUBLISHED: &str = "verifier status not published";

/// The span kind of a performed action (mode On, effect succeeded).
pub const ACTION_DONE: &str = "action_done";
/// The span kind of a shadowed action decision (mode Shadow, no effect).
pub const ACTION_SHADOW: &str = "action_shadow";
/// The span kind of an action the effect failed for (mode On).
pub const ACTION_FAILED: &str = "action_failed";
/// The span kind appended once when a key has failed three times; the key
/// is not tried again.
pub const ACTION_ABANDONED: &str = "action_abandoned";
/// The span kind whose presence after shadow decisions demotes them
/// (ADR-0001 D10).
pub const CONTRADICTION: &str = "contradiction";

/// Whether `kind` settles an action key: a key with one of these spans is
/// never decided or executed again. Used by the run pass to build the key
/// set [`decide`] skips and by the executor's own guard.
pub fn is_settled_kind(kind: &str) -> bool {
    matches!(kind, ACTION_DONE | ACTION_SHADOW | ACTION_ABANDONED)
}

/// One acting capability (ADR-0001 D10), serialised in lowercase. The
/// capability names the `factory.toml` `[modes]` field its base mode
/// comes from, and the `attrs.capability` value the evidence spans carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    /// The verification loop: set, complete and report commit statuses.
    Verify,
    /// The release loop (ADR-0001 D7): later phase.
    Release,
    /// The rollback loop: later phase.
    Rollback,
    /// The improvement loop (ADR-0001 D15): later phase.
    Improve,
}

impl Capability {
    /// The lowercase name: the `factory.toml` mode key and the
    /// `attrs.capability` value the action spans carry.
    pub fn name(&self) -> &'static str {
        match self {
            Capability::Verify => "verify",
            Capability::Release => "release",
            Capability::Rollback => "rollback",
            Capability::Improve => "improve",
        }
    }
}

/// The state of a commit status - gh's vocabulary, serialised in
/// lowercase: `pending`, `success`, `failure`, `error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusState {
    /// The check exists and is running.
    Pending,
    /// The check passed.
    Success,
    /// The check failed.
    Failure,
    /// The check could not run correctly (gh's neutral `error`).
    Error,
}

impl StatusState {
    /// The lowercase gh vocabulary form the keys and spans carry.
    pub fn name(&self) -> &'static str {
        match self {
            StatusState::Pending => "pending",
            StatusState::Success => "success",
            StatusState::Failure => "failure",
            StatusState::Error => "error",
        }
    }
}

impl fmt::Display for StatusState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why the executor posts a comment (issue #29). The purpose is part of
/// the action's key, so each purpose posts once per issue and SHA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentPurpose {
    /// Send a failed verdict back to the builder (ADR-0001 D6.5). The
    /// comment carries no marker: the daemon treats it as a new event and
    /// re-runs the builder.
    Feedback,
    /// Announce the park (ADR-0001 D6.6). The comment ends with the
    /// daemon marker, so it starts no new run.
    Park,
}

impl CommentPurpose {
    /// The lowercase string form, as it lands in the action's key and
    /// spans' `attrs.purpose`.
    pub fn name(self) -> &'static str {
        match self {
            CommentPurpose::Feedback => "feedback",
            CommentPurpose::Park => "park",
        }
    }
}

/// One effect the executor can perform (ADR-0001 D5, issue #26). V2 has
/// one variant; V3 (issue #29) adds the verifier's run, comment and park,
/// all in the verify capability.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Set one commit status of `repo` on `sha` (ADR-0001 D6.4). The
    /// pending status opens a verification (V2); the verdict (V3)
    /// completes it with success, failure or error.
    SetStatus {
        /// The work item the status is about.
        item: ItemRef,
        /// The repository, `owner/name`.
        repo: String,
        /// The commit the status attaches to.
        sha: String,
        /// The status context (`spiral/verify`).
        context: String,
        /// The state to set.
        state: StatusState,
        /// The short line shown next to the check on GitHub.
        description: String,
    },
    /// Run the independent verifier agent on one commit head (issue #29,
    /// ADR-0001 D6.3): fetch the issue criteria and the PR material,
    /// render the verifier prompt and let the agent judge. The verdict
    /// lands as a `verdict` span; the status completes on a later pass.
    RunVerifier {
        /// The work item the verdict is about.
        item: ItemRef,
        /// The repository, `owner/name`.
        repo: String,
        /// The pull request to fetch the diff and checks from.
        pr: u64,
        /// The commit being verified.
        sha: String,
    },
    /// Post one report comment on `issue` (issue #29): the failed
    /// criteria go back to the builder (`feedback`), or the park is
    /// announced (`park`).
    PostComment {
        /// The work item the comment is about.
        item: ItemRef,
        /// The repository, `owner/name`.
        repo: String,
        /// The issue to comment on.
        issue: u64,
        /// The commit the cycle is at - part of the key.
        sha: String,
        /// The comment's Markdown body.
        body: String,
        /// Why the comment is posted; part of the key.
        purpose: CommentPurpose,
    },
    /// Park the item at the verify stage (issue #29, ADR-0001 D6.6): a
    /// `parked` span folds it to [`ItemState::Parked`], the side exit
    /// where the loop lets it rest.
    Park {
        /// The work item parked.
        item: ItemRef,
        /// The commit the item was parked at.
        sha: String,
        /// Why it was parked (`verifier unavailable` when the verifier
        /// could not judge the change at all).
        note: String,
    },
    /// Merge the item's pull request under the standing merge
    /// authorization (issue #229): the factory's `[merge_policy]` rides
    /// the verify capability, and the rule proposes this merge only when
    /// CI passed on the exact head and the merge gate allows it. The
    /// executor performs it under the verify capability's effective mode
    /// a shadow policy records the rehearsal, an on policy merges -
    /// and a head that moved after the review never merges: the gate
    /// refuses any head but the pinned `sha`.
    MergePR {
        /// The work item whose pull request merges.
        item: ItemRef,
        /// The repository, `owner/name`.
        repo: String,
        /// The pull request to merge.
        pr: u64,
        /// The pinned head commit the authorization was granted for:
        /// the SHA the verifier reviewed, the only head the merge will
        /// accept.
        sha: String,
        /// The configured merge methods, preferred first (issue #5027);
        /// empty is the plain squash.
        methods: Vec<crate::merge_method::MergeMethod>,
    },
    /// Publish the release of one target (issue #33, ADR-0001 D7):
    /// create the Git tag on GitHub with the shipped items listed in
    /// the release body. The executor performs it under the release
    /// capability's mode and appends one `release_published` span per
    /// shipped item afterwards, folding each to [`ItemState::Released`].
    PublishRelease {
        /// The repository, `owner/name`.
        repo: String,
        /// The tag to publish (`v0.1.2`).
        tag: String,
        /// The commit the release points at: the default branch's head.
        target_sha: String,
        /// The release body - the shipped items, one per line.
        notes: String,
        /// The shipped items, in the decision's order (sorted).
        items: Vec<ItemRef>,
    },
    /// Probe the released target's health URL once (issue #34,
    /// ADR-0001 D7): the executor calls the URL and appends one `probe`
    /// span with the result - the URL itself is configuration, never a
    /// span field (issue #34). The probe belongs to no item; its
    /// idempotency key pins the slot, and the URL rides along in the
    /// action, out of the key.
    Probe {
        /// The repository, `owner/name`.
        repo: String,
        /// The released tag being watched (`v0.1.2`).
        tag: String,
        /// The probe's slot - the count of probes the window saw so
        /// far, so each slot probes once (`probe:<repo>:<tag>:<slot>`).
        slot: u64,
        /// The health URL to call - never recorded in a span.
        url: String,
    },
    /// Roll the release back to the previous tag (issue #34,
    /// ADR-0001 D7): re-run the target's deploy workflow with the
    /// rollback input, record `rolled_back` per shipped item and the
    /// `contradiction` that demotes the release capability when a
    /// release shipped those items. The workflow and its input ride
    /// along in the action; either missing means the rollback cannot
    /// run, and the executor records `rollback_unsupported`.
    Rollback {
        /// The repository, `owner/name`.
        repo: String,
        /// The degraded tag, the one being rolled back.
        from_tag: String,
        /// The previous tag to roll back to.
        to_tag: String,
        /// The deploy workflow to re-run.
        workflow: Option<String>,
        /// The workflow input that carries the tag to deploy.
        input: Option<String>,
        /// The items the degraded release shipped.
        items: Vec<ItemRef>,
    },
    /// Open the rollback issue on `repo` (issue #34, ADR-0001 D7): the
    /// degradation reason, the window's probes and the shipped items.
    /// Opens whatever the rollback can do - the notification never
    /// depends on the fix.
    OpenIssue {
        /// The repository, `owner/name`.
        repo: String,
        /// The issue title.
        title: String,
        /// The issue body, Markdown.
        body: String,
        /// The dedupe token the issue's key carries (`issue:<repo>:<dedupe>`)
        /// the degraded tag, so a tag opens its issue once.
        dedupe: String,
    },
    /// Confirm the watched window ended healthy (issue #34): append
    /// `deploy_healthy` per shipped item, folding each to
    /// [`ItemState::Live`].
    ConfirmHealthy {
        /// The repository, `owner/name`.
        repo: String,
        /// The watched tag that stayed healthy.
        tag: String,
        /// The items the watched release shipped.
        items: Vec<ItemRef>,
    },
    /// Open one improvement issue (issue #37, ADR-0001 D8): the engine
    /// analysis's validated proposal for a recurring failure signature,
    /// labelled `factory-improvement`, under the improve capability.
    /// Unlike the watcher's [`Action::OpenIssue`] it rides the improve
    /// effective mode - a shadowed analysis records its rehearsal, an
    /// off one acts on nothing - and never feeds the rollback's
    /// promotion evidence. The dedupe token is the signature hash: one
    /// issue per signature.
    OpenImprovementIssue {
        /// The repository, `owner/name`.
        repo: String,
        /// The proposal's issue title.
        title: String,
        /// The proposal's issue body, ending in the signature marker.
        body: String,
        /// The signature hash (`improve:<repo>:<hash>`).
        dedupe: String,
    },
}

impl Action {
    /// The work item the action belongs to, when it has one. The item
    /// actions carry theirs; a [`Action::PublishRelease`] anchors on
    /// its first shipped item - the decision sorts them, so the trace
    /// anchor is stable across passes - while the watch actions
    /// (issue #34) belong to a release, not to an item: their traces
    /// live in the fleet file, and their idempotency guard reads the
    /// spans of the pass's history.
    pub fn item(&self) -> Option<&ItemRef> {
        match self {
            Action::SetStatus { item, .. }
            | Action::RunVerifier { item, .. }
            | Action::PostComment { item, .. }
            | Action::Park { item, .. }
            | Action::MergePR { item, .. } => Some(item),
            Action::PublishRelease { items, .. } => Some(
                items
                    .first()
                    .expect("PublishRelease ships at least one item"),
            ),
            Action::Probe { .. }
            | Action::Rollback { .. }
            | Action::OpenIssue { .. }
            | Action::ConfirmHealthy { .. }
            | Action::OpenImprovementIssue { .. } => None,
        }
    }

    /// The capability this action exercises (ADR-0001 D10): the four
    /// verify actions are part of the verify loop; the release is part
    /// of the release loop; the watch actions (issue #34) exercise the
    /// rollback capability. The improvement issue (issue #37) exercises
    /// the improve capability - its rehearsal neither feeds nor starves
    /// the rollback's promotion evidence.
    pub fn capability(&self) -> Capability {
        match self {
            Action::SetStatus { .. }
            | Action::RunVerifier { .. }
            | Action::PostComment { .. }
            | Action::Park { .. }
            | Action::MergePR { .. } => Capability::Verify,
            Action::PublishRelease { .. } => Capability::Release,
            Action::OpenImprovementIssue { .. } => Capability::Improve,
            Action::Probe { .. }
            | Action::Rollback { .. }
            | Action::OpenIssue { .. }
            | Action::ConfirmHealthy { .. } => Capability::Rollback,
        }
    }

    /// The idempotency key (ADR-0001 D5): everything about the effect
    /// except who asked for it, so a restart never repeats it and the
    /// evidence spans of a key belong to exactly one effect.
    pub fn key(&self) -> String {
        match self {
            Action::SetStatus {
                repo,
                sha,
                context,
                state,
                ..
            } => format!("status:{repo}:{sha}:{context}:{}", state.name()),
            Action::RunVerifier { repo, sha, .. } => format!("verify:{repo}:{sha}"),
            Action::PostComment {
                repo,
                issue,
                purpose,
                sha,
                ..
            } => format!("comment:{repo}:{issue}:{}:{sha}", purpose.name()),
            // park:<item> (issue #29): an item parks once; the sha and
            // note ride along in the spans, not in the key.
            Action::Park { item, .. } => format!("park:{item}"),
            // merge:<repo>:<pr>:<sha> (issue #229): one pull request
            // merges once per pinned commit; the item rides along in the
            // spans, not in the key - a new head a new verification
            // covers proposes the merge again, under the new pinned
            // commit.
            Action::MergePR { repo, pr, sha, .. } => {
                format!("merge:{repo}:{pr}:{sha}")
            }
            // release:<repo>:<tag> (issue #33): a tag publishes once;
            // the commit, notes and shipped items ride along in the
            // spans, not in the key.
            Action::PublishRelease { repo, tag, .. } => format!("release:{repo}:{tag}"),
            // probe:<repo>:<tag>:<slot> (issue #34): one probe per slot
            // of the watch window; the slot pins the cadence step.
            Action::Probe {
                repo, tag, slot, ..
            } => {
                format!("probe:{repo}:{tag}:{slot}")
            }
            // rollback:<repo>:<from_tag> (issue #34): a tag rolls back
            // once; to_tag and the items ride along in the spans.
            Action::Rollback { repo, from_tag, .. } => format!("rollback:{repo}:{from_tag}"),
            // issue:<repo>:<dedupe> (issue #34): one issue per degraded
            // tag; title and body ride along in the spans.
            Action::OpenIssue { repo, dedupe, .. } => format!("issue:{repo}:{dedupe}"),
            // healthy:<repo>:<tag> (issue #34): a window confirms once.
            Action::ConfirmHealthy { repo, tag, .. } => {
                format!("healthy:{repo}:{tag}")
            }
            // improve:<repo>:<hash> (issue #37): one issue per failure
            // signature; title, body and samples ride along in the
            // spans.
            Action::OpenImprovementIssue { repo, dedupe, .. } => {
                format!("improve:{repo}:{dedupe}")
            }
        }
    }
}

/// The base [`Mode`] of `capability` in `factory`'s `[modes]` table
/// (ADR-0001 D10) - the input [`effective_mode`] reconciles with the
/// capability's evidence.
pub fn base_mode(factory: &Factory, capability: Capability) -> Mode {
    match capability {
        Capability::Verify => factory.modes.verify,
        Capability::Release => factory.modes.release,
        Capability::Rollback => factory.modes.rollback,
        Capability::Improve => factory.modes.improve,
    }
}

/// Reconcile the factory's base mode with the capability's evidence
/// (ADR-0001 D10):
///
/// - `Off` and `On` are returned unchanged - the owner decided, and no
///   evidence promotes or demotes that.
/// - `Shadow` looks at the spans of kind [`ACTION_SHADOW`] or
///   [`CONTRADICTION`] whose `attrs.capability` matches, in `ts` order,
///   and counts the [`ACTION_SHADOW`] spans after the last
///   [`CONTRADICTION`] (all of them when none contradicted). `On` when
///   that count is at least `promote_after`, `Shadow` otherwise; `after =
///   0` promotes immediately.
///
/// Unparsable timestamps sort first and otherwise ties break on the span
/// id, the store reader's order; the count does not depend on which equal
/// timestamps came first because both kinds feed it the same way.
pub fn effective_mode(
    base: Mode,
    capability: Capability,
    spans: &[Span],
    promote_after: u64,
) -> Mode {
    match base {
        Mode::Off | Mode::On => return base,
        Mode::Shadow => {}
    }

    let mut evidence: Vec<&Span> = spans
        .iter()
        .filter(|span| {
            (span.kind == ACTION_SHADOW || span.kind == CONTRADICTION)
                && span.attrs.get("capability").and_then(Value::as_str) == Some(capability.name())
        })
        .collect();
    evidence.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));

    // Spans after the last contradiction: `Some(pos)` excludes spans up
    // to and including it - the contradiction resets the count to zero
    // there (ADR-0001 D10).
    let shadows = match evidence.iter().rposition(|s| s.kind == CONTRADICTION) {
        Some(pos) => evidence[pos + 1..]
            .iter()
            .filter(|s| s.kind == ACTION_SHADOW)
            .count(),
        None => evidence.iter().filter(|s| s.kind == ACTION_SHADOW).count(),
    };

    if shadows as u64 >= promote_after {
        Mode::On
    } else {
        Mode::Shadow
    }
}

/// The folded work items become the actions of this pass (ADR-0001 D5,
/// issue #26). Every item in [`ItemState::Verifying`] or
/// [`ItemState::Building`] with a head SHA runs the verification rules of
/// issue #29, scoped to that SHA, reading the pass's span history:
///
///   1. No pending status for the head SHA yet (a [`ItemState::Verifying`]
///      item): [`Action::SetStatus`] pending in [`VERIFY_CONTEXT`].
///   2. A `ci_completed` span with `success` for the head SHA and no
///      `verdict` span for that SHA: [`Action::RunVerifier`] - unless the
///      verifier's own action key was abandoned, which parks the item
///      with the note [`VERIFIER_UNAVAILABLE`] instead.
///   3. The latest verdict for the head SHA is `pass` or `skipped`:
///      [`Action::SetStatus`] success.
///   4. It is `fail` and the folded `retries` are below
///      `budgets.retries_per_item`: [`Action::SetStatus`] failure and one
///      `feedback` [`Action::PostComment`] - without the daemon marker,
///      so the daemon re-runs the builder.
///   5. It is `fail` at the budget: failure status, one `park` comment
///      ending in the marker, and [`Action::Park`].
///   6. It is `error`: [`Action::SetStatus`] error; below the per-SHA
///      attempt budget [`Action::RunVerifier`] is decided again on a
///      later pass, at the budget the item parks with the note
///      [`VERIFIER_UNAVAILABLE`].
///
/// A key that already settled (`done_keys`: keys with an `action_done`,
/// `action_shadow` or `action_abandoned` span) is not decided again for
/// the status and comment actions; the executor re-checks anyway. Items
/// in any other state suggest nothing.
///
/// The `spans` argument is the pass's span history in store order (ts,
/// then id - the reader's order), everything the rules above read; the
/// `factory` argument contributes the verdict budgets. Both were part of
/// the decision signature all along (ADR-0001 D5:
/// `decide(state, factory, now)`); V3 makes the spans explicit.
pub fn decide(
    views: &[(ItemRef, ItemView)],
    done_keys: &HashSet<String>,
    spans: &[Span],
    factory: &Factory,
) -> Vec<Action> {
    let mut actions = Vec::new();
    for (item, view) in views {
        // Rule 1 is the V2 pending status of a `Verifying` item; rules
        // 2–6 also run for a `Building` item (issue #29: the same rules)
        // - all of them are scoped to the head SHA, so an old cycle's
        // verdicts never fire on a new push.
        let verifying = view.state == Some(ItemState::Verifying);
        let building = view.state == Some(ItemState::Building);
        if !verifying && !building {
            continue;
        }
        let Some(sha) = view.head_sha.as_deref().filter(|sha| !sha.is_empty()) else {
            continue;
        };
        let repo = format!("{}/{}", item.owner, item.repo);
        let budget = factory.budgets.retries_per_item;
        // A decision whose key already settled is not proposed again; the
        // executor re-checks the store whatever the caller decided.
        let mut push = |action: Action| {
            if !done_keys.contains(&action.key()) {
                actions.push(action);
            }
        };
        let status = |state: StatusState, description: &str| Action::SetStatus {
            item: item.clone(),
            repo: repo.clone(),
            sha: sha.to_string(),
            context: VERIFY_CONTEXT.to_string(),
            state,
            description: description.to_string(),
        };

        // The head SHA's verdict history: verdict spans about this item
        // and this SHA, in store order. The last one is the latest
        // verdict; the error ones are rule 6's attempt count.
        let verdicts: Vec<&Span> = spans
            .iter()
            .filter(|span| {
                span.kind == "verdict"
                    && span.item.as_ref() == Some(item)
                    && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
            })
            .collect();

        // Rule 1 - the pending status of a fresh verification.
        if verifying && verdicts.is_empty() {
            push(status(StatusState::Pending, VERIFY_DESCRIPTION));
        }

        // Rules 3–6 - the verdict decides the status and the follow-up.
        if let Some(latest) = verdicts.last().copied() {
            let Some(verdict) = verdict_from_span(latest) else {
                continue;
            };
            let criteria = criteria_from_span(latest);
            // The scored-turn aggregation (issue #4688): when the item
            // carries scoring observations, the rolled-up aggregate
            // gates beside the latest verdict - fail if any band fails
            // is the strictest reading, so a single overall pass cannot
            // stamp over a clear miss. Without observations the rules
            // below read the latest verdict exactly as before, and a
            // foreign sha's scored set never gates this push.
            let scored = crate::verdict_aggregation::aggregate_for_item(spans, item, Some(sha));
            let masked = matches!(verdict.overall, Overall::Pass | Overall::Skipped)
                && scored
                    .as_ref()
                    .is_some_and(|aggregate| aggregate.overall == Overall::Fail);
            if masked {
                // The aggregate wins: the failing bands' thresholds and
                // observed averages are the reason, said on the status
                // and in the comment (issue #4688). Rule 7 never fires
                // behind a losing band.
                if let Some(aggregate) = scored.as_ref() {
                    push(status(StatusState::Failure, "scored thresholds failed"));
                    push(Action::PostComment {
                        item: item.clone(),
                        repo: repo.clone(),
                        issue: item.issue,
                        sha: sha.to_string(),
                        body: aggregation_reason(aggregate),
                        purpose: CommentPurpose::Feedback,
                    });
                }
            } else {
                match verdict.overall {
                    // Rule 3 - accepted: the verdict completes the status -
                    // after the delivery playbook's gate (issue #231): a
                    // factory with a playbook releases the verify→merge
                    // transition only when every blocking step has a passing
                    // outcome for this head SHA; the refused item parks with
                    // the step's reason until its steps are on file.
                    Overall::Pass | Overall::Skipped => {
                        match crate::runbook::delivery_refusal(factory, spans, item, sha) {
                            Some(reason) => push(Action::Park {
                                item: item.clone(),
                                sha: sha.to_string(),
                                note: reason,
                            }),
                            None => {
                                push(status(StatusState::Success, "verification passed"));
                                // Rule 7 - the standing merge authorization
                                // (issue #229): an armed `[merge_policy]`
                                // lets the daemon merge the interactive run's
                                // pull request once CI passed on this exact
                                // commit and the merge gate allows it. No
                                // separate human merge instruction after the
                                // gates: the run folds to `merged` on the
                                // next ingest pass.
                                if let Some(pr) = view.pr {
                                    if let Some(merge) =
                                        standing_merge(spans, factory, item, &repo, pr, sha)
                                    {
                                        push(merge);
                                    }
                                }
                            }
                        }
                    }
                    // Rules 4/5 - rejected: send it back, or park at budget.
                    Overall::Fail => {
                        push(status(StatusState::Failure, "verification failed"));
                        let (purpose, body) = if (view.retries as u64) < budget {
                            (
                                CommentPurpose::Feedback,
                                feedback_comment(&verdict, &criteria),
                            )
                        } else {
                            (
                                CommentPurpose::Park,
                                park_comment(&verdict, &criteria, view.retries, DAEMON_MARKER),
                            )
                        };
                        if purpose == CommentPurpose::Park {
                            push(Action::Park {
                                item: item.clone(),
                                sha: sha.to_string(),
                                note: format!("reached the retry budget ({})", view.retries),
                            });
                        }
                        push(Action::PostComment {
                            item: item.clone(),
                            repo: repo.clone(),
                            issue: item.issue,
                            sha: sha.to_string(),
                            body,
                            purpose,
                        });
                    }
                    // Rule 6 - unusable: report the error and run the
                    // verifier again on a later pass, or park at the
                    // per-SHA attempt budget.
                    Overall::Error => {
                        push(status(StatusState::Error, "verification errored"));
                        // The per-SHA attempt count (issue #29 rule 6): the
                        // error verdicts for this SHA so far. At the budget
                        // - or with the verifier's action key abandoned -
                        // the item parks with the unavailable note.
                        let attempts = verdicts
                            .iter()
                            .filter(|span| {
                                span.attrs.get("overall").and_then(Value::as_str) == Some("error")
                            })
                            .count();
                        // A stored pass that only reads as an error (issue
                        // #4949) has settled its verifier key and counts no
                        // attempt: a retry would never run, so it parks.
                        let stored_error =
                            latest.attrs.get("overall").and_then(Value::as_str) == Some("error");
                        if stored_error
                            && (attempts as u64) < budget
                            && !verify_abandoned(spans, &repo, sha)
                        {
                            if let Some(pr) = view.pr {
                                push(Action::RunVerifier {
                                    item: item.clone(),
                                    repo: repo.clone(),
                                    pr,
                                    sha: sha.to_string(),
                                });
                            }
                        } else {
                            park_unavailable(
                                &mut actions,
                                item,
                                &repo,
                                sha,
                                attempts,
                                &verdict.note,
                                done_keys,
                            );
                        }
                    }
                }
            }
        } else {
            // Rule 2 - a green CI and no verdict: run the verifier. A
            // verifier key that was abandoned with no verdict to show
            // parks the item: the verifier is unavailable here too.
            let green = spans.iter().any(|span| {
                span.kind == "ci_completed"
                    && span.item.as_ref() == Some(item)
                    && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
                    && span.attrs.get("conclusion").and_then(Value::as_str) == Some("success")
            });
            if green {
                if verify_abandoned(spans, &repo, sha) {
                    park_unavailable(&mut actions, item, &repo, sha, 0, "", done_keys);
                } else if let Some(pr) = view.pr {
                    push(Action::RunVerifier {
                        item: item.clone(),
                        repo: repo.clone(),
                        pr,
                        sha: sha.to_string(),
                    });
                }
            }
        }
    }
    actions
}

/// The masked verdict's comment body (issue #4688): the failing bands'
/// thresholds and observed averages, so the reason is inspectable where
/// the operator reads it.
fn aggregation_reason(aggregate: &crate::verdict_aggregation::Aggregate) -> String {
    let rows = aggregate
        .failing
        .iter()
        .map(|(scorer, bound, average)| {
            format!("- scorer `{scorer}`: band {bound:.6}, observed average {average:.6}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("Scored thresholds failed (issue #4688):\n{rows}")
}

/// The standing merge authorization's proposal (issue #229), one pure
/// function: `Some` is the [`Action::MergePR`] the `[merge_policy]`
/// authorizes, `None` is "no standing authorization applies". The policy
/// must be armed and the verify capability must be in
/// `allowed_capability_modes` (the merge rides the verify loop that
/// produced the verdict); CI must have passed on this exact commit (the
/// newest `ci_completed` span about the item and the pinned hash reads
/// `success`); and the merge gate must allow the head - an ungated
/// target allows with the pinned-commit check alone, a gated target
/// additionally waits for its live review-round approval. A head that
/// moved after the review blocks at
/// [`crate::review::BlockReason::CommitDiverged`] and proposes nothing:
/// the run waits for the human, the regression the policy exists to
/// guarantee.
fn standing_merge(
    spans: &[Span],
    factory: &Factory,
    item: &ItemRef,
    repo: &str,
    pr: u64,
    sha: &str,
) -> Option<Action> {
    if !factory.merge_policy.enabled
        || !factory
            .merge_policy
            .allowed_capability_modes
            .iter()
            .any(|mode| mode == Capability::Verify.name())
    {
        return None;
    }
    let green = spans
        .iter()
        .rev()
        .find(|span| {
            span.kind == "ci_completed"
                && span.item.as_ref() == Some(item)
                && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
        })
        .and_then(|span| span.attrs.get("conclusion").and_then(Value::as_str))
        == Some("success");
    if !green {
        return None;
    }
    let rules = factory.target(repo).and_then(|target| {
        crate::review::ReviewRules::for_target(target, &factory.trusted_authors)
    });
    match crate::review::merge_gate(spans, item, rules.as_ref(), Some(sha)) {
        crate::review::Verdict::Allow => Some(Action::MergePR {
            item: item.clone(),
            repo: repo.to_string(),
            pr,
            sha: sha.to_string(),
            methods: factory
                .merge_policy
                .method
                .into_iter()
                .chain(factory.merge_policy.fallback.iter().copied())
                .collect(),
        }),
        crate::review::Verdict::Block(_) => None,
    }
}

/// The park of an unusable verifier (issue #29 rule 6's exhaustion, and
/// rule 2's abandoned verifier key): an `error` status (already pushed by
/// the caller where a verdict exists), a `park` comment ending in the
/// daemon marker, and the [`Action::Park`] with the note.
fn park_unavailable(
    actions: &mut Vec<Action>,
    item: &ItemRef,
    repo: &str,
    sha: &str,
    attempts: usize,
    last_error: &str,
    done_keys: &HashSet<String>,
) {
    let comment = Action::PostComment {
        item: item.clone(),
        repo: repo.to_string(),
        issue: item.issue,
        sha: sha.to_string(),
        body: unavailable_park_comment(sha, attempts, last_error, DAEMON_MARKER),
        purpose: CommentPurpose::Park,
    };
    if !done_keys.contains(&comment.key()) {
        actions.push(comment);
    }
    let park = Action::Park {
        item: item.clone(),
        sha: sha.to_string(),
        note: VERIFIER_UNAVAILABLE.to_string(),
    };
    if !done_keys.contains(&park.key()) {
        actions.push(park);
    }
}

/// Whether the verifier's action key for `sha` was abandoned - an
/// `action_abandoned` span carrying `verify:<repo>:<sha>` (issue #29):
/// the verifier got its full attempt budget with no usable verdict, so
/// nothing about this SHA can run again.
fn verify_abandoned(spans: &[Span], repo: &str, sha: &str) -> bool {
    let key = format!("verify:{repo}:{sha}");
    spans.iter().any(|span| {
        span.kind == ACTION_ABANDONED
            && span.attrs.get("key").and_then(Value::as_str) == Some(key.as_str())
    })
}
