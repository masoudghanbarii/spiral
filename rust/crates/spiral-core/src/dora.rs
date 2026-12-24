//! spiral_core::dora — the DORA delivery metrics per repository and ISO
//! week (issue #239), folded straight off the trace store's spans.
//!
//! The four metrics, with the exact definitions this module folds:
//!
//!   - deployment frequency: the count of `release_published` spans —
//!     the kind the state fold maps to [`crate::state::ItemState::Released`]
//!     — attributed to a repository and a week. A deployment span
//!     attributes to its own work item's `owner/repo`, or to
//!     `attrs.repo` when it carries no item. Zero deployments in a week
//!     are a zero, never an error.
//!   - lead time: per deployment event, the elapsed seconds from the
//!     item's first issue-ready span (`queued`, `force_started`,
//!     `run_requeued` — the state fold's queue admissions) to the
//!     release; the week's value is the median over its deployment
//!     events. An item with no ready anchor before the release is
//!     counted in `lead_time_incomplete` — never folded into a silent
//!     zero.
//!   - change failure rate: the fraction of the week's deployments that
//!     failed — a deployment followed (at or after its timestamp) by a
//!     linked `rolled_back` span, or by a `ci_postmerge_failed` span
//!     (the failed post-merge check of issue #118). Zero deployments
//!     leave the rate `null`. A revert links back to its change either
//!     through `attrs.revert_of` (the parent span's id) or its own work
//!     item ref; a revert with neither is *excluded* from every rate,
//!     counted in `unlinked_reverts` and warned.
//!   - time to restore: per linked revert that a later deployment of the
//!     same item follows, the elapsed seconds revert → restoring
//!     release; the week of the *revert* carries the median. A revert
//!     with no later deployment is counted in
//!     `time_to_restore_incomplete`.
//!
//! Weeks are ISO 8601 (`2026-W01`, Monday through Sunday) computed in
//! UTC. Every span timestamp is RFC 3339 UTC by schema (`validate_ts`
//! rejects anything else), so the normalisation is the parse itself:
//! `2025-12-28T23:59:59Z` is 2025-W52 and `2025-12-29T00:00:00Z` is
//! 2026-W01.
//!
//! Cross-repository work items attribute each span to the repository of
//! that span's own item ref, independently per repository — a span
//! never counts twice. Spans that name no item and no `attrs.repo`
//! (fleet-level probes and watch records) carry no repository and count
//! for no row.
//!
//! Incomplete lifecycles are a first-class output: an item whose whole
//! trace never reached a terminal deliver event (`release_published`,
//! `deploy_healthy`, `rolled_back`, `issue_closed`) is counted once, in
//! the week of its latest activity. `pr_merged` is deliberately not
//! terminal: merged is not delivered, and merged-but-never-shipped is
//! exactly the drift the `incomplete_items` bucket exists to surface.
//!
//! Pure: takes spans and returns rows — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{ItemRef, Span};
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// The span kind of a deployment event (the state fold's released move):
/// a `release_published` span is the deployment.
pub const DEPLOYMENT_KIND: &str = "release_published";

/// The span kind of a revert event (the state fold's rolled-back move):
/// a `rolled_back` span is the revert.
pub const REVERT_KIND: &str = "rolled_back";

/// The span kind of a failed post-merge check (issue #118): the change
/// that already shipped verifies `failed` after the fact — a second
/// change-failure signal beside the linked revert.
pub const FAILED_POST_MERGE_KIND: &str = "ci_postmerge_failed";

/// The terminal deliver events: a release, a healthy deploy, a rollback
/// or a closure — the anchors an item needs for its lifecycle to count
/// as complete.
pub const TERMINAL_KINDS: [&str; 4] = [
    DEPLOYMENT_KIND,
    "deploy_healthy",
    REVERT_KIND,
    "issue_closed",
];

/// The issue-ready kinds: the queue-side admissions that anchor an
/// item's lead time (the state fold's queue moves).
pub const READY_KINDS: [&str; 3] = ["queued", "force_started", "run_requeued"];

/// An ISO 8601 week: the ISO week-numbering year and the week number,
/// computed in UTC. The week-numbering year is the calendar year of the
/// week's Thursday — 2026-W01 runs Monday 2025-12-29 through Sunday
/// 2026-01-04.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IsoWeekKey {
    /// The ISO week-numbering year (the year of the week's Thursday).
    pub iso_year: u32,
    /// The ISO week number, 1..=53.
    pub week: u8,
}

impl std::fmt::Display for IsoWeekKey {
    /// The canonical ISO 8601 label: `2026-W07`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-W{:02}", self.iso_year, self.week)
    }
}

/// Days since 1970-01-01 for the civil date — Howard Hinnant's
/// `days_from_civil`, the standard leap-era arithmetic. `None` when the
/// fields are not a real calendar date.
fn civil_days(year: u64, month: u64, day: u64) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 || day > 31 {
        return None;
    }
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let month_len = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if leap {
                29
            } else {
                28
            }
        }
    };
    if day > month_len {
        return None;
    }
    // The March-based numbering year: January and February belong to
    // the previous one.
    let y = year as i64 - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let mp = (month as i64 + 9) % 12; // March = 0 .. February = 11
    let doy = (153 * mp + 2) / 5 + day as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    Some(era * 146_097 + doe - 719_468)
}

