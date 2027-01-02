//! spiral_core::scorecard - the deterministic summary of one run (ADR-0001
//! D8/F7, issue #17). A scorecard is the unit the fleet metrics, the engine
//! analysis and the experiments are built from, so it is computed by a pure
//! function from one item's spans and never stored as a source of truth.
//!
//! [`scorecards`] takes one item's spans (in any order) and returns one
//! [`Scorecard`] per run number that has a `run_started` span. A run's
//! spans are those carrying its run number, plus spans without a run
//! number whose `ts` lies between this run's `run_started` and the next
//! run's `run_started` (the GitHub-derived facts are stamped with no run
//! number, so the time window is what ties them to a run, ADR-0001 F6).
//!
//! Timestamps go through [`rfc3339_utc_to_epoch`], the small pure helper
//! that converts an RFC 3339 UTC string to seconds since the epoch.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{ts_key, ItemRef, Span};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Chronological sort key of a span timestamp - the tuple [`ts_key`]
/// returns (an alias for the bookkeeping here).
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// The outcome of one run (ADR-0001 D8/F7), serialised in snake_case.
/// `InFlight` is the "no `run_finished` yet" state; the others need the
/// finish: `Shipped` on a merged pull request, `Parked` on a park span,
/// `Answered` for a successful run that needed no implementation (no
/// pull request), `PermissionDenied` for a run the permission gate
/// stopped before anything ran (issue #157 - the distinct class, never
/// a generic build failure), `Failed` everything else.
///
/// The lifecycle-resilience classes (issue #257) sit beside these:
/// `Interrupted` is a run whose agent has left (`agent_exit`) but whose
/// finish was never recorded - the stop the trace can prove without any
/// daemon-generation context, never counted a failure; it is also
/// exactly the population the run-record view flags
/// `stale_restart`/`exited_not_recorded` in. `NoChangeNeeded` is a run
/// whose only measured stop reason is the empty-run gate (issue #177)
/// the gate's own item-side flip is unchanged; the run outcome just
/// stops reading the measured no-op as a generic build failure. Both
/// are non-failure stops: [`classify_outcome`] answers `is_failure`
/// `false`, and the fleet metrics never count them as failures.
///
/// Issue #217 completes the classification layer: `Split` is a run the
/// agent explicitly marked as partial - the work divided across
/// multiple runs, this run published only its portion - never a
/// failure. The runner spells the agent's own stop in the
/// `run_finished` status (`interrupted` for a timeout or signal kill,
/// `split`, `no_change_needed`); the fold reads them here alongside
/// issue #257's trace-proven stops, and [`classify_outcome`] remains
/// the single source of truth every production consumer calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    InFlight,
    Shipped,
    Parked,
    Answered,
    PermissionDenied,
    Interrupted,
    Split,
    NoChangeNeeded,
    /// The agent's mid-step human input checkpoint (issue #160): the
    /// run paused to ask a question - a non-failure stop, the pause
    /// resumes in a later run.
    Checkpoint,
    Failed,
}

/// What kind of stop one outcome is (issue #217) - the four buckets the
/// issue's classifier contract names: a real failure, a stop that is
/// not a failure, work still moving, and a successful conclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeCategory {
    Failure,
    NonFailureStop,
    InProgress,
    Success,
}

/// The structured classification of one outcome (issue #217 handoff 2):
/// `is_failure` - the question the metrics, retry and alerting paths
/// must never answer by string-matching; `is_terminal` - whether the
/// run concluded (an in-flight run has not); `category` - the
/// [`OutcomeCategory`] bucket. Built only by
/// [`classify_outcome`], the single source of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeClassification {
    /// The outcome is a real failure - exactly [`Outcome::Failed`].
    pub is_failure: bool,
    /// The run concluded (a terminal stop or success); `false` only for
    /// [`Outcome::InFlight`].
    pub is_terminal: bool,
    /// The [`OutcomeCategory`] bucket the outcome sits in.
    pub category: OutcomeCategory,
}

impl Default for OutcomeClassification {
    /// The neutral default (serde's, for an old recorded scorecard the
    /// new field is absent on - issue #217): the in-flight answer -
    /// never a failure, never terminal. The fold always writes the real
    /// one; the default only exists so an old card parses instead of
    /// refusing its own recorded shape.
    fn default() -> Self {
        Self::from_outcome(Outcome::InFlight)
    }
}

impl OutcomeClassification {
    /// The classification of one outcome - the fold's construction path;
    /// [`classify_outcome`] is the public spelling.
    fn from_outcome(outcome: Outcome) -> Self {
        let (is_failure, is_terminal, category) = match outcome {
            Outcome::InFlight => (false, false, OutcomeCategory::InProgress),
            Outcome::Shipped | Outcome::Answered => (false, true, OutcomeCategory::Success),
            Outcome::Parked
            | Outcome::PermissionDenied
            | Outcome::Interrupted
            | Outcome::Split
            | Outcome::NoChangeNeeded
            | Outcome::Checkpoint => (false, true, OutcomeCategory::NonFailureStop),
            Outcome::Failed => (true, true, OutcomeCategory::Failure),
        };
        Self {
            is_failure,
            is_terminal,
            category,
        }
    }
}

/// The outcome classifier (issue #217): the single source of truth for
/// "is this outcome a real failure?" - the structured result every
/// production consumer (the fleet metrics, the retry plan, the API
/// serialisation) calls instead of string-matching outcomes. Only
/// [`Outcome::Failed`] is a failure; `shipped`/`answered` are
/// successes; the non-failure stops (`parked`, `permission_denied`,
/// `interrupted`, `split`, `no_change_needed`) are terminal stops the
/// fleet keeps out of the failure counts.
pub fn classify_outcome(outcome: Outcome) -> OutcomeClassification {
    OutcomeClassification::from_outcome(outcome)
}

