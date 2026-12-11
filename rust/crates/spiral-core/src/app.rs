//! spiral_core::app — the pure state of the Spiral desktop app (ADR-0001
//! A1 and A2, issues #24 and #27). The app window is only a view over
//! [`AppState`]: it paints what this module holds and forwards every
//! interaction as a [`Msg`], and [`update`] folds messages into state
//! and returns the [`Effect`]s the app should run on its background
//! thread — refreshing the work-item list, the reactor health and, with
//! [A3] (issue #28), the selected item's detail. Everything the windows
//! show is decided here: the fleet rows ([`fleet`]), the filtered and
//! sorted item list ([`visible`]), the relative ages ([`relative_time`])
//! and the inspector's content — the trace timeline ([`timeline`]), one
//! row's words ([`summary`], [`row_line`]) and the verdict and scorecard
//! lines ([`verdict_line`], [`criterion_line`], [`scorecard_line`],
//! [`group_header`]). The
//! `spiral-app` crate only paints and forwards input; it never decides.
//!
//! Pure: takes data and returns data — no I/O, no clock, no process
//! spawning (ADR-0001 D2). Time enters through `Msg::Tick` (unix
//! seconds), never from a clock read here.

use std::collections::HashSet;

use crate::scorecard::{attr_str, scorecards, Outcome, Scorecard};
use crate::span::{ts_key, ItemRef, Span, Stage};
use crate::state::{fold, ItemState, ItemView};
use crate::verify::CriterionResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The load gate (ADR-0001 A1): a `Msg::Tick` returns the load effects
/// only when at least this many seconds passed since the last one. The UI
/// ticks every frame; without the gate every frame would re-read the
/// whole trace store.
pub const LOAD_INTERVAL_SECONDS: u64 = 2;

/// The health of the machine as a work machine (ADR-0001 A1): the time of
/// the last ingest and the state of the smee stream, shown in the app's
/// top bar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReactorHealth {
    /// The `ts` of the newest span in the store; `None` when nothing has
    /// been ingested (or the store has no traces yet).
    pub last_ingest_ts: Option<String>,
    /// The smee stream health, shown as a word by
    /// [`StreamHealth::word`]. The trace store holds no stream spans yet —
    /// the daemon's stream kinds arrive with [F3] — so this stays
    /// [`StreamHealth::NoData`] until then.
    pub stream: StreamHealth,
}

/// The smee webhook stream's health, one word in the top bar: `up`,
/// `down` or `no-data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamHealth {
    /// Deliveries flow: the newest open outlived the newest error.
    Up,
    /// The newest error outlives the newest open.
    Down,
    /// No stream spans to judge by — the only value until [F3].
    #[default]
    NoData,
}

impl StreamHealth {
    /// The word the top bar shows.
    pub fn word(self) -> &'static str {
        match self {
            StreamHealth::Up => "up",
            StreamHealth::Down => "down",
            StreamHealth::NoData => "no-data",
        }
    }
}

/// The four glyph groups of [A1], collapsed one step (ADR-0001 A2): the
/// sidebar's per-repo counts and the central panel's toggles both speak
/// these, never the twelve raw [`ItemState`]s. The groups match the
/// glyphs [`glyph`] paints: `●` running, `○` waiting, `✓` done, `⚡`
/// needs attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateGroup {
    Running,
    Waiting,
    Done,
    Attention,
}

impl StateGroup {
    /// The house glyph of the group, the same one [`glyph`] paints for
    /// each member state.
    pub fn glyph(self) -> &'static str {
        match self {
            StateGroup::Running => "●",
            StateGroup::Waiting => "○",
            StateGroup::Done => "✓",
            StateGroup::Attention => "⚡",
        }
    }

    /// The word the group toggles show.
    pub fn word(self) -> &'static str {
        match self {
            StateGroup::Running => "running",
            StateGroup::Waiting => "waiting",
            StateGroup::Done => "done",
            StateGroup::Attention => "attention",
        }
    }
}

/// Which [`StateGroup`] an [`ItemState`] sits in — the exhaustive link
/// between the fold's states and ADR-0001 A2's four groups. A new
/// `ItemState` variant is a compile error here until it is placed.
pub fn group_of(state: ItemState) -> StateGroup {
    match state {
        ItemState::Building | ItemState::Verifying => StateGroup::Running,
        ItemState::Seen | ItemState::Queued => StateGroup::Waiting,
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered => StateGroup::Done,
        ItemState::Failed | ItemState::Parked | ItemState::RolledBack => StateGroup::Attention,
    }
}

/// The central panel's view of the fleet (ADR-0001 A2): which repo is
/// scoped, which state group is toggled on, and the search text the
/// operator typed. The window builds messages that fold into this; the
/// filtering itself happens in [`visible`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Filter {
    /// Only items of this repo; `None` shows every repo ("All repos").
    pub repo: Option<String>,
    /// Only items in this glyph group; `None` shows every group.
    pub group: Option<StateGroup>,
    /// Case-insensitive substring match against the item reference
    /// (`owner/repo#12`); the empty query (the default) matches all.
    pub query: String,
}

impl Filter {
    /// Does the view pass this filter? An item the fold lost the
    /// identity of answers every non-trivial filter with "no": it cannot
    /// be named, grouped or searched.
    fn matches(&self, view: &ItemView) -> bool {
        if let Some(repo) = &self.repo {
            let in_repo = view
                .item
                .as_ref()
                .is_some_and(|item| item.repo.as_str() == repo.as_str());
            if !in_repo {
                return false;
            }
        }
        if let Some(group) = self.group {
            match view.state {
                Some(state) if group_of(state) == group => {}
                _ => return false,
            }
        }
        if !self.query.is_empty() {
            let Some(item) = &view.item else {
                return false;
            };
            let haystack = item.to_string().to_lowercase();
            if !haystack.contains(&self.query.to_lowercase()) {
                return false;
            }
        }
        true
    }
}

/// One sidebar row (ADR-0001 A2): a repo and how many of its items sit
/// in each group. `total` is every item of the repo, done or stateless
/// ones included; the per-group counts only the states their group
/// covers. Sorted by repo in [`fleet`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FleetRow {
    /// The repo name (`spiral` in `owner/spiral#12`).
    pub repo: String,
    /// Items currently building or verifying (`●`).
    pub running: usize,
    /// Items seen or queued (`○`).
    pub waiting: usize,
    /// Items failed, parked or rolled back (`⚡`).
    pub attention: usize,
    /// Every item of the repo, all groups and stateless ones included.
    pub total: usize,
}

impl FleetRow {
    /// The glyph of the row's most urgent group (ADR-0001 A2):
    /// attention, then running, then waiting, then done.
    pub fn glyph(&self) -> &'static str {
        if self.attention > 0 {
            StateGroup::Attention.glyph()
        } else if self.running > 0 {
            StateGroup::Running.glyph()
        } else if self.waiting > 0 {
            StateGroup::Waiting.glyph()
        } else {
            StateGroup::Done.glyph()
        }
    }
}

/// The fleet, one [`FleetRow`] per repo (ADR-0001 A2), sorted by repo.
/// Items the fold lost the identity of have no repo to sit under and are
/// skipped. Pure: takes data and returns data.
pub fn fleet(items: &[ItemView]) -> Vec<FleetRow> {
    fn record(row: &mut FleetRow, view: &ItemView) {
        row.total += 1;
        if let Some(state) = view.state {
            match group_of(state) {
                StateGroup::Running => row.running += 1,
                StateGroup::Waiting => row.waiting += 1,
                StateGroup::Done => {}
                StateGroup::Attention => row.attention += 1,
            }
        }
    }

    let mut rows: Vec<FleetRow> = Vec::new();
    for view in items {
        let Some(item) = &view.item else { continue };
        match rows.iter().position(|row| row.repo == item.repo) {
            Some(index) => record(&mut rows[index], view),
            None => {
                let mut row = FleetRow {
                    repo: item.repo.clone(),
                    ..FleetRow::default()
                };
                record(&mut row, view);
                rows.push(row);
            }
        }
    }
    rows.sort_by(|a, b| a.repo.cmp(&b.repo));
    rows
}

/// The items of the current [`Filter`]'s scope (ADR-0001 A2): passed by
/// repo, by [`StateGroup`] and by a case-insensitive [`Filter::query`]
/// match against the item reference, sorted by `last_ts` newest first.
/// A timestamp with no usable sort key sorts last (it is the only
/// unknown); equal timestamps keep the store's order. Items the fold
/// lost the identity of are dropped: they can neither be named nor
/// searched. Pure: takes data and returns data.
pub fn visible<'a>(items: &'a [ItemView], filter: &Filter) -> Vec<&'a ItemView> {
    let mut rows: Vec<&'a ItemView> = items
        .iter()
        .filter(|view| view.item.is_some() && filter.matches(view))
        .collect();
    // `Reverse` makes `Some(key)` sort before `None`, which is "newest
    // first" with an unknown timestamp last; `sort_by_key` is stable.
    rows.sort_by_key(|view| std::cmp::Reverse(ts_key(view.last_ts.as_deref().unwrap_or(""))));
    rows
}