/// The inverse of [`civil_days`]: the civil (year, month, day) of a day
/// count since 1970-01-01 — Hinnant's `civil_from_days`.
fn civil_ymd(days: i64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);
    (year as u64, m as u64, d as u64)
}

/// The ISO 8601 week of a civil date, in UTC. The week-numbering year
/// is the calendar year of the week's Thursday, and W01 is the week
/// holding January 4 — these two rules together put 2025-12-28 (Sunday)
/// in 2025-W52 and 2025-12-29 (Monday) in 2026-W01, and give long years
/// their 53rd week.
pub fn iso_week(year: u64, month: u64, day: u64) -> Option<IsoWeekKey> {
    let days = civil_days(year, month, day)?;
    // 1970-01-01 is a Thursday; Monday = 0 .. Sunday = 6.
    let weekday = (days + 3).rem_euclid(7);
    // The Thursday of the week `days` falls in.
    let thursday = days - weekday + 3;
    let (iso_year, _, _) = civil_ymd(thursday);
    // W01 is the week containing Jan 4 — the Thursday in Jan 4's week
    // is the ISO year's first Thursday.
    let jan4 = civil_days(iso_year, 1, 4)?;
    let jan4_weekday = (jan4 + 3).rem_euclid(7);
    let first_thursday = jan4 - jan4_weekday + 3;
    let week = (thursday - first_thursday) / 7 + 1;
    u8::try_from(week).ok().map(|week| IsoWeekKey {
        iso_year: u32::try_from(iso_year).unwrap_or(0),
        week,
    })
}

/// A strict `YYYY-MM-DD` civil date parse — the `from`/`to` bounds of
/// the API and the panel. `None` for anything else, including a
/// well-formed but impossible date.
pub fn parse_date(text: &str) -> Option<(u64, u64, u64)> {
    let bytes = text.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return None;
    }
    let year: u64 = text.get(0..4)?.parse().ok()?;
    let month: u64 = text.get(5..7)?.parse().ok()?;
    let day: u64 = text.get(8..10)?.parse().ok()?;
    civil_days(year, month, day)?;
    Some((year, month, day))
}

/// Whole seconds since the epoch for a parsed timestamp tuple — the
/// duration arithmetic the fold runs on. Fractional seconds truncate.
fn unix_seconds(key: (u64, u64, u64, u64, u64, u64, u64)) -> i64 {
    let days = civil_days(key.0, key.1, key.2).unwrap_or(0);
    days * 86_400 + (key.3 as i64) * 3_600 + (key.4 as i64) * 60 + key.5 as i64
}

/// The (repository, ISO year, week) bucket of an epoch-seconds stamp —
/// the same bucket the fold's `bucket_of` closure names, derived from
/// the day count instead of a re-parse, so events the fold already
/// carries as seconds never re-read a timestamp (and never panic).
fn bucket_of_epoch(repo: &str, epoch: i64) -> Option<(String, u32, u8)> {
    if epoch < 0 {
        return None;
    }
    let (year, month, day) = civil_ymd(epoch.div_euclid(86_400));
    iso_week(year, month, day).map(|week| (repo.to_string(), week.iso_year, week.week))
}

/// The linkage a revert carries back to its originating change —
/// `attrs.revert_of` naming the parent span's id, or the revert's own
/// work item ref; the two forms the issue names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevertLink {
    /// `attrs.revert_of`: the reverted change's span id.
    ParentSpan(String),
    /// The revert's own work item ref: the change it rolled back.
    WorkItem(ItemRef),
}

/// One revert, classified. `link: None` means the revert carries no
/// resolvable linkage — the fold excludes it from every rate, counts it
/// in `unlinked_reverts` and warns.
#[derive(Debug, Clone)]
struct Revert {
    /// Epoch seconds of the revert.
    at: i64,
    /// The revert span (its own id, ts and attrs ride here).
    span: Span,
    /// The linkage back to the originating change, when resolvable.
    link: Option<RevertLink>,
    /// The work item the revert attributes to — its own ref, else the
    /// resolved `revert_of` parent span's ref.
    attributed_item: Option<ItemRef>,
}

/// The revert classification of one span. A revert links back through
/// `attrs.revert_of` (the parent span's id, resolved against the
/// store's span-id index) or its own item ref; the item it attributes
/// to is its own ref, else the resolved parent's ref. No item and no
/// resolvable parent: the linkage is `None` — excluded and warned.
fn classify_revert(span: &Span, span_items: &BTreeMap<String, ItemRef>) -> Revert {
    let at = span.ts_key().map(unix_seconds).unwrap_or_default();
    let parent = span
        .attrs
        .get("revert_of")
        .and_then(serde_json::Value::as_str)
        .filter(|parent| !parent.is_empty())
        .map(str::to_string);
    if let Some(item) = span.item.clone() {
        return Revert {
            at,
            span: span.clone(),
            link: Some(match parent {
                Some(parent) => RevertLink::ParentSpan(parent),
                None => RevertLink::WorkItem(item.clone()),
            }),
            attributed_item: Some(item),
        };
    }
    // An item-less revert: the only linkage left is the parent span
    // id, and only when that span is known to the store.
    match parent.and_then(|parent| span_items.get(&parent).cloned().map(|item| (parent, item))) {
        Some((parent, item)) => Revert {
            at,
            span: span.clone(),
            link: Some(RevertLink::ParentSpan(parent)),
            attributed_item: Some(item),
        },
        None => Revert {
            at,
            span: span.clone(),
            link: None,
            attributed_item: None,
        },
    }
}