impl Outcome {
    /// Whether one outcome is a real failure (issue #257): the failure
    /// classifier the fleet metrics and downstream consumers read -
    /// delegated to [`classify_outcome`] (issue #217), the single place
    /// that decides what a "failure" is, so interrupted, split,
    /// no-change-needed and the other non-failure stops never inflate
    /// the failure numbers. Only [`Outcome::Failed`] is a failure.
    pub fn is_failure(self) -> bool {
        classify_outcome(self).is_failure
    }
}

/// The deterministic summary of one run (ADR-0001 D8/F7, issue #17). Field
/// order here is the serialisation order - one JSON object per scorecard,
/// on the CLI and on `/api/scorecards` alike.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scorecard {
    /// The work item; `None` when no span of the run carries an item ref
    /// (the caller that knows the item fills it in).
    pub item: Option<ItemRef>,
    /// The run number - the other half of the identity.
    pub run: u64,
    /// The `factory` value of the run's `run_started` span (ADR-0001 D9).
    pub factory: String,
    /// `attrs.model` of the last `run_started` or `model_retry` span of
    /// the run - the model the run ended up on.
    pub model: Option<String>,
    /// `attrs.agent` of the run's `run_started` span (issue #210): the
    /// rotation member whose credentials funded the run, with the turn
    /// number the pin rode on `attrs.turn`. Traceability, not inference
    /// "whose credentials ran this job" is answered by the run's own
    /// record. `None` on an unpinned run (the pre-#210 posture and the
    /// unconfigured rotation serialise exactly as before).
    #[serde(default)]
    pub agent: Option<String>,
    /// The item's work type (issue #4972); `None` while unclassified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_type: Option<crate::work_type::WorkType>,
    /// `attrs.turn` of the run's `run_started` span (issue #210): the
    /// rotation turn the pinned run rode - the sequence position the
    /// alternation reads. `None` on an unpinned run.
    #[serde(default)]
    pub turn: Option<u64>,
    /// Number of `model_retry` spans (fallbacks used).
    pub fallbacks: usize,
    /// Number of `ci_completed` spans.
    pub ci_runs: usize,
    /// Number of `ci_completed` spans with `conclusion == "failure"` (CI red).
    pub ci_red: usize,
    /// The first `ci_completed` of the run concluded `success`; `false`
    /// when it did not; `null` when the run has no `ci_completed`.
    pub first_pass_ci: Option<bool>,
    /// Number of `verdict` spans with `overall == "fail"`.
    pub verdicts_failed: usize,
    /// Number of `action_failed` spans with `attrs.status == "failed"`
    /// the run carries (issue #151): discrete agent actions - file
    /// edits, commands, tool calls - that failed inside this run, each
    /// recorded with its explicit authoritative status.
    #[serde(default)]
    pub action_failures: usize,
    /// Number of `action_failed` spans with `attrs.status ==
    /// "ambiguous"` the run carries (issue #151): actions whose outcome
    /// could not be classified - surfaced for review, never silently a
    /// success.
    #[serde(default)]
    pub action_ambiguous: usize,
    /// Seconds from the `run_started` to the `run_finished`; `null` while
    /// the run is in flight.
    pub duration_s: Option<f64>,
    /// Seconds from the `run_started` to the first successful
    /// `ci_completed`; `null` when the run never went green.
    pub time_to_green_s: Option<f64>,
    /// The run's outcome - see [`Outcome`].
    pub outcome: Outcome,
    /// The outcome's structured classification (issue #217) -
    /// [`classify_outcome`] of [`Scorecard::outcome`], computed in the
    /// same fold so the API serialisation can never spell a
    /// classification one outcome disagrees with. Deserialises as the
    /// neutral in-flight default on an old recorded card the field is
    /// absent on.
    #[serde(default)]
    pub classification: OutcomeClassification,
    /// `ts` of the `run_finished` span, or `null` while in flight.
    pub finished_ts: Option<String>,
    /// The run has the item's `pr_merged` span and the item carries an
    /// `escaped_defect` span (issue #35, ADR-0001 D8.7): the run shipped
    /// a defect that escaped.
    #[serde(default)]
    pub escaped: bool,
    /// The intake source the run's item came from (issue #106): the
    /// stable identity the item's trace first carried - `unknown` is a
    /// backfilled/migration spelling, never a real automation. `None`
    /// when the item's spans carry no attribution; the `by_source`
    /// aggregation reads those as `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<String>,
    /// The external issue URL the run started from (`attrs.issue_url`
    /// of the run's `run_started` span, issue #121) - the originating
    /// GitHub issue, kept apart from the scorecard's own identity
    /// (`item`, `run`, internal). `None` when the trail carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
    /// The granular failure reason (issue #212): the run's own stop in
    /// the four-word vocabulary `real_failure` / `interrupted` /
    /// `split` / `no_change_needed` - the same spelling the trace's
    /// `run_finished` status and the state fold carry, read off the
    /// decided outcome (never re-derived, so a card can never spell a
    /// reason its outcome disagrees with). `None` while the run has no
    /// stop to name (in-flight, shipped, parked, answered,
    /// permission-denied): a reason without the stop behind it would be
    /// an inference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Why a failed, interrupted, denied or parked run stopped (issue
    /// #5100). `None` for every other run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_class: Option<crate::failure_reason::ReasonClass>,
    /// The agent's last words on such a run, redacted and capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reply: Option<String>,
    /// The line that says why the newest failed action failed (issue
    /// #4988), for a `real_failure`. It quotes the run's output, so it is
    /// shown only to who may read the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_cause: Option<String>,
    /// Which step of the run failed (issue #212), for a `real_failure`:
    /// the finish's own `failed_step` attribute first, then the newest
    /// failed action's step, then the gate that stopped it
    /// (`failed_step::failed_step` over the run's own spans). `None`
    /// for every other outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
    /// The runner fleet the run dispatched onto (`attrs.runner` of the
    /// run's `run_started` span, issue #208) - the job's own
    /// workspace's resolution, decided at enqueue and stamped on both
    /// the queued and the run spans. `None` for runs before the
    /// resolution wired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    /// The runs' accountable owner (`attrs.owner` of the run's
    /// `run_started` span, issue #126's spelling) - the resolved email
    /// the job queued under, surfaced for the fleet-access questions
    /// (issue #208). `None` for an owner-less target's runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The plan-validation fallback's flag (issue #196): `Some(reason)`
    /// when the run's `plan_validated` span carries `via ==
    /// "local_fallback"` - the hosted authority answered an
    /// authorization-style rejection without judging the plan's content
    /// and the locally passing checks carried the verification through.
    /// The reason text is the remote rejection - the discrepancy surfaced
    /// in the card, never folded into the failure counts (a completed
    /// verification is a completion - its completion path flagged, not a
    /// verdict). `None` on a remotely verified plan and on runs that
    /// validated nothing: older cards deserialize exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_fallback: Option<String>,
    /// The run's commit authorship (issue #203): the policy mode, the
    /// author and committer the run actually carried and the fallback's
    /// reason, read off the run's `commit_attribution` span. `None` for
    /// every run before the policy wired and every run the factory
    /// configured nothing for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<crate::commit_attribution::Facts>,
    /// The requested model (issue #190): `attrs.model` of the run's
    /// first `run_started` span - the chain entry the run's dispatch
    /// resolved, declared once and never recomputed (a later change of
    /// the workspace default or of the chain rewrites nothing). The
    /// queue-time resolution rides the queued span one boundary
    /// earlier (the queue snapshot's `model`); this is the dispatch
    /// boundary the scorecard folds. `None` on a run whose start
    /// span carried no model at all (the pre-#256 streams).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_requested: Option<String>,
    /// The executed model (issue #190): `attrs.model` of the run's
    /// last `run_finished` span - the model that actually produced the
    /// work, kept apart from [`Scorecard::model_requested`] so a
    /// fallback promotion (executed differing from requested) is
    /// visible, never silently read as either. `None` when no finish
    /// recorded a producing model (never reached, nothing produced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_executed: Option<String>,
    /// Whether the run's own trace proves the SDK was reached (issue
    /// #190): an `agent_exit` span (the builder ran and left) or a
    /// `run_finished` recording a producing model are the evidence -
    /// the explicit absence marker the executed field needs, so a run
    /// halted before SDK execution (`false`, no executed model) is
    /// filterable from a completed run without conflating the two.
    /// Older cards deserialize exactly as before.
    #[serde(default)]
    pub reached_sdk: bool,
    /// The highest context fill any snapshot of the run reported, in
    /// tokens (issue #295): the high-water across the run's
    /// `context_usage` spans - compaction or not (the peak is the
    /// budget-tuning figure, the pre-compaction size it drove toward).
    /// `None` on a run the meter never recorded a reading for - the
    /// field's absence is the pre-#295 shape, never a zero fill.
    #[serde(default)]
    pub peak_context_fill: Option<u64>,
    /// The context fill the meter reads at the run's end (issue #295):
    /// the selected bucket's tokens - condenser-role entries filtered
    /// out, the most recently active agent-role entry's reading; the
    /// max-across-all fallback only when the run had no agent-role
    /// entry at all. `None` with no reading, as above.
    #[serde(default)]
    pub final_context_fill: Option<u64>,
    /// How many compactions the run performed (issue #295): its
    /// `context_compacted` spans. Older cards without the field
    /// deserialize as 0 - the pre-#295 shape, never a count.
    #[serde(default)]
    pub compaction_count: usize,
    /// The sandbox allocation the run's sandbox rode in (issue #328):
    /// `warm` when the run's sandbox came from the pool's inventory,
    /// `cold` when it was provisioned fresh, `unknown` when a lifecycle
    /// span recorded the allocation as `unknown` - the pool's own event,
    /// read off the newest sandbox lifecycle span carrying
    /// `attrs.sandbox_allocation` (the newest event wins, a later run's
    /// allocation replacing the earlier one). `None` while no span
    /// recorded one: a pre-#328 run and a run that never had a sandbox
    /// are both indistinguishable here (the scorecard never invents an
    /// allocation), and older cards deserialize exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_allocation: Option<crate::factory::SandboxAllocation>,
    /// The delivered payload bytes the run's wake folds stood in for
    /// (issue #1966): the sum of the `covered_bytes` the run's
    /// `parent_wake_folded` spans record - what the parent did not have
    /// to carry verbatim through its folds. Older cards without the
    /// field deserialize as 0: the pre-#1966 shape, never a count.
    #[serde(default)]
    pub delivered_payload_bytes: u64,
    /// How many parent-wake folds the run performed (issue #1966): its
    /// `parent_wake_folded` spans. Older cards without the field
    /// deserialize as 0 - the pre-#1966 shape, never a count.
    #[serde(default)]
    pub wake_fold_count: usize,
    /// How many batched wake digests the run delivered (issue #1966):
    /// its `result_digest_delivered` spans. Older cards without the
    /// field deserialize as 0 - the pre-#1966 shape, never a count.
    #[serde(default)]
    pub digest_count: usize,
    /// The acting principal (user identity) of the run (issue #1818):
    /// the `principal` field of the run's `run_started` span. `None`
    /// for runs predating the principal field or for unattributed runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The environment identifier (issue #1816): the daemon endpoint
    /// this run was ingested from. `None` for runs predating the field
    /// or single-environment deployments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// The isolated desktop the run provisioned (issue #1561): the
    /// run's own `desktop_provisioned` span's `attrs.desktop_id` - the
    /// handle of the VM the run rode, recorded for cost tracking.
    /// `None` for a run that never asked for a desktop and for cards
    /// predating the field: a run's desktop is proven by its own span,
    /// never a default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_id: Option<String>,
    /// The disk bytes the run's desktops consumed (issue #1561): the
    /// sum of the `attrs.disk_bytes` the run's `desktop_provisioned`
    /// spans record - the run's own recorded figure, never re-derived
    /// from the store. `0` for a run that never had a desktop: the
    /// pre-#1561 shape, never an invented allocation.
    #[serde(default)]
    pub desktop_disk_bytes: u64,
    /// The wall clock the run's desktop boots took (issue #1561): the
    /// sum of the `attrs.duration_s` the run's `desktop_ready` spans
    /// record - the provision-to-ready time the scorecards and cost
    /// tracking carry. `0` for a run that never had a desktop.
    #[serde(default)]
    pub desktop_boot_seconds: f64,
    /// The run's tokens and decode speed (issue #5292), from its
    /// `model_turns` spans. `None` when the agent reported no turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throughput: Option<crate::throughput::Throughput>,
    /// The newest secrets-directory hardening outcome recorded for this
    /// run (issue #3154); `None` on traces with no `secrets_hardened` span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets_hardening: Option<crate::secrets::SecretsHardening>,
}

