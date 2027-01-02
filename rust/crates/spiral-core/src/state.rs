//! spiral_core::state - the work-item state fold (ADR-0001 D5, F4,
//! issue #14). A work item's state is never stored; it is computed from
//! the item's spans by a pure function. Every decision the factory makes
//! later starts from this view.
//!
//! [`fold`] takes one item's spans in `ts` order and returns an
//! [`ItemView`]: the [`ItemState`], the distinct run numbers, the failed
//! verifier-verdict count, the pull request and head SHA, and the
//! merge/release bookkeeping. Kinds the fold does not know (the
//! GitHub-derived kinds arrive with F6) leave the state unchanged, so a
//! future span dialect never errors here (ADR-0001 D4: `kind` is open).
//!
//! The terminal-state gate (issue #256): a bare `run_started` record can
//! never drag a delivered item (`Merged`, `Released`, `Live`, `Closed`,
//! `RolledBack`) back to `Building` - the build phase only starts from the
//! queue-side, build-side and review-side phases, so a late or
//! intermediate run record cannot regress the board.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{ItemRef, Span, Stage};
use crate::verify::{verdict_from_span, Overall};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The `run_finished` attribute naming an operational stop (issue #5188).
pub const BLOCKED_ATTR: &str = "blocked";
/// Blocked on a provider's usage limit.
pub const BLOCKED_QUOTA: &str = "quota_exhausted";
/// Blocked because the provider rejected the run's credential.
pub const BLOCKED_REFUSAL: &str = "provider_refusal";

/// The lifecycle state of a work item (ADR-0001 D5), serialised in
/// snake_case. `Answered` is the side exit for a successful run that needs
/// no implementation; `Failed`, `Parked` and `RolledBack` are the other
/// side exits. `A Merged item with no release span is called unreleased`
/// that moment is the [`ItemView::unreleased`] flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Seen,
    Queued,
    /// The planning phase: work is queued but the planner hasn't started yet.
    Planning,
    Building,
    Verifying,
    /// The human review gate (issue #129): verification passed, the merge
    /// waits for a live human approval.
    ReviewPending,
    Merged,
    Released,
    Live,
    Closed,
    Answered,
    Failed,
    Parked,
    RolledBack,
    /// Admitted and queued, then withdrawn at the dispatch boundary
    /// before any run started (issue #6191): the sender's permission was
    /// revoked, paused or removed while the job waited. `cancel_reason`
    /// names why. No agent ran and no `run_started` span exists.
    Cancelled,
    /// A run stopped without failing (issue #217): the harness killed
    /// it at its timeout or by signal - the `run_finished` status
    /// `interrupted` (or the legacy `timeout` spelling). Not a failure:
    /// the fold raises the item here only from `Building`, and the
    /// metrics and retry paths treat it as a non-failure stop.
    Interrupted,
    /// A run the agent explicitly marked partial (issue #217): the
    /// `run_finished` status `split` - work divided across multiple
    /// runs, this run published only its portion. Not a failure; the
    /// item waits for the rest.
    Partial,
    /// The mid-step human input checkpoint (issue #160): the agent
    /// stopped mid-task to ask a question - the runner recorded the
    /// pause (the `checkpoint` span, or the finish's own status
    /// `checkpoint`), its runner slot released and the durable
    /// `CheckpointRecord` saved. Not a failure and not a stop: the
    /// item waits for the human input, and a resume
    /// (`checkpoint_resumed`) returns it to `Building`. A cancelled or
    /// expired pause (`checkpoint_cancelled` / `checkpoint_expired`,
    /// the deadline's anti-forever contract) fails it instead.
    AwaitingInput,
    /// An operator stopped the run and the runner confirmed its
    /// processes exited (issue #4678). Queued work is held until the
    /// interrupted run is resumed or continued.
    Stopped,
    /// A native resume of the stopped run was accepted and the runner
    /// has not acknowledged it yet (issue #4678).
    Resuming,
    /// A fresh attempt carrying the interrupted run's context was
    /// accepted and has not started yet (issue #4678).
    Continued,
    /// A run stopped for an operational reason (issue #5188): a usage
    /// limit being waited out, or one that refused the run. Nobody has a
    /// decision to make, and the work itself did not fail. The view's
    /// `blocked_reason` names the cause. A limit's wait ends by the timed
    /// resume or a cancel; a refusal ends by a retry.
    Blocked,
    /// The operator's archive (issue #189): the work item is put away -
    /// out of the active boards - until an explicit `restored` span
    /// brings it back. The restore returns the item to the state it
    /// held at the archive moment (a never-started one re-enters as
    /// [`ItemState::Queued`]); every later ambient span folds the item
    /// back to `Archived` until then, so it can never silently vanish
    /// from the API - it sits in the archived view, timeline readable.
    Archived,
}

impl ItemState {
    /// The state's serialised name - the snake_case spelling every
    /// surface keeps. (Also the exact text the tracker's state map
    /// validates against, issue #284.)
    pub fn as_name(&self) -> &'static str {
        match self {
            ItemState::Seen => "seen",
            ItemState::Queued => "queued",
            ItemState::Planning => "planning",
            ItemState::Building => "building",
            ItemState::Verifying => "verifying",
            ItemState::ReviewPending => "review_pending",
            ItemState::Merged => "merged",
            ItemState::Released => "released",
            ItemState::Live => "live",
            ItemState::Closed => "closed",
            ItemState::Answered => "answered",
            ItemState::Failed => "failed",
            ItemState::Parked => "parked",
            ItemState::RolledBack => "rolled_back",
            ItemState::Cancelled => "cancelled",
            ItemState::Interrupted => "interrupted",
            ItemState::Partial => "partial",
            ItemState::AwaitingInput => "awaiting_input",
            ItemState::Stopped => "stopped",
            ItemState::Resuming => "resuming",
            ItemState::Continued => "continued",
            ItemState::Blocked => "blocked",
            ItemState::Archived => "archived",
        }
    }

    /// The state a name names - the inverse of [`ItemState::as_name`].
    /// (The external tracker's state mapping reads it, issue #284.)
    pub fn parse_name(name: &str) -> Option<ItemState> {
        let state = match name {
            "seen" => ItemState::Seen,
            "queued" => ItemState::Queued,
            "planning" => ItemState::Planning,
            "building" => ItemState::Building,
            "verifying" => ItemState::Verifying,
            "review_pending" => ItemState::ReviewPending,
            "merged" => ItemState::Merged,
            "released" => ItemState::Released,
            "live" => ItemState::Live,
            "closed" => ItemState::Closed,
            "answered" => ItemState::Answered,
            "failed" => ItemState::Failed,
            "parked" => ItemState::Parked,
            "rolled_back" => ItemState::RolledBack,
            "cancelled" => ItemState::Cancelled,
            "interrupted" => ItemState::Interrupted,
            "partial" => ItemState::Partial,
            "awaiting_input" => ItemState::AwaitingInput,
            "blocked" => ItemState::Blocked,
            "archived" => ItemState::Archived,
            _ => return None,
        };
        Some(state)
    }
}

impl ItemState {
    /// The snake_case event word (issue #209) - the name the outbound
    /// observability events, the destination filters and the filter
    /// parsing all speak. Identical to the serde serialisation (`rename
    /// = "snake_case"`).
    pub fn event_name(&self) -> &'static str {
        match self {
            ItemState::Seen => "seen",
            ItemState::Queued => "queued",
            ItemState::Planning => "planning",
            ItemState::Building => "building",
            ItemState::Verifying => "verifying",
            ItemState::ReviewPending => "review_pending",
            ItemState::Merged => "merged",
            ItemState::Released => "released",
            ItemState::Live => "live",
            ItemState::Closed => "closed",
            ItemState::Answered => "answered",
            ItemState::Failed => "failed",
            ItemState::Parked => "parked",
            ItemState::RolledBack => "rolled_back",
            ItemState::Cancelled => "cancelled",
            ItemState::Interrupted => "interrupted",
            ItemState::Partial => "partial",
            ItemState::AwaitingInput => "awaiting_input",
            ItemState::Stopped => "stopped",
            ItemState::Resuming => "resuming",
            ItemState::Continued => "continued",
            ItemState::Blocked => "blocked",
            ItemState::Archived => "archived",
        }
    }

    /// The event word's state, or `None` for anything unshipped - the
    /// filter parser.
    pub fn parse_event(word: &str) -> Option<ItemState> {
        match word {
            "seen" => Some(ItemState::Seen),
            "queued" => Some(ItemState::Queued),
            "planning" => Some(ItemState::Planning),
            "building" => Some(ItemState::Building),
            "verifying" => Some(ItemState::Verifying),
            "review_pending" => Some(ItemState::ReviewPending),
            "merged" => Some(ItemState::Merged),
            "released" => Some(ItemState::Released),
            "live" => Some(ItemState::Live),
            "closed" => Some(ItemState::Closed),
            "answered" => Some(ItemState::Answered),
            "failed" => Some(ItemState::Failed),
            "parked" => Some(ItemState::Parked),
            "rolled_back" => Some(ItemState::RolledBack),
            "cancelled" => Some(ItemState::Cancelled),
            "interrupted" => Some(ItemState::Interrupted),
            "partial" => Some(ItemState::Partial),
            "awaiting_input" => Some(ItemState::AwaitingInput),
            "stopped" => Some(ItemState::Stopped),
            "resuming" => Some(ItemState::Resuming),
            "continued" => Some(ItemState::Continued),
            "blocked" => Some(ItemState::Blocked),
            "archived" => Some(ItemState::Archived),
            _ => None,
        }
    }
}

/// One child entity of an item's run resource tree (issue #1545): an
/// agent attempt, a model fallback step, or a verification stage -
/// derived from the span stream, never stored. Each child names the
/// span that carries it (`id`), so every aggregate indicator is
/// traceable to a named child through the API (acceptance criterion 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunChild {
    /// The span id that names this child - the traceable anchor.
    pub id: String,
    /// The run this child belongs to.
    pub run: u64,
    /// The pipeline stage word of the carrying span: build, verify, …
    pub phase: String,
    /// The open kind string of the carrying span: `run_started`,
    /// `agent_exit`, `model_retry`, `verdict`, `ci_completed`,
    /// `run_finished`.
    pub kind: String,
    /// 1-based attempt index within the run, counted over
    /// attempt-carrying kinds (`run_started`, `agent_exit`,
    /// `model_retry`); `0` for children that carry no attempt.
    pub attempt: usize,
    /// The carrying span's timestamp.
    pub started_at: String,
    /// The timestamp of the next child of the same run, `None` while
    /// the child is still open - the live end of the child's activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

/// The lowercase wire word of a stage (issue #1545): mirrors the
/// `#[serde(rename_all = "lowercase")]` spelling of [`Stage`] so the
/// child descriptor's `phase` matches the span's serialised stage.
fn stage_word(stage: Stage) -> &'static str {
    match stage {
        Stage::Intake => "intake",
        Stage::Plan => "plan",
        Stage::Build => "build",
        Stage::Verify => "verify",
        Stage::Merge => "merge",
        Stage::Release => "release",
        Stage::Deploy => "deploy",
        Stage::Run => "run",
        Stage::Improve => "improve",
    }
}

/// The kinds of span that carry a child entity of a run (issue #1545):
/// the agent attempt lifecycle, the model fallback step, and the
/// verification stages. A child of any other kind is noise, not a
/// resource-tree entity.
fn is_child_kind(kind: &str) -> bool {
    matches!(
        kind,
        "run_started" | "agent_exit" | "model_retry" | "verdict" | "ci_completed" | "run_finished"
    )
}

