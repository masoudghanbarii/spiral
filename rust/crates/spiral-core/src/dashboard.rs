//! The project Dashboard's numbers and filter state (issue #4959, matrix
//! W78 to W87). Every figure is folded from spans the trace store already
//! holds; a figure with no recorded source is `None` or empty, so the screen
//! can say why instead of drawing a number. Days are UTC days counted from
//! 1970-01-01.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::cost::run_cost;
use crate::experiment::{experiments_from_spans, ExperimentStatus, EXPERIMENT_KEPT};
use crate::metrics::{fleet_metrics, FleetMetrics};
use crate::scorecard::{rfc3339_utc_to_epoch, scorecards, Scorecard};
use crate::span::{ItemRef, Span};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The span `spiral analyze` records for a proposal that asked to change a
/// frozen path (matrix W84).
pub const PROPOSAL_BLOCKED: &str = "proposal_blocked";

/// The version the daemon stamps when it has no factory to hash.
pub const UNVERSIONED: &str = "unversioned";

/// How many days the merged-per-day chart can hold.
pub const DAY_BARS: usize = 14;

/// The span kinds a person causes, with the words the screen says for them.
const HUMAN_KINDS: [(&str, &str); 6] = [
    ("force_started", "force starts"),
    ("stop_requested", "stops"),
    ("checkpoint_resumed", "answered questions"),
    ("review_approved", "review approvals"),
    ("review_rejected", "review rejections"),
    ("review_dismissed", "review dismissals"),
];

/// What the store holds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    pub items: BTreeMap<ItemRef, Vec<Span>>,
    /// Spans that name no item.
    pub fleet: Vec<Span>,
    /// Lines of the store that did not read.
    pub unreadable: usize,
}

/// What narrows every panel. `None` is "all".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// `owner/repo`: a repository has one factory, its Spiral.
    pub repo: Option<String>,
    pub version: Option<String>,
    /// First and last day, both inside.
    pub range: Option<(i64, i64)>,
}

impl Filter {
    fn holds_day(&self, day: Option<i64>) -> bool {
        match self.range {
            None => true,
            Some((from, to)) => day.is_some_and(|day| day >= from && day <= to),
        }
    }

    fn holds_repo(&self, repo: &str) -> bool {
        self.repo.as_deref().is_none_or(|own| own == repo)
    }

    fn holds_version(&self, version: &str) -> bool {
        self.version.as_deref().is_none_or(|own| own == version)
    }
}

/// One factory version's runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VersionRow {
    pub version: String,
    /// The day of its first run in the store.
    pub first_day: Option<i64>,
    pub metrics: FleetMetrics,
    /// The recorded usage cost of its runs, `None` when none records one.
    pub cost: Option<f64>,
    pub costed_runs: usize,
}

/// One kind of waiting, over the runs that record both its ends.
#[derive(Debug, Clone, PartialEq)]
pub struct Wait {
    pub name: &'static str,
    pub median_s: f64,
    pub total_s: f64,
    pub count: usize,
}

/// Everything the screen shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// Every repository and version in the store, whatever the filter.
    pub repos: Vec<String>,
    pub versions: Vec<String>,
    /// Runs inside the filter.
    pub runs: usize,
    /// Merges inside the filter; `None` when the store records none at all.
    pub merged: Option<usize>,
    /// Merges by day, the last [`DAY_BARS`] days that have any.
    pub per_day: Vec<(i64, usize)>,
    /// The median seconds from queued to merged.
    pub time_per_pr_s: Option<f64>,
    /// The mean seconds between merges.
    pub merge_every_s: Option<f64>,
    /// Passed verdicts over all verdicts.
    pub done: Option<(usize, usize)>,
    pub rows: Vec<VersionRow>,
    /// Longest first, by the time they took in all.
    pub waits: Vec<Wait>,
    /// The people's actions by kind; `None` when the store records none.
    pub interventions: Option<Vec<(&'static str, usize)>>,
    /// Median seconds from an improvement's first span to its being kept,
    /// and how many were kept.
    pub learning: Option<(f64, usize)>,
    /// Blocked proposals: title and the frozen path, newest first.
    pub blocked: Vec<(String, String)>,
    /// Analysis passes inside the filter.
    pub analyses: usize,
    /// The days a version first ran, for the calendar.
    pub ship_days: BTreeMap<i64, Vec<String>>,
    /// The days a release was published.
    pub release_days: BTreeSet<i64>,
    pub unreadable: usize,
}