/// RFC 3339 UTC → seconds since the epoch. The small pure helper every
/// scorecard duration is built on: `1970-01-01T00:00:00Z` is 0, fractional
/// seconds survive as the fraction, and the `+00:00` / `-00:00` UTC
/// spellings are accepted alongside `Z`. `None` for anything else
/// (including timestamps that do not parse to a sort key).
///
/// A leap second (`…:60Z`) adds a sixtieth second - it maps past the
/// minute boundary rather than being rejected, matching the schema's
/// tolerance for `second 60` (ADR-0001 D4).
pub fn rfc3339_utc_to_epoch(ts: &str) -> Option<f64> {
    let (year, month, day, hour, minute, second, nanos) = ts_key(ts)?;
    // The calendar ranges the schema's `validate_ts` accepts (ADR-0001
    // D4): a sort-key-shaped but impossible date is not an RFC 3339 UTC
    // timestamp, and a duration built on it would be fiction.
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year as i64, month as i64, day as i64);
    let secs = days * 86_400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64;
    Some(secs as f64 + nanos as f64 / 1_000_000_000.0)
}

/// `days_from_civil` (proleptic Gregorian): a civil date to days since
/// 1970-01-01 - the inverse of `lifecycle::civil_from_days`.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// One [`Scorecard`] per run number that has a `run_started` span, in
/// `run_started` order. Spans are taken in any order; each run's spans are
/// folded chronologically (by `ts`, then `id` - the store's order).
pub fn scorecards(spans: &[Span]) -> Vec<Scorecard> {
    // The runs to score: the run numbers with a `run_started` span, each
    // starting at its earliest `run_started`, ordered by that start.
    // The escaped-defect flag of the item (issue #35): one
    // `escaped_defect` span anywhere marks every run that carries this
    // item's `pr_merged` as escaped.
    let has_escaped = spans.iter().any(|span| span.kind == "escaped_defect");
    // A rollback names no run (issue #5292): it undoes what was merged.
    let has_rolled_back = spans.iter().any(|span| span.kind == "rolled_back");
    let mut starts: Vec<(Option<TsKey>, &str, u64)> = spans
        .iter()
        .filter(|span| span.kind == "run_started")
        .filter_map(|span| span.run.map(|run| (span.ts_key(), span.id.as_str(), run)))
        .collect();
    starts.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut windows: Vec<(u64, Option<TsKey>)> = Vec::new();
    for (key, _, run) in starts {
        match windows.last_mut() {
            // A later `run_started` of a run already seen does not move
            // that run's window: the earliest start opens it.
            Some((seen, start)) if *seen == run => {}
            _ => windows.push((run, key)),
        }
    }
    windows
        .iter()
        .enumerate()
        .map(|(i, (run, start))| {
            score_run(
                spans,
                *run,
                *start,
                windows.get(i + 1).map(|w| w.1),
                has_escaped,
                has_rolled_back,
            )
        })
        .map(|mut card| {
            card.work_type = crate::work_type::current(spans);
            card.source_identity = crate::attribution::first_in(spans).source_identity;
            // Capture the principal from the run_started span (issue #1818).
            let start_span = spans
                .iter()
                .find(|s| s.kind == "run_started" && s.run == Some(card.run));
            if let Some(start) = start_span {
                card.principal = start.principal.clone();
            }
            card
        })
        .collect()
}