/// One repository-week's DORA metrics. A rate or a median with no
/// population is `null`; an excluded sample is counted in its
/// `*_incomplete` sibling, never folded into a silent zero.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DoraRow {
    /// The repository, `owner/repo`.
    pub repo: String,
    /// The ISO 8601 week label, `2026-W07`.
    pub week: String,
    /// The ISO week-numbering year.
    pub iso_year: u32,
    /// The ISO week number, 1..=53.
    pub iso_week: u8,
    /// Deployment frequency: the count of deployment events in the
    /// week (the count is the metric — issue #239). Zero is a zero,
    /// not an error.
    pub deployment_frequency: usize,
    /// Deployments that failed: followed at or after their timestamp by
    /// a linked revert or a failed post-merge check.
    pub failed_changes: usize,
    /// `failed_changes / deployment_frequency`; `null` on zero
    /// deployments.
    pub change_failure_rate: Option<f64>,
    /// The median lead time (issue-ready anchor → release), seconds,
    /// over the week's deployment events with a usable anchor; `null`
    /// when none of them has one.
    pub lead_time_median_s: Option<f64>,
    /// The week's deployment events whose lead time was not computable
    /// (no issue-ready anchor, or the anchor ordered after the release).
    pub lead_time_incomplete: usize,
    /// Items with activity in this week whose whole trace never reached
    /// a terminal deliver event — the partial-data bucket.
    pub incomplete_items: usize,
    /// Linked reverts attributed to this week (the revert's week).
    pub reverts: usize,
    /// Reverts with no resolvable linkage to a change — excluded from
    /// every rate, warned in the report.
    pub unlinked_reverts: usize,
    /// Linked reverts of this week that a later deployment of the same
    /// item restored.
    pub restorations: usize,
    /// The median restore time (revert → restoring release), seconds,
    /// over this week's restored reverts; `null` when none.
    pub time_to_restore_median_s: Option<f64>,
    /// This week's linked reverts with no restoring deployment — the
    /// time-to-restore incompleteness bucket.
    pub time_to_restore_incomplete: usize,
}

/// The aggregated DORA report: one row per repository-week and the
/// warnings the fold raised (the unlinked reverts, one line each).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DoraReport {
    /// One row per repository-week with any attributed span activity,
    /// sorted by repository then week.
    pub rows: Vec<DoraRow>,
    /// Warnings raised while folding (currently: unlinked reverts),
    /// sorted — the same store always yields the same report.
    pub warnings: Vec<String>,
}

impl DoraReport {
    /// The rows that match the read's narrowing: an exact repository
    /// (`owner/repo`) and/or an inclusive `from`..=`to` date range,
    /// applied at week granularity — a row shows when its ISO week
    /// falls inside the range, the range's own boundary weeks included
    /// whole. Warnings pass through unfiltered: they describe the store
    /// the fold read, not the rows shown.
    pub fn filtered(
        &self,
        repo: Option<&str>,
        from: Option<(u64, u64, u64)>,
        to: Option<(u64, u64, u64)>,
    ) -> DoraReport {
        let from_week = from.and_then(|(y, m, d)| iso_week(y, m, d));
        let to_week = to.and_then(|(y, m, d)| iso_week(y, m, d));
        let rows = self
            .rows
            .iter()
            .filter(|row| {
                let repo_matches = repo.is_none_or(|want| row.repo == want);
                let week = (row.iso_year, row.iso_week);
                let after_from = from_week.is_none_or(|fw| week >= (fw.iso_year, fw.week));
                let before_to = to_week.is_none_or(|tw| week <= (tw.iso_year, tw.week));
                repo_matches && after_from && before_to
            })
            .cloned()
            .collect();
        DoraReport {
            rows,
            warnings: self.warnings.clone(),
        }
    }
}

/// One deployment event: the release span with its epoch seconds — the
/// unit the frequency, lead-time and failure folds count.
#[derive(Debug, Clone)]
struct Deployment {
    /// Epoch seconds of the deployment.
    at: i64,
    /// The deployment span.
    span: Span,
}

/// The fold's internal per-(repo, week) accumulator.
#[derive(Debug, Default)]
struct Bucket {
    deployments: usize,
    failed_spans: BTreeSet<String>,
    lead_times: Vec<f64>,
    lead_time_incomplete: usize,
    incomplete_items: usize,
    reverts: usize,
    unlinked_reverts: usize,
    restore_times: Vec<f64>,
    time_to_restore_incomplete: usize,
}

