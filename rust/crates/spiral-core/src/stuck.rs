//! spiral_core::stuck - the stuck-work-item detector (issue #241). The
//! temporal dimension of the state fold: an item that sits in a transient
//! state (building / verifying / review-pending) past its threshold is
//! stuck, and the detector flags it with a computed elapsed time so the
//! operator sees the stall before the queue chokes on it.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The periodic sweep calls it with the folded views, the
//! [stuck] configuration and the current timestamp; the alert emission
//! (label/comment/webhook) and the span append live in spiral-exec and the
//! CLI edges.
//!
//! The pieces:
//!
//!   - [`StuckConfig`], the factory's `[stuck]` table: per-state thresholds
//!     in minutes, the staleness window, the cooldown minutes and the
//!     default threshold for states without an explicit one;
//!   - [`StuckItem`], one flagged item: the work-item ref, its state, the
//!     elapsed seconds, the threshold it crossed and the reason
//!     ([`StuckReason::ThresholdExceeded`] or [`StuckReason::Stale`]);
//!   - [`detect_stuck`], the evaluation: the folded views in, the flagged
//!     items and the aggregate counters out - including the counts by
//!     state and by duration bucket the JSON API exposes.

use crate::factory::Factory;
use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{fold, ItemState};
use crate::watch::ts_epoch;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The default threshold in minutes for a state without an explicit one.
pub const DEFAULT_THRESHOLD_MINUTES: u64 = 120;
/// The default staleness window in minutes (issue #241): an item whose
/// newest activity span is older than this is flagged stale even when its
/// state threshold has not elapsed yet.
pub const DEFAULT_STALENESS_MINUTES: u64 = 180;
/// The default alert cooldown in minutes (issue #241): re-alerts on the
/// same stuck item inside the window are suppressed by the emitter.
pub const DEFAULT_COOLDOWN_MINUTES: u64 = 240;
/// The default pull-request stall threshold in minutes (issue #212): a
/// pull request that has been mergeable-but-unmerged this long is
/// stalled - the CI is green and nobody merged it, or nobody even
/// looked, and nothing in the item's spans says a fix loop or a review
/// round is moving.
pub const DEFAULT_PR_STALL_MINUTES: u64 = 30;
/// The default transient grace in minutes (issue #212): movement inside
/// this window past the mergeable moment - a CI re-run, a fresh review
/// round, a fix loop round - reads as a transient stall, not a stuck
/// one; the alert stays off while the movement is this fresh.
pub const DEFAULT_PR_GRACE_MINUTES: u64 = 15;

/// The buckets of the aggregate reporting (issue #241, handoff step 7):
/// elapsed-since-threshold ranges the counts group into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StuckBucket {
    /// Crossed the threshold within the last hour.
    UpTo1h,
    /// 1–3 hours past the threshold.
    UpTo3h,
    /// 3–24 hours past the threshold.
    UpTo24h,
    /// More than a day past the threshold.
    Over24h,
}

impl StuckBucket {
    /// The bucket of an elapsed-seconds value measured PAST the threshold.
    pub fn of_past_seconds(past: i64) -> StuckBucket {
        if past <= 3_600 {
            StuckBucket::UpTo1h
        } else if past <= 3 * 3_600 {
            StuckBucket::UpTo3h
        } else if past <= 24 * 3_600 {
            StuckBucket::UpTo24h
        } else {
            StuckBucket::Over24h
        }
    }

    /// The serialised name the JSON API and dashboard read.
    pub fn as_str(self) -> &'static str {
        match self {
            StuckBucket::UpTo1h => "<=1h",
            StuckBucket::UpTo3h => "<=3h",
            StuckBucket::UpTo24h => "<=24h",
            StuckBucket::Over24h => ">24h",
        }
    }
}

/// The `[stuck]` configuration table (issue #241): per-state thresholds
/// (minutes), the staleness window, the cooldown and the default. Every
/// value optional - absent keeps the defaults above.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StuckConfig {
    /// The `building` state's threshold, in minutes.
    #[serde(default)]
    pub building_minutes: Option<u64>,
    /// The `verifying` state's threshold, in minutes.
    #[serde(default)]
    pub verifying_minutes: Option<u64>,
    /// The `review_pending` state's threshold, in minutes.
    #[serde(default)]
    pub review_pending_minutes: Option<u64>,
    /// The staleness window, in minutes (issue #241, handoff step 6).
    #[serde(default)]
    pub staleness_minutes: Option<u64>,
    /// The alert cooldown, in minutes (issue #241, handoff step 5).
    #[serde(default)]
    pub cooldown_minutes: Option<u64>,
    /// The pull-request stall threshold, in minutes (issue #212): how
    /// long a mergeable-but-unmerged pull request may sit before it
    /// counts as stalled.
    #[serde(default)]
    pub pr_stall_minutes: Option<u64>,
    /// The transient grace, in minutes (issue #212): how fresh the
    /// fix-loop / re-run / review movement must be for a stalled pull
    /// request to read as transient instead of stuck.
    #[serde(default)]
    pub pr_grace_minutes: Option<u64>,
}