/// Fold the spans of one run into its [`Scorecard`]. A run's spans are the
/// ones carrying its run number, plus runless spans whose `ts` lies in the
/// window `[start, next_start)`; `next_start` `None` means the end of the
/// trace. A runless span without a usable sort key belongs to no run.
/// `has_escaped` is the item's escaped-defect flag (issue #35): when it
/// holds, the run that carries the item's `pr_merged` span is the one
/// that shipped a defect.
///
/// Trajectory exemption (issue #4690): this fold **describes** the run,
/// so it deliberately still folds errored runs — `Outcome::Failed` and
/// `Interrupted` carry their `failure_reason` and `failed_step` here by
/// design. The confidence scorer's null rule (a failed run produces no
/// verification score) lives in [`crate::confidence::run_error_of`] and
/// must never be copied here: blinding the run-level report to failed
/// runs would hide exactly what the scorecard exists to show.
fn score_run(
    spans: &[Span],
    run: u64,
    start: Option<TsKey>,
    next_start: Option<Option<TsKey>>,
    has_escaped: bool,
    has_rolled_back: bool,
) -> Scorecard {
    // The end of the window: the next run's start, or the end of the trace.
    let end = next_start.unwrap_or(None);
    let mut run_spans: Vec<&Span> = spans
        .iter()
        .filter(|span| {
            // Linked continuation spans carry `parent_run` and belong to this
            // run's full activity window (issue #3075), even though their own
            // `run` number is the continuation run's number.
            crate::continuation::is_continuation_of(span, run)
                || match span.run {
                    Some(span_run) => span_run == run,
                    None => match (start, span.ts_key(), end) {
                        (Some(start), Some(key), Some(end)) => key >= start && key < end,
                        (Some(start), Some(key), None) => key >= start,
                        _ => false,
                    },
                }
        })
        .collect();
    run_spans.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));

    let mut card = Scorecard {
        item: None,
        run,
        factory: String::new(),
        model: None,
        agent: None,
        work_type: None,
        turn: None,
        fallbacks: 0,
        ci_runs: 0,
        ci_red: 0,
        first_pass_ci: None,
        verdicts_failed: 0,
        action_failures: 0,
        action_ambiguous: 0,
        duration_s: None,
        time_to_green_s: None,
        outcome: Outcome::InFlight,
        classification: classify_outcome(Outcome::InFlight),
        finished_ts: None,
        escaped: false,
        source_identity: None,
        issue_url: None,
        failure_reason: None,
        reason_class: None,
        last_reply: None,
        failure_cause: None,
        failed_step: None,
        runner: None,
        owner: None,
        attribution: None,
        model_requested: None,
        model_executed: None,
        reached_sdk: false,
        validation_fallback: None,
        peak_context_fill: None,
        final_context_fill: None,
        compaction_count: 0,
        sandbox_allocation: None,
        delivered_payload_bytes: 0,
        wake_fold_count: 0,
        digest_count: 0,
        desktop_id: None,
        desktop_disk_bytes: 0,
        desktop_boot_seconds: 0.0,
        principal: None,
        environment: None,
        throughput: None,
        secrets_hardening: None,
    };
    let mut turns = Vec::new();
    let mut started: Option<(String, f64)> = None; // the earliest run_started
    let mut finished: Option<(String, f64, bool)> = None; // ts, epoch, status == "success"
                                                          // The finish's own `attrs.status` spelling (issue #217): the
                                                          // runner's stop reason - `interrupted` (a timeout or signal kill),
                                                          // `split`, `no_change_needed` - the non-failure stops the fold maps
                                                          // beside the trace-proven ones.
    let mut finished_status: Option<String> = None;
    let mut first_conclusion_success: Option<bool> = None;
    let mut time_to_green: Option<f64> = None;
    let mut pr_merged = false;
    let mut parked = false;
    let mut pr_opened = false;
    // The permission gate's verdict (issue #157): one `permission_denied`
    // span in the run scores the run as its own outcome class, whatever
    // its finish said - the run never attempted anything.
    let mut permission_denied = false;
    // The lifecycle-resilience observations (issue #257): `agent_exit`
    // without a following `run_finished` proves the run was interrupted
    // (the agent left; the finish was never recorded - the run cannot be
    // a live in-flight one), and an `empty_run` span is the measured
    // no-op the outcome classifier may read as no-change-needed.
    let mut agent_exit_seen = false;
    let mut empty_run_seen = false;
    // The in-run action mask (issue #151), the scorecard's mirror of the
    // item fold's: a discrete agent action that failed or ended
    // ambiguously inside this run keeps a successful finish from being
    // reported as `Answered` - the run is not fully successful.
    let mut in_run_action_failed = false;
    let mut in_run_action_ambiguous = false;
    // The run's context-usage meter (issue #295): one ledger, built the
    // way a live caller builds theirs - one snapshot pushed per
    // `context_usage` span, in the fold's chronological order, then the
    // selection and peak read off it. Compaction events are not re-
    // derived here: the run's own `context_compacted` spans are the
    // recorded events (the fold never re-litigates the writer's
    // emission), so the count is their number.
    let mut usage_ledger = crate::context_usage::ContextUsageLedger::new();

    for span in &run_spans {
        if card.item.is_none() {
            card.item = span.item.clone();
        }
        if span.kind == crate::secrets::HARDENING_SPAN_KIND {
            if let Some(hardening) = crate::secrets::SecretsHardening::from_span(span) {
                card.secrets_hardening = Some(hardening);
            }
        }
        let epoch = rfc3339_utc_to_epoch(&span.ts);
        match span.kind.as_str() {
            "run_started" => {
                if started.is_none() {
                    started = Some((span.ts.clone(), epoch.unwrap_or(f64::NAN)));
                    card.factory = span.factory.clone();
                }
                card.model = attr_str(&span.attrs, "model");
                // The requested model (issue #190): the dispatch-time
                // resolution, pinned at the run's first `run_started`
                // - declared once, never recomputed by a later span or
                // a config change.
                if card.model_requested.is_none() {
                    card.model_requested = attr_str(&span.attrs, "model");
                }
                // The pinned rotation member and its turn (issue #210):
                // read straight off the run's own `run_started` span -
                // `None` on an unpinned run, both fields independently.
                card.agent = attr_str(&span.attrs, "agent");
                card.turn = span.attrs.get("turn").and_then(Value::as_u64);
                // The run's external origin (issue #121), read straight
                // off the run's own `run_started` span - never derived
                // from the run number or the item ref. A blank one is
                // as good as none.
                card.issue_url = attr_url(&span.attrs);
                // The run's fleet and owner (issue #208, issue #126),
                // straight off the same span - the dispatch-time
                // spellings, never re-derived. A blank is as good as
                // none.
                card.runner = attr_str(&span.attrs, "runner");
                card.owner = attr_str(&span.attrs, "owner");
                // The environment identifier (issue #1816): the daemon
                // endpoint this run was ingested from. Read from the
                // span's environment field.
                card.environment = span.environment.clone();
            }
            "model_retry" => {
                card.fallbacks += 1;
                card.model = attr_str(&span.attrs, "model");
            }
            // The run's commit authorship (issue #203): the attribution
            // record's facts, newest wins - a retried run's later
            // record outranks its earliest.
            "commit_attribution" => {
                card.attribution = crate::commit_attribution::Facts::of_span(&span.attrs);
            }
            "ci_completed" => {
                card.ci_runs += 1;
                let success = attr_str(&span.attrs, "conclusion").as_deref() == Some("success");
                if attr_str(&span.attrs, "conclusion").as_deref() == Some("failure") {
                    card.ci_red += 1;
                }
                if first_conclusion_success.is_none() {
                    first_conclusion_success = Some(success);
                }
                if success && time_to_green.is_none() {
                    if let (Some((_, start_epoch)), Some(epoch)) = (started.as_ref(), epoch) {
                        time_to_green = Some(epoch - *start_epoch);
                    }
                }
            }
            "verdict" => {
                if attr_str(&span.attrs, "overall").as_deref() == Some("fail") {
                    card.verdicts_failed += 1;
                }
            }
            // The in-run action record (issue #151): `attrs.status` is
            // authoritative always - never inferred from an exit code. A
            // failed action counts on the card and masks the success; an
            // ambiguous one (an empty change list, say) counts and masks
            // the success too; a succeeded one is the fold's default
            // assumption, it touches nothing.
            "action_failed" => match attr_str(&span.attrs, "status").as_deref() {
                Some("failed") => {
                    card.action_failures += 1;
                    in_run_action_failed = true;
                }
                Some("ambiguous") => {
                    card.action_ambiguous += 1;
                    in_run_action_ambiguous = true;
                }
                Some("succeeded") | Some(_) | None => {}
            },
            "pr_opened" => pr_opened = true,
            "pr_merged" => pr_merged = true,
            // The plan-validation fallback's flag (issue #196): a
            // `plan_validated` span with `via == "local_fallback"`
            // surfaces the run's completed-via-local verification and
            // the remote rejection's reason (the discrepancy, exactly
            // as the span stamped it) - a completed verification is not
            // a failure, so the flag touches nothing else.
            "plan_validated" => {
                if attr_str(&span.attrs, "via").as_deref() == Some("local_fallback") {
                    card.validation_fallback = attr_str(&span.attrs, "fallback_reason");
                }
            }
            "parked" => parked = true,
            // The gate's verdict (issue #157): the run never ran.
            "permission_denied" => permission_denied = true,
            // The lifecycle facts (issue #257): the agent's exit and the
            // measured empty worktree. Neither carries a verdict of its
            // own - the outcome chain reads them together with the
            // finish.
            "agent_exit" => {
                agent_exit_seen = true;
                // The SDK-reached evidence (issue #190): the builder ran
                // and left - the run executed under the SDK, whatever
                // its finish (or its absence) said after.
                card.reached_sdk = true;
            }
            "empty_run" => empty_run_seen = true,
            // The context-usage meter (issue #295): the observation is
            // pushed onto the ledger in fold order - the selection and
            // peak read off it after the walk. A span whose attrs name
            // no readable observation touches nothing.
            "context_usage" => {
                if let Some(snapshot) = crate::context_usage::snapshot_of_span(span) {
                    usage_ledger.push(snapshot);
                }
            }
            // The recorded compaction event (issue #295): the count is
            // the run's emitted events - never re-derived from the
            // readings here.
            "context_compacted" => card.compaction_count += 1,
            // The result-delivery fold (issue #1966): the fold count is
            // the run's emitted folds, and the delivered payload bytes
            // the run's wake folds stood in for - the spans' own
            // recorded figures, never re-derived from the payloads
            // (which live behind their references in the store).
            "parent_wake_folded" => {
                card.wake_fold_count += 1;
                card.delivered_payload_bytes += attr_u64(&span.attrs, "covered_bytes").unwrap_or(0);
            }
            // The batched wake digest (issue #1966): the count is the
            // run's emitted digests.
            "result_digest_delivered" => card.digest_count += 1,
            // The run's desktop (issue #1561): the provisioned span
            // records the handle and the disk it was created with, the
            // ready span the boot's wall clock - the run's own recorded
            // figures, never re-derived. The newest provisioned handle
            // wins, matching the sandbox allocation's newest-event rule.
            "desktop_provisioned" => {
                if let Some(id) = attr_str(&span.attrs, "desktop_id") {
                    card.desktop_id = Some(id);
                }
                card.desktop_disk_bytes += attr_u64(&span.attrs, "disk_bytes").unwrap_or(0);
            }
            "desktop_ready" => {
                card.desktop_boot_seconds += attr_f64(&span.attrs, "duration_s").unwrap_or(0.0);
            }
            "run_finished" => {
                let status_success = attr_str(&span.attrs, "status").as_deref() == Some("success");
                // The last `run_finished` of the run is its finish; its
                // status spelling rides with it (issue #217).
                if let Some(epoch) = epoch {
                    finished = Some((span.ts.clone(), epoch, status_success));
                } else {
                    finished = Some((span.ts.clone(), f64::NAN, status_success));
                }
                finished_status = attr_str(&span.attrs, "status");
                // The executed model (issue #190): the finish's own
                // producing model - a recorded model overwrites (the
                // latest producer wins, exactly like the status), a
                // null one never erases an earlier recording (a
                // non-producing finish is not evidence nothing
                // produced - `reached_sdk` carries that verdict). A
                // recorded model is also the SDK-reached evidence.
                if let Some(executed) = attr_str(&span.attrs, "model") {
                    // An attributed finish names who answered (issue
                    // #4935): that is the run's model. Older records
                    // keep their reading.
                    if span.attrs.contains_key(crate::runner::ATTR_REQUESTED_MODEL) {
                        card.model = Some(executed.clone());
                    }
                    card.model_executed = Some(executed);
                    card.reached_sdk = true;
                }
            }
            // The run's sandbox allocation (issue #328): the pool's own
            // event - `attrs.sandbox_allocation` (`warm`, `cold` or
            // `unknown`) of the run's sandbox lifecycle span, the newest
            // event winning. An unparseable value keeps the last-carried
            // one; a missing one is simply no event (the run never had a
            // sandbox or predates the field - never a silent default).
            "sandbox_created" | "sandbox_extended" | "sandbox_capped" | "sandbox_destroyed"
            | "sandbox_error" => {
                if let Some(raw) = attr_str(&span.attrs, crate::factory::ATTR_SANDBOX_ALLOCATION) {
                    if let Some(allocation) = crate::factory::SandboxAllocation::parse_name(&raw) {
                        card.sandbox_allocation = Some(allocation);
                    }
                }
            }
            // One attempt's model turns (issue #5292), summed below.
            crate::throughput::MODEL_TURNS_KIND => {
                turns.extend(crate::throughput::turns_of_span(span))
            }
            // Kinds not listed (any future dialect) touch no field.
            _ => {}
        }
    }

    card.throughput = crate::throughput::rollup(&turns, has_rolled_back && pr_merged);
    card.first_pass_ci = first_conclusion_success;
    card.time_to_green_s = time_to_green.filter(|seconds| seconds.is_finite());
    // The context-usage readings (issue #295): the peak across every
    // recorded snapshot, the final fill the selection rule reports -
    // the most recently active non-condenser bucket's tokens, max-fallback
    // only with no agent-role entry - and a run the meter never
    // recorded for reads both `null`.
    card.peak_context_fill = usage_ledger.peak_tokens();
    card.final_context_fill = usage_ledger.final_tokens();
    // The run that has the item's `pr_merged` span is the shipping run;
    // an `escaped_defect` span anywhere on the item marks it (issue #35).
    card.escaped = has_escaped && pr_merged;
    if let Some((ts, epoch, _)) = &finished {
        card.finished_ts = Some(ts.clone());
        if let Some((_, start_epoch)) = &started {
            let duration = epoch - start_epoch;
            if duration.is_finite() {
                card.duration_s = Some(duration);
            }
        }
    }
    card.outcome = if finished.is_none() {
        if agent_exit_seen {
            // The interrupted stop (issue #257): the agent has left
            // (`agent_exit` spans exist) and no `run_finished` was ever
            // recorded - the run's process died with the daemon (the
            // stale-restart / exited-not-recorded population) and can
            // never be a live in-flight one again. A stop the trace
            // proves on its own, never a failure.
            Outcome::Interrupted
        } else {
            Outcome::InFlight
        }
    } else if pr_merged {
        Outcome::Shipped
    } else if parked {
        Outcome::Parked
    } else if permission_denied {
        // The distinct class (issue #157): a denied run is never a
        // generic build failure - the gate stopped it before anything
        // ran, and the scorecard says so.
        Outcome::PermissionDenied
    } else {
        // The runner-spelled stops (issue #217): the `run_finished`
        // status carries the stop reason the runner itself judged -
        // `interrupted` for a timeout or signal kill (the legacy
        // `timeout` spelling reads the same), `split` for the agent's
        // explicit partial mark, `no_change_needed` for the agent's
        // explicit no-code-change determination. The kill needs no
        // further proof - the harness ended the run - but the two
        // agent-determined stops keep the negative mask: a run whose
        // window carries red CI, a failed verdict or a failed or
        // ambiguous action is a real failure whatever its agent wrote.
        match finished_status.as_deref() {
            Some("interrupted") | Some("timeout") => Outcome::Interrupted,
            Some("checkpoint") if !in_run_action_failed && !in_run_action_ambiguous => {
                Outcome::Checkpoint
            }
            Some("split") | Some("no_change_needed")
                if card.ci_red == 0
                    && card.verdicts_failed == 0
                    && !in_run_action_failed
                    && !in_run_action_ambiguous =>
            {
                if finished_status.as_deref() == Some("split") {
                    Outcome::Split
                } else {
                    Outcome::NoChangeNeeded
                }
            }
            _ => {
                match &finished {
                    // The last successful gate (issue #151): a green finish whose
                    // in-run actions failed or ended ambiguously is not a fully
                    // successful run - it scores `Failed`.
                    Some((_, _, true))
                        if !pr_opened && !in_run_action_failed && !in_run_action_ambiguous =>
                    {
                        Outcome::Answered
                    }
                    // The measured no-op (issue #257): the empty-run gate's own
                    // span (issue #177) was the only negative fact of the whole
                    // run - no red CI, no failed verdict, no failed or ambiguous
                    // action, no pull request. The run stopped because there was
                    // nothing to publish, which is exactly what issue #257
                    // separates from a real failure: the item-side flip the gate
                    // performed (state, issue #177) is unchanged; the *run*
                    // outcome stops reading the measured no-op as a build
                    // failure.
                    _ if empty_run_seen
                        && !pr_opened
                        && card.ci_red == 0
                        && card.verdicts_failed == 0
                        && !in_run_action_failed
                        && !in_run_action_ambiguous =>
                    {
                        Outcome::NoChangeNeeded
                    }
                    _ => Outcome::Failed,
                }
            }
        }
    };
    // Post-settle continuation window (issue #3075): a run is never scored
    // completed while its continuation window/run is still open — even when
    // a `run_finished` span landed at settle. Once drained (window expiry or
    // explicit final completion), `finished_ts` and `duration_s` measure the
    // full activity window through final drain, not just the settle moment.
    let cont_window_secs = crate::continuation::DEFAULT_CONTINUATION_WINDOW_SECS;
    if crate::continuation::open_parent_runs(spans, None, cont_window_secs).contains(&run) {
        card.finished_ts = None;
        card.duration_s = None;
        card.outcome = Outcome::InFlight;
    } else if let Some(end_ts) = crate::continuation::finalized_end_ts(spans, run) {
        if let Some((_, start_epoch)) = &started {
            if let Some(end_epoch) = rfc3339_utc_to_epoch(&end_ts) {
                let duration = end_epoch - start_epoch;
                if duration.is_finite() {
                    card.duration_s = Some(duration);
                }
            }
        }
        card.finished_ts = Some(end_ts);
    }

    // The classification (issue #217): computed from the decided
    // outcome in the same fold, so a card can never carry a
    // classification its outcome disagrees with.
    card.classification = classify_outcome(card.outcome);
    // The granular reason (issue #212): read off the decided outcome,
    // never re-derived - the same fold that decided the outcome spells
    // its vocabulary name, and a real failure names its step from the
    // run's own spans. The non-failure outcomes that describe a
    // carried work shape (shipped, parked, answered, permission-gated,
    // in-flight) keep the fields unset: a reason without the stop
    // behind it would be an inference.
    card.failure_reason = match card.outcome {
        Outcome::Failed => Some("real_failure".into()),
        Outcome::Interrupted => Some("interrupted".into()),
        Outcome::Split => Some("split".into()),
        Outcome::NoChangeNeeded => Some("no_change_needed".into()),
        _ => None,
    };
    if card.outcome == Outcome::Failed {
        card.failed_step = crate::failed_step::failed_step(&run_spans);
        card.failure_cause = crate::failure_cause::failure_cause(&run_spans);
    }
    if parked
        || matches!(
            card.outcome,
            Outcome::Failed | Outcome::Interrupted | Outcome::Parked | Outcome::PermissionDenied
        )
    {
        card.reason_class = Some(crate::failure_reason::classify(&run_spans));
        card.last_reply = run_spans
            .iter()
            .rev()
            .find(|span| span.kind == "run_finished")
            .and_then(|span| attr_str(&span.attrs, crate::failure_reason::LAST_REPLY_ATTR));
    }
    card
}