/// The last activity as a short relative age (ADR-0001 A2): how far
/// behind `now` (unix seconds, from `Msg::Tick`) the timestamp is,
/// bucketed into `s`, `m`, `h` and `d`. `None` reads as an em dash; a
/// timestamp that cannot be parsed (for instance a future-proofed new
/// format) is painted as-is rather than mislabelled. Pure: the clock
/// enters through `now`, never from here.
pub fn relative_time(ts: Option<&str>, now: u64) -> String {
    let Some(ts) = ts else {
        return "—".to_string();
    };
    let Some(key) = ts_key(ts) else {
        return ts.to_string();
    };
    let (year, month, day, hour, minute, second, _) = key;
    let epoch = epoch_seconds(year, month, day, hour, minute, second);
    let age = now.saturating_sub(epoch);
    if age < 8 {
        "now".to_string()
    } else if age < 60 {
        format!("{age}s")
    } else if age < 3600 {
        format!("{}m", age / 60)
    } else if age < 86_400 {
        format!("{}h", age / 3600)
    } else {
        format!("{}d", age / 86_400)
    }
}

/// Unix seconds of one UTC civil date plus the day's time (ADR-0001 A2's
/// `relative_time`). Days since the epoch come from Howard Hinnant's
/// `days_from_civil`; a date before 1970 clamps to the epoch.
fn epoch_seconds(year: u64, month: u64, day: u64, hour: u64, minute: u64, second: u64) -> u64 {
    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = (m + 9) % 12; // March is 0 … February is 11.
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    let days = days_from_civil(year as i64, month as i64, day as i64);
    let seconds = days * 86_400 + (hour * 3600 + minute * 60 + second) as i64;
    seconds.max(0) as u64
}

// ----------------------------------------------------------------------------
// The work-item detail (ADR-0001 A3, issue #28)

/// Chronological sort key of a span timestamp — the tuple [`ts_key`]
/// returns (an alias for the timeline's bookkeeping).
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// One row of the item's timeline (ADR-0001 A3): one span with the words
/// [`summary`] and [`failure`] already computed for it. The issue's row
/// shape (`ts`, `stage`, `kind`, `source`, `summary`, `failure`) plus the
/// two fields the inspector's paint needs and gets from here: the span
/// `id`, the stable identity the row's expansion state is kept by, and
/// the `attrs` already formatted as JSON — the expanded row's text, so
/// the app crate never touches JSON or looks things up.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineRow {
    /// The span's id — the identity `Msg::ToggleRowExpanded` names.
    pub id: String,
    /// The span's `ts`.
    pub ts: String,
    /// The span's stage.
    pub stage: Stage,
    /// The span's kind.
    pub kind: String,
    /// The span's source.
    pub source: String,
    /// [`summary`]'s words for the span.
    pub summary: String,
    /// [`failure`]'s verdict for the span — a red CI result, a failing
    /// verdict or a failed action.
    pub failure: bool,
    /// The span's `attrs`, pretty-printed: the row's expansion text.
    pub attrs_json: String,
}

/// One run of the item's timeline (ADR-0001 A3): its number and its
/// rows, oldest first. `run: None` is the activity that predates the
/// first `run_started` of the trace.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineGroup {
    /// The run number the group is named by; `None` for the group before
    /// the first run (and for a runless span no time window fits).
    pub run: Option<u64>,
    /// The group's rows, in `ts` order (ties by span `id`, the store's
    /// order).
    pub rows: Vec<TimelineRow>,
}

/// Everything the inspector shows about one work item (ADR-0001 A3): its
/// fold, its trace timeline, its run scorecards and its latest verdict's
/// per-criterion results. [`detail`] builds one from the store's spans.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemDetail {
    /// The item's fold ([`fold`]) — the header line's source.
    pub view: ItemView,
    /// The trace timeline ([`timeline`]) — the timeline section's
    /// source.
    pub groups: Vec<TimelineGroup>,
    /// The run scorecards ([`scorecards`], issue #17) — the scorecard
    /// rows' source.
    pub scorecards: Vec<Scorecard>,
    /// The latest `verdict` span's per-criterion results — the verdict
    /// section's source. Empty when the trace holds no verdict; the
    /// inspector paints "No verdict yet." for it.
    pub criteria_results: Vec<CriterionResult>,
}