impl StuckConfig {
    /// The threshold of one state, in seconds (the explicit value wins;
    /// absent states fall to [`DEFAULT_THRESHOLD_MINUTES`]).
    pub fn threshold_seconds(&self, state: &ItemState) -> i64 {
        let minutes = match state {
            ItemState::Building => self.building_minutes,
            ItemState::Verifying => self.verifying_minutes,
            ItemState::ReviewPending => self.review_pending_minutes,
            _ => None,
        };
        (minutes.unwrap_or(DEFAULT_THRESHOLD_MINUTES) * 60) as i64
    }

    /// The staleness window in seconds.
    pub fn staleness_seconds(&self) -> i64 {
        (self.staleness_minutes.unwrap_or(DEFAULT_STALENESS_MINUTES) * 60) as i64
    }

    /// The alert cooldown in seconds.
    pub fn cooldown_seconds(&self) -> i64 {
        (self.cooldown_minutes.unwrap_or(DEFAULT_COOLDOWN_MINUTES) * 60) as i64
    }

    /// The pull-request stall threshold in seconds (issue #212).
    pub fn pr_stall_seconds(&self) -> i64 {
        (self.pr_stall_minutes.unwrap_or(DEFAULT_PR_STALL_MINUTES) * 60) as i64
    }

    /// The transient grace in seconds (issue #212).
    pub fn pr_grace_seconds(&self) -> i64 {
        (self.pr_grace_minutes.unwrap_or(DEFAULT_PR_GRACE_MINUTES) * 60) as i64
    }
}

/// Why one item was flagged (issue #241, pitfalls 1–3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StuckReason {
    /// The state threshold elapsed (the mergeable-but-unmerged,
    /// blocked-too-long and building-too-long scenarios all read here).
    ThresholdExceeded,
    /// The item's newest activity is older than the staleness window
    /// (the stale-branch scenario - no movement while still transient).
    Stale,
}

/// One flagged work item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StuckItem {
    /// The work-item reference.
    pub item: ItemRef,
    /// The state the item sits in.
    pub state: String,
    /// Seconds since the item's newest span.
    pub elapsed_seconds: i64,
    /// The threshold (seconds) the item crossed.
    pub threshold_seconds: i64,
    /// Why it was flagged.
    pub reason: StuckReason,
    /// The aggregate bucket the elapsed-past-threshold value lands in.
    pub bucket: StuckBucket,
}

/// The evaluation's report: the flagged items plus the aggregate counts the
/// JSON API and dashboard expose (issue #241, handoff step 7).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StuckReport {
    /// The flagged items, threshold-order (longest elapsed first).
    pub flagged: Vec<StuckItem>,
    /// Stuck counts by state (item state name → count).
    pub by_state: std::collections::BTreeMap<String, u64>,
    /// Stuck counts by duration bucket (bucket name → count).
    pub by_bucket: std::collections::BTreeMap<String, u64>,
}

/// The threshold seconds of each state from the factory's `[stuck]` table -
/// the same defaults the [`StuckConfig`] spells.
pub fn stuck_config_of(factory: &Factory) -> StuckConfig {
    factory.stuck.clone().unwrap_or_default()
}

/// The alert cooldown in seconds, factory-aware.
pub fn cooldown_seconds(factory: &Factory) -> i64 {
    stuck_config_of(factory).cooldown_seconds()
}

/// True when the cooldown window allows a fresh alert for the item: the
/// deduplication rule (issue #241, handoff step 5). `prev_alert_ts` is the
/// newest prior `stuck_alert` span's ts for the same item (`None` = no
/// prior alert); an item inside the window is suppressed.
pub fn cooldown_allows(prev_alert_ts: Option<&str>, cooldown_s: i64, now: &str) -> bool {
    match (prev_alert_ts, ts_epoch(now)) {
        (Some(prev), Some(now_epoch)) => match ts_epoch(prev) {
            Some(prev_epoch) => now_epoch.saturating_sub(prev_epoch) >= cooldown_s,
            None => true,
        },
        _ => true,
    }
}