/// Aggregate the store's spans into per-repository ISO-week DORA rows.
/// Spans attribute to the repository their own item names, or
/// `attrs.repo` when the span carries no item; item-less, repo-less
/// spans count for no row. The fold never trusts the caller's order:
/// every per-item timeline is re-sorted by (timestamp, id).
pub fn dora_report(spans: &[Span]) -> DoraReport {
    // The item of every span id the store knows — the revert_of
    // parent-span resolution reads this.
    let span_items: BTreeMap<String, ItemRef> = spans
        .iter()
        .filter_map(|span| span.item.clone().map(|item| (span.id.clone(), item)))
        .collect();

    // Per-item timelines, the fold's unit of lifecycle: every span with
    // an item and a usable UTC timestamp, re-sorted (timestamp, id).
    let mut timelines: BTreeMap<String, Vec<Span>> = BTreeMap::new();
    for span in spans {
        let Some(item) = span.item.as_ref() else {
            continue;
        };
        if span.ts_key().is_none() {
            continue;
        }
        timelines
            .entry(item.to_string())
            .or_default()
            .push(span.clone());
    }
    for list in timelines.values_mut() {
        list.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    }

    // The deploy events per item timeline.
    let mut deployments: BTreeMap<String, Vec<Deployment>> = BTreeMap::new();
    for (item, list) in &timelines {
        for span in list {
            let Some(ts_key) = span.ts_key() else {
                continue;
            };
            if span.kind == DEPLOYMENT_KIND {
                deployments
                    .entry(item.clone())
                    .or_default()
                    .push(Deployment {
                        at: unix_seconds(ts_key),
                        span: span.clone(),
                    });
            }
        }
    }

    // Every revert in the store, classified — item-ful or not.
    let reverts: Vec<Revert> = spans
        .iter()
        .filter(|span| span.kind == REVERT_KIND && span.ts_key().is_some())
        .map(|span| classify_revert(span, &span_items))
        .collect();

    // The repo of one span: its own item's `owner/repo`, else
    // `attrs.repo` when the span carries no item (the executor's fleet
    // records) — nothing left means no repository, no row (fleet-level
    // probes and watch records).
    let repo_of = |span: &Span| -> Option<String> {
        if let Some(item) = span.item.as_ref() {
            return Some(format!("{}/{}", item.owner, item.repo));
        }
        span.attrs
            .get("repo")
            .and_then(serde_json::Value::as_str)
            .filter(|repo| !repo.is_empty() && repo.matches('/').count() == 1)
            .map(str::to_string)
    };

    let mut buckets: BTreeMap<(String, u32, u8), Bucket> = BTreeMap::new();
    let bucket_of =
        |repo: &str, at_key: (u64, u64, u64, u64, u64, u64, u64)| -> Option<(String, u32, u8)> {
            iso_week(at_key.0, at_key.1, at_key.2)
                .map(|week| (repo.to_string(), week.iso_year, week.week))
        };

    // The warnings, deduplicated and sorted — the same store folds to
    // the same report.
    let mut warnings: BTreeSet<String> = BTreeSet::new();

    // Pass 1: the counts that belong to a span's own week and repo —
    // deployment frequency, linked and unlinked reverts (+warnings).
    for span in spans {
        let Some(at_key) = span.ts_key() else {
            continue;
        };
        let kind = span.kind.as_str();
        if kind != DEPLOYMENT_KIND && kind != REVERT_KIND {
            continue;
        }
        let Some(repo) = repo_of(span) else {
            continue;
        };
        let Some(bucket_key) = bucket_of(&repo, at_key) else {
            continue;
        };
        let bucket = buckets.entry(bucket_key).or_default();
        if kind == DEPLOYMENT_KIND {
            bucket.deployments += 1;
        }
    }
    for revert in &reverts {
        let Some(at_key) = revert.span.ts_key() else {
            continue;
        };
        let Some(repo) = repo_of(&revert.span).or_else(|| {
            revert
                .attributed_item
                .as_ref()
                .map(|item| format!("{}/{}", item.owner, item.repo))
        }) else {
            continue; // unlinked and unattributable: excluded, counted below
        };
        let Some(bucket_key) = bucket_of(&repo, at_key) else {
            continue;
        };
        let bucket = buckets.entry(bucket_key).or_default();
        if revert.link.is_some() {
            bucket.reverts += 1;
        } else {
            bucket.unlinked_reverts += 1;
            let item_note = match revert.span.item.as_ref() {
                Some(item) => item.to_string(),
                None => "no item ref".to_string(),
            };
            warnings.insert(format!(
                "unlinked revert span {} ({}): no revert_of and no resolvable item; \
                 excluded from change-failure-rate aggregation (issue #239)",
                revert.span.id, item_note
            ));
        }
    }

    // The failed deployments: each failure signal — a linked revert and
    // a failed post-merge check — points at the newest deployment of
    // its item at or before the signal's own timestamp (the exact span
    // id wins when `revert_of` names one of the item's deployments).
    // Reverts walk the classified list, not the item timelines: an
    // item-less revert resolved through `revert_of` fails its change
    // all the same.
    let mut failed_spans: BTreeSet<String> = BTreeSet::new();
    let failure_target = |label: &str, signal_at: i64, exact: Option<&str>| -> Option<Span> {
        deployments
            .get(label)?
            .iter()
            .find(|deployment| exact.is_some_and(|id| deployment.span.id == id))
            .or_else(|| {
                deployments
                    .get(label)?
                    .iter()
                    .rev()
                    .find(|deployment| deployment.at <= signal_at)
            })
            .map(|deployment| deployment.span.clone())
    };
    for revert in &reverts {
        if revert.link.is_none() {
            continue; // excluded from every rate
        }
        let Some(attributed) = revert.attributed_item.as_ref() else {
            continue;
        };
        let exact = match &revert.link {
            Some(RevertLink::ParentSpan(id)) => Some(id.as_str()),
            _ => None,
        };
        if let Some(deployment) = failure_target(&attributed.to_string(), revert.at, exact) {
            failed_spans.insert(deployment.id);
        }
    }
    for (label, list) in &timelines {
        for span in list {
            if span.kind == FAILED_POST_MERGE_KIND {
                let Some(ts_key) = span.ts_key() else {
                    continue;
                };
                let signal_at = unix_seconds(ts_key);
                if let Some(deployment) = failure_target(label, signal_at, None) {
                    failed_spans.insert(deployment.id);
                }
            }
        }
    }

    // The restorations: per linked revert, the attributed item's next
    // deployment strictly after the revert (the release that put the
    // change back); the duration from the revert to it, else
    // incompleteness. The week is the revert's own.
    for revert in &reverts {
        if revert.link.is_none() {
            continue;
        }
        let Some(attributed) = revert.attributed_item.as_ref() else {
            continue;
        };
        let restored = deployments.get(&attributed.to_string()).and_then(|list| {
            list.iter()
                .find(|deployment| deployment.at > revert.at)
                .map(|deployment| deployment.at)
        });
        let repo = repo_of(&revert.span)
            .unwrap_or_else(|| format!("{}/{}", attributed.owner, attributed.repo));
        // The bucket is the revert's own week — the fold carries the
        // revert's epoch seconds, so the civil date falls out of the
        // day count; no re-parse, no panic path.
        let Some(bucket_key) = bucket_of_epoch(&repo, revert.at) else {
            continue;
        };
        let bucket = buckets.entry(bucket_key).or_default();
        match restored {
            Some(restored_at) => bucket.restore_times.push((restored_at - revert.at) as f64),
            None => bucket.time_to_restore_incomplete += 1,
        }
    }

    // Pass 2: lead time — one sample per deployment event of each item,
    // anchored at the item's first issue-ready span (when it precedes
    // the release; else the sample is incomplete, never zero).
    for (item, list) in &timelines {
        let ready: Vec<i64> = list
            .iter()
            .filter(|span| READY_KINDS.contains(&span.kind.as_str()))
            .filter_map(|span| span.ts_key().map(unix_seconds))
            .collect();
        for deployment in deployments.get(item).into_iter().flatten() {
            let Some(repo) = repo_of(&deployment.span) else {
                continue;
            };
            let Some(bucket_key) = bucket_of_epoch(&repo, deployment.at) else {
                continue;
            };
            let bucket = buckets.entry(bucket_key).or_default();
            match ready
                .iter()
                .filter(|ready_at| **ready_at <= deployment.at)
                .min()
            {
                Some(&ready_at) => bucket.lead_times.push((deployment.at - ready_at) as f64),
                None => bucket.lead_time_incomplete += 1,
            }
        }
    }

    // Pass 3: failed changes — every failed deployment span counts in
    // its own deployment week.
    for list in deployments.values() {
        for deployment in list {
            if !failed_spans.contains(&deployment.span.id) {
                continue;
            }
            let Some(repo) = repo_of(&deployment.span) else {
                continue;
            };
            let Some(bucket_key) = bucket_of_epoch(&repo, deployment.at) else {
                continue;
            };
            buckets
                .entry(bucket_key)
                .or_default()
                .failed_spans
                .insert(deployment.span.id.clone());
        }
    }

    // Pass 4: incomplete items — an item whose whole trace (including
    // spans without a usable timestamp) never reached a terminal event
    // counts once, in the week of its latest activity.
    for (item, list) in &timelines {
        let complete = spans.iter().any(|span| {
            span.item
                .as_ref()
                .is_some_and(|ref_item| ref_item.to_string() == *item)
                && TERMINAL_KINDS.contains(&span.kind.as_str())
        });
        if complete {
            continue;
        }
        let Some(latest) = list.last() else {
            continue;
        };
        let Some(repo) = repo_of(latest) else {
            continue;
        };
        let Some(ts_key) = latest.ts_key() else {
            continue;
        };
        let Some(bucket_key) = bucket_of(&repo, ts_key) else {
            continue;
        };
        buckets.entry(bucket_key).or_default().incomplete_items += 1;
    }

    // The rows, folded per bucket: the map's order already gives
    // repository, then ISO year, then week.
    let rows = buckets
        .into_iter()
        .map(|((repo, iso_year, week_number), bucket)| {
            let deployment_frequency = bucket.deployments;
            DoraRow {
                repo,
                week: IsoWeekKey {
                    iso_year,
                    week: week_number,
                }
                .to_string(),
                iso_year,
                iso_week: week_number,
                deployment_frequency,
                failed_changes: bucket.failed_spans.len(),
                change_failure_rate: rate(bucket.failed_spans.len(), deployment_frequency),
                lead_time_median_s: median(&bucket.lead_times),
                lead_time_incomplete: bucket.lead_time_incomplete,
                incomplete_items: bucket.incomplete_items,
                reverts: bucket.reverts,
                unlinked_reverts: bucket.unlinked_reverts,
                restorations: bucket.restore_times.len(),
                time_to_restore_median_s: median(&bucket.restore_times),
                time_to_restore_incomplete: bucket.time_to_restore_incomplete,
            }
        })
        .collect();
    DoraReport {
        rows,
        warnings: warnings.into_iter().collect(),
    }
}