impl Report {
    pub fn interventions_total(&self) -> usize {
        let kinds = self.interventions.iter().flatten();
        kinds.map(|(_, count)| count).sum()
    }
}

/// The day a timestamp falls on.
pub fn day_of(ts: &str) -> Option<i64> {
    rfc3339_utc_to_epoch(ts).map(|secs| (secs / 86_400.0).floor() as i64)
}

/// `(year, month, day)` of a day number.
pub fn civil(day: i64) -> (i64, i64, i64) {
    crate::lifecycle::civil_from_days(day)
}

/// The day number of a date, for a month from 1 to 12.
pub fn day_at(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    let upper = *values.get(mid)?;
    if values.len() % 2 == 1 {
        return Some(upper);
    }
    let lower = *values.get(mid.checked_sub(1)?)?;
    Some((lower + upper) / 2.0)
}

fn slug(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

fn in_order(spans: &[Span]) -> Vec<&Span> {
    let mut ordered: Vec<&Span> = spans.iter().collect();
    ordered.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    ordered
}

/// The factory version a span of an item counts for: the one of the run
/// under way when it happened, since facts read from GitHub carry none.
fn version_at<'a>(ordered: &[&'a Span], at: &'a Span) -> &'a str {
    let run = ordered
        .iter()
        .take_while(|span| span.ts_key() <= at.ts_key())
        .filter(|span| span.kind == "run_started")
        .last();
    run.map_or(at.factory.as_str(), |run| run.factory.as_str())
}

fn card_day(card: &Scorecard, ordered: &[&Span]) -> Option<i64> {
    let finished = card.finished_ts.as_deref().and_then(day_of);
    finished.or_else(|| {
        let start = ordered
            .iter()
            .find(|span| span.run == Some(card.run) && span.kind == "run_started");
        start.and_then(|span| day_of(&span.ts))
    })
}

/// The wait under way of each kind, by the second it began.
#[derive(Default)]
struct Open {
    queue: Option<f64>,
    /// And the run it is of.
    agent: Option<(f64, Option<u64>)>,
    ci: Option<f64>,
    merge: Option<f64>,
}

/// The seconds each kind of waiting took, for the spans `held` lets through.
/// Work that goes round again ends the waits of the round before: a wait is
/// counted only when the round that began it also ended it.
fn waits_of(
    ordered: &[&Span],
    held: &dyn Fn(&Span) -> bool,
    into: &mut BTreeMap<&'static str, Vec<f64>>,
) {
    let mut open = Open::default();
    for span in ordered {
        let at = rfc3339_utc_to_epoch(&span.ts);
        let said = |key| span.attrs.get(key).and_then(Value::as_str);
        let mut ended = |name, from: Option<f64>| {
            if let (Some(from), Some(to), true) = (from, at, held(span)) {
                into.entry(name).or_default().push((to - from).max(0.0));
            }
        };
        match span.kind.as_str() {
            // Said again while a run is under way, it starts no wait.
            "queued" if open.agent.is_some() => {}
            "queued" | "force_started" | "run_requeued" => {
                // The first of a row of openings is when the wait began.
                open = Open {
                    queue: open.queue.or(at),
                    ..Open::default()
                };
            }
            "run_started" => {
                ended("Waiting in the queue", open.queue);
                open = Open {
                    agent: at.map(|at| (at, span.run)),
                    ..Open::default()
                };
            }
            "run_finished" => {
                let own = open.agent.take().filter(|(_, run)| *run == span.run);
                ended("Agent running", own.map(|(from, _)| from));
                open = Open::default();
                // Only a run that worked has something for CI to check.
                if said("status") == Some("success") {
                    open.ci = at;
                }
            }
            "ci_completed" => {
                ended("Waiting for CI", open.ci.take());
                open.merge = match said("conclusion") {
                    Some("success") => open.merge.or(at),
                    _ => None,
                };
            }
            "pr_merged" => ended("Waiting to merge", open.merge.take()),
            "parked" => open = Open::default(),
            _ => {}
        }
    }
}