/// The evaluation (issue #241, handoff step 2): every item's spans folded,
/// transient states compared against their thresholds, staleness checked,
/// flags and aggregates computed. `now` is the RFC 3339 UTC instant of the
/// sweep; `spans_by_item` pairs each folded item with its spans (the
/// newest-activity read is the staleness input).
pub fn detect_stuck(views: &[crate::state::ItemView], cfg: &StuckConfig, now: &str) -> StuckReport {
    let now_epoch = ts_epoch(now).unwrap_or(0);
    let mut flagged: Vec<StuckItem> = Vec::new();
    let mut by_state: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let mut by_bucket: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();

    for view in views {
        let Some(state) = view.state else { continue };
        if !is_transient(state) {
            continue;
        }
        let state_name = state_name(state);
        let Some(last_epoch) = view.last_ts.as_deref().and_then(ts_epoch) else {
            continue;
        };
        let elapsed = now_epoch.saturating_sub(last_epoch);
        // A stuck flag needs BOTH: past the state threshold, or past the
        // staleness window (handoff steps 3 & 6).
        let threshold = cfg.threshold_seconds(&state);
        if elapsed >= threshold {
            let past = elapsed - threshold;
            let bucket = StuckBucket::of_past_seconds(past);
            *by_state.entry(state_name.to_string()).or_insert(0) += 1;
            *by_bucket.entry(bucket.as_str().to_string()).or_insert(0) += 1;
            flagged.push(StuckItem {
                item: view
                    .item
                    .clone()
                    .unwrap_or_else(|| ItemRef::parse("unknown/unknown#0").expect("static")),
                state: state_name.to_string(),
                elapsed_seconds: elapsed,
                threshold_seconds: threshold,
                reason: StuckReason::ThresholdExceeded,
                bucket,
            });
        } else if elapsed >= cfg.staleness_seconds() {
            // Stale: below the state threshold but no movement in the window
            // (the branch has seen no commits; handoff step 6). The bucket is
            // the staleness window's own bucket for the aggregate.
            let bucket = StuckBucket::UpTo1h;
            *by_state.entry(state_name.to_string()).or_insert(0) += 1;
            *by_bucket.entry(bucket.as_str().to_string()).or_insert(0) += 1;
            flagged.push(StuckItem {
                item: view
                    .item
                    .clone()
                    .unwrap_or_else(|| ItemRef::parse("unknown/unknown#0").expect("static")),
                state: state_name.to_string(),
                elapsed_seconds: elapsed,
                threshold_seconds: cfg.staleness_seconds(),
                reason: StuckReason::Stale,
                bucket,
            });
        }
    }

    // Threshold-order: the longest elapsed first.
    flagged.sort_by_key(|f| std::cmp::Reverse(f.elapsed_seconds));
    StuckReport {
        flagged,
        by_state,
        by_bucket,
    }
}

/// Fold one item's spans (the caller's per-item slices) - exposed for the
/// sweep edges that fold per item before handing views in.
pub fn fold_item(spans: &[crate::span::Span]) -> crate::state::ItemView {
    fold(spans)
}

fn is_transient(state: ItemState) -> bool {
    matches!(
        state,
        ItemState::Building | ItemState::Verifying | ItemState::ReviewPending
    )
}

fn state_name(state: ItemState) -> &'static str {
    match state {
        ItemState::Seen => "seen",
        ItemState::Queued => "queued",
        ItemState::Planning => "planning",
        ItemState::Building => "building",
        ItemState::Verifying => "verifying",
        ItemState::ReviewPending => "review_pending",
        ItemState::AwaitingApproval => "awaiting_approval",
        ItemState::Merged => "merged",
        ItemState::Released => "released",
        ItemState::Live => "live",
        ItemState::Closed => "closed",
        ItemState::Answered => "answered",
        ItemState::Failed => "failed",
        ItemState::Parked => "parked",
        // The non-failure stops (issue #217).
        ItemState::Interrupted => "interrupted",
        ItemState::Partial => "partial",
        // The checkpoint pause (issue #160) waits on the human.
        ItemState::AwaitingInput => "awaiting_input",
        ItemState::RolledBack => "rolled_back",
        ItemState::Cancelled => "cancelled",
        ItemState::Archived => "archived",
        ItemState::Stopped => "stopped",
        ItemState::Resuming => "resuming",
        ItemState::Continued => "continued",
        ItemState::Blocked => "blocked",
    }
}