/// The kinds that count as an attempt within a run (issue #1545).
fn is_attempt_kind(kind: &str) -> bool {
    matches!(kind, "run_started" | "agent_exit" | "model_retry")
}

/// Derive the child entities of one item's runs from its span stream
/// (issue #1545): each span of a child-carrying kind, in stream order,
/// becomes one child descriptor - `id` (the span that names it), `phase`
/// (its stage), `attempt` (the 1-based attempt index within the run),
/// and the open/end timestamps.
///
/// The derivation is a pure fold over the existing span stream: it
/// filters and groups, never re-orders, and it reads no other state.
/// Automation- and background-sourced spans carry children exactly like
/// human-triggered ones (pitfall 4): a child stays visible - open,
/// `ended_at == None` - until a later child of the same run closes it or
/// the run reaches its terminal span.
pub fn derive_children(spans: &[Span]) -> Vec<RunChild> {
    let mut carriers: Vec<&Span> = spans
        .iter()
        .filter(|span| span.run.is_some() && is_child_kind(&span.kind))
        .collect();
    // Stream order is first-appearance order; equal timestamps keep
    // arrival order, which is the fold's own order.
    carriers.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.id.cmp(&b.id)));

    let mut attempts: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    let mut out: Vec<RunChild> = Vec::with_capacity(carriers.len());
    for (i, span) in carriers.iter().enumerate() {
        let run = span.run.expect("filtered to Some");
        let attempt = if is_attempt_kind(&span.kind) {
            let entry = attempts.entry(run).or_insert(0);
            *entry += 1;
            *entry
        } else {
            *attempts.get(&run).unwrap_or(&0)
        };
        let ended_at = carriers
            .get(i + 1)
            .filter(|next| next.run == Some(run))
            .map(|next| next.ts.clone());
        out.push(RunChild {
            id: span.id.clone(),
            run,
            phase: stage_word(span.stage).to_string(),
            kind: span.kind.clone(),
            attempt,
            started_at: span.ts.clone(),
            ended_at,
        });
    }
    out
}

/// The computed view of one work item (ADR-0001 D5): everything a decision
/// A span count that is no part of a view's identity: compaction drops
/// redundant spans and the folded view must still compare equal (issue
/// #4680).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Activity(pub usize);

impl PartialEq for Activity {
    fn eq(&self, _: &Activity) -> bool {
        true
    }
}

impl Eq for Activity {}