/// Whether a span of no item is of the filter's repository: it names one, or
/// those it looked at. One that names none is of no single repository.
fn of_repo(span: &Span, filter: &Filter) -> bool {
    let one = span.attrs.get("repo").and_then(Value::as_str);
    let many = span.attrs.get("repos").and_then(Value::as_array);
    let many = many.into_iter().flatten().filter_map(Value::as_str);
    filter.repo.is_none()
        || one
            .into_iter()
            .chain(many)
            .any(|repo| filter.holds_repo(repo))
}

/// Fold what the store holds into what the screen shows.
pub fn report(history: &History, filter: &Filter) -> Report {
    let mut repos = BTreeSet::new();
    let mut versions: BTreeMap<String, Option<i64>> = BTreeMap::new();
    let mut ship_days: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    let mut release_days = BTreeSet::new();
    let mut cards = Vec::new();
    let mut costs: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    let mut waits = BTreeMap::new();
    let mut merges: Vec<(f64, i64)> = Vec::new();
    let mut merged_recorded = false;
    let mut lead = Vec::new();
    let mut done = (0, 0);
    let mut human: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut human_recorded = false;
    let mut learned = Vec::new();

    for (item, spans) in &history.items {
        let repo = slug(item);
        repos.insert(repo.clone());
        let ordered = in_order(spans);
        for span in &ordered {
            if span.kind == "run_started" {
                let first = versions.entry(span.factory.clone()).or_default();
                if let Some(day) = day_of(&span.ts) {
                    *first = Some(first.map_or(day, |seen| seen.min(day)));
                }
            }
            merged_recorded |= span.kind == "pr_merged";
            human_recorded |= HUMAN_KINDS.iter().any(|(kind, _)| span.kind == *kind);
        }
        if !filter.holds_repo(&repo) {
            continue;
        }
        let held = |span: &Span| {
            filter.holds_day(day_of(&span.ts)) && filter.holds_version(version_at(&ordered, span))
        };
        for span in &ordered {
            if span.kind == "release_published" {
                release_days.extend(day_of(&span.ts));
            }
            if !held(span) {
                continue;
            }
            if span.kind == "verdict" {
                done.1 += 1;
                let passed = span.attrs.get("overall").and_then(Value::as_str) == Some("pass");
                done.0 += usize::from(passed);
            }
            if let Some((_, words)) = HUMAN_KINDS.iter().find(|(kind, _)| span.kind == *kind) {
                *human.entry(words).or_default() += 1;
            }
            if span.kind == "pr_merged" {
                let (Some(at), Some(day)) = (rfc3339_utc_to_epoch(&span.ts), day_of(&span.ts))
                else {
                    continue;
                };
                merges.push((at, day));
                let queued = ordered.iter().find(|one| one.kind == "queued");
                if let Some(from) = queued.and_then(|one| rfc3339_utc_to_epoch(&one.ts)) {
                    lead.push((at - from).max(0.0));
                }
            }
        }
        waits_of(&ordered, &held, &mut waits);
        for mut card in scorecards(spans) {
            if !filter.holds_version(&card.factory) || !filter.holds_day(card_day(&card, &ordered))
            {
                continue;
            }
            card.item = card.item.or_else(|| Some(item.clone()));
            let records: Vec<Span> = ordered
                .iter()
                .filter(|span| span.run == Some(card.run))
                .map(|span| (*span).clone())
                .collect();
            if let Some(cost) = run_cost(&records) {
                let sum = costs.entry(card.factory.clone()).or_default();
                sum.0 += cost;
                sum.1 += 1;
            }
            cards.push(card);
        }
    }

    for experiment in experiments_from_spans(&history.items) {
        if experiment.status != ExperimentStatus::Kept || !filter.holds_repo(&slug(&experiment.id))
        {
            continue;
        }
        let Some(spans) = history.items.get(&experiment.id) else {
            continue;
        };
        let ordered = in_order(spans);
        let kept = ordered.iter().find(|span| span.kind == EXPERIMENT_KEPT);
        let (Some(first), Some(kept)) = (ordered.first(), kept) else {
            continue;
        };
        if !filter.holds_day(day_of(&kept.ts)) || !filter.holds_version(version_at(&ordered, kept))
        {
            continue;
        }
        if let (Some(from), Some(to)) = (
            rfc3339_utc_to_epoch(&first.ts),
            rfc3339_utc_to_epoch(&kept.ts),
        ) {
            learned.push((to - from).max(0.0));
        }
    }

    let mut blocked = Vec::new();
    let mut analyses = 0;
    for span in in_order(&history.fleet).into_iter().rev() {
        if !filter.holds_day(day_of(&span.ts))
            || !filter.holds_version(&span.factory)
            || !of_repo(span, filter)
        {
            continue;
        }
        analyses += usize::from(span.kind == crate::signatures::ANALYSIS_RUN);
        if span.kind == PROPOSAL_BLOCKED {
            let said = |key| span.attrs.get(key).and_then(Value::as_str);
            blocked.push((
                said("title").unwrap_or("A proposal").to_string(),
                said("path").unwrap_or("a frozen path").to_string(),
            ));
        }
    }

    for (version, first) in &versions {
        if let (Some(day), false) = (first, version == UNVERSIONED) {
            ship_days.entry(*day).or_default().push(version.clone());
        }
    }

    merges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let merge_every_s = match (merges.first(), merges.last()) {
        (Some(first), Some(last)) if merges.len() > 1 => {
            Some((last.0 - first.0) / (merges.len() - 1) as f64)
        }
        _ => None,
    };
    let mut by_day: BTreeMap<i64, usize> = BTreeMap::new();
    for (_, day) in &merges {
        *by_day.entry(*day).or_default() += 1;
    }
    let skip = by_day.len().saturating_sub(DAY_BARS);

    // Oldest first run first: the order the versions came in.
    let mut ordered: Vec<(&String, &Option<i64>)> = versions.iter().collect();
    ordered.sort_by_key(|(name, day)| (**day, (*name).clone()));
    let rows = ordered
        .iter()
        .filter_map(|(version, first_day)| {
            let own: Vec<Scorecard> = cards
                .iter()
                .filter(|card| card.factory == **version)
                .cloned()
                .collect();
            if own.is_empty() {
                return None;
            }
            let cost = costs.get(*version);
            Some(VersionRow {
                version: (*version).clone(),
                first_day: **first_day,
                metrics: fleet_metrics(&own),
                cost: cost.map(|sum| sum.0),
                costed_runs: cost.map_or(0, |sum| sum.1),
            })
        })
        .collect();

    let mut waits: Vec<Wait> = waits
        .into_iter()
        .filter_map(|(name, values): (&'static str, Vec<f64>)| {
            let (total_s, count) = (values.iter().sum(), values.len());
            median(values).map(|median_s| Wait {
                name,
                median_s,
                total_s,
                count,
            })
        })
        .collect();
    waits.sort_by(|a, b| b.total_s.total_cmp(&a.total_s));

    Report {
        repos: repos.into_iter().collect(),
        versions: ordered.iter().map(|(name, _)| (*name).clone()).collect(),
        runs: cards.len(),
        merged: merged_recorded.then_some(merges.len()),
        per_day: by_day.into_iter().skip(skip).collect(),
        time_per_pr_s: median(lead),
        merge_every_s,
        done: (done.1 > 0).then_some(done),
        rows,
        waits,
        interventions: human_recorded.then(|| human.into_iter().collect()),
        learning: {
            let count = learned.len();
            median(learned).map(|median| (median, count))
        },
        blocked,
        analyses,
        ship_days,
        release_days,
        unreadable: history.unreadable,
    }
}