/// The `stuck_alert` span constructor (issue #241, handoff steps 4–5): one
/// span per emitted alert, its id deduped per item per cooldown bucket so
/// the trace store's id dedup suppresses re-alerts inside the window even
/// before the emitter's cooldown check.
pub fn stuck_alert_span(
    item: &ItemRef,
    stuck: &StuckItem,
    cooldown_s: i64,
    now_epoch: i64,
    ts: &str,
    factory_version: &str,
) -> crate::span::Span {
    // The cooldown bucket: the id repeats inside the window (dedup) and
    // differs outside it (fresh alert).
    let bucket_key = if cooldown_s > 0 {
        now_epoch / cooldown_s
    } else {
        now_epoch
    };
    let mut attrs = Map::new();
    attrs.insert("state".into(), json!(stuck.state));
    attrs.insert("reason".into(), json!(reason_str(stuck.reason)));
    attrs.insert("elapsed_s".into(), json!(stuck.elapsed_seconds));
    attrs.insert("threshold_s".into(), json!(stuck.threshold_seconds));
    attrs.insert("bucket".into(), json!(StuckBucket::as_str(stuck.bucket)));
    crate::span::Span::new(
        crate::span::span_id("stuck", &format!("{item}:{bucket_key}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        crate::span::Stage::Run,
        "stuck_alert",
        "stuck",
        factory_version,
        attrs,
    )
}

fn reason_str(reason: StuckReason) -> &'static str {
    match reason {
        StuckReason::ThresholdExceeded => "threshold_exceeded",
        StuckReason::Stale => "stale",
    }
}

/// The `[stuck_alert]` aggregate the JSON API exposes (issue #241,
/// handoff step 7): flagged counts by state / bucket as one JSON object.
pub fn aggregate_json(report: &StuckReport) -> Value {
    json!({
        "flagged": report.flagged.len(),
        "by_state": report.by_state,
        "by_bucket": report.by_bucket,
    })
}

// --------------------------------------- pull-request stall (issue #212)

/// One flagged pull-request stall (issue #212, handoff 1): the PR that
/// has been mergeable-but-unmerged past the threshold, how long it has
/// sat there, the thresholds it is measured against, the
/// [`StallVerdict`] and the newest post-mergeable movement signal the
/// verdict read - the `Why` the operator sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStall {
    /// The pull request number (the item's unresolved newest
    /// `pr_opened`).
    pub pr: u64,
    /// The head SHA the item's facts last carried (the feedback loop's
    /// round key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// Seconds since the pull request turned mergeable (the newest
    /// green check or passing verdict) and stayed unmerged.
    pub elapsed_seconds: i64,
    /// The stall threshold, in seconds, the PR crossed.
    pub threshold_seconds: i64,
    /// The transient grace, in seconds, the verdict read.
    pub grace_seconds: i64,
    /// Transient (being worked, no alert) or stuck (alert).
    pub verdict: StallVerdict,
    /// The newest post-mergeable movement signal, its kind and its age
    /// in seconds - `None` when nothing in the spans moved the PR past
    /// its mergeable moment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_signal: Option<(String, i64)>,
}

/// Whether a stalled pull request's stall is being worked (issue #212's
/// transient half) or has dead-ended (the stuck half): the alert's
/// verdict - a transient stall gets no alert, a stuck one does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallVerdict {
    /// Movement inside the grace window past the mergeable moment: a CI
    /// re-run reported, a fresh review round opened, a fix-loop round
    /// queued. The merge must wait for that work, so the wait is not a
    /// stall the operator is paged for.
    Transient,
    /// Mergeable-but-unmerged past the threshold with no movement: the
    /// fleet-level bottleneck the issue names.
    Stuck,
}

impl StallVerdict {
    /// The serialised name the alert span and the API read.
    pub fn as_str(self) -> &'static str {
        match self {
            StallVerdict::Transient => "transient",
            StallVerdict::Stuck => "stuck",
        }
    }
}

/// The span kinds that count as post-mergeable movement (issue #212):
/// a fix-loop round, a fresh CI report, a review round moving.
const PR_SIGNAL_KINDS: [&str; 6] = [
    "run_started",
    "run_finished",
    "ci_completed",
    "ci_feedback_retried",
    "review_requested",
    "review_rejected",
];