/// The item's trace timeline (ADR-0001 A3): one [`TimelineGroup`] per
/// run, in first-timestamp order, each row one span, oldest first. The
/// attribution is the scorecard's (issue #17): a run's group holds the
/// spans carrying its run number plus the runless spans whose `ts` lies
/// in the run's `[start, next_start)` window; runless spans that predate
/// every `run_started` form the `run: None` group; a run number with
/// spans but no `run_started` span has no window and keeps a group of
/// its own; a runless span without a usable sort key cannot sit in a
/// window, so it shows in the `run: None` group too. Pure: takes data
/// and returns data.
pub fn timeline(spans: &[Span]) -> Vec<TimelineGroup> {
    // The run windows, drawn exactly as the scorecard draws them: one
    // per run number with a `run_started` span, each opening at its
    // earliest start, the next run's start closing it.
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
            Some((seen, _)) if *seen == run => {}
            _ => windows.push((run, key)),
        }
    }

    // One group per window, in window order; a window's rows are its
    // run's spans and its window's runless spans, chronological.
    let mut groups: Vec<(Option<TsKey>, TimelineGroup)> = windows
        .iter()
        .enumerate()
        .map(|(index, (run, start))| {
            let run = *run;
            let start = *start;
            let end = match windows.get(index + 1) {
                Some((_, next_start)) => *next_start,
                None => None, // the last window: the trace's end.
            };
            let mut rows: Vec<TimelineRow> = spans
                .iter()
                .filter(|span| match span.run {
                    Some(span_run) => span_run == run,
                    None => match (start, span.ts_key(), end) {
                        (Some(start), Some(key), Some(end)) => key >= start && key < end,
                        (Some(start), Some(key), None) => key >= start,
                        _ => false,
                    },
                })
                .map(row_of)
                .collect();
            rows.sort_by(|a, b| {
                ts_key(&a.ts)
                    .cmp(&ts_key(&b.ts))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let key = rows.first().and_then(|row| ts_key(&row.ts));
            (
                key,
                TimelineGroup {
                    run: Some(run),
                    rows,
                },
            )
        })
        .collect();

    // The spans no window claimed, chronologically: run numbers without
    // a `run_started` span (no window to join) keep their own groups;
    // the runless spans form the `run: None` group in front of them.
    let mut leftovers: Vec<&Span> = spans
        .iter()
        .filter(|span| !claimed(span, &windows))
        .collect();
    leftovers.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    let mut before: Vec<TimelineRow> = Vec::new();
    let mut orphans: Vec<(u64, Vec<TimelineRow>)> = Vec::new();
    for span in leftovers {
        match span.run {
            Some(run) => match orphans.iter_mut().find(|(seen, _)| *seen == run) {
                Some((_, rows)) => rows.push(row_of(span)),
                None => orphans.push((run, vec![row_of(span)])),
            },
            None => before.push(row_of(span)),
        }
    }
    if !before.is_empty() {
        let key = before.first().and_then(|row| ts_key(&row.ts));
        groups.push((
            key,
            TimelineGroup {
                run: None,
                rows: before,
            },
        ));
    }
    for (run, rows) in orphans {
        let key = rows.first().and_then(|row| ts_key(&row.ts));
        groups.push((
            key,
            TimelineGroup {
                run: Some(run),
                rows,
            },
        ));
    }
    // Every group at its first row's timestamp (a group of only
    // keyless rows sorts last); ties keep the order the groups were
    // built in.
    groups.sort_by_key(|(key, _)| *key);
    groups.into_iter().map(|(_, group)| group).collect()
}

/// Does the span belong to one of the run windows — by its run number,
/// or, when it has none, by its `ts` inside `[start, next_start)` (see
/// [`timeline`])? The window half of the scorecard's attribution.
fn claimed(span: &Span, windows: &[(u64, Option<TsKey>)]) -> bool {
    windows.iter().enumerate().any(|(index, (run, start))| {
        let end = match windows.get(index + 1) {
            Some((_, next_start)) => *next_start,
            None => None, // the last window: the trace's end.
        };
        match span.run {
            Some(span_run) => *run == span_run,
            None => match (*start, span.ts_key(), end) {
                (Some(start), Some(key), Some(end)) => key >= start && key < end,
                (Some(start), Some(key), None) => key >= start,
                _ => false,
            },
        }
    })
}

/// One [`TimelineRow`] from one span: [`summary`] and [`failure`] say
/// what happened, and the `attrs` are already laid out as the JSON the
/// expanded row shows. Pure.
fn row_of(span: &Span) -> TimelineRow {
    TimelineRow {
        id: span.id.clone(),
        ts: span.ts.clone(),
        stage: span.stage,
        kind: span.kind.clone(),
        source: span.source.clone(),
        summary: summary(span),
        failure: failure(span),
        attrs_json: serde_json::to_string_pretty(&span.attrs).unwrap_or_else(|_| "{}".into()),
    }
}

/// One timeline row's human words (ADR-0001 A3): exactly one string per
/// span, no matter the kind. The four kinds this issue names get their
/// words —
///
///   - `run_started` → `run 11 started with <model>` (the short start of
///     a run),
///   - `ci_completed` → `CI <conclusion> on <sha-7>` (the CI result),
///   - `verdict` → `verdict <overall>: <passed>/<total> criteria` (the
///     verifier's judgement),
///   - `action_done` → `<capability> done` (the executor's action),
///
/// — and every other kind (the open future dialects, ADR-0001 D4) the
/// kind itself followed by its `attrs` as compact JSON, cut at 80
/// characters (an ellipsis marks the cut); empty attrs are just the
/// kind. Missing attrs read as nothing, never as an error. Pure.
pub fn summary(span: &Span) -> String {
    match span.kind.as_str() {
        "run_started" => match (span.run, attr_str(&span.attrs, "model")) {
            (Some(run), Some(model)) => format!("run {run} started with {model}"),
            (Some(run), None) => format!("run {run} started"),
            (None, Some(model)) => format!("run started with {model}"),
            (None, None) => "run started".to_string(),
        },
        "ci_completed" => {
            let conclusion = attr_str(&span.attrs, "conclusion");
            let sha = attr_str(&span.attrs, "sha").map(|mut sha| {
                sha.truncate(7);
                sha
            });
            match (conclusion, sha) {
                (Some(conclusion), Some(sha)) => format!("CI {conclusion} on {sha}"),
                (Some(conclusion), None) => format!("CI {conclusion}"),
                (None, Some(sha)) => format!("CI completed on {sha}"),
                (None, None) => "CI completed".to_string(),
            }
        }
        "verdict" => match (attr_str(&span.attrs, "overall"), verdict_marks(&span.attrs)) {
            (Some(overall), Some((passed, total))) => {
                format!("verdict {overall}: {passed}/{total} criteria")
            }
            (Some(overall), None) => format!("verdict {overall}"),
            (None, Some((passed, total))) => format!("verdict: {passed}/{total} criteria"),
            (None, None) => "verdict".to_string(),
        },
        "action_done" => attr_str(&span.attrs, "capability")
            .map(|capability| format!("{capability} done"))
            .unwrap_or_else(|| "action done".to_string()),
        other => {
            let attrs = serde_json::to_string(&span.attrs).unwrap_or_default();
            if attrs == "{}" {
                other.to_string()
            } else {
                let full: Vec<char> = attrs.chars().collect();
                if full.len() <= 80 {
                    format!("{other} {attrs}")
                } else {
                    let digest: String = full[..80].iter().collect();
                    format!("{other} {digest}…")
                }
            }
        }
    }
}

/// The passed and total the verdict span's `attrs.results` carries:
/// `Some((passed, total))`; `None` when the verdict names no results.
fn verdict_marks(attrs: &serde_json::Map<String, Value>) -> Option<(usize, usize)> {
    let results = attrs.get("results")?.as_array()?;
    let passed = results
        .iter()
        .filter(|result| result.get("pass").and_then(Value::as_bool) == Some(true))
        .count();
    Some((passed, results.len()))
}

/// Is the span one of the failure signatures worth shouting about
/// (ADR-0001 D8, A3's `failure` flag): a red CI result, a failing
/// verdict, or an executor action that failed. Everything else is not.
/// Pure.
pub fn failure(span: &Span) -> bool {
    match span.kind.as_str() {
        "ci_completed" => attr_str(&span.attrs, "conclusion").as_deref() == Some("failure"),
        "verdict" => attr_str(&span.attrs, "overall").as_deref() == Some("fail"),
        "action_failed" => true,
        _ => false,
    }
}

/// One item's [`ItemDetail`] (ADR-0001 A3), from the item's spans as the
/// store holds them (any order): the fold, the timeline, the scorecards
/// and the latest verdict's criteria. Pure; the reader thread calls this
/// with the spans it read.
pub fn detail(item: &ItemRef, spans: &[Span]) -> ItemDetail {
    let mut view = fold(spans);
    if view.item.is_none() {
        view.item = Some(item.clone());
    }
    ItemDetail {
        view,
        groups: timeline(spans),
        scorecards: scorecards(spans),
        criteria_results: latest_criteria(spans),
    }
}

/// The per-criterion results of the trace's latest `verdict` span (the
/// newest by `ts`, ties by span `id`), read back from the span's
/// `attrs.results`. A trace without a verdict, or with one whose results
/// do not read back, has none. Pure.
fn latest_criteria(spans: &[Span]) -> Vec<CriterionResult> {
    let latest = spans
        .iter()
        .filter(|span| span.kind == "verdict")
        .max_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    match latest {
        Some(span) => {
            serde_json::from_value(span.attrs.get("results").cloned().unwrap_or(Value::Null))
                .unwrap_or_default()
        }
        None => Vec::new(),
    }
}

/// A timeline group's header words (ADR-0001 A3): the run number and the
/// outcome [`scorecards`] computed for it. An unstarted run (no
/// scorecard) shows its number alone; the group before the first run
/// says so.
pub fn group_header(group: &TimelineGroup, scorecards: &[Scorecard]) -> String {
    let Some(run) = group.run else {
        return "Before first run".to_string();
    };
    match scorecards.iter().find(|card| card.run == run) {
        Some(card) => format!("Run {run} · {}", outcome_word(card.outcome)),
        None => format!("Run {run}"),
    }
}

/// One [`Outcome`]'s one word (issue #17's outcome vocabulary).
fn outcome_word(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::InFlight => "in flight",
        Outcome::Shipped => "shipped",
        Outcome::Parked => "parked",
        Outcome::Answered => "answered",
        Outcome::Failed => "failed",
    }
}

/// One timeline row's whole line (ADR-0001 A3): the failure mark (✗
/// only for [`failure`] spans), the day's time, the stage, the source
/// and the [`summary`]. The `ts` shows as `hh:mm:ss` — the timeline of
/// one work item's recent hours — falling back to the whole timestamp
/// when it cannot be shorn.
pub fn row_line(row: &TimelineRow) -> String {
    let stage = format!("{:?}", row.stage).to_lowercase();
    format!(
        "{}{} · {} · {} · {}",
        if row.failure { "✗ " } else { "" },
        row.ts.get(11..19).unwrap_or(&row.ts),
        stage,
        row.source,
        row.summary,
    )
}

/// One scorecard's line in the inspector's small table (ADR-0001 A3):
/// the outcome, the model the run ended up on, its CI turns (the red
/// ones counted), its failed verdicts and its duration. The run number
/// is the table's other column.
pub fn scorecard_line(card: &Scorecard) -> String {
    let verdicts = match card.verdicts_failed {
        0 => String::new(),
        1 => " · 1 failed verdict".to_string(),
        verdicts => format!(" · {verdicts} failed verdicts"),
    };
    let duration = card
        .duration_s
        .map(|seconds| format!(" · {seconds:.0}s"))
        .unwrap_or_default();
    format!(
        "{} · {} · {} CI run{} · {} red{verdicts}{duration}",
        outcome_word(card.outcome),
        card.model.as_deref().unwrap_or("model unknown"),
        card.ci_runs,
        if card.ci_runs == 1 { "" } else { "s" },
        card.ci_red,
    )
}

/// The verdict section's header words (ADR-0001 A3): the passed and
/// total of the latest verdict's criteria.
pub fn verdict_line(results: &[CriterionResult]) -> String {
    let passed = results.iter().filter(|result| result.pass).count();
    format!("{passed}/{} criteria passed", results.len())
}

/// One criterion's line (ADR-0001 A3): its pass/fail mark (✓ or ✗), its
/// index in the issue's acceptance-criteria list and the verifier's
/// evidence.
pub fn criterion_line(result: &CriterionResult) -> String {
    let mark = if result.pass { "✓" } else { "✗" };
    format!("{mark} criterion {} · {}", result.index, result.evidence)
}