/// The calendar as it stands open: what is picked is not the filter until
/// Apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar {
    /// The day the keys stand on; its month is the one drawn.
    pub cursor: i64,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// The person chose to pick the ends themselves.
    pub custom: bool,
}

/// What a control of the filter row or the calendar does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterAct {
    Repo(Option<String>),
    Version(Option<String>),
    NextRepo,
    NextVersion,
    ToggleCalendar,
    /// Move the calendar's cursor by days.
    Step(i64),
    /// Move the calendar by months.
    Month(i64),
    /// Start a range at a day, or end the one begun.
    Pick(i64),
    PickCursor,
    Apply,
    Cancel,
    /// The last so many days up to today; `None` is all time.
    Preset(Option<i64>),
    /// Forget the picked ends, so the next two picks make a range.
    Custom,
}

/// The filter and the open calendar. Kept in memory only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filtering {
    pub filter: Filter,
    pub calendar: Option<Calendar>,
}

fn next_of(all: &[String], now: Option<&String>) -> Option<String> {
    match now {
        None => all.first().cloned(),
        Some(now) => {
            let at = all.iter().position(|one| one == now)?;
            all.get(at + 1).cloned()
        }
    }
}

/// The same day of the month `by` months away, or that month's last.
fn month_away(day: i64, by: i64) -> i64 {
    let (year, month, date) = civil(day);
    let months = year * 12 + month - 1 + by;
    let (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
    day_at(year, month, date.min(month_days(year, month)))
}

/// How many days a month has.
pub fn month_days(year: i64, month: i64) -> i64 {
    let next = if month == 12 {
        day_at(year + 1, 1, 1)
    } else {
        day_at(year, month + 1, 1)
    };
    next - day_at(year, month, 1)
}

impl Filtering {
    /// Apply one control. `report` gives the chips, `today` the clock.
    pub fn act(&mut self, act: FilterAct, report: &Report, today: i64) {
        match act {
            FilterAct::Repo(repo) => self.filter.repo = repo,
            FilterAct::Version(version) => self.filter.version = version,
            FilterAct::NextRepo => {
                self.filter.repo = next_of(&report.repos, self.filter.repo.as_ref());
            }
            FilterAct::NextVersion => {
                self.filter.version = next_of(&report.versions, self.filter.version.as_ref());
            }
            FilterAct::ToggleCalendar => {
                self.calendar = match self.calendar {
                    Some(_) => None,
                    None => Some(Calendar {
                        cursor: self.filter.range.map_or(today, |range| range.1),
                        from: self.filter.range.map(|range| range.0),
                        to: self.filter.range.map(|range| range.1),
                        custom: false,
                    }),
                };
            }
            FilterAct::Preset(days) => {
                self.filter.range = days.map(|days| (today - days + 1, today));
                self.calendar = None;
            }
            FilterAct::Cancel => self.calendar = None,
            FilterAct::Custom => {
                if let Some(calendar) = &mut self.calendar {
                    (calendar.from, calendar.to) = (None, None);
                    calendar.custom = true;
                }
            }
            FilterAct::Apply => {
                let picked = self.calendar.take();
                // A custom range with no day picked leaves the filter alone.
                let picked = picked.filter(|open| !open.custom || open.from.is_some());
                if let Some(calendar) = picked {
                    self.filter.range = calendar
                        .from
                        .map(|from| (from, calendar.to.unwrap_or(from)));
                }
            }
            FilterAct::Step(by) => {
                if let Some(calendar) = &mut self.calendar {
                    calendar.cursor += by;
                }
            }
            FilterAct::Month(by) => {
                if let Some(calendar) = &mut self.calendar {
                    calendar.cursor = month_away(calendar.cursor, by);
                }
            }
            FilterAct::Pick(day) => self.pick(day),
            FilterAct::PickCursor => {
                if let Some(day) = self.calendar.as_ref().map(|calendar| calendar.cursor) {
                    self.pick(day);
                }
            }
        }
    }

    fn pick(&mut self, day: i64) {
        let Some(calendar) = &mut self.calendar else {
            return;
        };
        calendar.cursor = day;
        match (calendar.from, calendar.to) {
            (Some(from), None) => {
                calendar.from = Some(from.min(day));
                calendar.to = Some(from.max(day));
            }
            _ => {
                calendar.from = Some(day);
                calendar.to = None;
            }
        }
    }
}