/// A non-empty string attribute.
fn stall_attr(span: &Span, key: &str) -> Option<String> {
    span.attrs
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// The item's still-open pull request: its newest `pr_opened` fact
/// `(pr, sha, ts)` unless a later `pr_merged` / `pr_closed` fact
/// resolved it - a resolved pull request is not a stall whatever its
/// age. Chronological read, store order kept for ties.
fn open_pr(spans: &[Span]) -> Option<(u64, Option<String>, String)> {
    let mut opened: Option<(u64, Option<String>, String)> = None;
    let mut resolved = false;
    for span in spans {
        match span.kind.as_str() {
            "pr_opened" => {
                opened = Some((
                    span.attrs.get("pr").and_then(Value::as_u64).unwrap_or(0),
                    stall_attr(span, "sha"),
                    span.ts.clone(),
                ));
                resolved = false;
            }
            "pr_merged" | "pr_closed" => resolved = true,
            _ => {}
        }
    }
    if resolved {
        return None;
    }
    opened.filter(|(pr, _, _)| *pr != 0)
}

/// The pull-request stall detector (issue #212, handoff 1): the item's
/// spans, the stall threshold and grace (seconds), the current instant
/// in; the flagged [`PrStall`] out, or `None` - no open PR, no
/// mergeable moment, or an age still inside the threshold.
///
/// The mergeable clock starts at the newest green check (`ci_completed`
/// with a `success` conclusion) or passing review verdict (`verdict`
/// with `overall == "pass"`) that follows the PR-open fact: before that
/// the PR is red-or-pending, a different stall the generic state
/// thresholds already flag. Past the threshold, the verdict reads the
/// newest post-clock movement signal inside the grace window; none
/// (or one gone stale), `Stuck`. A `Stuck` verdict on a PR whose only
/// movement is the movement that made it mergeable is exactly the
/// silent wait this detector exists to surface.
pub fn detect_pr_stall(
    spans: &[Span],
    stall_threshold_s: i64,
    grace_s: i64,
    now: &str,
) -> Option<PrStall> {
    let now_epoch = ts_epoch(now)?;
    let (pr, sha, opened_ts) = open_pr(spans)?;
    let _ = opened_ts;
    // The mergeable moment: the newest green gate AFTER the PR opened
    // (a green check on an earlier PR of the item does not start this
    // clock). Newest-first read wins; the clock is one instant.
    let green_gate = spans.iter().rev().find(|span| {
        let green = match span.kind.as_str() {
            "ci_completed" => stall_attr(span, "conclusion").as_deref() == Some("success"),
            "verdict" => span.attrs.get("overall").and_then(Value::as_str) == Some("pass"),
            _ => false,
        };
        green && ts_epoch(&span.ts).is_some_and(|ts| ts_epoch(&opened_ts).is_some_and(|o| ts >= o))
    })?;
    let clock = ts_epoch(&green_gate.ts)?;
    let elapsed = now_epoch.saturating_sub(clock);
    if elapsed < stall_threshold_s {
        return None;
    }
    // The newest post-clock movement signal, whichever kind it is.
    let newest_signal = spans
        .iter()
        .rev()
        .find(|span| {
            PR_SIGNAL_KINDS.contains(&span.kind.as_str())
                && ts_epoch(&span.ts).is_some_and(|ts| ts >= clock)
        })
        .and_then(|span| {
            ts_epoch(&span.ts).map(|ts| (span.kind.clone(), now_epoch.saturating_sub(ts)))
        });
    let verdict = match &newest_signal {
        Some((_, age)) if *age <= grace_s => StallVerdict::Transient,
        _ => StallVerdict::Stuck,
    };
    Some(PrStall {
        pr,
        sha,
        elapsed_seconds: elapsed,
        threshold_seconds: stall_threshold_s,
        grace_seconds: grace_s,
        verdict,
        newest_signal,
    })
}

/// The `pr_stall_alert` span constructor (issue #212, handoff 1): one
/// span per emitted alert, its id bucketed by the same cooldown the
/// stuck alert dedups on, so re-alerts inside the window collapse. The
/// attrs carry the verdict and the signals, so the alert is
/// diagnosable without opening the span log by hand.
pub fn pr_stall_alert_span(
    item: &ItemRef,
    stall: &PrStall,
    cooldown_s: i64,
    now_epoch: i64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let bucket_key = if cooldown_s > 0 {
        now_epoch / cooldown_s
    } else {
        now_epoch
    };
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(stall.pr));
    if let Some(sha) = &stall.sha {
        attrs.insert("sha".into(), json!(sha));
    }
    attrs.insert("elapsed_s".into(), json!(stall.elapsed_seconds));
    attrs.insert("threshold_s".into(), json!(stall.threshold_seconds));
    attrs.insert("grace_s".into(), json!(stall.grace_seconds));
    attrs.insert("verdict".into(), json!(stall.verdict.as_str()));
    if let Some((kind, age)) = &stall.newest_signal {
        attrs.insert("signal".into(), json!(kind));
        attrs.insert("signal_age_s".into(), json!(age));
    }
    Span::new(
        span_id("pr_stall", &format!("{item}:{}:{bucket_key}", stall.pr)),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        "pr_stall_alert",
        "stuck",
        factory_version,
        attrs,
    )
}