fn rate(numerator: usize, denominator: usize) -> Option<f64> {
    if denominator == 0 {
        return None;
    }
    Some(numerator as f64 / denominator as f64)
}

/// The median of `values`: the middle value, or the mean of the two
/// middle ones on an even count; `None` on no values — an empty
/// population is never a silent zero.
fn median(values: &[f64]) -> Option<f64> {
    let mut values = values.to_vec();
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let mid = values.len() / 2;
    if values.is_empty() {
        None
    } else if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, Stage};

    /// A span with a unique-enough id for the fold's bookkeeping: the
    /// digest of the kind, timestamp and attrs keeps ids distinct within
    /// a test.
    fn s(ts: &str, item: Option<&str>, kind: &str) -> Span {
        s_attrs(ts, item, kind, Vec::new())
    }

    /// The same, with `attrs` — the `revert_of` and `repo` carriers.
    fn s_attrs(ts: &str, item: Option<&str>, kind: &str, attrs: Vec<(&str, &str)>) -> Span {
        let mut map = serde_json::Map::new();
        let mut raw = format!("{kind} {ts}");
        for (key, value) in &attrs {
            map.insert((*key).to_string(), serde_json::json!(value));
            raw.push_str(&format!(" {key}={value}"));
        }
        let item = item.map(|text| ItemRef::parse(text).expect("test item parses"));
        Span::new(
            span_id("test", &raw),
            ts.to_string(),
            item,
            None,
            Stage::Run,
            kind,
            "test",
            "test",
            map,
        )
    }

    fn row<'a>(report: &'a DoraReport, repo: &str, week: &str) -> &'a DoraRow {
        report
            .rows
            .iter()
            .find(|row| row.repo == repo && row.week == week)
            .unwrap_or_else(|| panic!("no row for {repo} {week}: {:?}", report.rows))
    }

    #[test]
    fn iso_week_edges_split_and_name_the_years() {
        // The midnight boundary the issue names: Sunday closes the old
        // year's last week, Monday opens the next ISO year's W01.
        assert_eq!(
            iso_week(2025, 12, 28).map(|w| w.to_string()),
            Some("2025-W52".into())
        );
        assert_eq!(
            iso_week(2025, 12, 29).map(|w| w.to_string()),
            Some("2026-W01".into())
        );
        assert_eq!(
            iso_week(2026, 1, 4).map(|w| w.to_string()),
            Some("2026-W01".into())
        );
        assert_eq!(
            iso_week(2026, 1, 5).map(|w| w.to_string()),
            Some("2026-W02".into())
        );
        // W01 always holds Jan 4, and long years carry a 53rd week.
        assert_eq!(
            iso_week(2026, 12, 28).map(|w| w.to_string()),
            Some("2026-W53".into())
        );
        assert_eq!(
            iso_week(2020, 12, 31).map(|w| w.to_string()),
            Some("2020-W53".into())
        );
        assert_eq!(
            iso_week(2016, 1, 1).map(|w| w.to_string()),
            Some("2015-W53".into())
        );
        // Impossible dates are nothing, not a panic.
        assert_eq!(iso_week(2026, 2, 30), None);
        assert_eq!(iso_week(2026, 13, 1), None);
    }

    #[test]
    fn parse_date_is_strict_and_real() {
        assert_eq!(parse_date("2026-12-15"), Some((2026, 12, 15)));
        assert_eq!(parse_date("2026-2-5"), None);
        assert_eq!(parse_date("2026-02-30"), None);
        assert_eq!(parse_date("2026/12/15"), None);
        assert_eq!(parse_date(""), None);
        assert_eq!(parse_date("2026-12-15 "), None);
    }

    #[test]
    fn incomplete_lead_time_is_bucketed_never_a_silent_zero() {
        // An item released with no issue-ready anchor before it: the
        // lead time is not a zero — the row reports the incompleteness.
        let spans = vec![
            s("2026-11-25T10:00:00Z", Some("octo/app#5"), "pr_merged"),
            s("2026-11-26T10:00:00Z", Some("octo/app#5"), DEPLOYMENT_KIND),
        ];
        let report = dora_report(&spans);
        let week = row(&report, "octo/app", "2026-W48");
        assert_eq!(week.deployment_frequency, 1);
        assert_eq!(week.lead_time_median_s, None);
        assert_eq!(week.lead_time_incomplete, 1);
        // The lifecycle reached a terminal event: not in the incomplete
        // items bucket.
        assert_eq!(week.incomplete_items, 0);
    }

    #[test]
    fn unlinked_revert_is_excluded_and_warned() {
        // An item-less rollback with no revert_of: excluded from the
        // rates, counted as an unlinked revert, one warning raised.
        let spans = vec![
            s("2026-11-24T10:00:00Z", Some("octo/app#7"), DEPLOYMENT_KIND),
            s_attrs(
                "2026-11-25T10:00:00Z",
                None,
                REVERT_KIND,
                vec![("repo", "octo/app")],
            ),
        ];
        let report = dora_report(&spans);
        let week = row(&report, "octo/app", "2026-W48");
        assert_eq!(week.unlinked_reverts, 1);
        assert_eq!(week.reverts, 0);
        // Nothing rate-visible folded: no failed deployments — a week
        // with a deployment and no failure rates a clean 0.0.
        assert_eq!(week.failed_changes, 0);
        assert_eq!(week.change_failure_rate, Some(0.0));
        assert_eq!(report.warnings.len(), 1);
        assert!(
            report.warnings[0].contains("unlinked revert"),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn zero_deployments_give_zero_frequency_not_an_error() {
        // A store with queue activity only: every metric folds to a
        // zero or a null — a zero never becomes a panic or an omission.
        let spans = vec![s("2026-11-24T10:00:00Z", Some("octo/app#9"), "queued")];
        let report = dora_report(&spans);
        let week = row(&report, "octo/app", "2026-W48");
        assert_eq!(week.deployment_frequency, 0);
        assert_eq!(week.change_failure_rate, None);
        assert_eq!(week.lead_time_median_s, None);
        // The item never reached a terminal event: counted once.
        assert_eq!(week.incomplete_items, 1);
        // The empty store: no rows, no warnings, no error.
        assert_eq!(
            dora_report(&[]),
            DoraReport {
                rows: Vec::new(),
                warnings: Vec::new(),
            }
        );
    }

    #[test]
    fn midnight_week_boundary_splits_sunday_and_monday() {
        // Same repository, one span either side of the ISO week
        // boundary at UTC midnight: two rows, two weeks, two years.
        let spans = vec![
            s("2025-12-28T23:59:59Z", Some("octo/app#1"), DEPLOYMENT_KIND),
            s("2025-12-29T00:00:00Z", Some("octo/app#2"), DEPLOYMENT_KIND),
        ];
        let report = dora_report(&spans);
        assert_eq!(row(&report, "octo/app", "2025-W52").deployment_frequency, 1);
        assert_eq!(row(&report, "octo/app", "2026-W01").deployment_frequency, 1);
        assert_eq!(report.rows.len(), 2);
    }

    #[test]
    fn cross_repo_item_attributes_per_repository_independently() {
        // One logical change touching two repositories: each span
        // attributes to the repository its own item names, so both
        // repos see exactly their own events and neither double-counts.
        let spans = vec![
            s("2026-11-24T10:00:00Z", Some("octo/app#1"), DEPLOYMENT_KIND),
            s("2026-11-24T12:00:00Z", Some("octo/lib#1"), DEPLOYMENT_KIND),
            s("2026-11-25T10:00:00Z", Some("octo/app#1"), REVERT_KIND),
            s("2026-11-27T10:00:00Z", Some("octo/app#1"), DEPLOYMENT_KIND),
        ];
        let report = dora_report(&spans);
        let app = row(&report, "octo/app", "2026-W48");
        assert_eq!(app.deployment_frequency, 2);
        assert_eq!(app.reverts, 1);
        // The linked revert failed the 24th's deployment; the 27th's
        // restored it.
        assert_eq!(app.failed_changes, 1);
        assert_eq!(app.change_failure_rate, Some(0.5));
        assert_eq!(app.restorations, 1);
        assert_eq!(app.time_to_restore_median_s, Some(86_400.0 * 2.0));
        // The second repository saw exactly its own one deployment.
        let lib = row(&report, "octo/lib", "2026-W48");
        assert_eq!(lib.deployment_frequency, 1);
        assert_eq!(lib.reverts, 0);
        assert_eq!(lib.failed_changes, 0);
    }

    #[test]
    fn linked_revert_via_revert_of_fails_the_named_deployment() {
        // The executor-shaped linkage: an item-less rollback whose
        // `attrs.revert_of` names the deployment span. The failure
        // folds onto the deployment's week, the revert counts as
        // linked in the revert's own week, and no warning is raised.
        let dep = s("2026-11-23T10:00:00Z", Some("octo/app#3"), DEPLOYMENT_KIND);
        let mut revert = s_attrs(
            "2026-12-01T10:00:00Z",
            None,
            REVERT_KIND,
            vec![("revert_of", dep.id.as_str()), ("repo", "octo/app")],
        );
        revert.id = span_id("test", "revert-1");
        let spans = vec![dep, revert];
        let report = dora_report(&spans);
        assert_eq!(row(&report, "octo/app", "2026-W48").failed_changes, 1);
        assert_eq!(
            row(&report, "octo/app", "2026-W48").change_failure_rate,
            Some(1.0)
        );
        assert_eq!(row(&report, "octo/app", "2026-W49").reverts, 1);
        // The revert was never restored: the incompleteness bucket.
        assert_eq!(
            row(&report, "octo/app", "2026-W49").time_to_restore_incomplete,
            1
        );
        assert_eq!(report.warnings, Vec::<String>::new());
    }

    #[test]
    fn failed_postmerge_check_fails_the_deployment_it_follows() {
        let spans = vec![
            s("2026-11-24T10:00:00Z", Some("octo/app#4"), DEPLOYMENT_KIND),
            s(
                "2026-11-25T09:00:00Z",
                Some("octo/app#4"),
                FAILED_POST_MERGE_KIND,
            ),
        ];
        let report = dora_report(&spans);
        let week = row(&report, "octo/app", "2026-W48");
        assert_eq!(week.failed_changes, 1);
        assert_eq!(week.change_failure_rate, Some(1.0));
    }

    #[test]
    fn lead_time_median_runs_over_the_issue_ready_anchor() {
        // Two deployments, anchors queued 1h and 3h before them: the
        // week's median is the mean of the two samples.
        let spans = vec![
            s("2026-11-24T09:00:00Z", Some("octo/app#1"), "queued"),
            s("2026-11-24T10:00:00Z", Some("octo/app#1"), DEPLOYMENT_KIND),
            s("2026-11-25T06:00:00Z", Some("octo/app#2"), "queued"),
            s("2026-11-25T09:00:00Z", Some("octo/app#2"), DEPLOYMENT_KIND),
        ];
        let report = dora_report(&spans);
        let week = row(&report, "octo/app", "2026-W48");
        assert_eq!(week.deployment_frequency, 2);
        assert_eq!(week.lead_time_median_s, Some(7_200.0));
        assert_eq!(week.lead_time_incomplete, 0);
    }

    #[test]
    fn filtering_narrows_rows_by_repo_and_week_range() {
        let spans = vec![
            s("2025-12-28T23:00:00Z", Some("octo/app#1"), DEPLOYMENT_KIND),
            s("2025-12-29T01:00:00Z", Some("octo/app#2"), DEPLOYMENT_KIND),
            s("2025-12-29T02:00:00Z", Some("octo/lib#2"), DEPLOYMENT_KIND),
        ];
        let report = dora_report(&spans);
        // The repo filter drops the other repository's rows.
        let app = report.filtered(Some("octo/app"), None, None);
        assert_eq!(app.rows.len(), 2);
        assert!(app.rows.iter().all(|row| row.repo == "octo/app"));
        // The date range is week-granular: both boundary weeks come
        // whole (2025-W52 and 2026-W01 straddle the range's edges).
        let both = report
            .filtered(None, Some((2025, 12, 28)), Some((2026, 1, 2)))
            .rows;
        assert_eq!(both.len(), 3);
        let one = report
            .filtered(None, Some((2026, 1, 1)), Some((2026, 1, 7)))
            .rows;
        assert_eq!(one.len(), 2);
        assert!(one.iter().all(|row| row.week == "2026-W01"));
        // A reversed range is empty, not an error.
        assert!(report
            .filtered(None, Some((2027, 1, 1)), Some((2026, 1, 1)))
            .rows
            .is_empty());
    }

    #[test]
    fn incomplete_items_bucket_lands_in_the_latest_week() {
        // An item still in flight across two weeks: counted once, in
        // the week of its latest span, and nowhere else.
        let spans = vec![
            s("2026-11-04T10:00:00Z", Some("octo/app#8"), "queued"),
            s("2026-11-27T10:00:00Z", Some("octo/app#8"), "pr_opened"),
        ];
        let report = dora_report(&spans);
        // One row only: rows materialise for weeks with deployment or
        // revert activity, while the incomplete item counts once — in
        // the week of its LATEST span, not per activity week.
        assert_eq!(report.rows.len(), 1);
        assert_eq!(row(&report, "octo/app", "2026-W48").incomplete_items, 1);
        // Merged-but-never-shipped or closed counts as complete; merged
        // alone does not.
        // Closed counts as terminal: the item never enters the
        // incomplete bucket — no row materialises at all (an
        // in-flight item would have created its latest week's row).
        let closed = vec![
            s("2026-11-24T10:00:00Z", Some("octo/app#10"), "queued"),
            s("2026-11-25T10:00:00Z", Some("octo/app#10"), "issue_closed"),
        ];
        assert!(
            dora_report(&closed)
                .rows
                .iter()
                .all(|row| row.incomplete_items == 0),
            "closed is a terminal deliver event"
        );
        assert_eq!(dora_report(&closed).rows.len(), 0);
    }
}