/// (`decide`) later reads, and nothing of it is stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemView {
    /// The newest secrets-directory hardening outcome recorded for this
    /// item's runs (issue #3154), folded from `secrets_hardened` spans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets_hardening: Option<crate::secrets::SecretsHardening>,
    /// An operator's stop is on record and the runner has not confirmed
    /// the run's processes exited (issue #4678). Acceptance is never
    /// proof of a stop: the state stays where it was until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_pending: bool,
    /// `owner/repo#issue`, the latest item reference in the spans.
    pub item: Option<ItemRef>,
    /// The folded state; `None` until a state-setting kind arrives -
    /// `event_seen` only sets [`ItemState::Seen`] "when there is no state
    /// yet", so the no-state moment must stay representable.
    pub state: Option<ItemState>,
    /// Distinct run numbers, in first-appearance order.
    pub runs: Vec<u64>,
    /// The item's run resource tree (issue #1545): child entities -
    /// agent attempts, model fallback steps, verification stages -
    /// derived from the span stream by [`derive_children`]. Every
    /// active parent row must resolve to at least one child; an active
    /// item with none resolves as indeterminate, never busy.
    #[serde(default)]
    pub children: Vec<RunChild>,
    /// Whether the item's active state is unresolvable (issue #1545,
    /// pitfall 2): the item's folded state is active (Building or
    /// Verifying) but no child span resolved - the row renders
    /// indeterminate rather than falsely busy.
    #[serde(default, skip_serializing_if = "is_false")]
    pub indeterminate: bool,
    /// The timestamp of the newest span (the item's last activity).
    pub last_ts: Option<String>,
    /// How many spans the item holds (issue #5069): the unread count is
    /// this minus what the operator last saw.
    #[serde(default)]
    pub activity: Activity,
    /// The newest span in one line (`app::summary`), the row's preview.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preview: String,
    /// What kind of work this is (issue #4972); `None` while unclassified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_type: Option<crate::work_type::WorkType>,
    /// Steps beside the newest run that failed without stopping it
    /// (issue #4905).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_failures: Vec<crate::background_failure::BackgroundFailure>,
    /// Count of `verdict` spans with `attrs.overall == "fail"`.
    pub retries: usize,
    /// The pull request of the latest `pr_opened` (`attrs.pr`).
    pub pr: Option<u64>,
    /// The latest `attrs.sha` on a `pr_opened` or `ci_completed` span.
    pub head_sha: Option<String>,
    /// The overall of the newest `verdict` span - `pass`, `fail`,
    /// `skipped` or `error` - or `None` when the item has no readable
    /// verdict yet. The release decision reads it (issue #33, ADR-0001
    /// D7): a `Merged` item whose latest verdict is not passing holds
    /// the release.
    pub verdict: Option<Overall>,
    /// The commit SHA the newest `verdict` span judged (issue #237):
    /// `attrs.sha` riding with the verdict, the reviewed SHA the merge
    /// gate holds a merge against - a later push moves `head_sha` while
    /// this one stays, and the mismatch is exactly a stale verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_sha: Option<String>,
    /// The authoritative reviewer decision the newest
    /// `review_snapshot` span recorded (issue #204): `approved`,
    /// `changes_requested`, `none` or `unknown` - the fold of the pull
    /// request's fetched review history, never a webhook-only fact. A
    /// decision read after the span loop, callers route an `unknown`
    /// (a failed lookup) to the retry path, never to approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_decision: Option<String>,
    /// The state is `Merged` and no `release_published` span followed the
    /// merge.
    pub unreleased: bool,
    /// An `issue_reopened` span exists.
    pub reopened: bool,
    /// A `force_started` span exists (issue #141): the operator's
    /// manual run trigger fired on this item at least once - the
    /// force-start flag of the state model, on for every later fold.
    pub force_started: bool,
    /// Count of `action_failed` spans whose `attrs.status == "failed"`
    /// (issue #151): discrete agent actions (file edits, commands, tool
    /// calls) that failed inside this item's runs. The in-run mask:
    /// a `run_finished` success in a run containing one never folds the
    /// item to `Answered` - the item stays `Failed`.
    pub action_failures: usize,
    /// Count of `action_failed` spans with `attrs.status == "ambiguous"`
    /// (issue #151): actions whose outcome could not be classified -
    /// surfaced for review, never silently a success, never a hard
    /// failure.
    pub action_ambiguous: usize,
    /// Count of `permission_denied` spans (issue #157): runs the
    /// permission gate stopped before anything ran - the work item
    /// asked for an elevated capability the operator manifest does not
    /// authorize. The distinct class the API and dashboard read; a
    /// denial is never a generic build failure.
    #[serde(default)] // pre-#157 views: no denial count in the JSON
    pub permission_denials: usize,
    /// Intake source attribution (issue #106): the item's first-carried
    /// spellings (see `attribution::first_in`), flat under the same
    /// names the span schema and JSON API use. Unset fields stay unset:
    /// a pre-#106 item serialises exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_ticket: Option<String>,
    /// Task-to-run provenance (issue #113): the run that created the
    /// item and the automation that executed it - the item's
    /// first-carried stamp (`provenance::first_run`). Unset fields stay
    /// unset: a pre-#113 item serialises exactly as before. The
    /// automation's name is display data (issue #117): the fold speaks
    /// it plain, stripped of any markdown link syntax, and a name that
    /// strips to nothing is no name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_automation: Option<String>,
    /// The external issue URL the latest run that carried one started
    /// from (`attrs.issue_url` of the newest non-empty `run_started`
    /// span, issue #121) - the originating GitHub issue, strictly
    /// separate from the item ref, which is the internal routing
    /// identifier. `None` when the trace carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
    /// The base branch the item's run context works from (issue #224):
    /// the latest `run_started`'s `attrs.base_branch`, kept current by
    /// `base_branch_changed` spans - the branch a rerun builds on.
    /// `None` when no run carried one (an unreadable checkout reports
    /// nothing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// Count of `base_branch_changed` spans (issue #224): the branches
    /// the run context moved between while the daemon stayed up.
    pub branch_changes: usize,
    /// Count of `contention` spans (issue #224): rerun or reply events
    /// the contention guard resolved while the item's run was queued or
    /// in flight.
    pub contentions: usize,
    /// The resolution the newest `contention` span took (issue #224):
    /// `rejected`, `deferred`, `replaced` or `elevated`. `None` when the
    /// item never contended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_contention: Option<String>,
    /// The item's accountable owner (issue #126): the email the intake
    /// queued it under - the first span's non-empty `attrs.owner`
    /// (`owners::first_in`, read the way `attribution::first_in` reads
    /// its fields). Unset means the item was queued owner-less (a
    /// pre-#126 item serialises exactly as before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The pinned rotation agent (issue #210): the item's newest
    /// `run_started` span's non-empty `attrs.agent` - the member whose
    /// credentials funded the item's newest run. The *newest* one: the
    /// pin is per-run, and the view shows the present truth, with an
    /// older run's pin superseded by a newer run's. Unset means no run
    /// of the item was ever pinned (the pre-#210 posture and the
    /// unconfigured rotation serialise exactly as before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The agent session identity (issue #1989): the item's newest
    /// non-empty `attrs.session` from `run_started`, `agent_exit`, or
    /// `run_finished` spans - the factory phase/session responsible for
    /// the run. The *newest* one wins: the session is per-run, and the
    /// view shows the present truth. Unset means no session identity
    /// was recorded (the pre-#1989 posture and the silent exit
    /// serialise exactly as before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The reviewer the open review round names (issue #129): the newest
    /// `spiral`-sourced `review_requested` span's `attrs.reviewer`. `None`
    /// while no review round ever opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    /// The open review round's token (issue #129): the newest
    /// `spiral`-sourced `review_requested` span's `attrs.token` - the
    /// supersession token an approval must carry to satisfy the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_token: Option<String>,
    /// A reconciled run re-entered live via the `run_resumed` transition
    /// (issue #841) and has not since finished. Consumed by the desktop
    /// fleet list as a distinct resumed marker.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resumed: bool,
    /// Exact call identifier of the resumed binding (`attrs.call_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_call_id: Option<String>,
    /// Marked stopped by a restart rather than by a run outcome; stays on
    /// the GitHub polling schedule past the activation grace window.
    #[serde(default, skip_serializing_if = "is_false")]
    pub restart_stopped: bool,
    /// Timestamp of the restart-stopped marker span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_stopped_ts: Option<String>,
    /// An `assignment_unknown` reconciliation span marked this item's
    /// assignment unknown and parked it (never transcript-derived).
    #[serde(default, skip_serializing_if = "is_false")]
    pub assignment_unknown: bool,
    /// Why an admitted job was cancelled before starting work (issue
    /// #6191): `attrs.reason` of the `job_cancelled` span that folded
    /// the item to [`ItemState::Cancelled`]. Unset for every other state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    /// The owner-set display title (issue #1595): the `attrs.title` of
    /// the latest `title_renamed` span. `None` when the item was never
    /// renamed - the UI falls back to the run-derived title then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The item's change revision (issue #1595, extended by issue #1568):
    /// the count of the item's change-carrying spans - a `title_renamed`
    /// span, a run's start, a run's finish, and a checkpoint. Zero until
    /// the item's first change.
    ///
    /// The rename endpoint compares it against the editor's expected
    /// revision and refuses a stale copy with 409 instead of clobbering a
    /// newer title. The run view's reads are keyed on it (issue #1568): a
    /// transcript tail read against the revision it answered for is a
    /// cache hit; a newer revision is a cache miss and supersedes the
    /// in-flight read.
    #[serde(default)]
    pub revision: usize,
    /// The newest `ci_completed` span's `attrs.conclusion` (issue #258):
    /// `success` or `failure` - the check failure the tracker answers
    /// with, surfaced where the item is shown instead of left buried in
    /// the span log. `None` while no readable check result exists; a
    /// later round's conclusion supersedes the earlier one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_conclusion: Option<String>,
    /// The queued event's label names (issue #242): `attrs.labels` of
    /// the newest `queued` span that carried a non-empty list - the
    /// labels the item was admitted under. The scheduler's priority,
    /// group membership and retry overrides read these. A pre-#242
    /// item (or a label-less admission) serialises exactly as before:
    /// the empty list never serialises.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// The granular failure reason of the item's newest stop (issue
    /// #212): `real_failure` for a failed run, `interrupted` for a
    /// harness-killed one, `split` for a marked-partial one - the one
    /// name the operator and the metrics read instead of inferring
    /// from the state alone. `None` while the item's newest stop needs
    /// no reason (in-flight, delivered, answered): a stale reason on a
    /// later stop-less item would be an inference, and the field never
    /// serialises with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Why the item is [`ItemState::Blocked`] (issue #5188):
    /// [`BLOCKED_QUOTA`] or [`BLOCKED_REFUSAL`]. `None` in every other
    /// state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Which step of the failed run failed (issue #212), read off the
    /// run's own spans (`failed_step::failed_step`): the finish's own
    /// `failed_step` attribute, the newest failed action's step, or the
    /// gate that stopped it. `None` unless the item's newest stop was a
    /// real failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
    /// The canonical run-log name the item's newest stop is diagnosed
    /// in (issue #193): `attrs.log` of the `run_started` span that
    /// recorded the stop's run - the name the failure-log route and
    /// the app's failure panel resolve under the store's `logs/runs/`
    /// area, so no surface ever reconstructs a path. For `Failed`,
    /// `Interrupted` and `Partial` it is the run the newest stop
    /// belongs to; for `Parked` and `RolledBack` - the attention
    /// states without a stop-run behind them - the newest run's log
    /// (the run whose work the rollback undrew, or whose stop parked
    /// the item). `None` for every other state, when no run carried a
    /// log name (a `pre-#124` trace, backfill out of scope), or when
    /// the item is mid-build after a failed round. Empty means no
    /// field; the JSON never serialises a guess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log: Option<String>,
    /// The status note the item's newest park carries (issue #186): the
    /// `parked` or `run_denied` span's own words - the executor's park
    /// note (`verifier unavailable`, `verifier status not published`),
    /// the scheduler's spent-retry-budget sentence, the anti-churn stop
    /// rule's note, or the dispatch denial's reason - folded, so the
    /// operator's surfaces show *why* a parked item sits parked instead
    /// of leaving that reason buried in the span log. The note rides
    /// only a live `Parked` state: a note on a delivered, queued or
    /// archived item would be a stale inference (the failure-reason
    /// precedent). `None` otherwise; the field never serialises one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub park_note: Option<String>,
    /// Count of `ci_feedback_retried` spans (issue #212): the CI
    /// failure feedback loop's revise rounds this item's PRs have
    /// spent. The per-PR round limit counts per PR in
    /// `ci_feedback`; the view count is the item-level sum every
    /// listing shows.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub ci_feedback_rounds: usize,
    /// The newest merge-confidence verdict (issue #211): the fold's read
    /// of the newest `spiral`-sourced `merge_confidence` span - the score
    /// and level the check run on the pull request carries, and the raw
    /// CI/verifier readings behind it. `None` while no verdict was ever
    /// published for the item; a later verdict supersedes the earlier one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_confidence: Option<crate::confidence::ConfidenceVerdict>,
    /// The newest merge gate's refusal reasons (issue #211): the fold's
    /// read of the newest `spiral`-sourced `merge_refused` span, in the
    /// gate's own stable order. Empty while the gate never refused; a
    /// later refusal replaces the earlier reasons wholesale.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_refusal_reasons: Vec<String>,
    /// The work item is archived (issue #189): an `archived` span put it
    /// away and no `restored` span has brought it back yet. Additive over
    /// the pre-#189 view: a false never serialises, so an unarchived
    /// item's JSON is byte-identical to what it was.
    #[serde(default, skip_serializing_if = "is_false")]
    pub archived: bool,
    /// The run context (issue #185): the newest `run_started` or
    /// `run_finished`-carried context - where the item's newest run
    /// executed (`worktree`, `isolated`, `shared`), read off the span
    /// record rather than inferred from the runner's code position.
    /// `None` while no run carried one: a pre-#185 item serialises
    /// exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<crate::factory::RunContext>,
    /// The newest sandbox allocation the item's runs recorded (issue
    /// #328): `warm`, `cold` or `unknown`, read off the newest sandbox
    /// lifecycle span carrying `attrs.sandbox_allocation` - how the
    /// item's most recent sandbox was acquired, the pool's own answer
    /// rather than an inference from timing. The newest event wins: a
    /// later run's allocation replaces the earlier one. `None` while
    /// no span recorded one: a pre-#328 item serialises exactly as
    /// before, and a run with no sandbox is indistinguishable from one
    /// that predates the field (the fold never invents an allocation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_allocation: Option<crate::factory::SandboxAllocation>,
    /// Count of spans that carried a `run_context` on a non-run record
    /// (issue #185): a context is only meaningful on a run-family
    /// record, so a `run_context` riding anything else is a misplaced
    /// stamp the fold surfaces as a count instead of silently
    /// swallowing or misapplying it. Zero never serialises.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub run_context_misplaced: usize,
    /// The runner fleet (issue #184): the newest `queued` or
    /// `run_started`-carried fleet the item's work resolved onto
    /// (`attrs.runner`, the same spelling the spans carry) - the fold's
    /// own record of the runner-pool identity, so the fleet the runs
    /// belong to reads straight off the view. The newest carries
    /// (`run_started` replaces the queued stamp, a later run replaces
    /// the earlier one); `None` while no span named one - a pre-#208
    /// item serialises exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    /// The workspace (issue #302): the named workspace the item's work
    /// ran in - `attrs.workspace`, stamped by the daemon's row fold, the
    /// newest span carrying a non-empty name wins. `None` is the
    /// unnamed default workspace every pre-#302 span implies: the item
    /// serialises exactly as before and the sidebar's group tree files
    /// it under the workspace-level default node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The credential source the item's newest run resolved (issue
    /// #357): `attrs.credential_source` of the newest `run_started` -
    /// `run_override`, `saved_secret`, `connected_account` or
    /// `environment_default`, the machine spellings the resolution
    /// contract's kinds carry. The newest run wins: a later run's
    /// resolution replaces the earlier one, so the card always names
    /// the source the item's most recent run rode. `None` while no run
    /// stamped one: a pre-#357 item serialises exactly as before - and
    /// an ambient run stamps its resolution, so "no value" means a run
    /// predates the contract, never a hidden default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<String>,
    /// The task intent the item's newest fast-path resolution carried
    /// (issue #169): `attrs.intent` of the newest `fast_path_resolved`
    /// span - `health_check` or `informational`, the snake_case
    /// spelling the spans carry. An item resolved without a build job
    /// shows the intent beside its answered state; a full-pipeline
    /// item (or a pre-#169 item) serialises exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<crate::intent::TaskIntent>,
    /// Whether the newest `agent_startup_failed` span's structured
    /// recovery instructions (issue #169) are still live: the
    /// `attrs.recovery` the span carried, passed to the next attempt's
    /// context envelope. `None` while the item never saw a startup
    /// failure - a pre-#169 item serialises exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_instructions: Option<String>,
    /// The environment-eligibility evaluations of this item (issue
    /// #1699): every `eligibility_evaluated` record the trace carries,
    /// newest-first, each one marked [`EligibilityEvaluation::stale`]
    /// when a newer evaluation for the same environment supersedes it.
    /// The trace keeps *every* evaluation - a failing-then-recovering
    /// scratch root folds to the fresh verdict, but the earlier record
    /// stays visible and marked stale, so nothing about the rejection
    /// history is silently dropped. Empty while the item never saw an
    /// evaluation - a pre-#1699 item serialises exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub eligibility_evaluations: Vec<crate::eligibility::EligibilityEvaluation>,
    /// The fallback decisions of this item (issue #1699): every
    /// `fallback_chosen` record the trace carries, newest-first - each
    /// naming the rejected environment, its reason code, and the chosen
    /// replacement. A reassignment without a named rejected environment
    /// is the silent fallback this issue exists to stop, and the
    /// fallback record's shape makes that unspellable. Empty while the
    /// item never saw a reassignment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<crate::eligibility::FallbackDecision>,
    /// The open background work of the item's newest failed turn (issue
    /// #4684): the finalization a prompt error stamped, the tool and
    /// subagent rows still outstanding, and whether they may still
    /// answer. `None` while no turn ever finalized - a pre-#4684 item
    /// serialises exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_background: Option<TurnBackground>,
    /// The item's subagents (issue #4682): every subagent the item's
    /// spans name, with its lifecycle state folded alongside the
    /// work-item states - `subagent_spawned`, `subagent_state` and
    /// `subagent_finished` records, each naming `attrs.subagent` as
    /// `parent.child`. A child record never moves the work item's own
    /// state; this table is where the children's lifecycle lives.
    /// Empty while the item never spawned a subagent: a pre-#4682
    /// item serialises exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<crate::subagent::SubagentView>,
    /// The item is paused on a usage limit (issue #4686): why, until
    /// when, and how many finished children it holds. `None` when it is
    /// not paused; the state itself stays `AwaitingInput`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_pause: Option<crate::quota_hold::QuotaPause>,
    /// The child results this item held while paused (issue #4686), each
    /// held, delivered or released. Empty never serialises.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_children: Vec<crate::quota_hold::HeldResult>,
}

/// The turn's open background work, as the newest finalization (issue
/// #4684) recorded it: the turn that failed, the tool and subagent
/// rows that were outstanding at the moment of failure, and whether
/// they may still report back. A later span may carry their answers;
/// the count stands for the moment of failure.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnBackground {
    /// The failing turn's identity (`attrs.turn_id`), when the
    /// producer stamps one - the key its continuations reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// Tool and subagent rows outstanding at the moment of failure.
    pub outstanding: u64,
    /// Whether the background work may still report back after the
    /// finalization.
    pub continuation: bool,
}

/// `skip_serializing_if` for the archive flag (issue #189): a false never
/// serialises, so a pre-#189 view's JSON is unchanged.
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// `skip_serializing_if` for the CI feedback round counter (issue #212):
/// a zero never serialises, so a pre-#212 view's JSON is unchanged.
fn is_zero_usize(count: &usize) -> bool {
    *count == 0
}