/// A work item's GitHub URL (ADR-0001 A3): what the inspector's "Open on
/// GitHub" opens. (GitHub redirects a pull request's number here to the
/// pull request itself.)
pub fn github_url(item: &ItemRef) -> String {
    format!(
        "https://github.com/{}/{}/issues/{}",
        item.owner, item.repo, item.issue
    )
}

/// Everything the app window shows (ADR-0001 A1 → A2). The pure fold of
/// all messages this session received; the fold [`update`] owns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppState {
    /// The work items of the fleet, as the store folds them, in store
    /// order (owner, repo, issue). The central panel shows the
    /// [`visible`] slice of this, sorted by `last_ts`.
    pub items: Vec<ItemView>,
    /// The live filters and search text ([A2]): [`Filter::repo`] from the
    /// sidebar, [`Filter::group`] from the toggles, [`Filter::query`]
    /// from the search field.
    pub filter: Filter,
    /// The selected work item, if any — the inspector's subject.
    pub selected: Option<ItemRef>,
    /// The reactor health shown in the top bar.
    pub health: ReactorHealth,
    /// The newest `now` this session saw (unix seconds, from `Msg::Tick`).
    pub now: u64,
    /// The `now` of the last load-triggering tick; starts at `0`, so the
    /// first tick of a session (at 2 real seconds or later) loads.
    pub last_load: u64,
    /// The selected item's detail ([A3], issue #28), once
    /// `Msg::DetailLoaded` delivered it; `None` until then — the
    /// inspector says so — and again after `Msg::ClearSelection`.
    pub detail: Option<ItemDetail>,
    /// The timeline rows currently unfolded to their `attrs` JSON, by
    /// span id (ADR-0001 A3's row click). A new detail or a cleared
    /// selection collapses them all again.
    pub expanded: HashSet<String>,
}

/// One message from the world to the app (ADR-0001 A1, A2). The window
/// sends the selection and filter messages; its reader thread answers
/// the load effects with the loaded messages.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// `Effect::LoadItems` finished: the folded work items, in store order.
    ItemsLoaded(Vec<ItemView>),
    /// `Effect::LoadHealth` finished: the reactor health.
    HealthLoaded(ReactorHealth),
    /// The operator selected (clicked) a work item.
    Select(ItemRef),
    /// The operator closed the inspector.
    ClearSelection,
    /// The operator clicked a sidebar row (ADR-0001 A2): `None` is the
    /// "All repos" row, `Some(repo)` one repo's row.
    SetRepo(Option<String>),
    /// The operator toggled a group on (or off with `None`).
    SetGroup(Option<StateGroup>),
    /// The operator typed in the search field.
    SetQuery(String),
    /// The operator pressed the down arrow (ADR-0001 A2): move the
    /// selection to the next visible item, stopping at the list's last.
    SelectNext,
    /// The operator pressed the up arrow (ADR-0001 A2): move the
    /// selection to the previous visible item, stopping at the list's
    /// first.
    SelectPrevious,
    /// `Effect::LoadDetail` finished ([A3], issue #28): the selected
    /// item's `ItemDetail` — its fold, timeline, scorecards and latest
    /// verdict's criteria.
    DetailLoaded(ItemDetail),
    /// The operator clicked a timeline row ([A3], issue #28): fold or
    /// unfold the row's `attrs` JSON. `String` is the row's span id.
    ToggleRowExpanded(String),
    /// Time passed: `now` is unix seconds. Tick carries the only time the
    /// app ever sees (ADR-0001 D2).
    Tick(u64),
}

/// One request from the core to the app's background reader thread
/// (ADR-0001 A1). Effects are requests to re-read the trace store; their
/// answers come back as messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Re-read the store: every item, folded.
    LoadItems,
    /// Re-read the store: the reactor health.
    LoadHealth,
    /// Read the store: one work item's spans, folded into its
    /// [`ItemDetail`], answered with `Msg::DetailLoaded` ([A3], issue
    /// #28). Carrying the item is why an effect stopped being `Copy`.
    LoadDetail(ItemRef),
}

/// Fold one message into the app state (ADR-0001 A1, A2, A3) and return
/// the effects to run. Load messages replace their slice of state and ask
/// for no effect; the filter messages set what [`visible`] will show; the
/// selection messages move the inspector's subject and ask for the
/// subject's detail (`Effect::LoadDetail`) whenever — and only whenever —
/// the selection moved; `Msg::DetailLoaded` installs the detail and
/// collapses the expanded rows; `Tick` records `now` and returns
/// `LoadItems` then `LoadHealth` when at least [`LOAD_INTERVAL_SECONDS`]
/// passed since the last load.
pub fn update(state: &mut AppState, msg: Msg) -> Vec<Effect> {
    match msg {
        Msg::ItemsLoaded(items) => {
            state.items = items;
            Vec::new()
        }
        Msg::HealthLoaded(health) => {
            state.health = health;
            Vec::new()
        }
        Msg::Select(item) => {
            // The selection changed: the inspector's subject moves and its
            // detail is asked for. Re-selecting the shown item — a click
            // on the already-selected row — asks for nothing.
            if state.selected.as_ref() != Some(&item) {
                state.selected = Some(item.clone());
                vec![Effect::LoadDetail(item)]
            } else {
                Vec::new()
            }
        }
        Msg::ClearSelection => {
            state.selected = None;
            state.detail = None;
            state.expanded.clear();
            Vec::new()
        }
        Msg::SetRepo(repo) => {
            state.filter.repo = repo;
            // The visible list loses nothing the fold can recompute; no
            // effect (a reload) is needed for a pure re-filter.
            Vec::new()
        }
        Msg::SetGroup(group) => {
            state.filter.group = group;
            Vec::new()
        }
        Msg::SetQuery(query) => {
            state.filter.query = query;
            Vec::new()
        }
        Msg::SelectNext => {
            let before = state.selected.clone();
            step_selection(state, 1);
            selection_effect(state, &before)
        }
        Msg::SelectPrevious => {
            let before = state.selected.clone();
            step_selection(state, -1);
            selection_effect(state, &before)
        }
        Msg::DetailLoaded(detail) => {
            state.detail = Some(detail);
            // A different item's rows must not surface another item's
            // unfolded `attrs`; the new detail starts collapsed.
            state.expanded.clear();
            Vec::new()
        }
        Msg::ToggleRowExpanded(id) => {
            if !state.expanded.remove(&id) {
                state.expanded.insert(id);
            }
            Vec::new()
        }
        Msg::Tick(now) => {
            state.now = now;
            if now >= state.last_load + LOAD_INTERVAL_SECONDS {
                state.last_load = now;
                vec![Effect::LoadItems, Effect::LoadHealth]
            } else {
                Vec::new()
            }
        }
    }
}

/// The effect a selection step owes ([A3]): when the step moved the
/// selection, the new subject's detail; when it stopped at an end (or the
/// step could not move at all), nothing.
fn selection_effect(state: &AppState, before: &Option<ItemRef>) -> Vec<Effect> {
    if &state.selected == before {
        Vec::new()
    } else {
        match &state.selected {
            Some(selected) => vec![Effect::LoadDetail(selected.clone())],
            None => Vec::new(),
        }
    }
}

/// Move the selection one step through the visible list (ADR-0001 A2):
/// `direction` is `1` for [`Msg::SelectNext`] and `-1` for
/// [`Msg::SelectPrevious`]. Nothing selected (or a selection that fell
/// out of the visible list) enters the list at its near end — first for
/// next, last for previous; the far end stops the step. An empty visible
/// list changes nothing.
fn step_selection(state: &mut AppState, direction: isize) {
    let refs: Vec<ItemRef> = visible(&state.items, &state.filter)
        .iter()
        .filter_map(|view| view.item.clone())
        .collect();
    if refs.is_empty() {
        return;
    }
    let position = state
        .selected
        .as_ref()
        .and_then(|selected| refs.iter().position(|item| item == selected));
    let next = match (position, direction > 0) {
        (Some(current), true) => current.saturating_add(1).min(refs.len() - 1),
        (Some(current), false) => current.saturating_sub(1),
        (None, true) => 0,
        (None, false) => refs.len() - 1,
    };
    state.selected = Some(refs[next].clone());
}