/// The failure reasons stopped runs carry (issue #212), counted: the
/// aggregate the metrics expose - stopped runs grouped by why they
/// stopped (`real_failure` / `interrupted` / `split` /
/// `no_change_needed`), cards without a reason skipped. A BTreeMap of
/// reason spelling to card count, in the vocabulary's order.
pub fn failure_reason_breakdown(cards: &[Scorecard]) -> std::collections::BTreeMap<String, u64> {
    let mut counts: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for card in cards {
        if let Some(reason) = card.failure_reason.as_deref() {
            *counts.entry(reason.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

/// Stopped runs counted per [`crate::failure_reason::ReasonClass`] name.
pub fn reason_class_breakdown(
    cards: &[Scorecard],
) -> std::collections::BTreeMap<&'static str, u64> {
    let mut counts = std::collections::BTreeMap::new();
    for class in cards.iter().filter_map(|card| card.reason_class) {
        *counts.entry(class.as_str()).or_insert(0) += 1;
    }
    counts
}

/// An attribute as a non-empty string. Shared with `crate::app`, whose
/// `summary` and `failure` read the same span attrs.
pub(crate) fn attr_str(attrs: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(|text| text.to_string())
}

/// An attribute as a `u64` (issue #1966): a whole number reads, anything
/// else (missing, wrong-typed, fractional) reads as none - a scorecard
/// reader never invents a figure from a malformed attr.
fn attr_u64(attrs: &serde_json::Map<String, Value>, key: &str) -> Option<u64> {
    attrs.get(key).and_then(Value::as_u64)
}

/// An attribute as an `f64` (issue #1561): a duration reads, anything
/// else (missing, wrong-typed) reads as none - a scorecard reader never
/// invents a duration from a malformed attr.
fn attr_f64(attrs: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    attrs.get(key).and_then(Value::as_f64)
}

/// The run's external `issue_url` attribute (issue #121): a trimmed,
/// non-empty string - blanks read as none, never as a placeholder.
fn attr_url(attrs: &serde_json::Map<String, Value>) -> Option<String> {
    attr_str(attrs, "issue_url").and_then(|url| {
        let trimmed = url.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

/// An attribute as a comma-joined list of its string entries (issue
/// #157): empty or wrong-typed arrays read as none - the span's
/// readers never see a placeholder. Shared with `crate::app`.
pub(crate) fn attr_arr(attrs: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<&str>>()
                .join(", ")
        })
        .filter(|joined| !joined.is_empty())
}

#[cfg(test)]
mod trajectory_exemption_tests {
    use super::*;

    // Issue #4690's documented exemption, demonstrated: the trajectory
    // fold still describes a failed run — the scorecard carries the
    // failure outcome, the reason and the failed step. The confidence
    // scorer's null rule (spiral-core/src/confidence.rs::run_error_of)
    // never copied here.
    fn span(ts: &str, run: u64, kind: &str, attrs: &[(&str, &str)]) -> Span {
        let mut map = serde_json::Map::new();
        for (k, v) in attrs {
            map.insert((*k).to_string(), serde_json::json!(v));
        }
        Span::new(
            crate::span::span_id("trajectory", "t"),
            ts.to_string(),
            None,
            Some(run),
            crate::span::Stage::Run,
            kind.to_string(),
            "test".to_string(),
            "f".repeat(12),
            map,
        )
    }

    #[test]
    fn the_trajectory_fold_describes_a_failed_run() {
        let spans = vec![
            span(
                "2026-12-27T10:00:01Z",
                3,
                "run_started",
                &[("state", "reading")],
            ),
            span(
                "2026-12-27T10:00:02Z",
                3,
                "action_failed",
                &[("status", "failed"), ("step", "verify")],
            ),
            span(
                "2026-12-27T10:00:03Z",
                3,
                "run_finished",
                &[
                    ("status", "failed"),
                    ("failed_step", "verify"),
                    ("why", "real_failure"),
                ],
            ),
        ];
        let cards = scorecards(&spans);
        assert_eq!(cards.len(), 1, "the failed run is folded, not skipped");
        let last = cards.last().expect("the folded card");
        assert_eq!(last.outcome, Outcome::Failed);
        assert!(last.classification.is_failure);
        assert_eq!(last.failure_reason.as_deref(), Some("real_failure"));
        assert_eq!(last.failed_step.as_deref(), Some("verify"));
    }
}