/// Chronological sort key of a span timestamp (the tuple [`Span::ts_key`]
/// returns); an alias for the fold's bookkeeping.
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// The queued event's label names (issue #242): `attrs.labels` as a
/// string list. `None` when the span carries none - only a non-empty,
/// all-string list reads.
fn labels_of(span: &crate::span::Span) -> Option<Vec<String>> {
    let labels = span.attrs.get("labels")?.as_array()?;
    let names: Vec<String> = labels
        .iter()
        .filter_map(|label| label.as_str().map(str::to_string))
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

/// One state move the fold made (issue #209): the record that caused it,
/// the two states, and the item. The observability fan-out turns these
/// into outbound events keyed on the record's identity plus the catalog
/// generation, so a re-ingested (retried) record can never double-emit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    /// The causing span's identity (`span.id`, FNV-1a of the source
    /// record) - the dedup key's record half.
    pub span_id: String,
    /// The work item the transition belongs to (`None` on a fleet-level
    /// span that moved something it cannot name).
    pub item: Option<ItemRef>,
    /// The state before the move (`None` when the item had no state yet).
    pub from: Option<ItemState>,
    /// The state after the move.
    pub to: Option<ItemState>,
    /// The timestamp of the causing span (the event's `ts`).
    pub ts: String,
}

/// Fold one item's spans (in `ts` order) into its [`ItemView`]. Spans are
/// applied in order: each kind sets the state per the ADR-0001 F4 table,
/// kinds not listed leave it unchanged. An empty slice folds to the
/// default view (`state: None`, nothing seen).
pub fn fold(spans: &[Span]) -> ItemView {
    fold_traced(spans, None)
}