/// The house glyph for a work-item state (ADR-0001 A1): `●` running,
/// `○` waiting, `✓` done, `⚡` needs attention. The match is exhaustive and
/// deliberately has no wildcard — a new `ItemState` variant is a compile
/// error here, and `tests`' `ALL_STATES` array forces the test list to
/// grow in the same commit.
pub fn glyph(state: ItemState) -> &'static str {
    match state {
        ItemState::Building | ItemState::Verifying => "●",
        ItemState::Seen | ItemState::Queued => "○",
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered => "✓",
        ItemState::Failed | ItemState::Parked | ItemState::RolledBack => "⚡",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::span_id;
    use serde_json::json;

    /// Every `ItemState` variant, exactly once. Adding a variant without
    /// growing this array breaks the compile; the array then drives the
    /// glyph tests below, so the new variant cannot skip its glyph.
    const ALL_STATES: [ItemState; 12] = [
        ItemState::Seen,
        ItemState::Queued,
        ItemState::Building,
        ItemState::Verifying,
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
    ];

    /// The timestamp the tests that do not care about order carry.
    const TS: &str = "2026-12-01T10:00:00Z";

    /// A convenient `owner/repo#issue`, parsed rather than constructed, so
    /// a `ItemRef` change surfaces here first.
    fn item(text: &str) -> ItemRef {
        ItemRef::parse(text).unwrap_or_else(|e| panic!("test item {text:?} does not parse: {e}"))
    }

    /// One folded view for a test row: identity, `state` and the given
    /// `last_ts` so the sort order has something to bite on.
    fn view(ref_: &str, state: Option<ItemState>, last_ts: &str) -> ItemView {
        ItemView {
            item: Some(item(ref_)),
            state,
            last_ts: Some(last_ts.into()),
            ..Default::default()
        }
    }

    #[test]
    fn load_messages_replace_their_slice_of_state() {
        let mut state = AppState::default();

        // `ItemsLoaded` replaces the whole list.
        let effects = update(
            &mut state,
            Msg::ItemsLoaded(vec![ItemView {
                item: Some(item("masoudghanbarii/spiral#24")),
                ..Default::default()
            }]),
        );
        assert!(effects.is_empty());
        assert_eq!(state.items.len(), 1);

        // `HealthLoaded` replaces the health.
        let effects = update(
            &mut state,
            Msg::HealthLoaded(ReactorHealth {
                last_ingest_ts: Some("2026-12-01T10:00:00Z".into()),
                stream: StreamHealth::Up,
            }),
        );
        assert!(effects.is_empty());
        assert_eq!(state.health.stream.word(), "up");
        assert_eq!(
            state.health.last_ingest_ts.as_deref(),
            Some("2026-12-01T10:00:00Z")
        );
    }

    #[test]
    fn selection_messages_move_and_clear_the_inspector() {
        let mut state = AppState::default();
        let item = item("masoudghanbarii/spiral#11");

        // Selecting an item asks for its detail …
        assert_eq!(
            update(&mut state, Msg::Select(item.clone())),
            vec![Effect::LoadDetail(item.clone())]
        );
        assert_eq!(state.selected, Some(item.clone()));

        // … but re-selecting the shown item asks for nothing.
        assert!(update(&mut state, Msg::Select(item.clone())).is_empty());

        // Clearing lets go of the subject and its detail.
        assert!(update(&mut state, Msg::ClearSelection).is_empty());
        assert_eq!(state.selected, None);
        assert_eq!(state.detail, None);
    }

    #[test]
    fn tick_records_now() {
        let mut state = AppState::default();
        assert_eq!(state.now, 0);
        // A fresh state has `last_load = 0`, so any real-world tick (years
        // after the epoch, at least 2 seconds in) loads on first contact —
        // and records `now`.
        assert_eq!(
            update(&mut state, Msg::Tick(1_800_000_000)),
            vec![Effect::LoadItems, Effect::LoadHealth]
        );
        assert_eq!(state.now, 1_800_000_000);
    }

    #[test]
    fn tick_loads_only_after_two_seconds() {
        let mut state = AppState::default();
        // The load gate: no effects before 2s since the last load. A fresh
        // state has `last_load = 0`, so the first Tick under `2s` is quiet.
        assert_eq!(update(&mut state, Msg::Tick(0)), Vec::<Effect>::new());
        assert_eq!(update(&mut state, Msg::Tick(1)), Vec::<Effect>::new());

        // Two whole seconds: both load effects, in this order.
        assert_eq!(
            update(&mut state, Msg::Tick(2)),
            vec![Effect::LoadItems, Effect::LoadHealth]
        );
        // …and the next tick inside the window is quiet again.
        assert_eq!(update(&mut state, Msg::Tick(3)), Vec::<Effect>::new());

        // Two more seconds: loads again, then quiet.
        assert_eq!(
            update(&mut state, Msg::Tick(4)),
            vec![Effect::LoadItems, Effect::LoadHealth]
        );
        assert_eq!(update(&mut state, Msg::Tick(5)), Vec::<Effect>::new());
    }

    #[test]
    fn glyph_maps_every_state_to_a_house_glyph() {
        // The exhaustive `match` in `glyph` keeps a new variant from
        // compiling unmapped; this loop keeps every state covered in
        // tests. No state may map to an empty string.
        for state in ALL_STATES {
            assert!(!glyph(state).is_empty());
        }
    }

    #[test]
    fn glyph_groups_follow_the_house_rules() {
        for state in ALL_STATES {
            match glyph(state) {
                "●" => assert!(
                    matches!(state, ItemState::Building | ItemState::Verifying),
                    "● is only for running states, saw {state:?}"
                ),
                "○" => assert!(
                    matches!(state, ItemState::Seen | ItemState::Queued),
                    "○ is only for waiting states, saw {state:?}"
                ),
                "✓" => assert!(
                    matches!(
                        state,
                        ItemState::Merged
                            | ItemState::Released
                            | ItemState::Live
                            | ItemState::Closed
                            | ItemState::Answered
                    ),
                    "✓ is only for done states, saw {state:?}"
                ),
                "⚡" => assert!(
                    matches!(
                        state,
                        ItemState::Failed | ItemState::Parked | ItemState::RolledBack
                    ),
                    "⚡ is only for attention states, saw {state:?}"
                ),
                other => panic!("unmapped glyph {other:?} for {state:?}"),
            }
        }
    }

    #[test]
    fn glyph_samples() {
        assert_eq!(glyph(ItemState::Building), "●");
        assert_eq!(glyph(ItemState::Queued), "○");
        assert_eq!(glyph(ItemState::Merged), "✓");
        assert_eq!(glyph(ItemState::Failed), "⚡");
    }

    #[test]
    fn stream_health_spells_itself_out() {
        assert_eq!(StreamHealth::Up.word(), "up");
        assert_eq!(StreamHealth::Down.word(), "down");
        // The default is no-data: the store holds no stream spans yet.
        assert_eq!(StreamHealth::default().word(), "no-data");
        assert_eq!(StreamHealth::default(), StreamHealth::NoData);
    }

    #[test]
    fn group_of_places_every_state_in_a_glyph_group() {
        for state in ALL_STATES {
            // Every group_of answer must be one of the four groups; the
            // exhaustive match in `group_of` proves coverage, this proves
            // the four group glyphs agree with the state glyphs.
            assert_eq!(group_of(state).glyph(), glyph(state));
        }
    }

    #[test]
    fn group_of_samples() {
        assert_eq!(group_of(ItemState::Verifying), StateGroup::Running);
        assert_eq!(group_of(ItemState::Queued), StateGroup::Waiting);
        assert_eq!(group_of(ItemState::Live), StateGroup::Done);
        assert_eq!(group_of(ItemState::Parked), StateGroup::Attention);
    }

    #[test]
    fn fleet_counts_and_sorts_the_repos() {
        let items = vec![
            view("b/acme#1", Some(ItemState::Failed), "2026-12-01T10:00:00Z"),
            view(
                "b/acme#2",
                Some(ItemState::Building),
                "2026-12-01T09:00:00Z",
            ),
            view(
                "a/spiral#11",
                Some(ItemState::Queued),
                "2026-12-01T08:00:00Z",
            ),
            view(
                "a/spiral#12",
                Some(ItemState::Merged),
                "2026-12-01T07:00:00Z",
            ),
            view(
                "a/spiral#13",
                Some(ItemState::Parked),
                "2026-12-01T06:00:00Z",
            ),
            // A stateless item still counts in the repo's total.
            view("a/spiral#14", None, "2026-12-01T05:00:00Z"),
        ];

        let rows = fleet(&items);
        assert_eq!(rows.len(), 2, "one row per repo");

        // Sorted by repo: acme before spiral.
        assert_eq!(rows[0].repo, "acme");
        assert_eq!(
            (
                rows[0].running,
                rows[0].waiting,
                rows[0].attention,
                rows[0].total
            ),
            (1, 0, 1, 2)
        );
        // Attention is the most urgent group present, so its glyph wins.
        assert_eq!(rows[0].glyph(), "⚡");

        assert_eq!(rows[1].repo, "spiral");
        assert_eq!(
            (
                rows[1].running,
                rows[1].waiting,
                rows[1].attention,
                rows[1].total
            ),
            (0, 1, 1, 4)
        );
        assert_eq!(rows[1].glyph(), "⚡");
    }

    #[test]
    fn fleet_glyph_walks_the_urgency_order() {
        // Attention first …
        let parked = fleet(&[view("r/x#1", Some(ItemState::Parked), TS)]);
        assert_eq!(parked[0].glyph(), "⚡");
        // … then running, over waiting and done …
        let building = fleet(&[view("r/x#1", Some(ItemState::Building), TS)]);
        assert_eq!(building[0].glyph(), "●");
        // … then waiting …
        let queued = fleet(&[view("r/x#1", Some(ItemState::Queued), TS)]);
        assert_eq!(queued[0].glyph(), "○");
        // … and done last.
        let done = fleet(&[view("r/x#1", Some(ItemState::Merged), TS)]);
        assert_eq!(done[0].glyph(), "✓");
    }

    #[test]
    fn fleet_ignores_unnameable_items() {
        let items = vec![ItemView {
            item: None,
            state: Some(ItemState::Building),
            ..Default::default()
        }];
        assert!(fleet(&items).is_empty(), "no repo to sit under, no row");
    }

    #[test]
    fn visible_filters_by_repo() {
        let items = vec![
            view("a/spiral#11", Some(ItemState::Building), TS),
            view("a/other#2", Some(ItemState::Building), TS),
        ];
        let filter = Filter {
            repo: Some("spiral".into()),
            ..Filter::default()
        };
        let rows = visible(&items, &filter);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].item.as_ref().map(|it| it.to_string()).as_deref(),
            Some("a/spiral#11")
        );
    }

    #[test]
    fn visible_filters_by_group() {
        let items = vec![
            view("r/a#1", Some(ItemState::Building), TS),
            view("r/b#2", Some(ItemState::Queued), TS),
            view("r/c#3", Some(ItemState::Merged), TS),
            view("r/d#4", Some(ItemState::Parked), TS),
        ];
        let filter = Filter {
            group: Some(StateGroup::Running),
            ..Filter::default()
        };
        let rows = visible(&items, &filter);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, Some(ItemState::Building));
    }

    #[test]
    fn visible_matches_the_query_on_repo_and_number_and_case() {
        let items = vec![
            view("acme/widget#12", Some(ItemState::Building), TS),
            view("acme/widget#13", Some(ItemState::Queued), TS),
        ];

        // On the repo name …
        let on_repo = Filter {
            query: "widget".into(),
            ..Filter::default()
        };
        assert_eq!(visible(&items, &on_repo).len(), 2);

        // … on the `#12` part, including its hash …
        let on_number = Filter {
            query: "#12".into(),
            ..Filter::default()
        };
        let rows = visible(&items, &on_number);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].item.as_ref().map(|it| it.to_string()).as_deref(),
            Some("acme/widget#12")
        );

        // … and regardless of case, of both the query and the reference.
        let shouty = Filter {
            query: "ACME/WIDGET".into(),
            ..Filter::default()
        };
        assert_eq!(visible(&items, &shouty).len(), 2);
    }

    #[test]
    fn visible_combines_the_filters_and_finds_the_empty_result() {
        let items = vec![
            view("a/spiral#11", Some(ItemState::Building), TS),
            view("a/spiral#12", Some(ItemState::Merged), TS),
        ];
        let filter = Filter {
            repo: Some("spiral".into()),
            group: Some(StateGroup::Running),
            ..Filter::default()
        };
        assert_eq!(visible(&items, &filter).len(), 1);

        // A query that matches nothing wins over everything else.
        let nothing = Filter {
            query: "no-such-thing".into(),
            ..Filter::default()
        };
        assert!(visible(&items, &nothing).is_empty());
        // The default query (`""`) matches everything.
        assert_eq!(visible(&items, &Filter::default()).len(), 2);
    }

    #[test]
    fn visible_sorts_newest_first_and_unknowns_last() {
        let items = vec![
            view("r/a#1", Some(ItemState::Building), "2026-12-01T10:00:00Z"),
            // Newest — lands first despite being last in the input.
            view("r/b#2", Some(ItemState::Queued), "2026-12-02T09:00:00Z"),
            // Same ts as #1: a tie keeps the store's order (stable sort).
            view("r/c#3", Some(ItemState::Failed), "2026-12-01T10:00:00Z"),
            // Fractional seconds sort chronologically, not lexicographically.
            view("r/d#4", Some(ItemState::Failed), "2026-12-01T10:00:00.5Z"),
            // An unparseable ts is the only unknown and sorts last.
            view("r/e#5", Some(ItemState::Merged), "not-a-timestamp"),
        ];

        let rows = visible(&items, &Filter::default());
        let refs: Vec<String> = rows
            .iter()
            .filter_map(|view| view.item.as_ref())
            .map(|item| item.to_string())
            .collect();
        assert_eq!(refs, vec!["r/b#2", "r/d#4", "r/a#1", "r/c#3", "r/e#5",]);
    }

    #[test]
    fn selection_steps_through_the_visible_list_and_stops_at_its_ends() {
        // In store order the oldest first, so the visible order (newest
        // first) is #3, #2, #1 — the selection moves in that order.
        let items = vec![
            view("r/x#1", Some(ItemState::Building), "2026-12-01T08:00:00Z"),
            view("r/x#2", Some(ItemState::Queued), "2026-12-01T09:00:00Z"),
            view("r/x#3", Some(ItemState::Failed), "2026-12-01T10:00:00Z"),
        ];
        let mut state = AppState {
            items,
            ..AppState::default()
        };

        // Nothing selected: next enters the list at its first.
        update(&mut state, Msg::SelectNext);
        assert_eq!(state.selected, Some(item("r/x#3")));
        // Down through the list …
        update(&mut state, Msg::SelectNext);
        assert_eq!(state.selected, Some(item("r/x#2")));
        update(&mut state, Msg::SelectNext);
        assert_eq!(state.selected, Some(item("r/x#1")));
        // … and it stops at the last: further nexts change nothing.
        update(&mut state, Msg::SelectNext);
        assert_eq!(state.selected, Some(item("r/x#1")));

        // Back up …
        update(&mut state, Msg::SelectPrevious);
        assert_eq!(state.selected, Some(item("r/x#2")));
        update(&mut state, Msg::SelectPrevious);
        assert_eq!(state.selected, Some(item("r/x#3")));
        // … and it stops at the first.
        update(&mut state, Msg::SelectPrevious);
        assert_eq!(state.selected, Some(item("r/x#3")));

        // Nothing selected: previous enters from the list's other end,
        // the last visible item.
        update(&mut state, Msg::ClearSelection);
        update(&mut state, Msg::SelectPrevious);
        assert_eq!(state.selected, Some(item("r/x#1")));
    }

    #[test]
    fn selection_does_nothing_on_an_empty_visible_list() {
        let items = vec![view("r/x#1", Some(ItemState::Building), TS)];
        let mut state = AppState {
            items,
            ..AppState::default()
        };

        // The query matches nothing, so the visible list is empty.
        update(&mut state, Msg::SetQuery("zzz".into()));
        for msg in [Msg::SelectNext, Msg::SelectPrevious] {
            let what = format!("{msg:?}");
            let effects = update(&mut state, msg);
            assert!(effects.is_empty());
            assert_eq!(
                state.selected, None,
                "{what} on an empty list must not select"
            );
        }
    }

    #[test]
    fn selection_reenters_the_visible_list_when_it_fell_out_of_it() {
        let items = vec![
            view("r/x#1", Some(ItemState::Building), "2026-12-01T08:00:00Z"),
            view("r/y#2", Some(ItemState::Queued), "2026-12-01T09:00:00Z"),
        ];
        let mut state = AppState {
            items,
            ..AppState::default()
        };

        update(&mut state, Msg::Select(item("r/x#1")));
        // The repo filter drops the selected item from the visible list.
        update(&mut state, Msg::SetRepo(Some("y".into())));
        update(&mut state, Msg::SelectNext);
        assert_eq!(
            state.selected,
            Some(item("r/y#2")),
            "next re-enters at the first visible"
        );
        // And previous re-enters at the last visible.
        state.selected = None;
        update(&mut state, Msg::Select(item("r/x#1")));
        update(&mut state, Msg::SelectPrevious);
        assert_eq!(state.selected, Some(item("r/y#2")));
    }

    #[test]
    fn filter_messages_set_their_slice_of_state() {
        let mut state = AppState::default();
        assert!(update(&mut state, Msg::SetRepo(Some("spiral".into()))).is_empty());
        assert!(update(&mut state, Msg::SetGroup(Some(StateGroup::Waiting))).is_empty());
        assert!(update(&mut state, Msg::SetQuery("#12".into())).is_empty());
        assert_eq!(
            state.filter,
            Filter {
                repo: Some("spiral".into()),
                group: Some(StateGroup::Waiting),
                query: "#12".into(),
            }
        );
        // And they clear, one by one.
        update(&mut state, Msg::SetRepo(None));
        update(&mut state, Msg::SetGroup(None));
        update(&mut state, Msg::SetQuery(String::new()));
        assert_eq!(state.filter, Filter::default());
    }

    #[test]
    fn relative_time_buckets_the_age() {
        // The fixed `last_ts` the test views carry: 2026-12-01T10:00:00Z.
        const EPOCH: u64 = 1_796_119_200;

        assert_eq!(relative_time(None, 0), "—");
        // A timestamp the parser cannot read is painted as-is.
        assert_eq!(relative_time(Some("not-a-timestamp"), 0), "not-a-timestamp");
        // A future timestamp (clock skew) reads as *now*, never negative.
        assert_eq!(relative_time(Some("2026-12-01T10:00:00Z"), 0), "now");

        assert_eq!(relative_time(Some("2026-12-01T10:00:00Z"), EPOCH), "now");
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 7),
            "now"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 30),
            "30s"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 59),
            "59s"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 61),
            "1m"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 3599),
            "59m"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 3601),
            "1h"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 86_399),
            "23h"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 86_401),
            "1d"
        );
        assert_eq!(
            relative_time(Some("2026-12-01T10:00:00Z"), EPOCH + 90_000),
            "1d"
        );
    }

    // ------------------------------------------------------------------
    // A3 (issue #28): the work-item detail.

    /// One span of the test item, with a run number and attrs, named by
    /// `(kind, ts)` so the id stays stable and distinct per entry.
    fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
        Span::new(
            span_id(kind, ts),
            ts.into(),
            Some(item("r/x#1")),
            run,
            Stage::Run,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    #[test]
    fn timeline_groups_every_run_with_its_window() {
        let spans = vec![
            // Before any run started: the runless activity forms the
            // `run: None` group that leads the timeline.
            sp("2026-12-01T08:00:00Z", "issue_opened", None, json!({})),
            // Run 11, with two runless spans inside its `[start, next)`
            // window: the CI result and the verdict.
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "claude-3" }),
            ),
            sp(
                "2026-12-01T09:10:00Z",
                "ci_completed",
                None,
                json!({ "conclusion": "failure", "sha": "abc1234ef" }),
            ),
            sp(
                "2026-12-01T09:15:00Z",
                "verdict",
                None,
                json!({ "overall": "fail" }),
            ),
            // Run 12 takes the window over at its start.
            sp(
                "2026-12-01T10:00:00Z",
                "run_started",
                Some(12),
                json!({ "model": "claude-4" }),
            ),
            sp(
                "2026-12-01T10:05:00Z",
                "action_done",
                None,
                json!({ "capability": "patch" }),
            ),
        ];

        let groups = timeline(&spans);
        assert_eq!(
            groups.iter().map(|group| group.run).collect::<Vec<_>>(),
            vec![None, Some(11), Some(12)],
            "the groups lead with the runless activity, then run by run, \
             in first-timestamp order"
        );
        fn kinds(group: &TimelineGroup) -> Vec<&str> {
            group.rows.iter().map(|row| row.kind.as_str()).collect()
        }
        assert_eq!(kinds(&groups[0]), vec!["issue_opened"]);
        assert_eq!(
            kinds(&groups[1]),
            vec!["run_started", "ci_completed", "verdict"],
            "run 11's group holds its run spans and the runless ones inside \
             its window"
        );
        assert_eq!(kinds(&groups[2]), vec!["run_started", "action_done"]);
    }

    #[test]
    fn timeline_keeps_a_run_without_a_start_in_its_own_group() {
        // Run 13 has spans but no `run_started` of its own: no window to
        // join, so it keeps a group of its own, after run 11's (whose
        // window starts earlier).
        let spans = vec![
            sp("2026-12-01T09:00:00Z", "action_done", Some(13), json!({})),
            sp("2026-12-01T08:00:00Z", "run_started", Some(11), json!({})),
        ];
        let groups = timeline(&spans);
        assert_eq!(
            groups.iter().map(|group| group.run).collect::<Vec<_>>(),
            vec![Some(11), Some(13)]
        );
    }

    #[test]
    fn timeline_rows_carry_their_words_and_flags() {
        let spans = vec![
            sp(
                "2026-12-01T09:10:00Z",
                "ci_completed",
                Some(11),
                json!({ "conclusion": "failure", "sha": "abc1234ef" }),
            ),
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "claude-3" }),
            ),
        ];
        let rows = &timeline(&spans)[0].rows;
        // Rows sort chronologically, not in input order.
        assert_eq!(rows[0].ts, "2026-12-01T09:00:00Z");
        assert_eq!(rows[0].summary, "run 11 started with claude-3");
        assert!(!rows[0].failure);
        assert_eq!(rows[1].summary, "CI failure on abc1234");
        assert!(rows[1].failure);
        // The attrs, laid out as the exact JSON the expanded row shows.
        assert!(rows[1].attrs_json.contains("\"conclusion\""));
    }

    #[test]
    fn summary_says_the_known_kinds() {
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "claude-3" })
            )),
            "run 11 started with claude-3"
        );
        // Its smaller fallbacks.
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({})
            )),
            "run 11 started"
        );
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:10:00Z",
                "ci_completed",
                None,
                json!({ "conclusion": "failure", "sha": "abc1234567" })
            )),
            "CI failure on abc1234"
        );
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:10:00Z",
                "ci_completed",
                None,
                json!({ "conclusion": "success" })
            )),
            "CI success"
        );
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:15:00Z",
                "verdict",
                None,
                json!({
                    "overall": "pass",
                    "results": [
                        { "index": 0, "pass": true },
                        { "index": 1, "pass": false },
                    ],
                })
            )),
            "verdict pass: 1/2 criteria"
        );
        assert_eq!(
            summary(&sp("2026-12-01T09:15:00Z", "verdict", None, json!({}))),
            "verdict"
        );
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:20:00Z",
                "action_done",
                None,
                json!({ "capability": "patch" })
            )),
            "patch done"
        );
        assert_eq!(
            summary(&sp("2026-12-01T09:20:00Z", "action_done", None, json!({}))),
            "action done"
        );
    }

    #[test]
    fn summary_says_the_unknown_kinds_kind_plus_attrs() {
        // A known-shaped unknown kind with small attrs: kind plus the
        // attrs in compact JSON …
        assert_eq!(
            summary(&sp(
                "2026-12-01T09:00:00Z",
                "future_kind",
                None,
                json!({ "a": 1 })
            )),
            "future_kind {\"a\":1}"
        );
        // … nothing to say when the attrs are empty …
        assert_eq!(
            summary(&sp("2026-12-01T09:00:00Z", "future_kind", None, json!({}))),
            "future_kind"
        );
        // Long attrs are cut at 80 characters behind an ellipsis.
        let long = json!({
            "note": "the future dialect of spans arrives carrying more attributes than a row can show"
        });
        let words = summary(&sp("2026-12-01T09:00:00Z", "future_kind", None, long));
        assert!(
            words.starts_with("future_kind {"),
            "an unknown kind leads with the kind: {words:?}"
        );
        assert_eq!(
            words.chars().count(),
            "future_kind ".chars().count() + 80 + 1,
            "the attrs are cut at 80 characters behind an ellipsis: {words:?}"
        );
        assert!(words.ends_with('…'), "the cut is marked: {words:?}");
    }

    #[test]
    fn failure_flags_the_d8_signatures() {
        // A red CI result, a failing verdict and a failed action.
        assert!(failure(&sp(
            "2026-12-01T09:10:00Z",
            "ci_completed",
            None,
            json!({ "conclusion": "failure" })
        )));
        assert!(!failure(&sp(
            "2026-12-01T09:10:00Z",
            "ci_completed",
            None,
            json!({ "conclusion": "success" })
        )));
        assert!(!failure(&sp(
            "2026-12-01T09:10:00Z",
            "ci_completed",
            None,
            json!({})
        )));
        assert!(failure(&sp(
            "2026-12-01T09:15:00Z",
            "verdict",
            None,
            json!({ "overall": "fail" })
        )));
        assert!(!failure(&sp(
            "2026-12-01T09:15:00Z",
            "verdict",
            None,
            json!({ "overall": "pass" })
        )));
        assert!(failure(&sp(
            "2026-12-01T09:20:00Z",
            "action_failed",
            None,
            json!({})
        )));
        // None of the usual happy-path spans.
        assert!(!failure(&sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({})
        )));
    }

    #[test]
    fn detail_bundles_the_fold_the_timeline_the_cards_and_the_verdict() {
        let spans = vec![
            sp(
                "2026-12-01T09:05:00Z",
                "verdict",
                None,
                json!({ "overall": "pass", "results": [] }),
            ),
            // The newest verdict (10:05) wins, whatever order the spans
            // arrive in.
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "claude-3" }),
            ),
            sp(
                "2026-12-01T09:20:00Z",
                "verdict",
                None,
                json!({
                    "overall": "fail",
                    "pr": 24,
                    "sha": "abc1234",
                    "model": "claude-3",
                    "results": [
                        { "index": 0, "pass": true, "evidence": "one" },
                        { "index": 1, "pass": false, "evidence": "two" },
                    ],
                }),
            ),
        ];

        let detail = detail(&item("r/x#1"), &spans);
        assert_eq!(detail.view.item, Some(item("r/x#1")));
        assert_eq!(
            detail
                .groups
                .iter()
                .map(|group| group.run)
                .collect::<Vec<_>>(),
            vec![Some(11)]
        );
        assert_eq!(detail.scorecards.len(), 1, "one run, one scorecard");
        assert_eq!(
            detail.criteria_results.len(),
            2,
            "the newest verdict's criteria, not the older verdict's"
        );
        assert_eq!(detail.criteria_results[1].index, 1);
        assert_eq!(detail.criteria_results[1].evidence, "two");
        assert!(!detail.criteria_results[1].pass);
    }

    #[test]
    fn detail_names_the_item_when_the_spans_say_nothing() {
        // The store's answer for a vanished item: empty spans. The
        // detail still answers — with the item named and nothing else.
        let detail = detail(&item("r/x#9"), &[]);
        assert_eq!(detail.view.item, Some(item("r/x#9")));
        assert!(detail.groups.is_empty());
        assert!(detail.scorecards.is_empty());
        assert_eq!(detail.criteria_results, Vec::new());
    }

    #[test]
    fn selecting_requests_the_detail_again_only_when_it_changes() {
        // In store order the oldest first, so the visible (newest-first)
        // order is #3, #2, #1.
        let items = vec![
            view("r/x#1", Some(ItemState::Building), "2026-12-01T08:00:00Z"),
            view("r/x#2", Some(ItemState::Queued), "2026-12-01T09:00:00Z"),
            view("r/x#3", Some(ItemState::Failed), "2026-12-01T10:00:00Z"),
        ];
        let mut state = AppState {
            items,
            ..AppState::default()
        };

        // Next from nothing: it enters the list at its first …
        assert_eq!(
            update(&mut state, Msg::SelectNext),
            vec![Effect::LoadDetail(item("r/x#3"))]
        );
        // … every step through the list asks for the new subject's
        // detail …
        assert_eq!(
            update(&mut state, Msg::SelectNext),
            vec![Effect::LoadDetail(item("r/x#2"))]
        );
        assert_eq!(
            update(&mut state, Msg::SelectNext),
            vec![Effect::LoadDetail(item("r/x#1"))]
        );
        // … and a step that cannot move — the list's far end here — asks
        // for nothing.
        assert!(update(&mut state, Msg::SelectNext).is_empty());

        // The plain selection does the same. #2 is not the selection, so
        // selecting it asks, and re-selecting it a moment later does not.
        assert_eq!(
            update(&mut state, Msg::Select(item("r/x#2"))),
            vec![Effect::LoadDetail(item("r/x#2"))]
        );
        assert!(update(&mut state, Msg::Select(item("r/x#2"))).is_empty());
    }

    #[test]
    fn detail_loaded_arrives_and_resets_the_expanded_rows() {
        let mut state = AppState::default();

        // A row is expanded …
        update(&mut state, Msg::ToggleRowExpanded("row-a".into()));
        assert!(state.expanded.contains("row-a"));

        // … and the new detail collapses every row again.
        assert!(update(&mut state, Msg::DetailLoaded(detail(&item("r/x#1"), &[]))).is_empty());
        assert!(state.expanded.is_empty());
        assert!(state.detail.is_some());

        // The expansion starts collapsed again: toggling unfolds …
        update(&mut state, Msg::ToggleRowExpanded("row-a".into()));
        assert!(state.expanded.contains("row-a"));
        // … and toggling again folds it back up.
        update(&mut state, Msg::ToggleRowExpanded("row-a".into()));
        assert!(state.expanded.is_empty());
    }

    #[test]
    fn group_header_names_the_run_and_its_outcome() {
        let spans = vec![
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "claude-3" }),
            ),
            sp(
                "2026-12-01T09:10:00Z",
                "ci_completed",
                Some(11),
                json!({ "conclusion": "failure", "sha": "abc1234" }),
            ),
            sp("2026-12-01T09:30:00Z", "run_finished", Some(11), json!({})),
        ];
        let groups = timeline(&spans);
        let cards = scorecards(&spans);
        let card = &cards[0];
        let word = match card.outcome {
            Outcome::InFlight => "in flight",
            Outcome::Shipped => "shipped",
            Outcome::Parked => "parked",
            Outcome::Answered => "answered",
            Outcome::Failed => "failed",
        };
        assert_eq!(group_header(&groups[0], &cards), format!("Run 11 · {word}"));
        // A run the scorecard does not know keeps its number alone …
        let unknown = TimelineGroup {
            run: Some(14),
            rows: Vec::new(),
        };
        assert_eq!(group_header(&unknown, &cards), "Run 14");
        // … and the runless lead keeps its words.
        let before = TimelineGroup {
            run: None,
            rows: Vec::new(),
        };
        assert_eq!(group_header(&before, &cards), "Before first run");
    }

    #[test]
    fn row_line_spells_the_row_out_and_marks_the_failures() {
        let ok = sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        );
        let bad = sp(
            "2026-12-01T09:10:00Z",
            "ci_completed",
            None,
            json!({ "conclusion": "failure", "sha": "abc1234ef" }),
        );
        let rows = &timeline(&[ok, bad])[0].rows;
        // `hh:mm:ss` for the readable timestamps, the failure mark only
        // on the red CI row.
        assert_eq!(
            row_line(&rows[0]),
            "09:00:00 · run · daemon · run 11 started with claude-3"
        );
        assert_eq!(
            row_line(&rows[1]),
            "✗ 09:10:00 · run · daemon · CI failure on abc1234"
        );
    }

    #[test]
    fn scorecard_line_spells_the_run_out() {
        let spans = vec![
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "claude-3" }),
            ),
            sp(
                "2026-12-01T09:05:00Z",
                "ci_completed",
                Some(11),
                json!({ "conclusion": "failure", "sha": "a1" }),
            ),
            sp(
                "2026-12-01T09:10:00Z",
                "ci_completed",
                Some(11),
                json!({ "conclusion": "failure", "sha": "a2" }),
            ),
            sp(
                "2026-12-01T09:15:00Z",
                "ci_completed",
                Some(11),
                json!({ "conclusion": "success", "sha": "a3" }),
            ),
            sp(
                "2026-12-01T09:20:00Z",
                "verdict",
                Some(11),
                json!({ "overall": "fail" }),
            ),
            sp("2026-12-01T09:30:00Z", "run_finished", Some(11), json!({})),
        ];
        let card = &scorecards(&spans)[0];
        assert_eq!(card.run, 11);
        assert_eq!(
            scorecard_line(card),
            format!(
                "{} · claude-3 · 3 CI runs · 2 red · 1 failed verdict · 1800s",
                match card.outcome {
                    Outcome::InFlight => "in flight",
                    Outcome::Shipped => "shipped",
                    Outcome::Parked => "parked",
                    Outcome::Answered => "answered",
                    Outcome::Failed => "failed",
                }
            )
        );
    }

    #[test]
    fn verdict_criterion_and_url_lines() {
        let results = vec![
            CriterionResult {
                index: 4,
                pass: true,
                evidence: "the badge is green".into(),
            },
            CriterionResult {
                index: 5,
                pass: false,
                evidence: "no release yet".into(),
            },
        ];
        assert_eq!(verdict_line(&results), "1/2 criteria passed");
        assert_eq!(
            criterion_line(&results[0]),
            "✓ criterion 4 · the badge is green"
        );
        assert_eq!(
            criterion_line(&results[1]),
            "✗ criterion 5 · no release yet"
        );
        assert_eq!(
            github_url(&item("acme/widget#12")),
            "https://github.com/acme/widget/issues/12"
        );
    }
}