/// The same fold with an optional transition trace (issue #209): when
/// `trace` is `Some`, every state move records one [`Transition`] - the
/// exact per-span attribution of the fold's state work, nothing more.
/// The fold's every other behaviour (`view`, its serialisation, its
/// guards) is byte-identical to [`fold`]; parity is pinned by test.
pub fn fold_traced(spans: &[Span], mut trace: Option<&mut Vec<Transition>>) -> ItemView {
    let mut view = ItemView::default();
    let mut state: Option<ItemState> = None;
    // The open usage-limit wait and the stop's named cause (issue #5188).
    let mut quota_waiting = false;
    let mut blocked_reason: Option<&str> = None;

    // A `pr_merged` has been folded, and whether a `release_published`
    // came after the latest such merge (the "unreleased" bookkeeping).
    let mut released_after_merge = false;
    // Any `pr_opened` span has been folded ("no pr_opened span so far").
    let mut pr_seen = false;
    // Per-action failures (issue #151): the in-run mask - a run whose
    // discrete actions failed or ended ambiguously must not fold to
    // `Answered` on that run's success. Reset at every `run_started`; a
    // retried round re-arms it. The ambiguous half is the
    // review-required mask (criterion 6): an empty-change-list action is
    // surfaced for review, never silently a success.
    let mut in_run_action_failed = false;
    let mut in_run_action_ambiguous = false;
    // The failure-log bookkeeping (issue #193): `attrs.log` of every
    // `run_started`, by run - the fold's only source for where a run's
    // diagnostic log lives - and the run the newest stop-setting span
    // names (the spans that move the state to a stop state).
    let mut run_log_names: BTreeMap<u64, String> = BTreeMap::new();
    let mut stop_run: Option<u64> = None;
    let mut last_ts_key: Option<TsKey> = None;
    // The span `last_ts` names (issue #5069).
    let mut newest: Option<&Span> = None;
    // The archive bookkeeping (issue #189): whether an `archived` span was
    // folded and no `restored` span brought it back yet, and the state the
    // item held at that archive moment - the restore's return target
    // (`None`, a never-started item, restores to `Queued`).
    let mut archived = false;
    let mut pre_archive: Option<ItemState> = None;
    // The park's status note (issue #186): the newest park-folding
    // span's own words, kept by the span loop and attached only while
    // the state it folded to still stands.
    let mut park_note: Option<String> = None;
    // Parked for an agent CLI update, the one park a retry resumes.
    let mut cli_parked = false;
    // The turn rows (issue #4684): every tool or subagent observation
    // this stream carries, open until its own observation settles -
    // what the finalization reads as its outstanding set at the
    // moment of failure, and what the background's late answers
    // resolve. A later observation of the same id wins.
    let mut turn_rows: BTreeMap<String, &'static str> = BTreeMap::new();

    // The subagent lifecycle (issue #4682): the item's children, each
    // with its own folded state - updated by the loop, emptied into
    // the view after it.
    let mut subagents = crate::subagent::subagent_book();
    // The attempt an accepted resume names (issue #4678): only its own
    // acknowledgement moves the item.
    let mut resume_attempt: Option<u64> = None;

    for span in spans {
        // last_ts: the newest span's ts. Ties (same key) pick the later
        // span, so the last span read wins; a ts without a usable sort
        // key only fills an empty slot.
        // A mergeability read is the watcher looking, not the item moving
        // (issue #5135).
        // Watching and scoring an item is not news to the operator
        // (issue #5069).
        let quiet = matches!(
            span.kind.as_str(),
            crate::reconcile::PR_OBSERVED
                | "verdict_score"
                | "verdict_aggregated"
                | crate::work_type::WORK_CLASSIFIED
        );
        view.activity.0 += usize::from(!quiet);
        if span.kind == crate::secrets::HARDENING_SPAN_KIND {
            if let Some(hardening) = crate::secrets::SecretsHardening::from_span(span) {
                view.secrets_hardening = Some(hardening);
            }
        }
        // A conversation is never quoted on a row.
        let previewable = !quiet
            && !crate::chat::is_chat_span(span)
            && span.kind != crate::task_chat::CHAT_MESSAGE_KIND;
        match span.ts_key() {
            _ if span.kind == crate::reconcile::PR_OBSERVED => {}
            Some(key) => {
                if last_ts_key.is_none_or(|prev| key >= prev) {
                    view.last_ts = Some(span.ts.clone());
                    last_ts_key = Some(key);
                    if previewable {
                        newest = Some(span);
                    }
                }
            }
            None if view.last_ts.is_none() => {
                view.last_ts = Some(span.ts.clone());
                newest = previewable.then_some(span);
            }
            None => {}
        }
        // Distinct run numbers, first-appearance order.
        if let Some(run) = span.run {
            if !view.runs.contains(&run) {
                view.runs.push(run);
            }
            // The run's own record of its diagnostic log (issue #193):
            // `attrs.log` of the `run_started` that opened the run -
            // a later record for the same run number replaces the
            // earlier one (the newest start wins the name).
            if span.kind == "run_started" {
                if let Some(name) = attr_str(&span.attrs, "log") {
                    run_log_names.insert(run, name);
                }
            }
        }
        // The item reference of the folds' spans.
        if let Some(item) = &span.item {
            view.item = Some(item.clone());
        }

        // ------------------------------------------------------------
        // The chat write barrier (issue #149): a span marked
        // `session_kind = "chat"` is a post-run chat session record -
        // conversation, not pipeline. The fold keeps its last_ts (the
        // session is real activity on the item), but the whole state
        // match below is skipped, so a chat span (whatever kind its
        // `kind` names - even a pipeline kind smuggled in) can never
        // move the work item's state, PR, run bookkeeping or verdicts.
        // Rust/crates/spiral-core/src/chat.rs:is_chat_span is the key.
        if crate::chat::is_chat_span(span) {
            continue;
        }

        // The run context (issue #185): a run-family record carries
        // where the run executed - the newest run's context is the
        // view's, a later run superseding the earlier one. A context on
        // any other kind is a misplaced stamp: surfaced as a count
        // (never a state move, never a silent swallow), while the run's
        // own view field keeps the newest genuine value.
        if let Some(context) = span.run_context {
            if span.kind == "run_started" || span.kind == "run_finished" {
                view.run_context = Some(context);
            } else {
                view.run_context_misplaced += 1;
            }
        }

        // The sandbox allocation (issue #328): a sandbox lifecycle
        // record carries how its sandbox was acquired - `attrs.
        // sandbox_allocation` (`warm`, `cold` or `unknown`) - the pool's
        // own event-driven answer, never inferred from timing or state.
        // The newest event wins: a later run's allocation replaces the
        // earlier one, so the view always names the mode the item's
        // most recent sandbox rode in. An unparseable or missing value
        // keeps the last-carried mode (never invents one); a null or
        // absent stamp is simply no event, and the item stays without
        // an allocation rather than defaulting to a real mode.
        if is_sandbox_lifecycle_span(&span.kind) {
            if let Some(raw) = attr_str(&span.attrs, crate::factory::ATTR_SANDBOX_ALLOCATION) {
                if let Some(allocation) = crate::factory::SandboxAllocation::parse_name(&raw) {
                    view.sandbox_allocation = Some(allocation);
                }
            }
        }

        // The runner fleet (issue #184): a queued or run-family record
        // carries the fleet the item's work resolves onto (`attrs.runner`,
        // the same spelling the spans carry) - the newest carries, a
        // later run replacing the earlier one, so the view always names
        // the fleet the item's most recent work belongs to. A fleet stamp
        // on any other kind is never read: the state table stays honest
        // and the pre-#208 items carry no runner at all.
        if span.kind == "queued" || span.kind == "run_started" {
            if let Some(runner) = span.attrs.get("runner").and_then(|v| v.as_str()) {
                if !runner.is_empty() {
                    view.runner = Some(runner.to_string());
                }
            }
        }

        // The workspace (issue #302): any span may stamp
        // `attrs.workspace` with the named workspace its work ran in -
        // the newest stamp wins, a later name replacing an earlier one,
        // so the view always names the workspace the item's most recent
        // work belongs to. An absent or empty stamp keeps the
        // last-carried name (and a span-set default of `None` means the
        // unnamed default workspace).
        if let Some(workspace) = attr_str(&span.attrs, "workspace") {
            view.workspace = Some(workspace);
        }

        // The credential source (issue #357): the newest `run_started`
        // stamps where its run's credential came from - `attrs.
        // credential_source`, the machine spelling of the resolution's
        // winning source kind. The newest run wins: a later run's
        // resolution replaces the earlier one, so the card always names
        // the source the item's most recent run rode. A stamp on any
        // other kind is never read: the fold reads the run's own record,
        // and an item with no stamped run simply carries none.
        if span.kind == "run_started" {
            if let Some(source) = attr_str(&span.attrs, "credential_source") {
                view.credential_source = Some(source);
            }
        }

        // The transition trace (issue #209): the state before this
        // span's match arm ran - the move the arm makes (if any) is
        // attributed to exactly this span after the match.
        let before = state;

        // The turn rows (issue #4684): a tool or subagent observation
        // opens its row while it is unanswered, and its own terminal
        // observation closes it - a later observation of the same id
        // wins, so the background's late answer resolves the row.
        if let Some((id, kind)) = crate::turn_activity::row_of(span) {
            if crate::turn_activity::classify(std::slice::from_ref(span)).settled() {
                turn_rows.remove(&id);
            } else {
                turn_rows.insert(id, kind);
            }
        }

        let overall_fail = span.attrs.get("overall").and_then(Value::as_str) == Some("fail");
        let status_success = span.attrs.get("status").and_then(Value::as_str) == Some("success");
        match span.kind.as_str() {
            "event_seen" => {
                if state.is_none() {
                    state = Some(ItemState::Seen);
                }
            }
            "queued" => {
                if !matches!(
                    state,
                    Some(ItemState::Building)
                        | Some(ItemState::Verifying)
                        | Some(ItemState::AwaitingInput)
                ) && !(quota_waiting && state == Some(ItemState::Blocked))
                {
                    state = Some(ItemState::Queued);
                }
                // The queued event's labels (issue #242): the newest
                // `queued` span carrying a non-empty list wins - the
                // admission's read of the issue. Absent or empty keeps
                // the last-carried set.
                if let Some(labels) = labels_of(span) {
                    view.labels = labels;
                }
            }
            // The fast path (issue #169): a health-check ping or an
            // informational request resolved without a run - one span,
            // one response, no build job queued, nothing ever
            // started. The span's `attrs.intent` rides the view, and
            // the item lands in `Answered`: the question was closed
            // here, not by a pipeline verdict. The same guard `queued`
            // has - a build or verify run in flight is never dragged
            // back to answered by a ping that arrived while it ran.
            "fast_path_resolved" => {
                if let Some(read) = span
                    .attrs
                    .get("intent")
                    .and_then(Value::as_str)
                    .and_then(crate::intent::TaskIntent::parse_name)
                {
                    view.intent = Some(read);
                }
                if !matches!(
                    state,
                    Some(ItemState::Building) | Some(ItemState::Verifying)
                ) {
                    state = Some(ItemState::Answered);
                }
            }
            // The startup failure (issue #169): the newest structured
            // recovery instructions ride the view, so an operator (and
            // the next attempt's context) reads them where the item is
            // shown instead of hunting the span log. A span without a
            // readable `recovery` leaves the last one standing.
            "agent_startup_failed" => {
                if let Some(recovery) = span.attrs.get("recovery").and_then(Value::as_str) {
                    if !recovery.is_empty() {
                        view.recovery_instructions = Some(recovery.to_string());
                    }
                }
            }
            // The drain re-queue (issue #155): a waiting job handed to
            // the fresh queue after a definition reload. The same guard
            // as `queued` - a run in flight is never dragged back - and
            // the fresh run id rides the span itself (`run`), so the
            // view's run list grows with the new number (from_run stays
            // in the attrs, readable in the trail).
            "run_requeued" => {
                if !matches!(
                    state,
                    Some(ItemState::Building) | Some(ItemState::Verifying)
                ) {
                    state = Some(ItemState::Queued);
                }
            }
            // Per-action failure (issue #151): a discrete agent action -
            // file edit, command, tool call - that failed, ended
            // ambiguously, or succeeded. The counters surface the bad
            // outcomes always; the failed status flips a `Building` item
            // to `Failed` at the span (the empty-run gate's precedent);
            // both the failed and the ambiguous status mask the in-run
            // success. `succeeded` is the explicit success record: the
            // fold's default assumption, it flips nothing.
            "action_failed" => match span.attrs.get("status").and_then(Value::as_str) {
                Some("failed") => {
                    view.action_failures += 1;
                    in_run_action_failed = true;
                    stop_run = span.run;
                    if state == Some(ItemState::Building) {
                        state = Some(ItemState::Failed);
                    }
                }
                Some("ambiguous") => {
                    view.action_ambiguous += 1;
                    in_run_action_ambiguous = true;
                }
                Some("succeeded") => {}
                Some(_) | None => {}
            },
            "run_started" => {
                // The terminal-state gate (issue #256): a bare run record
                // may only set the build phase when the item still sits in
                // a queue-side, build-side or review-side phase. The
                // terminal deliver phases - merged, released, live,
                // closed, rolled back - never regress: a late or
                // intermediate run record (a replayed event, a parallel
                // automation, an old ledger row) must not drag a
                // delivered item back to `Building` before an explicit
                // phase signal does (`issue_reopened`, `force_started`,
                // `retry_initiated` - the operator-initiated re-queue
                // kinds). Everything else keeps today's behaviour.
                if !matches!(
                    state,
                    Some(ItemState::Merged)
                        | Some(ItemState::Released)
                        | Some(ItemState::Live)
                        | Some(ItemState::Closed)
                        | Some(ItemState::RolledBack)
                        | Some(ItemState::Archived)
                        | Some(ItemState::Resuming)
                ) {
                    state = Some(ItemState::Building);
                }
                view.stop_pending = false;
                // The run's origin (issue #121): the external issue URL
                // the newest run carried, read straight off the span -
                // never derived from the run number or the item ref.
                if let Some(url) = attr_url(span) {
                    view.issue_url = Some(url);
                }
                // The run's base branch (issue #224): the checkout's
                // branch at dispatch - what a rerun builds on, until a
                // later change span moves it. A run dispatched on no
                // branch records none: an earlier run's is not its own.
                // Older traces spell that `HEAD` (issue #4687).
                view.base_branch =
                    attr_str(&span.attrs, "base_branch").filter(|branch| branch != "HEAD");
                in_run_action_failed = false;
                in_run_action_ambiguous = false;
                view.resumed = false;
                view.resumed_call_id = None;
                view.restart_stopped = false;
                view.restart_stopped_ts = None;
                view.assignment_unknown = false;
                // A new run starts its own turn rows (issue #4684):
                // what ran before it carries over through the trail,
                // not through this bookkeeping.
                turn_rows.clear();
            }
            // Reconciled admission (issue #841): a verified live child
            // re-enters building (or verifying when a PR/phase says so)
            // cleanly — never seeded into a retired/terminal set — and
            // clears restart-stopped and unknown-assignment markers.
            crate::inflight_reconcile::RUN_RESUMED_KIND => {
                if !matches!(
                    state,
                    Some(
                        ItemState::Merged
                            | ItemState::Released
                            | ItemState::Live
                            | ItemState::Closed
                            | ItemState::RolledBack
                            | ItemState::Archived
                    )
                ) {
                    let phase = span.attrs.get("phase").and_then(Value::as_str);
                    state = Some(
                        if phase == Some("verifying") || (pr_seen && phase != Some("building")) {
                            ItemState::Verifying
                        } else {
                            ItemState::Building
                        },
                    );
                    view.resumed = true;
                    view.resumed_call_id = span
                        .attrs
                        .get("call_id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    view.restart_stopped = false;
                    view.restart_stopped_ts = None;
                    view.assignment_unknown = false;
                    view.stop_pending = false;
                    in_run_action_failed = false;
                    in_run_action_ambiguous = false;
                    if let Some(url) = attr_url(span) {
                        view.issue_url = Some(url);
                    }
                }
            }
            // Restart-stopped (issue #841): stopped by the daemon restart,
            // not by a run outcome. Never overrides a delivered terminal
            // outcome, and stays on the polling schedule past the
            // activation grace window (see `on_polling_schedule`).
            crate::inflight_reconcile::RESTART_STOPPED_KIND => {
                if matches!(
                    state,
                    None | Some(
                        ItemState::Seen
                            | ItemState::Queued
                            | ItemState::Building
                            | ItemState::Verifying
                            | ItemState::Parked
                            | ItemState::Stopped
                            | ItemState::Failed
                            | ItemState::Interrupted
                    )
                ) {
                    state = Some(ItemState::Parked);
                    view.restart_stopped = true;
                    view.restart_stopped_ts = Some(span.ts.clone());
                    view.resumed = false;
                    view.resumed_call_id = None;
                    view.assignment_unknown = false;
                    view.stop_pending = false;
                }
            }
            // Unreadable / foreign / encrypted assignment record: mark
            // the assignment unknown and park its work item — never
            // recover from transcript text.
            crate::inflight_reconcile::ASSIGNMENT_UNKNOWN_KIND => {
                if !matches!(
                    state,
                    Some(
                        ItemState::Merged
                            | ItemState::Released
                            | ItemState::Live
                            | ItemState::Closed
                            | ItemState::RolledBack
                            | ItemState::Archived
                    )
                ) {
                    view.assignment_unknown = true;
                    view.resumed = false;
                    view.resumed_call_id = None;
                    state = Some(ItemState::Parked);
                }
            }
            // Run control (issue #4678). A request alone never says the
            // run stopped; the runner's acknowledgement does.
            crate::run_control::STOP_REQUESTED_KIND => view.stop_pending = true,
            crate::run_control::STOP_ACKNOWLEDGED_KIND => {
                use crate::run_control::StopOutcome;
                match crate::run_control::stop_outcome(span) {
                    Some(StopOutcome::Stopped) => {
                        view.stop_pending = false;
                        stop_run = span.run;
                        if matches!(
                            state,
                            None | Some(ItemState::Queued)
                                | Some(ItemState::Building)
                                | Some(ItemState::Interrupted)
                                | Some(ItemState::Failed)
                                | Some(ItemState::Resuming)
                                | Some(ItemState::Continued)
                        ) {
                            state = Some(ItemState::Stopped);
                        }
                    }
                    Some(StopOutcome::AlreadyFinished) => view.stop_pending = false,
                    Some(StopOutcome::Unconfirmed) | None => {}
                }
            }
            // Both are appended only for a stopped or interrupted run; an
            // interrupted one still reads `Building` off the item file,
            // its finish being a fleet record.
            crate::run_control::RESUME_REQUESTED_KIND => {
                if matches!(
                    state,
                    Some(ItemState::Stopped)
                        | Some(ItemState::Interrupted)
                        | Some(ItemState::Building)
                ) {
                    state = Some(ItemState::Resuming);
                    resume_attempt = crate::run_control::attempt_of(span);
                }
            }
            crate::run_control::RESUME_ACKNOWLEDGED_KIND => {
                if crate::run_control::attempt_of(span) == resume_attempt {
                    // A release that never started holds nothing.
                    if crate::run_control::resume_failed(span) {
                        if matches!(state, Some(ItemState::Resuming | ItemState::Continued)) {
                            state = Some(ItemState::Interrupted);
                        }
                    } else if state == Some(ItemState::Resuming) {
                        state = Some(ItemState::Building);
                    }
                }
            }
            crate::run_control::CONTINUED_KIND => {
                if matches!(
                    state,
                    Some(ItemState::Stopped)
                        | Some(ItemState::Interrupted)
                        | Some(ItemState::Building)
                ) {
                    state = Some(ItemState::Continued);
                    resume_attempt = crate::run_control::attempt_of(span);
                }
            }
            // An operator's cancel drops the interrupted run, and with it
            // the queue hold.
            crate::run_control::CANCEL_KIND => {
                view.stop_pending = false;
                if matches!(
                    state,
                    Some(ItemState::Stopped)
                        | Some(ItemState::Resuming)
                        | Some(ItemState::Continued)
                ) {
                    state = Some(ItemState::Interrupted);
                }
            }
            "contention" => {
                // The contention guard's verdict (issue #224): the span
                // itself speaks in the timeline; the fold keeps the
                // count and the newest resolution on the item.
                view.contentions += 1;
                if let Some(resolution) = attr_str(&span.attrs, "resolution") {
                    view.last_contention = Some(resolution);
                }
            }
            "base_branch_changed" => {
                // A run-context branch move (issue #224): the new branch
                // is what the context works from now.
                view.branch_changes += 1;
                if let Some(branch) = attr_str(&span.attrs, "new") {
                    view.base_branch = Some(branch).filter(|branch| branch != "HEAD");
                }
            }
            "ci_completed" => {
                if let Some(sha) = attr_sha(span) {
                    view.head_sha = Some(sha);
                }
                // The check result itself is surfaced (issue #258): the
                // newest round's conclusion wins - a failure stays
                // visible in the view until a later round succeeds.
                if let Some(conclusion) = span
                    .attrs
                    .get("conclusion")
                    .and_then(|v| v.as_str())
                    .filter(|c| !c.is_empty())
                {
                    view.ci_conclusion = Some(conclusion.to_string());
                }
            }
            "pr_opened" => {
                pr_seen = true;
                if let Some(pr) = attr_u64(&span.attrs, "pr") {
                    view.pr = Some(pr);
                }
                if let Some(sha) = attr_sha(span) {
                    view.head_sha = Some(sha);
                }
                state = Some(ItemState::Verifying);
            }
            "verdict" => {
                // The latest verdict, whatever it says (issue #33): a
                // span without a readable overall leaves it unchanged.
                if let Some(verdict) = verdict_from_span(span) {
                    view.verdict = Some(verdict.overall);
                }
                // The reviewed commit (issue #237): the SHA the verdict
                // judged, folded alongside the verdict itself - the
                // merge gate's mismatch guard reads it back.
                if let Some(sha) = attr_sha(span) {
                    view.verified_sha = Some(sha);
                }
                if overall_fail {
                    view.retries += 1;
                    state = Some(ItemState::Building);
                }
            }
            // The scored-turn layer (issue #4688): a scoring observation
            // and an emitted aggregate carry eval facts, not lifecycle
            // facts - no state flips, no verdict overwrite, no retry
            // count moves. The aggregation reads them
            // (`crate::verdict_aggregation`); the fold keeps the state
            // machine exactly as the unscored world built it, so every
            // existing consumer parses a store that carries the new
            // kinds unchanged.
            "verdict_score" | "verdict_aggregated" => {}
            "run_finished" => {
                view.resumed = false;
                view.resumed_call_id = None;
                view.restart_stopped = false;
                view.restart_stopped_ts = None;
                view.assignment_unknown = false;
                // Per-action mask (issue #151): a successful finish may
                // only fold to `Answered` when the run's discrete actions
                // neither failed nor ended ambiguously inside it - the
                // green-run-with-failures mask, and the review-required
                // mask for the ambiguous half (an empty change list is
                // surfaced for review, never marked completed). A retried
                // round re-arms the mask at its own `run_started`.
                //
                // The non-failure stops (issue #217): the finish's own
                // status names the stop the runner judged - `split` (the
                // agent's explicit partial mark), `interrupted` (or the
                // legacy `timeout` spelling - a timeout or signal kill),
                // `no_change_needed` (the agent's explicit no-change
                // determination). Each folds to its own item state, only
                // from `Building` - the same one-gate precedent every
                // status flip follows; anything else (a finish off
                // `Building`, the unmasked success-with-PR case) leaves
                // the state unchanged.
                let status = span.attrs.get("status").and_then(Value::as_str);
                // Every finish is potentially the newest stop's
                // evidence (issue #193): the failure log anchors on the
                // run the finish names, whatever the status folds to.
                stop_run = span.run;
                if status_success && !pr_seen && !in_run_action_failed && !in_run_action_ambiguous {
                    state = Some(ItemState::Answered);
                } else if status == Some("split")
                    && !in_run_action_failed
                    && !in_run_action_ambiguous
                    && state == Some(ItemState::Building)
                {
                    // The split mask matches the scorecard's: the
                    // agent's mark is honored only when the run's
                    // discrete actions did not fail or end ambiguously
                    // - a marked run that still failed its actions is
                    // a failure (the mask falls through to `Failed`).
                    state = Some(ItemState::Partial);
                } else if (status == Some("interrupted") || status == Some("timeout"))
                    && state == Some(ItemState::Building)
                {
                    // The kill is the stop reason: no negative mask -
                    // the harness ended the run whatever it was doing.
                    state = Some(ItemState::Interrupted);
                } else if status == Some("no_change_needed")
                    && !in_run_action_failed
                    && !in_run_action_ambiguous
                    && state == Some(ItemState::Building)
                {
                    state = Some(ItemState::Closed);
                } else if status == Some("checkpoint")
                    && !in_run_action_failed
                    && !in_run_action_ambiguous
                    && state == Some(ItemState::Building)
                {
                    // The mid-step human input checkpoint (issue #160):
                    // the agent's own pause - the run finished waiting,
                    // the work resumes in a later run's checkpoint
                    // resume. The same mask discipline the `split` mark
                    // keeps: a pausing run whose discrete actions
                    // failed or ended ambiguously is a failure
                    // whatever the mark said.
                    state = Some(ItemState::AwaitingInput);
                } else if !status_success && state == Some(ItemState::Building) {
                    // An operational stop the runner named (issue #5188)
                    // is not a failure of the work.
                    let named = span.attrs.get(BLOCKED_ATTR).and_then(Value::as_str);
                    match named {
                        Some(reason @ (BLOCKED_QUOTA | BLOCKED_REFUSAL)) => {
                            state = Some(ItemState::Blocked);
                            blocked_reason = Some(reason);
                            quota_waiting = false;
                        }
                        _ => state = Some(ItemState::Failed),
                    }
                }
                // A success with a pull request so far leaves the state
                // (verifying, …) unchanged; any other status off
                // `Building` leaves it unchanged too.
            }
            // The mid-step checkpoint record's own spans (issue #160):
            // the pause, the resume, the cancel and the deadline
            // expiry - each the one-gate move the statuses follow
            // (flip only from the state they name), so a replayed or
            // stale record never drags a delivered or mid-flight item.
            // The turn-finalization projection (issue #4684): the span
            // a prompt error stamps closes the turn for new input - a
            // mid-flight item goes terminal for input - while the
            // background keeps applying: nothing here blocks a later
            // span from folding, an unmarked guard would be the
            // pitfall. A turn that closed without a continuation
            // heals its rows at the drain; a continuation keeps them
            // open for their answers until they drain or the window
            // passes (the projection owns the exact outcomes).
            "agent_turn_finalized" => {
                if matches!(state, Some(ItemState::Building) | Some(ItemState::Planning)) {
                    state = Some(ItemState::Failed);
                }
                view.turn_background = Some(TurnBackground {
                    turn: attr_str(&span.attrs, crate::turn_activity::TURN_ID_ATTR),
                    outstanding: turn_rows.len() as u64,
                    continuation: span
                        .attrs
                        .get("continuation")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
                if !view
                    .turn_background
                    .as_ref()
                    .is_some_and(|background| background.continuation)
                {
                    // The rows heal with the turn: the projection
                    // closed them at the drain.
                    turn_rows.clear();
                }
            }
            "checkpoint" => {
                if state == Some(ItemState::Building) {
                    state = Some(ItemState::AwaitingInput);
                }
            }
            "checkpoint_resumed" => {
                if state == Some(ItemState::AwaitingInput) {
                    state = Some(ItemState::Building);
                }
            }
            "checkpoint_cancelled" => {
                if state == Some(ItemState::AwaitingInput) {
                    state = Some(ItemState::Failed);
                }
            }
            "checkpoint_expired" => {
                if state == Some(ItemState::AwaitingInput) {
                    state = Some(ItemState::Failed);
                }
            }
            // The quota wait record's own spans (issue #158), the
            // mirror of the checkpoint set: the wait's span is the
            // fold's one-gate move beside the finish's own checkpoint
            // status, and the resume, cancel and expiry are the same
            // one-gate moves the record's statuses follow (flip only
            // from the state they name), so a replayed or stale record
            // never drags a delivered or mid-flight item.
            "quota_wait" => {
                // The pausing run's own `checkpoint` finish may sort
                // either side of this span.
                if matches!(
                    state,
                    Some(ItemState::Building) | Some(ItemState::AwaitingInput)
                ) {
                    state = Some(ItemState::Blocked);
                    blocked_reason = Some(BLOCKED_QUOTA);
                    quota_waiting = true;
                }
            }
            "quota_resumed" => {
                if quota_waiting && state == Some(ItemState::Blocked) {
                    state = Some(ItemState::Building);
                    quota_waiting = false;
                }
            }
            "quota_cancelled" | "quota_expired" => {
                if quota_waiting && state == Some(ItemState::Blocked) {
                    state = Some(ItemState::Failed);
                    quota_waiting = false;
                }
            }
            // The empty-run gate (issue #177): a run that produced no
            // commits fails. Only a `Building` item flips - an item
            // already verifying carries a pull request with real
            // commits from an earlier round, and that work is not
            // empty.
            "empty_run" => {
                stop_run = span.run;
                if state == Some(ItemState::Building) {
                    state = Some(ItemState::Failed);
                }
            }
            // The anti-churn gate (issue #180): a run whose measured
            // diff the gate rejected (cosmetic, speculative,
            // coverage-padding, megadiff) fails - the empty-run
            // precedent. Only a `Building` item flips, for the same
            // reason the empty-run gate only flips one.
            "anti_churn" => {
                stop_run = span.run;
                if state == Some(ItemState::Building) {
                    state = Some(ItemState::Failed);
                }
            }
            // The improvement-PR intake's rejection (issue #180,
            // handoff 8): a proposal the protocol cannot prove fails -
            // no lane the body spelled, no served invariant, no pillar,
            // empty words. A `Building` item fails in place (the
            // anti-churn precedent); anything later keeps its state,
            // and an accepted decision folds like any other fact.
            "governance_intake" => {
                if span.attrs.get("decision").and_then(|d| d.as_str()) == Some("rejected") {
                    stop_run = span.run;
                    if state == Some(ItemState::Building) {
                        state = Some(ItemState::Failed);
                    }
                }
            }
            // The diff-size guard (issue #243): a run whose changeset
            // exceeds the configured `max_diff_lines` fails - the
            // empty-run and anti-churn precedent. Only a `Building`
            // item flips, for the same reason every gate only flips
            // one: an item already verifying carries an earlier
            // round's real work.
            "diff_size_exceeded" => {
                stop_run = span.run;
                if state == Some(ItemState::Building) {
                    state = Some(ItemState::Failed);
                }
            }
            // The commit-attribution policy's reject (issue #203): a
            // run whose worktree commits carry an author the factory's
            // policy did not approve fails - the gates' precedent,
            // reject never strip. Only a `Building` item flips, for the
            // same reason every gate only flips one: an item already
            // verifying carries an earlier round's real work.
            "commit_attribution_violation" => {
                stop_run = span.run;
                if state == Some(ItemState::Building) {
                    state = Some(ItemState::Failed);
                }
            }
            // The permission gate (issue #157): a run the operator
            // manifest stopped before anything ran. The counter is the
            // distinct class the API and dashboard read; the flip is
            // the empty-run precedent - the run's own failure record
            // (the `run_finished` it carries) would fail a `Building`
            // item anyway, and the span names why.
            "permission_denied" => {
                view.permission_denials += 1;
                stop_run = span.run;
                if state == Some(ItemState::Building) {
                    state = Some(ItemState::Failed);
                }
            }
            // The CI failure feedback loop's revise round (issue #212):
            // a failing check answered with a queued fix round for the
            // PR's head SHA - the item is no longer verifying-and-
            // waiting, the loop is running again. The same terminal-
            // state gate as `run_started` (a delivered item never
            // regresses; a late or replayed round span is inert), and
            // the round count rides the view.
            "ci_feedback_retried" => {
                view.ci_feedback_rounds += 1;
                if !matches!(
                    state,
                    Some(ItemState::Merged)
                        | Some(ItemState::Released)
                        | Some(ItemState::Closed)
                        | Some(ItemState::Live)
                        | Some(ItemState::RolledBack)
                        | Some(ItemState::Archived)
                ) {
                    state = Some(ItemState::Building);
                }
            }
            "pr_merged" => {
                state = Some(ItemState::Merged);
                released_after_merge = false;
            }
            "release_published" => {
                if state == Some(ItemState::Merged) {
                    state = Some(ItemState::Released);
                    released_after_merge = true;
                }
            }
            "deploy_healthy" => state = Some(ItemState::Live),
            "rolled_back" => state = Some(ItemState::RolledBack),
            // Cancelled at dispatch (issue #6191): an admitted, waiting
            // item (`Queued` / `Seen` / pre-state) that never entered
            // `Building` moves to `Cancelled` with its reason. A later
            // re-queue (`queued` / `force_started`) moves it on again;
            // a cancellation arriving after a run started never rewrites
            // the in-flight or finished run's state.
            "job_cancelled" => {
                if matches!(
                    state,
                    None | Some(ItemState::Seen) | Some(ItemState::Queued)
                ) {
                    state = Some(ItemState::Cancelled);
                    view.cancel_reason = span
                        .attrs
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
            "parked" => {
                cli_parked = false;
                // The park's status note (issue #186): the newest park's
                // own words, folded with the state move - a re-park
                // replaces the earlier note wholesale, so the view
                // speaks the present truth.
                state = Some(ItemState::Parked);
                park_note = park_note_of(span);
            }
            // An agent CLI too old for the run (issue #5060): waits for
            // the operator's update, never a failure.
            crate::cli_version::UPDATE_KIND => {
                cli_parked = true;
                state = Some(ItemState::Parked);
                park_note = park_note_of(span);
            }
            // The dispatch-time denial (issue #208): a queued run
            // refused before it started - the owner's authority lapsed
            // mid queue, or the fleet's access said no - parks the
            // item, deterministic in both directions. Its denial words
            // (:detail prose, or the stable `reason` code) are this
            // park's status note (issue #186).
            "run_denied" => {
                cli_parked = false;
                state = Some(ItemState::Parked);
                park_note = park_note_of(span);
            }
            // The queue-time plugin denial (issue #293): the job's
            // insertion itself was refused - the item is seen, never
            // queued - and its denial words (the classified prose the
            // span's `detail` carries) surface as this park's status
            // note, the same posture the dispatch denial keeps. The
            // operator's dashboard shows the denied item and *why*
            // nothing ever queued for it.
            "plugin_denied" => {
                cli_parked = false;
                state = Some(ItemState::Parked);
                park_note = park_note_of(span);
            }
            // The operator's archive (issue #189): the span puts the item
            // away. The archive moment's state is remembered for the
            // restore, and the post-arm clamp below holds the item at
            // `Archived` against every later ambient span until the
            // restore comes - a re-archive while archived is inert.
            "archived" => {
                if !archived {
                    archived = true;
                    pre_archive = state;
                }
            }
            // The restore (issue #189): only an archived item moves - a
            // `restored` span on a live item is a no-op (the server's
            // plan layer refuses it explicitly, and the fold stays
            // deterministic in both directions). The return state is the
            // archive moment's own; a never-started item re-enters as
            // `Queued`.
            "restored" => {
                if archived {
                    archived = false;
                    state = Some(pre_archive.unwrap_or(ItemState::Queued));
                }
            }
            "issue_closed" => state = Some(ItemState::Closed),
            // The external tracker's fact (issue #284): a `tracker_event`
            // span whose mapped `internal_state` names a state moves the
            // fold there; an unmapped one (no attribute, or gibberish)
            // is inert. While archived the clamp below re-raises the
            // item, so a tracker cannot pull an archived item back out.
            "tracker_event" => {
                let internal = span
                    .attrs
                    .get("internal_state")
                    .and_then(Value::as_str)
                    .and_then(crate::state::ItemState::parse_name);
                if let Some(next) = internal {
                    state = Some(next);
                }
            }
            "issue_reopened" => {
                view.reopened = true;
                state = Some(ItemState::Seen);
            }
            "retry_initiated" => {
                // A user-initiated retry of a failed run (issue #115):
                // the operator re-queues the failed item. Only a `Failed`
                // item moves - the appended span is a new record linked
                // to the same work item, and every span of the failed
                // run stays readable in place (the store is append-only).
                // An item parked for an agent CLI update (issue #5060)
                // moves too: the retry is how it resumes.
                if matches!(state, Some(ItemState::Failed) | Some(ItemState::Blocked))
                    || cli_parked && state == Some(ItemState::Parked)
                {
                    state = Some(ItemState::Queued);
                }
            }
            "stage_moved" => {
                // The stage-action catalog's move (issue #188): the one
                // span the executor appended sets the state from
                // `attrs.to` - the special stages included, so the
                // Done-like `closed` closes the item and a move back
                // into `backlog` re-opens (re-drafts) it, right here in
                // the fold. A shadow decision records without effect:
                // the attrs' `shadow` flag leaves the state as it is,
                // the decision trail only. An unreadable `to` is
                // skipped, never guessed (the fold's line reader's
                // tolerance, per kind).
                if let Some((to, reopens)) =
                    crate::stage_action::fold_target(&span.attrs).filter(|_| {
                        !span
                            .attrs
                            .get(crate::stage_action::SHADOW_ATTR)
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    })
                {
                    state = Some(to.state());
                    if reopens {
                        view.reopened = true;
                    }
                }
            }
            "force_started" => {
                // The operator's manual run trigger (issue #141): the
                // pre-analysis gates were bypassed at the endpoint, and
                // the appended span is the queue signal - seen, queued
                // or parked items move to `Queued` (the same append-only
                // re-queue shape the retry reads); every other state
                // stays as it is. The flag rides the view, so the
                // inspector and the API can read the manual origin back.
                view.force_started = true;
                if matches!(
                    state,
                    Some(ItemState::Seen)
                        | Some(ItemState::Queued)
                        | Some(ItemState::Parked)
                        | Some(ItemState::Cancelled)
                ) {
                    state = Some(ItemState::Queued);
                }
            }
            "recovery_pass" => {
                // The turn-start checkpoint recovery's one pass (issue
                // #4683): the interrupted run's work walks back into the
                // queue. Only an `Interrupted` item moves - the same
                // one-gate precedent every status flip follows (the
                // re-queue shapes `retry_initiated` and `force_started`
                // keep; the store is append-only, the interrupted run's
                // spans stay readable in place).
                if state == Some(ItemState::Interrupted) {
                    state = Some(ItemState::Queued);
                }
            }
            "recovery_parked" => {
                // The recovery's pass budget spent and the projection
                // never confirmed the run settled (issue #4683): the run
                // parks with its reason - a parked run, never one that
                // looks busy and is not. The park's own words fold as
                // the status note (issue #186).
                state = Some(ItemState::Parked);
                park_note = park_note_of(span);
            }
            "title_renamed" => {
                // Owner-side title editing (issue #1595): a rename is a
                // pure title update - the item's state never moves on a
                // rename, the append-only record is display data only.
                // The title rides the view; the revision counts this
                // change in the tail counter below (issue #1568), the
                // optimistic-locking handle the endpoint checks against
                // the editor's copy.
                if let Some(title) = attr_str(&span.attrs, crate::rename::TITLE_ATTR) {
                    view.title = Some(title);
                }
            }
            // The merge-confidence records (issue #211): the same
            // source discipline as the review spans - a `spiral`-sourced
            // record moves the view; the same kind from any other source
            // is inert (an agent-injected span can never pose as the
            // gate's verdict). The confidence verdict rides the view
            // (newest wins); a refusal parks the item - the merge is
            // real on GitHub but the gate refused to ride it, and the
            // pre-existing gates' precedent (`empty_run` flips only
            // Building) never drags a different stage's item: here the
            // item was verifying (or review-pending on a merged pull
            // request) and stays out of the merged-ride only via Parked.
            "merge_confidence" if span.source == crate::confidence::SOURCE => {
                if let Some(verdict) = crate::confidence::verdict_of_span(span) {
                    view.merge_confidence = Some(verdict);
                }
            }
            "merge_refused" if span.source == crate::confidence::SOURCE => {
                if let Some(reasons) = crate::confidence::refusal_of_span(span) {
                    view.merge_refusal_reasons = reasons;
                }
                if matches!(
                    state,
                    Some(ItemState::Verifying) | Some(ItemState::ReviewPending)
                ) {
                    state = Some(ItemState::Parked);
                }
            }
            // The environment-eligibility records (issue #1699): the
            // daemon's evaluation pass, same source discipline as the
            // confidence gate - a `daemon`-sourced record is the
            // evaluation; the same kind from any other source is inert
            // (an agent-injected span can never pose as a verdict).
            // Evaluations accumulate newest-first and never move
            // `state`: the assignment map's decision is the daemon's
            // to make, and the fold only carries what it recorded.
            // The staleness pass after the loop marks every record
            // superseded by a newer evaluation of the same environment
            // stale - the record stays (the trace keeps every
            // evaluation), so a failing-then-recovering scratch root
            // folds to the fresh verdict while the failure history
            // stays visible. Fallback records accumulate the same way:
            // each names the rejected environment, its reason, and the
            // chosen replacement - the silent fallback is unspellable.
            "eligibility_evaluated" if span.source == crate::eligibility::SOURCE => {
                if let Some(evaluation) = crate::eligibility::evaluation_of_span(span) {
                    view.eligibility_evaluations.push(evaluation);
                }
            }
            "fallback_chosen" if span.source == crate::eligibility::SOURCE => {
                if let Some(fallback) = crate::eligibility::fallback_of_span(span) {
                    view.fallbacks.push(fallback);
                }
            }
            // The subagent lifecycle (issue #4682): `spiral`-sourced
            // subagent records fold each child's state alongside the
            // work-item states. A child record moves no work-item
            // state: its lifecycle lives in the view's own table.
            "subagent_spawned" | "subagent_state" | "subagent_finished" => {
                crate::subagent::fold_subagent_span(&mut subagents, span);
            }
            // The review-history snapshot (issue #204): the verify
            // stage's fold of the pull request's fetched review
            // history. `spiral`-sourced like the review spans - the
            // same kind from any other source is inert. The decision
            // rides the view, newest snapshot wins (an `unknown`
            // snapshot - a failed lookup - overwrites too: the callers
            // route it to the retry path, never to approval). It moves
            // no state: the gate's verdicts still read the round spans.
            "review_snapshot" if span.source == crate::review::SOURCE => {
                if let Some(folded) = crate::review_history::fold_from_span(span) {
                    view.reviewer_decision = Some(folded.decision);
                }
            }
            // The human review gate (issue #129): a `spiral`-sourced
            // review span moves the state; the same kind from any other
            // source is not review state and leaves it unchanged below.
            _ if crate::review::is_review_span(span) => {
                match span.kind.as_str() {
                    "review_requested" => {
                        state = Some(ItemState::ReviewPending);
                        if let Some(reviewer) = span.attrs.get("reviewer").and_then(Value::as_str) {
                            view.reviewer = Some(reviewer.to_string());
                        }
                        if let Some(token) = span.attrs.get("token").and_then(Value::as_str) {
                            view.review_token = Some(token.to_string());
                        }
                    }
                    // A rejection sends the work back to the builder.
                    "review_rejected" => state = Some(ItemState::Building),
                    // An approval or a dismissal leaves the item in
                    // review-pending: the approval waits for the merge
                    // (the next ingest pass), a dismissal waits for the
                    // fresh round the next pass opens.
                    _ => {}
                }
            }
            // Kinds not listed (the GitHub-derived kinds arrive with F6,
            // and any future dialect) leave the state unchanged.
            _ => {}
        }

        // The archive clamp (issue #189): while an item is archived and
        // unrestored, every later ambient span (a replayed webhook, a CI
        // record, a fresh run record) folds the state back to `Archived`
        // - the item is out of the active board no matter what arrives.
        // The clamp runs before the transition trace, so the ambient
        // spans record no fake state moves: the item's own archive and
        // restore spans are the only transitions of an archived item.
        if archived {
            state = Some(ItemState::Archived);
        }

        // The queue hold (issue #4678): ambient records (a webhook's
        // queueing, a drain re-queue, a ping) never release an
        // interrupted run. Only a release action, a new run or an
        // operator's own move does.
        if matches!(
            before,
            Some(ItemState::Stopped) | Some(ItemState::Resuming) | Some(ItemState::Continued)
        ) && matches!(
            state,
            Some(ItemState::Seen)
                | Some(ItemState::Queued)
                | Some(ItemState::Planning)
                | Some(ItemState::Answered)
        ) {
            state = before;
        }

        // The transition trace (issue #209): a state move gets one
        // record here - the exact span that caused it, before and
        // after. The trace is pure bookkeeping: with no sink the fold
        // is byte-identical to `fold`.
        if state != before {
            if let Some(trace) = trace.as_deref_mut() {
                trace.push(Transition {
                    span_id: span.id.clone(),
                    item: span.item.clone(),
                    from: before,
                    to: state,
                    ts: span.ts.clone(),
                });
            }
        }

        // The change counter (issue #1568): a span that carries a state
        // move or a change-carrying kind is an item change. Counted here
        // - after the arm, beside the transition trace - so every
        // change-carrying span counts exactly once whatever path took
        // it, and the count stays deterministic from the spans alone
        // (the fold is pure, ADR-0001 D2). The run view's read cache
        // keys on this counter: a newer revision is a cache miss.
        if state != before
            || matches!(
                span.kind.as_str(),
                "run_started" | "run_finished" | "checkpoint" | "title_renamed"
            )
        {
            view.revision += 1;
        }
    }

    // `cancel_reason` belongs to `Cancelled` alone (issue #6191): a later
    // re-queue (`queued` / `force_started`) or run start clears it.
    if state != Some(ItemState::Cancelled) {
        view.cancel_reason = None;
    }
    view.unreleased = state == Some(ItemState::Merged) && !released_after_merge;
    // The eligibility ordering (issue #1699): evaluations and fallbacks
    // newest-first (the spans arrive oldest-first, so the accumulated
    // lists are reversed), then the staleness pass - for every
    // environment, the newest evaluation keeps its place and every
    // earlier one is marked stale. The record stays: the trace keeps
    // every evaluation, and a superseded soft condition (a cooldown
    // that later expires) is visible history, never a rewritten one.
    view.eligibility_evaluations.reverse();
    view.fallbacks.reverse();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for evaluation in &mut view.eligibility_evaluations {
        if !seen.insert(evaluation.environment.clone()) {
            evaluation.stale = true;
        }
    }
    // Intake source attribution (issue #106): the item's first-carried
    // spellings, each field independently (the fold's state work never
    // reads them, so they are set in one place, after the span loop).
    let found = crate::attribution::first_in(spans);
    view.source_identity = found.source_identity;
    view.source_label = found.source_label;
    view.creator_identity = found.creator_identity;
    view.origin_ticket = found.origin_ticket;
    // Task-to-run provenance (issue #113): the item's first-carried
    // stamp, read after the span loop in the same one place - so the
    // link the task-creation time wrote never moves across the state
    // transitions the fold walks (`provenance::first_run`).
    let provenance = crate::provenance::first_run(spans);
    view.created_by_run = provenance.created_by_run;
    // The automation's name is display data (issue #117): the pill it
    // paints from speaks the name, never the markup - and a name that
    // strips to nothing is no name.
    view.created_by_automation = provenance
        .created_by_automation
        .map(|name| crate::run_summary::plain_label(&name))
        .filter(|name| !name.is_empty());
    // The owner identity (issue #126): the intake-time spelling, the
    // first span that carried one - read after the span loop in the
    // same one place as its siblings (`owners::first_in`).
    view.owner = crate::owners::first_in(spans);
    // The pinned rotation agent (issue #210): the item's newest
    // `run_started` span's non-empty `attrs.agent`, read after the
    // span loop in the same one place - the run's own record of the
    // member whose credentials funded it, the newest pin being the
    // view's present truth.
    view.agent = spans
        .iter()
        .rev()
        .filter(|span| span.kind == "run_started")
        .find_map(|span| match span.attrs.get("agent") {
            Some(Value::String(agent)) if !agent.is_empty() => Some(agent.clone()),
            _ => None,
        });
    // The agent session identity (issue #1989): the item's newest
    // non-empty `attrs.session` from `run_started`, `agent_exit`, or
    // `run_finished` spans, read after the span loop in the same one
    // place. The *newest* session wins: the session is per-run, and
    // the view shows the present truth. Null and absent are treated
    // identically: `Value::Null` means no session was named, the
    // same as a silent exit's absent attr.
    view.session = spans
        .iter()
        .rev()
        .filter(|span| {
            matches!(
                span.kind.as_str(),
                "run_started" | "agent_exit" | "run_finished"
            )
        })
        .find_map(|span| match span.attrs.get("session") {
            Some(Value::String(session)) if !session.is_empty() => Some(session.clone()),
            _ => None,
        });
    // The granular failure reason (issue #212): read once, after the
    // span loop, from the item's newest stop - `Failed` is a real
    // failure and names its step, `Interrupted` and `Partial` carry
    // their own reasons without a step. An item whose newest stop is
    // none of these keeps the field unset: a reason without that
    // stop behind it would be an inference.
    match state {
        Some(ItemState::Failed) => {
            view.failure_reason = Some("real_failure".into());
            view.failed_step = crate::failed_step::failed_step(&spans.iter().collect::<Vec<_>>());
        }
        Some(ItemState::Interrupted) => view.failure_reason = Some("interrupted".into()),
        Some(ItemState::Partial) => view.failure_reason = Some("split".into()),
        _ => {}
    }
    // The park note (issue #186): only a live `Parked` state carries the
    // newest park's own words - a delivered, queued or archived item's
    // older note would be a stale inference (the failure-reason
    // precedent), so the field leaves the view with the state it named.
    if state == Some(ItemState::Parked) {
        view.park_note = park_note;
    }
    // The usage-limit pause and the results it holds (issue #4686).
    view.held_children = crate::quota_hold::held_children(spans);
    view.quota_pause = crate::quota_hold::pause_of(spans, &view.held_children);
    // A wait the operator has to confirm is their decision after all.
    if state == Some(ItemState::Blocked)
        && view
            .quota_pause
            .as_ref()
            .is_some_and(|pause| pause.state == crate::quota_hold::PauseState::AwaitingConfirmation)
    {
        state = Some(ItemState::AwaitingInput);
    }
    if state == Some(ItemState::Blocked) {
        view.blocked_reason = blocked_reason.map(str::to_string);
    }
    // The failure log's name (issue #193), read after the span loop in
    // the same one place: the attention states carry the canonical log
    // name their surfaces resolve, everything else - a mid-build item
    // after a failed round, a delivered or answered one - names none.
    if matches!(
        state,
        Some(ItemState::Failed)
            | Some(ItemState::Blocked)
            | Some(ItemState::Interrupted)
            | Some(ItemState::Partial)
            | Some(ItemState::Parked)
            | Some(ItemState::RolledBack)
    ) {
        // The stop's own run anchors the stops with a run behind them;
        // `Parked` and `RolledBack` have no stop-run to name (a denial
        // ran nothing, a rollback is the deploy's undo) and anchor on
        // the newest run - the run whose work rolled back or whose
        // stop parked the item.
        let run = match state {
            Some(ItemState::Parked) | Some(ItemState::RolledBack) => None,
            _ => stop_run,
        }
        .or_else(|| view.runs.last().copied());
        view.failure_log = run.and_then(|run| run_log_names.get(&run).cloned());
    }
    // The archive flag (issue #189): the fold's own archive bookkeeping -
    // the view's one copy of it, read by the API's status filter, the
    // dashboard's archived board and the restore plan.
    view.archived = archived;
    view.state = state;
    // The run resource tree (issue #1545): children derived from the
    // same span stream, in one pass - the derivation never feeds back
    // into the state fold above. An active item (Building or Verifying)
    // with no child span resolves as indeterminate (pitfall 2), never
    // falsely busy.
    view.children = derive_children(spans);
    view.indeterminate = matches!(
        state,
        Some(ItemState::Building) | Some(ItemState::Verifying)
    ) && view.children.is_empty();
    // The subagent lifecycle (issue #4682): the children's folded
    // states, in identity order.
    view.subagents = subagents.into_values().collect();
    view.work_type = crate::work_type::current(spans);
    view.background_failures = crate::background_failure::open(spans);
    view.preview = newest.map(crate::app::preview_line).unwrap_or_default();
    view
}

/// The batch fold (issue #179): fold many work items' spans in **one**
/// pass, producing the per-item [`ItemView`] map the fleet listings read.
/// The store-file's item reference is authoritative - a view the fold
/// left without an item reference (no item-bearing span in the file)
/// adopts its key - the exact rule every listing loop inlined per item,
/// now applied uniformly in the one pass. Iteration order is the map's
/// (owner, repo, issue - the reader's canonical order), and per-item
/// results are exactly `fold`'s: parity with the single-item calls the
/// batch map replaces is pinned by test.
///
/// Pure (ADR-0001 D2): data in, data out - no I/O, no clock.
pub fn fold_batch(spans_by_item: &BTreeMap<ItemRef, Vec<Span>>) -> BTreeMap<ItemRef, ItemView> {
    spans_by_item
        .iter()
        .map(|(item, spans)| {
            let mut view = fold(spans);
            if view.item.is_none() {
                view.item = Some(item.clone());
            }
            (item.clone(), view)
        })
        .collect()
}

/// An attribute as a run/pr number: a JSON number, or a numeric string.
fn attr_u64(attrs: &Map<String, Value>, key: &str) -> Option<u64> {
    match attrs.get(key) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// A span's `attrs.sha` as a non-empty string.
fn attr_sha(span: &Span) -> Option<String> {
    span.attrs
        .get("sha")
        .and_then(Value::as_str)
        .filter(|sha| !sha.is_empty())
        .map(|sha| sha.to_string())
}

/// A span's `attrs.issue_url` as a non-empty string (issue #121): the
/// external issue URL the run started from - never an empty string or a
/// placeholder.
fn attr_url(span: &Span) -> Option<String> {
    span.attrs
        .get("issue_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string)
}

/// A span's `attrs.<key>` as a non-empty string: the plain read the
/// run-context fields (issue #224) share (the branch names, the
/// resolution word).
fn attr_str(attrs: &Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Whether a span is one of the sandbox lifecycle records (issue #328):
/// the kinds the sandbox lifecycle manager writes (`sandbox_created`,
/// `sandbox_extended`, `sandbox_capped`, `sandbox_destroyed`,
/// `sandbox_error`) - the records that carry the run's sandbox
/// allocation (`attrs.sandbox_allocation`). A future lifecycle kind not
/// listed here touches no view field (same discipline as the scorecard's
/// match arms).
fn is_sandbox_lifecycle_span(kind: &str) -> bool {
    matches!(
        kind,
        "sandbox_created"
            | "sandbox_extended"
            | "sandbox_capped"
            | "sandbox_destroyed"
            | "sandbox_error"
    )
}

/// The parked status note a park-folding arm reads (issue #186): the
/// first non-empty string attribute of the span's own spellings win -
/// the executor's and scheduler's `note` (the verifier's park words),
/// the dispatch denial's `detail` prose, and finally the stable
/// `reason` code the governance park and the traces without a prose
/// note carry.
fn park_note_of(span: &Span) -> Option<String> {
    ["note", "detail", "reason"]
        .iter()
        .find_map(|name| attr_str(&span.attrs, name))
}
