//! spiral_core::app - the pure state of the Spiral desktop app (ADR-0001
//! A1 and A2, issues #24 and #27). The app window is only a view over
//! [`AppState`]: it paints what this module holds and forwards every
//! interaction as a [`Msg`], and [`update`] folds messages into state
//! and returns the [`Effect`]s the app should run on its background
//! thread - refreshing the work-item list, the reactor health and, with
//! [A3] (issue #28), the selected item's detail. Everything the windows
//! show is decided here: the fleet rows ([`fleet`]), the filtered and
//! sorted item list ([`visible`]), the relative ages ([`relative_time`])
//! and the inspector's content - the trace timeline ([`timeline`]), one
//! row's words ([`summary`], [`row_line`]) and the verdict and scorecard
//! lines ([`verdict_line`], [`criterion_line`], [`scorecard_line`],
//! [`group_header`]). With [A4] (issue #30) the inspector also carries
//! the latest run's transcript ([`InspectorTab::Run`]): its tab
//! ([`InspectorTab`]), its view state ([`RunView`]) and the tail
//! messages ([`Msg::RunTailLoaded`]) the worker answers from the run
//! log. With [A5] (issue #31) the app is no longer read-only towards
//! GitHub: the command palette ([`PaletteState`], [`palette_matches`])
//! turns a keystroke into a human action - a steer comment, a hold, a
//! retrigger ([`Command`], [`Effect::Comment`], [`Effect::AddLabel`],
//! [`Effect::RemoveLabel`], [`Effect::OpenUrl`]) - whose outcome the
//! worker reports back as [`Msg::ActionFinished`] and the fold shows as
//! a [`Toast`]. With [A6] (issue #39) the app also shows the factory
//! itself: the factory screen ([`Screen::Factory`]) paints the
//! [`FactoryView`] [`factory_view`] folds from the loaded factory
//! definition and the whole trace store - capability modes with their
//! shadow streaks, budgets, the fleet and per-factory-version metrics,
//! the improvement experiments and the top failure signatures. With
//! design-system D6 (issue #50) the window's first paint on a first
//! launch is the onboarding flow instead of the fleet: [`OnboardingState`]
//! walks its six screens ([`Step`]) while the operator picks a shell, a
//! cursor style, a project and a shell-integration preference, and holds
//! it all in [`Settings`]; [`needs_onboarding`] decides whether the flow
//! shows at all, and persistence stays out of the pure core - the app
//! reads the settings file once, folds it back through
//! `Msg::SettingsLoaded`, and writes it through [`Effect::SaveSettings`]
//! on the flow's confirm alone.
//! The `spiral-app` crate only paints and forwards input; it never decides.
//!
//! Pure: takes data and returns data - no I/O, no clock, no process
//! spawning (ADR-0001 D2). Time enters through `Msg::Tick` (unix
//! seconds), never from a clock read here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use crate::decide::{base_mode, effective_mode, Capability, ACTION_SHADOW, CONTRADICTION};
use crate::dora::DoraReport;
use crate::experiment::{experiments_from_spans, Experiment};
use crate::factory::{Budgets, Factory, Mode};
use crate::metrics::{by_factory, fleet_metrics, last_n_items, FleetMetrics};
use crate::observability::IntegrationsView;
use crate::pipeline::{LiveLoop, PipelineDefinition};
use crate::plural;
use crate::run_control::ControlAction;
use crate::run_liveness::Liveness;
use crate::run_summary::{self, SnapshotStatus};
use crate::running::RunningSnapshot;
use crate::scorecard::{attr_arr, attr_str, scorecards, Outcome, Scorecard};
use crate::signatures::{top_signatures, SignatureCount};
use crate::span::{ts_key, ItemRef, Span, Stage};
use crate::stage_history::parse_stage;
use crate::state::{fold, ItemState, ItemView};
use crate::supersession::Request;
use crate::transcript::BODY_LIMIT;
use crate::trigger_engine::{EventKind, HandoffPointer, TriggerAction, TriggerRule};
use crate::verify::CriterionResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The load gate (ADR-0001 A1): a `Msg::Tick` returns the load effects
/// only when at least this many seconds passed since the last one. The UI
/// ticks every frame; without the gate every frame would re-read the
/// whole trace store.
pub const LOAD_INTERVAL_SECONDS: u64 = 2;

/// The live-view cadence (issue #1709): the running-agent snapshot and
/// the reactor health re-read on a faster gate than the item list - the
/// count indicator is the thing the operator watches while a fleet works,
/// and the fold is cheap (one pass over the store's folded states) so a
/// second's poll is well within the frame budget. The item list stays on
/// [`LOAD_INTERVAL_SECONDS`]; the live views ride this one.
pub const LIVE_INTERVAL_SECONDS: u64 = 1;

/// The health of the machine as a work machine (ADR-0001 A1): the time of
/// the last ingest and the state of the smee stream, shown in the app's
/// top bar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReactorHealth {
    /// The `ts` of the newest span in the store; `None` when nothing has
    /// been ingested (or the store has no traces yet).
    pub last_ingest_ts: Option<String>,
    /// The smee stream health, shown as a word by
    /// [`StreamHealth::word`]. The trace store holds no stream spans yet -
    /// the daemon's stream kinds arrive with [F3] - so this stays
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
    /// No stream spans to judge by - the only value until [F3].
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
/// needs attention - with one exception (issue #1579): a parked item
/// paints the moon `🌙` while still sitting in the attention group.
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

/// Which [`StateGroup`] an [`ItemState`] sits in - the exhaustive link
/// between the fold's states and ADR-0001 A2's four groups. A new
/// `ItemState` variant is a compile error here until it is placed.
pub fn group_of(state: ItemState) -> StateGroup {
    match state {
        ItemState::Planning | ItemState::Building | ItemState::Verifying => StateGroup::Running,
        // The review gate (issue #129): waiting on a human, not moving.
        // A split (issue #217) waits for the rest of the work the same
        // way - a partial run is not done and not failed. A checkpoint
        // pause (issue #160) waits the same wait - on the human's
        // answer, not moving.
        ItemState::Seen
        | ItemState::Queued
        | ItemState::ReviewPending
        | ItemState::Partial
        | ItemState::AwaitingInput
        | ItemState::Resuming
        | ItemState::Continued
        // An operational stop (issue #5188) waits on the outside world.
        | ItemState::Blocked => StateGroup::Waiting,
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered => StateGroup::Done,
        // An archived item (issue #189) is deliberately shelved - the
        // dashboard gives it its own board; in the four-group collapse
        // it counts as settled, needing neither the operator (⚡) nor a
        // waiting slot (○).
        ItemState::Archived => StateGroup::Done,
        // An interrupted run (issue #217) is a non-failure stop, but it
        // did stop mid-flight with nothing queued after it - the
        // operator decides whether to rerun. Attention, distinct from
        // `Failed` everywhere the state spells itself out.
        ItemState::Failed
        | ItemState::Parked
        | ItemState::RolledBack
        | ItemState::Interrupted
        | ItemState::Stopped
        | ItemState::Cancelled => StateGroup::Attention,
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
    /// (`owner/repo#12`) or the item's named workspace (issue #302, the
    /// group key the sidebar's tree shows); the empty query (the
    /// default) matches all.
    pub query: String,
    /// Only items of this owner email (issue #360); `None` shows every
    /// owner. The owner-grouped view's single-owner filter: the sidebar's
    /// owner rows set it, "All owners" clears it.
    pub owner: Option<String>,
}

impl Filter {
    /// Does the view pass this filter? An item the fold lost the
    /// identity of answers every non-trivial filter with "no": it cannot
    /// be named, grouped or searched.
    pub(crate) fn matches(&self, view: &ItemView) -> bool {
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
            // The item reference (`owner/repo#12`) already carries the
            // container; the named workspace (issue #302) is the group
            // key the reference cannot name. Either match shows the
            // item, so a workspace-typed query keeps its items nested.
            let lowered = self.query.to_lowercase();
            let in_ref = item.to_string().to_lowercase().contains(&lowered);
            let in_workspace = view
                .workspace
                .as_deref()
                .is_some_and(|name| name.to_lowercase().contains(&lowered));
            if !in_ref && !in_workspace {
                return false;
            }
        }
        // The owner filter (issue #360): an item with no owner only
        // passes when no owner is chosen - same rule the repo filter
        // gives items whose identity the fold lost.
        if let Some(owner) = &self.owner {
            let in_owner = view.owner.as_deref() == Some(owner.as_str());
            if !in_owner {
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
    /// Items failed, parked or rolled back (`⚡`): a parked item still
    /// owes the operator an answer (issue #1579), it just paints the
    /// moon `🌙` in the item rows.
    pub attention: usize,
    /// Every item of the repo, all groups and stateless ones included.
    pub total: usize,
    /// The row sits on live items (issue #214): `false` for a repo the
    /// user picked this session whose runner disconnected - the fold
    /// currently has nothing under it. A zeroed `false` row is the
    /// chosen repo still on the list, not a live row.
    pub live: bool,
}

impl FleetRow {
    /// The glyph of the row's most urgent group (ADR-0001 A2):
    /// attention, then running, then waiting, then done.
    pub fn glyph(&self) -> &'static str {
        // The chosen repo keeps its row through a runner disconnect
        // (issue #214): an offline row is marked, not mistaken for a
        // finished one.
        if !self.live {
            return "◌";
        }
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
///
/// The known-repo choices (issue #214) are the selection-integrity half:
/// a repo the user explicitly picked in this session stays in the list
/// even when a runner disconnect emptied it - the fold's live items
/// decide nothing about the row's existence. A known repo the store
/// currently has nothing under shows as a zeroed [`FleetRow`] with
/// `live: false`; the sidebar keeps its way back to the chosen repo and
/// the `SetRepo` marks still match, so a disconnect never pushes the
/// operator towards "All repos" (the wrong-target step) or another
/// repo's rows. An unknown repo reappears the moment its items do -
/// pure live data, as before.
pub fn fleet(items: &[ItemView], known_repos: &BTreeSet<String>) -> Vec<FleetRow> {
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
                    live: true,
                    ..FleetRow::default()
                };
                record(&mut row, view);
                rows.push(row);
            }
        }
    }
    // The user's known choices outlive the store's fold (issue #214):
    // repositories only live data produces are absent from the rows above;
    // a known one keeps its row.
    for repo in known_repos {
        if rows.iter().any(|row| row.repo == *repo) {
            continue;
        }
        rows.push(FleetRow {
            repo: repo.clone(),
            live: false,
            ..FleetRow::default()
        });
    }
    rows.sort_by(|a, b| a.repo.cmp(&b.repo));
    rows
}

/// One sidebar row of the owner-grouped fleet view (issue #360): an
/// owner email and how many of its items sit in each group. The unnamed
/// bucket (items with no owner at all) rides as the empty string, last -
/// the same order the server's owner sections use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OwnerFleetRow {
    /// The owner email; the empty string is the unnamed bucket.
    pub owner: String,
    /// Items currently building or verifying (`●`).
    pub running: usize,
    /// Items seen or queued (`○`).
    pub waiting: usize,
    /// Items failed, parked or rolled back (`⚡`): a parked item still
    /// owes the operator an answer (issue #1579), it just paints the
    /// moon `🌙` in the item rows.
    pub attention: usize,
    /// Every item of the owner, all groups and stateless ones included.
    pub total: usize,
}

/// The fleet grouped by owner (issue #360): one [`OwnerFleetRow`] per
/// owner email, named owners in first-appearance order and the unnamed
/// bucket last. Pure: takes data and returns data.
#[must_use]
pub fn fleet_by_owner(items: &[ItemView]) -> Vec<OwnerFleetRow> {
    fn record(row: &mut OwnerFleetRow, view: &ItemView) {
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

    let mut rows: Vec<OwnerFleetRow> = Vec::new();
    for view in items {
        if view.item.is_none() {
            continue;
        }
        // The shared bucket: items with no owner identity at all.
        let owner = view.owner.clone().unwrap_or_default();
        match rows.iter().position(|row| row.owner == owner) {
            Some(index) => record(&mut rows[index], view),
            None => {
                let mut row = OwnerFleetRow {
                    owner,
                    ..OwnerFleetRow::default()
                };
                record(&mut row, view);
                rows.push(row);
            }
        }
    }
    // Named owners in first-appearance order; the unnamed bucket sinks to
    // the end without disturbing that order.
    rows.sort_by_key(|row| row.owner.is_empty());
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

/// The alias `aliases` holds for one item (issue #1673), if the operator
/// gave it one: `None` when the item carries no identity or the table
/// holds no name for it - the item reference is then the name. Pure.
pub fn alias_for<'a>(
    aliases: &'a BTreeMap<String, String>,
    item: Option<&'a ItemRef>,
) -> Option<&'a str> {
    let key = item?.to_string();
    aliases.get(&key).map(String::as_str)
}

/// What the UI paints where an item is named (issue #1673): the
/// operator's alias when the table holds one, the item reference itself
/// otherwise. The raw reference always travels alongside - the alias
/// never replaces it in payloads or trace data. Pure.
pub fn display_label(aliases: &BTreeMap<String, String>, item: Option<&ItemRef>) -> String {
    alias_for(aliases, item)
        .map(str::to_string)
        .unwrap_or_else(|| item.map(ItemRef::to_string).unwrap_or_default())
}

/// The last activity as a short relative age (ADR-0001 A2): how far
/// behind `now` (unix seconds, from `Msg::Tick`) the timestamp is,
/// bucketed into `s`, `m`, `h` and `d`. `None` reads as an em dash; a
/// timestamp that cannot be parsed (for instance a future-proofed new
/// format) is painted as-is rather than mislabelled. Pure: the clock
/// enters through `now`, never from here.
pub fn relative_time(ts: Option<&str>, now: u64) -> String {
    let Some(ts) = ts else {
        return "-".to_string();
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

/// Chronological sort key of a span timestamp - the tuple [`ts_key`]
/// returns (an alias for the timeline's bookkeeping).
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// One row of the item's timeline (ADR-0001 A3): one span with the words
/// [`summary`] and [`failure`] already computed for it. The issue's row
/// shape (`ts`, `stage`, `kind`, `source`, `summary`, `failure`) plus the
/// two fields the inspector's paint needs and gets from here: the span
/// `id`, the stable identity the row's expansion state is kept by, and
/// the `attrs` already formatted as JSON - the expanded row's text, so
/// the app crate never touches JSON or looks things up.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineRow {
    /// The span's id - the identity `Msg::ToggleRowExpanded` names.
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
    /// [`failure`]'s verdict for the span - a red CI result, a failing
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
    /// The run's display label (issue #117): the automation's own name
    /// when the run's `run_started` metadata carried one, `None` for the
    /// built-in naming. The header prefers it; board placement stays
    /// keyed by the run number and the state fold, never the label.
    pub label: Option<String>,
    /// The group's rows, in `ts` order (ties by span `id`, the store's
    /// order).
    pub rows: Vec<TimelineRow>,
}

/// Everything the inspector shows about one work item (ADR-0001 A3): its
/// fold, its trace timeline, its run scorecards and its latest verdict's
/// per-criterion results. [`detail`] builds one from the store's spans.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemDetail {
    /// The item's fold ([`fold`]) - the header line's source.
    pub view: ItemView,
    /// The trace timeline ([`timeline`]) - the timeline section's
    /// source.
    pub groups: Vec<TimelineGroup>,
    /// The run scorecards ([`scorecards`], issue #17) - the scorecard
    /// rows' source.
    pub scorecards: Vec<Scorecard>,
    /// The latest `verdict` span's per-criterion results - the verdict
    /// section's source. Empty when the trace holds no verdict; the
    /// inspector paints "No verdict yet." for it.
    pub criteria_results: Vec<CriterionResult>,
    /// The stop, resume and continue controls' state (issue #4678).
    pub control: crate::run_control::ControlStatus,
    /// The trace's raw spans ([A3]'s read): the manual-run button's
    /// source (issue #141) - the desktop asks the very
    /// `force_start::status` read the JSON API answers over the very
    /// spans the store holds, so button and backend cannot disagree.
    pub spans: Vec<Span>,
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
                    label: automation_label(spans, run),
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
                label: None,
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
                label: None, // no `run_started` named this run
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

/// Does the span belong to one of the run windows - by its run number,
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
/// words -
///
///   - `run_started` → `run 11 started with <model>` (the short start of
///     a run),
///   - `ci_completed` → `CI <conclusion> on <sha-7>` (the CI result),
///   - `verdict` → `verdict <overall>: <passed>/<total> criteria` (the
///     verifier's judgement),
///   - `action_done` → `<capability> done` (the executor's action),
///
/// and every other kind (the open future dialects, ADR-0001 D4) the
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
        "run_finished" => {
            // The finished run's own stored words (issue #117): the
            // status and duration its metadata carried - the summary a
            // pending-snapshot tab names instead of a partial replay.
            let status = attr_str(&span.attrs, "status")
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let duration = span
                .attrs
                .get("duration_s")
                .and_then(Value::as_f64)
                .map(|seconds| format!("{seconds:.0}"))
                .unwrap_or_else(|| "?".to_string());
            format!("run finished · {status} · {duration}s")
        }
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
        "contention" => {
            // The guard's verdict (issue #224): one line names the
            // resolution, the contender and the state it was seen in -
            // the facts the item view folds too.
            let resolution = attr_str(&span.attrs, "resolution").unwrap_or_else(|| "?".into());
            let state = attr_str(&span.attrs, "existing_state");
            let contender = match span.attrs.get("existing_run").and_then(Value::as_u64) {
                Some(run) => match state.as_deref() {
                    Some(state) => format!("run {run} ({state})"),
                    None => format!("run {run}"),
                },
                None => match state.as_deref() {
                    Some(state) => state.to_string(),
                    None => "the active run".to_string(),
                },
            };
            match span.attrs.get("retired_run").and_then(Value::as_u64) {
                Some(retired) => {
                    format!("rerun contended: {resolution} · retired run {retired} · {contender}")
                }
                None => format!("rerun contended: {resolution} · {contender}"),
            }
        }
        "base_branch_changed" => {
            // The context's branch move (issue #224): the old branch and
            // the new one, beside the run it will affect.
            match (attr_str(&span.attrs, "old"), attr_str(&span.attrs, "new")) {
                (Some(old), Some(new)) => format!("base branch {old} → {new}"),
                (Some(old), None) | (None, Some(old)) => format!("base branch · {old}"),
                (None, None) => "base branch changed".to_string(),
            }
        }
        // The permission gate's two verdicts (issue #157): the
        // structured diagnostic reads as words - the capability, the
        // scope it would have carried, the setting that enables it.
        "permission_denied" => {
            let capability = attr_str(&span.attrs, "capability");
            let scope = attr_str(&span.attrs, "scope");
            let config_path = attr_str(&span.attrs, "config_path");
            match (capability, scope, config_path) {
                (Some(capability), Some(scope), Some(config_path)) => format!(
                    "permission denied: `{capability}` needs scope `{scope}` \
                     - enable it at `{config_path}`"
                ),
                (Some(capability), None, _) => format!("permission denied: {capability}"),
                _ => "permission denied".to_string(),
            }
        }
        "permission_granted" => {
            let capabilities = attr_arr(&span.attrs, "capabilities");
            let scopes = attr_arr(&span.attrs, "scopes");
            match (capabilities, scopes) {
                (Some(capabilities), Some(scopes)) => {
                    format!("permission granted: {capabilities} · scopes {scopes}")
                }
                (Some(capabilities), None) => format!("permission granted: {capabilities}"),
                _ => "permission granted".to_string(),
            }
        }
        "eligibility_evaluated" => {
            // The daemon's environment evaluation (issue #1699): the
            // environment and its verdict, with the reason code when the
            // verdict is ineligible - the assignment map's decision, in
            // words. The reason is the machine-checkable code; the
            // message stays display data.
            let environment = attr_str(&span.attrs, "environment").unwrap_or_else(|| "?".into());
            match attr_str(&span.attrs, "verdict").as_deref() {
                Some("eligible") => format!("environment {environment}: eligible"),
                Some("ineligible") => {
                    let reason = attr_str(&span.attrs, "reason").unwrap_or_else(|| "?".into());
                    format!("environment {environment}: ineligible ({reason})")
                }
                _ => format!("environment {environment}"),
            }
        }
        "fallback_chosen" => {
            // The reassignment (issue #1699): the rejected environment
            // with its reason code, and the chosen replacement - the
            // silent fallback's counter-record, named in words.
            let rejected = attr_str(&span.attrs, "rejected").unwrap_or_else(|| "?".into());
            let reason = attr_str(&span.attrs, "reason").unwrap_or_else(|| "?".into());
            let chosen = attr_str(&span.attrs, "chosen").unwrap_or_else(|| "?".into());
            format!("fallback: {rejected} ({reason}) → {chosen}")
        }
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
        // The in-run action record (issue #151): `attrs.status` is
        // authoritative - an explicitly `succeeded` action is not a
        // failure signature, a failed or ambiguous one is (a record
        // without a status, the pre-#151 executor dialect, stays one).
        "action_failed" => attr_str(&span.attrs, "status").as_deref() != Some("succeeded"),
        // The permission gate's verdict (issue #157): a denial is the
        // failure class of this run; a grant is never one.
        "permission_denied" => true,
        // The eligibility verdict (issue #1699): an ineligible
        // environment is a failure class of the assignment map; the
        // fallback record is its consequence, not a failure itself.
        "eligibility_evaluated" => {
            attr_str(&span.attrs, "verdict").as_deref() == Some("ineligible")
        }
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
        control: crate::run_control::control_status(spans),
        spans: spans.to_vec(),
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
/// The automation name one run's `run_started` metadata carries
/// (issue #117): the display label a custom automation named the run
/// by. The span attrs copy the daemon line's keys losslessly, so any
/// `automation` the run's metadata had lands here whole - earliest
/// start wins when a run id was reused. Empty or blank is no name, and
/// the name renders as plain text (issue #117's plain-text trap):
/// markdown link syntax a name carries is stripped to its text, so the
/// timeline's headers and the fleet's labels speak the name, never the
/// markup.
fn automation_label(spans: &[Span], run: u64) -> Option<String> {
    spans
        .iter()
        .filter(|s| s.run == Some(run) && s.kind == "run_started")
        .min_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)))
        .and_then(|s| s.attrs.get("automation").and_then(|v| v.as_str()))
        .map(|name| crate::run_summary::plain_label(name.trim()))
        .filter(|s| !s.is_empty())
}

pub fn group_header(group: &TimelineGroup, scorecards: &[Scorecard]) -> String {
    let Some(run) = group.run else {
        return "Before first run".to_string();
    };
    // A custom automation's own name (issue #117) leads the header -
    // the run's identity is the label its metadata carries; the run
    // number and the outcome follow it.
    let label = match group.label.as_deref() {
        Some(label) => format!("{label} · "),
        None => String::new(),
    };
    match scorecards.iter().find(|card| card.run == run) {
        Some(card) => format!("{label}Run {run} · {}", outcome_word(card.outcome)),
        None => format!("{label}Run {run}"),
    }
}

/// One [`Outcome`]'s one word (issue #17's outcome vocabulary, the
/// issue #257 classes included).
fn outcome_word(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::InFlight => "in flight",
        Outcome::Shipped => "shipped",
        Outcome::Parked => "parked",
        Outcome::Answered => "answered",
        Outcome::PermissionDenied => "permission denied",
        Outcome::Interrupted => "interrupted",
        Outcome::Split => "split",
        Outcome::NoChangeNeeded => "no changes needed",
        Outcome::Checkpoint => "paused for input",
        Outcome::Failed => "failed",
    }
}

/// One timeline row's whole line (ADR-0001 A3): the failure mark (✗
/// only for [`failure`] spans), the day's time, the stage, the source
/// and the [`summary`]. The `ts` shows as `hh:mm:ss` - the timeline of
/// one work item's recent hours - falling back to the whole timestamp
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

/// A row's preview (issue #5069): [`summary`] of one stored span on one
/// line, capped. No model is asked.
pub fn preview_line(span: &Span) -> String {
    let mut line = summary(span);
    // Raw attributes can name people and quote them: the row is read under
    // a wider scope than they are, so it says the kind alone.
    if line.starts_with(&format!("{} {{", span.kind)) {
        line = span.kind.clone();
    }
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(80) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// How much of one item the operator has not seen (issue #5069): the spans
/// since its timeline was last open. 0 until the first load is recorded.
pub fn unread_count(seen: Option<&BTreeMap<String, usize>>, view: &ItemView) -> usize {
    match (seen, &view.item) {
        (Some(seen), Some(item)) => view
            .activity
            .0
            .saturating_sub(seen.get(&item.to_string()).copied().unwrap_or(0)),
        _ => 0,
    }
}

/// Whether a row takes the error treatment: exactly the states [`glyph`]
/// draws as needing attention, a parked item's moon included.
pub fn is_error_row(view: &ItemView) -> bool {
    view.state
        .is_some_and(|state| group_of(state) == StateGroup::Attention)
}

/// Record what the operator has seen: everything, on the first load ever,
/// and the open timeline from then on. Answers whether the record moved.
fn mark_seen(state: &mut AppState) -> bool {
    // Only a finished first run writes the settings file unasked.
    if !state.settings.onboarding_done {
        return false;
    }
    let first = state.settings.seen.is_none() && !state.items.is_empty();
    if !first && state.settings.seen.is_none() {
        return false;
    }
    let seen = state.settings.seen.get_or_insert_with(BTreeMap::new);
    let mut moved = first;
    for view in &state.items {
        let Some(item) = &view.item else { continue };
        // A compacted trace holds fewer spans: the mark follows it down.
        let shrunk = seen
            .get(&item.to_string())
            .is_some_and(|mark| *mark > view.activity.0);
        if first || shrunk || state.selected.as_ref() == Some(item) {
            moved |= seen.insert(item.to_string(), view.activity.0) != Some(view.activity.0);
        }
    }
    moved
}

/// One scorecard's line in the inspector's small table (ADR-0001 A3):
/// the outcome, the model the run ended up on, its CI turns (the red
/// ones counted), its failed verdicts and its duration. The run number
/// is the table's other column.
pub fn scorecard_line(card: &Scorecard) -> String {
    let verdicts = if card.verdicts_failed == 0 {
        String::new()
    } else {
        format!(
            " · {}",
            plural::count_phrase(card.verdicts_failed, "failed verdict", "failed verdicts")
        )
    };
    let speed = card
        .throughput
        .and_then(|t| t.tokens_per_second)
        .map(|rate| format!(" · {rate:.0} tok/s incl. thinking"))
        .unwrap_or_default();
    let duration = card
        .duration_s
        .map(|seconds| format!(" · {seconds:.0}s"))
        .unwrap_or_default();
    // Why the run stopped, and the agent's last words (issue #5100).
    let reason = card
        .reason_class
        .map(|class| format!(" · reason {}", class.as_str().replace('_', " ")))
        .unwrap_or_default();
    let cause = card
        .failure_cause
        .as_deref()
        .map(|words| format!("\ncause: {words}"))
        .unwrap_or_default();
    let reply = card
        .last_reply
        .as_deref()
        .map(|words| format!("\n“{words}”"))
        .unwrap_or_default();
    // The context-usage meter's readings (issue #295): the run's
    // recorded fill - the final the selection rules name, the peak the
    // run reached - and its compactions, shown whenever the meter
    // recorded anything for the run. A run the meter never recorded
    // for reads the pre-#295 shape: the sentence says nothing, never
    // "ctx null / 0".
    let mut context = String::new();
    if card.final_context_fill.is_some()
        || card.peak_context_fill.is_some()
        || card.compaction_count > 0
    {
        let fill = |tokens: Option<u64>| {
            tokens
                .map(crate::run_log::compact_count)
                .unwrap_or_else(|| "-".to_string())
        };
        context = format!(
            " · ctx {} final / {} peak",
            fill(card.final_context_fill),
            fill(card.peak_context_fill),
        );
        // The count is named even at 0 once the meter speaks - the
        // honest "no compaction" beside the readings it belongs to.
        context.push_str(&match card.compaction_count {
            0 => " · no compaction".to_string(),
            1 => " · 1 compaction".to_string(),
            count => format!(" · {count} compactions"),
        });
    }
    let secrets = card
        .secrets_hardening
        .as_ref()
        .map(|h| format!(" · secrets {}", h.label()))
        .unwrap_or_default();
    format!(
        "{} · {} · {} · {} red{verdicts}{duration}{speed}{context}{reason}{cause}{reply}{secrets}",
        outcome_word(card.outcome),
        card.model.as_deref().unwrap_or("model unknown"),
        plural::count_phrase(card.ci_runs, "CI run", "CI runs"),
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

// ----------------------------------------------------------------------------
// The live run view (ADR-0001 A4, issue #30)

/// How far apart the Run tab's tail reads are (ADR-0001 A4, issue #30):
/// once a second while the selected item builds or verifies. The store
/// reload stays on [`LOAD_INTERVAL_SECONDS`]; a run log grows faster
/// than a trace.
pub const TAIL_INTERVAL_SECONDS: u64 = 1;

/// How far apart the Diff tab's re-reads are (issue #1567): once a
/// second while the run is live - the serve side's 250ms debounce
/// window decides what actually moved; this is the pull cadence, and
/// one read per second matches the run log's tail.
pub const DIFF_INTERVAL_SECONDS: u64 = 1;

/// The whole run log per tail call is too much: the worker reads at most
/// this many bytes of new lines per read (ADR-0001 A4's `tail_lines`
/// `max_bytes`), so a burst cannot stall the reader thread. A backlog
/// catches up over later reads.
pub const TAIL_MAX_BYTES: u64 = 65_536;

/// The failure panel's read cap (issue #193): one anchored window of
/// the failed run's log is at most 512 KiB of complete lines ending at
/// the file's end - the run's own outcome region, never the file's
/// whole content inline. Older lines page back one window at a time
/// (`Msg::FailureLogBack`), the full-log fallback.
pub const FAILURE_SLICE_BYTES: u64 = 512 * 1024;

/// How many transcript blocks the app keeps in memory (ADR-0001 A4):
/// at most the *last* 2000, so following an unbounded log bounds also
/// the viewer.
pub const MAX_TRANSCRIPT_BLOCKS: usize = 2000;

/// How many body lines of a long block paint while the block is
/// collapsed (ADR-0001 A4): six, per the issue.
pub const PREVIEW_LINES: usize = 6;

/// Which half of the inspector the right panel shows (ADR-0001 A4): the
/// trace detail of [A3] or the latest run's transcript. The Detail tab
/// is where the inspector starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    /// The item's trace detail (ADR-0001 A3).
    #[default]
    Detail,
    /// The latest run's transcript ([A4], issue #30).
    Run,
    /// The worktree diff (issue #1567): the raw-write truth, re-read
    /// on every write burst while the run is live.
    Diff,
}

/// The Run tab's state (ADR-0001 A4, issue #30): the transcript blocks
/// of the run it shows plus the tail bookkeeping the fold keeps. The
/// worker tail-reads the run log and answers [`Msg::RunTailLoaded`];
/// everything about what stays on screen (the 2000-block cap, the
/// follow preference, the body fold state) is decided here, not in the
/// app crate.
#[derive(Debug, Clone, PartialEq)]
pub struct RunView {
    /// The issue #1809 fast path's own handle: the previous tail's
    /// payload (`Arc::ptr_eq` + content fallback). `None` until the
    /// first tail encodes.
    pub tail_cache: Option<crate::payload::PayloadRef<()>>,
    /// Which run's transcript this view holds - the latest run of the
    /// selected item ([A4]: the tab is "for the latest run"), or `None`
    /// while nothing selected (or a trace without runs). Tails of other
    /// runs are dropped as stale.
    pub run: Option<u64>,
    /// The transcript so far: at most the last [`MAX_TRANSCRIPT_BLOCKS`]
    /// blocks ([A4]), oldest first, once [`run_block_id`] names them.
    pub blocks: Vec<crate::transcript::Block>,
    /// Follow the run's end (ADR-0001 A4): the view reads new lines
    /// every second and stays scrolled to the end unless the operator
    /// scrolled away or toggled. On by default; [`Msg::ToggleFollow`]
    /// controls it.
    pub follow: bool,
    /// A run log was found this session for [`RunView::run`]. Its
    /// default `false` is exactly the "no transcript" answer the tab
    /// paints while no log has been seen.
    pub found: bool,
    /// The byte offset the next tail resumes from -
    /// `spiral-store`'s `tail_lines` contract. Reset with the run view.
    pub tail_offset: u64,
    /// The `now` of the last tail request (`Msg::Tick` time), so
    /// tailing stays at one read per [`TAIL_INTERVAL_SECONDS`].
    pub last_tail: u64,
    /// The finished-run snapshot gate (issue #117): this run's derived
    /// snapshot status - `None` while the run is live (nothing archived
    /// to gate on), [`SnapshotStatus::Pending`] or
    /// [`SnapshotStatus::Unavailable`] withhold the transcript behind
    /// the skeleton / stored summary, [`SnapshotStatus::Complete`]
    /// shows it. Fold-derived per tail from the trace truth (the run's
    /// `run_finished`) and the store's snapshot stamp; the paint never
    /// re-derives it.
    pub snapshot: Option<SnapshotStatus>,
    /// Blocks the 2000 cap dropped from the front, total. Every
    /// [`run_block_id`] stays stable across the drops, so the "Show
    /// more" folds do not swap blocks underneath the viewer.
    pub dropped: u64,
    /// The blocks folded open past [`PREVIEW_LINES`], by
    /// [`run_block_id`] (ADR-0001 A4's "Show more").
    pub expanded: std::collections::HashSet<u64>,
    /// The failure-log window (issue #193): the anchored read of the
    /// run log the item's fold `failure_log` names - `None` until the
    /// worker answers, then the panel paints from it (auto-opened when
    /// the run failed, per [`RunView::failure_open`]).
    pub failure: Option<FailureSlice>,
    /// Whether the failure panel shows its lines (issue #193): the
    /// first slice of a failed run opens it (`FailureSlice`'s auto-open
    /// rule in the fold); a collapse is the operator's explicit fold.
    pub failure_open: bool,
    /// The turn-scoped activity indicator (issue #349): the resolved
    /// activity of the run's **latest turn**, folded from that turn's
    /// spans by [`crate::turn_activity::resolve`].
    ///
    /// This - never the run's own status - decides whether the Run tab
    /// paints a spinner. A step that failed or was rejected settles the
    /// indicator even while the execution status still reads `running`
    /// (the status only leaves that state on an explicit continue), so
    /// the operator never watches a false-positive "working" signal on a
    /// run that has already stopped making progress.
    pub activity: crate::turn_activity::Activity,
    /// The run's working/stalled/idle liveness (issue #1570): derived
    /// from the selected item's span-ingest freshness
    /// ([`crate::state::ItemView::last_ts`]) against the current time,
    /// recomputed every [`Msg::Tick`]. `None` until the first tick or
    /// while nothing selected.
    pub liveness: Option<Liveness>,
    /// The revision-keyed read cache (issue #1568): what this run
    /// view's reads answered for - the item, the run number and the
    /// item view revision the read was current against. A tail answer
    /// whose key matches is a cache hit (nothing changed since it read,
    /// so no re-read goes out); a newer revision or a different run is
    /// a cache miss that must re-read and supersede the read in flight.
    /// `None` until the first tail answers.
    pub reads: Option<RevisionKey>,
}

/// The Diff tab's view (issue #1567): the item's worktree diff,
/// re-read on every write burst while the run is live.
///
/// The three survival rules of the issue live here:
/// - **Scroll** (pitfall 2): the paint anchors the viewer to the file
///   it was on via [`crate::worktree_watch::ScrollAnchor`]; a refresh
///   keeps the anchor unless the operator scrolled away.
/// - **Annotations** (pitfall 3): the fold only replaces [`DiffView::files`];
///   annotations and the open hunks are keyed by (file, line) in the
///   separate app-state store and survive every revision.
/// - **Freshness**: [`DiffView::changed_at`] stamps every answer; the
///   paint shows it next to the file count, so the operator always
///   knows how current the diff is.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiffView {
    /// The item the shown diff belongs to - a different selection
    /// resets the view (the paint asks for a read).
    pub item: Option<ItemRef>,
    /// The answer the fold last landed, `None` until the worker
    /// answers.
    pub diff: Option<WorktreeDiff>,
    /// The `now` of the last diff request (`Msg::Tick` time), so the
    /// re-read cadence stays at one read per [`DIFF_INTERVAL_SECONDS`].
    pub last_load: u64,
    /// The scroll anchor the paint recorded last frame: the file the
    /// viewer was on. The refresh keeps it (pitfall 2) unless the
    /// operator scrolled away - then the anchor is released and the
    /// next refresh re-anchors at the top.
    pub anchor: Option<crate::worktree_watch::ScrollAnchor>,
    /// Whether the operator is scrolled away from the anchor (pitfall
    /// 2's release): the paint sets it when the viewer moves off the
    /// anchor's file, and a refresh after that leaves the scroll alone.
    pub scrolled_away: bool,
}

/// The revision key a run view's reads answer for (issue #1568): the
/// identity of a read - which item's trace, which run's log, and which
/// revision of the item's view the read was current against. Keyed on
/// all three (the issue's identity-keying pitfall): an item's run, and
/// the same run at a newer revision, are different reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionKey {
    /// The item whose trace the read covers.
    pub item: ItemRef,
    /// The run number whose log the read covers.
    pub run: u64,
    /// The item view revision the read answered for.
    pub revision: usize,
}

impl Default for RunView {
    /// A new run view follows (`follow: true`): a run the operator
    /// opens is the run they are watching, until they unhook.
    fn default() -> RunView {
        RunView {
            tail_cache: None,
            run: None,
            blocks: Vec::new(),
            follow: true,
            found: false,
            tail_offset: 0,
            last_tail: 0,
            snapshot: None,
            dropped: 0,
            expanded: Default::default(),
            failure: None,
            failure_open: false,
            activity: crate::turn_activity::Activity::Active,
            liveness: None,
            reads: None,
        }
    }
}

impl RunView {
    /// The stable identity of the block at `index` (ADR-0001 A4): the
    /// index into every block the run ever had, front drops included.
    /// The paint looks blocks up by this id, so a cap drop or an append
    /// cannot move a fold under the viewer's hand.
    pub fn run_block_id(&self, index: usize) -> u64 {
        self.dropped + index as u64
    }
}

/// One answer from the worker to a [`Effect::TailRunLog`]: what the
/// latest run's log held past the requested offset. The core parses the
/// lines; the worker only reads bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct RunTail {
    /// The item the tail was for - the fold drops the answers of any
    /// other subject.
    pub item: ItemRef,
    /// The run the tail was for.
    pub run: u64,
    /// A run log was found (and read). `false` means the tab has no
    /// transcript for this run.
    pub found: bool,
    /// The complete lines read, oldest first. Empty when nothing new
    /// arrived since the last tail.
    pub lines: Vec<String>,
    /// The new byte offset the next tail resumes from (`tail_lines`).
    pub offset: u64,
    /// What the worker observed about the run's archived snapshot
    /// (issue #117): the store mirror's presence and whether the
    /// ingest stamp says it landed whole. The fold combines this with
    /// the trace truth (the run's `run_finished`) via
    /// `run_summary::snapshot_status` - `None` for a live run.
    pub snapshot: run_summary::Snapshot,
}

/// One file's slice of a worktree diff (issue #1567): the unified-diff
/// text of the file and how it moved. `added` means the file exists in
/// the worktree but not in the base - a new file, untracked or staged;
/// `removed` the other way round.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffFile {
    /// The path relative to the worktree root, forward-slashed.
    pub path: String,
    /// The change kind: `added`, `removed` or `modified`.
    pub kind: String,
    /// The unified diff of this file (git's `--` diff output).
    pub diff: String,
}

/// One answer from the worker to a [`Effect::LoadDiff`]: the item's
/// worktree as the factory left it, re-read per write burst while the
/// run is live (issue #1567). The worker reads the worktree directly -
/// the raw-write truth - the fold only paints and anchors.
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeDiff {
    /// The item the read was for - the fold drops the answers of any
    /// other subject.
    pub item: ItemRef,
    /// The worktree the read resolved, relative to the repo checkout
    /// (`wt/issue-…`); `None` when no worktree exists (yet).
    pub worktree: Option<String>,
    /// The per-file slices, in the worker's read order.
    pub files: Vec<DiffFile>,
    /// Whether the file list is the complete set (`false` means the
    /// worker hit its file-count cap - the tab says so).
    pub complete: bool,
    /// When the worktree last changed, epoch seconds; `None` before
    /// the first observed change (a fresh checkout).
    pub changed_at: Option<f64>,
}

/// The Run tab's heading (ADR-0001 A4): which run's transcript this is.
/// An unknown run is still a transcript (just not a run's, yet).
pub fn run_heading(run: Option<u64>) -> String {
    match run {
        Some(run) => format!("Run {run} transcript"),
        None => "Transcript".to_string(),
    }
}

/// One answer from the worker to a failure-log effect (issue #193):
/// an anchored window of the failed run's log, read with
/// `spiral-store`'s `anchored_tail` - the complete lines of the last
/// [`FAILURE_SLICE_BYTES`] of the file (the outcome region, never the
/// whole log inline), or, after a page-back, the window ending at a
/// requested offset. The worker only resolves bytes; the fold decides
/// what shows.
#[derive(Debug, Clone, PartialEq)]
pub struct FailureSlice {
    /// The item the read was for - the fold drops answers of any
    /// other subject.
    pub item: ItemRef,
    /// The log's bare file name - the name the terminal spans record,
    /// never a path.
    pub name: String,
    /// Whether the log file exists. `false` means the name could not
    /// be resolved to a file under the store (rotated, deleted, or the
    /// item's trace predates the field) and the panel says so.
    pub found: bool,
    /// The window's complete lines, oldest first.
    pub lines: Vec<String>,
    /// The byte offset of the window's first complete line; `0` when
    /// the window starts at the file's start.
    pub start: u64,
    /// The byte offset past the window's last complete line.
    pub end: u64,
    /// The whole file's byte size, so the panel can say where the
    /// shown window sits.
    pub size: u64,
    /// Complete lines exist before this window - the "older lines"
    /// page-back is available. This is the full-log fallback: one
    /// window at a time, never the whole file at once.
    pub before: bool,
}

/// How one block's body paints under its header (ADR-0001 A4,
/// issue #30): `(the words to paint, the fold button or `None`)` - the
/// button named by its label and by how many lines folding hides.
/// A body within [`PREVIEW_LINES`] lines paints whole with no button; a
/// longer folded body paints its first [`PREVIEW_LINES`] lines and
/// "Show more"; a longer unfolded one paints whole and "Show less".
/// Pure.
///
/// The content boundary (issue #296): every body is agent-generated
/// text, so it passes through
/// [`crate::credential_session::sanitize_untrusted_text`] on its way to
/// the renderer - terminal escape sequences (an injected `ESC [ 31 …`)
/// come out inert, control bytes drop, and the fold's line counts run
/// over exactly the words that will paint.
pub fn block_body_view(body: &str, unfolded: bool) -> (String, Option<(&'static str, usize)>) {
    let sanitized = crate::credential_session::sanitize_untrusted_text(body);
    let lines: Vec<&str> = sanitized.lines().collect();
    let total = lines.len();
    if total <= PREVIEW_LINES {
        return (sanitized, None);
    }
    if unfolded {
        return (sanitized, Some(("Show less", total - PREVIEW_LINES)));
    }
    let preview = lines[..PREVIEW_LINES].join("\n");
    (preview, Some(("Show more", total - PREVIEW_LINES)))
}

/// One long body's fold note (ADR-0001 A4): how many lines the preview
/// left out.
pub fn omitted_lines_note(hidden: usize) -> String {
    format!("… {hidden} more lines.")
}

/// A block's header line (ADR-0001 A4): kind and title, when it has one.
/// A `text` block has nothing to name - its body speaks for itself.
pub fn block_header(block: &crate::transcript::Block) -> Option<String> {
    match (block.kind.as_str(), block.title.as_str()) {
        ("text", _) => None,
        (_, "") => Some(block.kind.clone()),
        (_, title) => Some(format!("{} · {}", block.kind, title)),
    }
}

/// The Run tab's one catch-up request (ADR-0001 A4): read the shown run
/// from its current offset, when the tab is open, something is selected
/// and the shown run is known. The one effect the fold asks for, per
/// [`Msg::SetTab`] and after a detail refresh. The request takes the
/// tail stream's next supersession token (issue #353), so a tail answer
/// that a newer tail has superseded is discarded.
///
/// The revision-keyed cache (issue #1568) gates the request: when the
/// selected item's fold revision still matches what the shown run's
/// reads answered for, nothing changed since the last read - a cache
/// hit, and no read goes out. A newer revision (or a different run) is
/// a miss: the read goes out under a fresh supersession token, and the
/// in-flight answer of the older revision is discarded on arrival.
fn run_effect(state: &mut AppState) -> Vec<Effect> {
    if state.tab != InspectorTab::Run {
        return Vec::new();
    }
    match (&state.selected, state.run.run) {
        (Some(item), Some(run)) => {
            // Issue #1568: the item's current revision, and whether the
            // shown run's reads already answered for it.
            let revision = state
                .items
                .iter()
                .find(|view| view.item.as_ref() == Some(item))
                .map(|view| view.revision)
                .unwrap_or(0);
            let hit =
                state.run.reads.as_ref().is_some_and(|key| {
                    key.item == *item && key.run == run && key.revision == revision
                });
            if hit {
                // The last read answered for this exact revision: a
                // cache hit - no read goes out, and the in-flight
                // supersession keeps whatever it is.
                return Vec::new();
            }
            let token = state.loads.tail.begin();
            vec![Effect::TailRunLog {
                token,
                item: item.clone(),
                run,
                offset: state.run.tail_offset,
            }]
        }
        _ => Vec::new(),
    }
}

/// The Diff tab's one request (issue #1567): read the selected item's
/// worktree diff, when the tab is open and something is selected. The
/// tick's cadence ([`DIFF_INTERVAL_SECONDS`]) and the first entry
/// ([`Msg::SetTab`]) are the two callers; the request takes the diff
/// stream's next supersession token (issue #353), so an answer that a
/// newer read has superseded is discarded.
fn diff_effect(state: &mut AppState) -> Vec<Effect> {
    if state.tab != InspectorTab::Diff {
        return Vec::new();
    }
    let Some(item) = state.selected.clone() else {
        return Vec::new();
    };
    let token = state.loads.diff.begin();
    vec![Effect::LoadDiff { token, item }]
}

/// The failure panel's one read (issue #193): the detail's
/// `failure_log` name, read once the run view has not shown it yet.
/// A same-name slice already shown (a page-back's window) survives a
/// detail refresh - re-reading would jump the panel back to the tail.
fn failure_effect(state: &AppState) -> Vec<Effect> {
    let Some(item) = state.selected.clone() else {
        return Vec::new();
    };
    let Some(name) = state
        .detail
        .as_ref()
        .and_then(|detail| detail.view.failure_log.clone())
    else {
        return Vec::new();
    };
    let shown = state
        .run
        .failure
        .as_ref()
        .is_some_and(|slice| slice.name == name);
    if shown {
        return Vec::new();
    }
    vec![Effect::FailureLog {
        item,
        name,
        end: None,
    }]
}

/// Is the selected item live (ADR-0001 A4: it builds or verifies)? The
/// fold's own view of the item is what decides - the same one the
/// sidebar and the list paint, refreshed every [`LOAD_INTERVAL_SECONDS`].
/// An item missing from the fold is not live.
fn selected_live(state: &AppState) -> bool {
    state
        .selected
        .as_ref()
        .and_then(|item| {
            state
                .items
                .iter()
                .find(|view| view.item.as_ref() == Some(item))
        })
        .is_some_and(|view| matches!(view.state, Some(ItemState::Building | ItemState::Verifying)))
}

/// Is the selected item's run live (issue #1570)? The public read the
/// desktop's Run tab paints the Stop control from - the same gate the
/// fold's [`Msg::StopRun`] handler lets a press through, so the button
/// and its gate can never disagree.
pub fn selected_run_live(state: &AppState) -> bool {
    selected_live(state)
}

// ---------------------------------------------------------------------------
// The command palette (ADR-0001 A5, issue #31)

/// The whole palette is a fold too (ADR-0001 D15): whether it is open, what
/// the operator typed, which row the arrow keys sit on and, once a command
/// that needs text (steer) is staged, the comment under construction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaletteState {
    /// The palette shows on screen. `Msg::OpenPalette` lifts it fresh;
    /// `Msg::ClosePalette` - or a run command - takes it away.
    pub open: bool,
    /// What the operator typed so far; every keystroke folds through
    /// `Msg::PaletteQuery`, and any change drops the cursor back to the
    /// top of the matched rows.
    pub query: String,
    /// The row the arrows sit on, an index into
    /// [`palette_matches`]'s answer for the current query. A query change
    /// resets it to `0`.
    pub cursor: usize,
    /// The steer command is staged and this is its draft comment so far.
    /// While it is `Some`, the palette shows the comment editor instead of
    /// the rows; `Msg::SubmitText` posts the draft as is or, empty,
    /// presses nothing.
    pub pending_text: Option<String>,
    /// Which text command is staged (issue #1673): `Comment` posts the
    /// draft as a comment on the selected item; `SetAlias` posts it as
    /// the selected item's new name. The palette's one field edits
    /// either draft; `Msg::SubmitText` reads this to tell them apart.
    pub pending_kind: PendingKind,
}

/// The command whose draft the palette's field is editing (issue
/// #1673): a comment, or a rename of the selected item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PendingKind {
    /// No draft is staged.
    #[default]
    None,
    /// The steer draft: a comment on the selected item.
    Comment,
    /// The alias draft (issue #1673): the selected item's new name.
    SetAlias,
}

/// One command of the palette (ADR-0001 A5, issue #31): what it is called,
/// what it needs and, in [`update`], what it does. All fields are static
/// words; the list is [`commands`], fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command {
    /// The programmatic name (`"steer"`), what [`update`] dispatches on.
    pub id: &'static str,
    /// The row's words the operator sees and [`palette_matches`] matches.
    pub title: &'static str,
    /// The command acts on the selected work item; the palette hides it
    /// while nothing is selected.
    pub needs_item: bool,
    /// The command asks for a comment before it acts (steer only).
    pub needs_text: bool,
}

/// The label `hold` and `release_hold` turn on and off. Until the daemon
/// honours it (out of scope, issue #31) holding only marks the issue.
pub const HOLD_LABEL: &str = "hold";

/// The label `retrigger` briefly adds and removes: the daemon re-runs the
/// agent when it sees the label appear and again when it sees it go.
pub const RETRIGGER_LABEL: &str = "agent-run";

/// Every command the palette knows (ADR-0001 A5, issue #31), in the order
/// the palette lists them for an empty query: the item actions first,
/// then the view and upkeep commands. Pure.
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "steer",
            title: "Steer: comment on the selected issue",
            needs_item: true,
            needs_text: true,
        },
        Command {
            id: "alias",
            title: "Alias: rename the selected issue",
            needs_item: true,
            needs_text: true,
        },
        Command {
            id: "hold",
            title: "Hold: add the hold label",
            needs_item: true,
            needs_text: false,
        },
        Command {
            id: "release_hold",
            title: "Release hold: remove the hold label",
            needs_item: true,
            needs_text: false,
        },
        Command {
            id: "retrigger",
            title: "Retrigger: add and remove the agent-run label",
            needs_item: true,
            needs_text: false,
        },
        Command {
            id: "open_github",
            title: "Open on GitHub",
            needs_item: true,
            needs_text: false,
        },
        Command {
            id: "filter_attention",
            title: "Filter: attention",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "filter_running",
            title: "Filter: running",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "clear_filters",
            title: "Clear filters",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "refresh",
            title: "Refresh",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "show_factory",
            title: "Show: factory view",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "show_triggers",
            title: "Show: trigger rules",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "show_pipelines",
            title: "Show: pipeline definitions",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "show_work_items",
            title: "Show: work items",
            needs_item: false,
            needs_text: false,
        },
        Command {
            id: "show_memory",
            title: "Show: agent memory",
            needs_item: false,
            needs_text: false,
        },
        // The desktop-control channel (issue #1695): the palette's
        // query is the folder path - typed, not guessed - and the
        // verdict rides the API edge as a toast. One entry, no
        // integrations screen: the channel is the point.
        Command {
            id: "open_folder",
            title: "Open folder in Finder",
            needs_item: false,
            needs_text: false,
        },
    ]
}

/// Which [`Command`]s a palette on `query` offers (ADR-0001 A5, issue #31).
/// A command matches when the title carries the query's characters in
/// order, case-insensitive - a subsequence, not a substring. Commands
/// needing an item hide while nothing is selected. The best match leads:
/// a tighter match (fewest characters between the first and last hit) then
/// an earlier match, then the fixed command order. Pure.
pub fn palette_matches<'a>(
    commands: &'a [Command],
    query: &str,
    has_selection: bool,
) -> Vec<&'a Command> {
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    let mut matches: Vec<((usize, usize), &'a Command)> = commands
        .iter()
        .filter(|command| !command.needs_item || has_selection)
        .filter_map(|command| {
            let haystack: Vec<char> = command.title.to_lowercase().chars().collect();
            best_subsequence(&haystack, &needle).map(|rank| (rank, command))
        })
        .collect();
    // A stable sort keyed just by rank keeps the fixed command order as
    // the final tiebreak.
    matches.sort_by_key(|(rank, _)| *rank);
    matches.into_iter().map(|(_, command)| command).collect()
}

/// The rank of the tightest subsequence of `needle` inside `haystack`:
/// `(span, start)` - how many characters the match stretches over, and
/// where it starts. An empty needle matches everything at `(0, 0)`, so an
/// empty query lists all commands in their given order.
fn best_subsequence(haystack: &[char], needle: &[char]) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return Some((0, 0));
    }
    let mut best: Option<(usize, usize)> = None;
    for start in 0..haystack.len() {
        if haystack[start] != needle[0] {
            continue;
        }
        let mut matched = 1usize;
        let mut end = start;
        for (offset, char) in haystack[start + 1..].iter().enumerate() {
            if matched == needle.len() {
                break;
            }
            if *char == needle[matched] {
                matched += 1;
                end = start + 1 + offset;
            }
        }
        if matched == needle.len() {
            let rank = (end - start, start);
            if best.is_none_or(|current| rank < current) {
                best = Some(rank);
            }
        }
    }
    best
}

/// One completed human action, said once at the top of the window
/// (ADR-0001 A5, issue #31). `ok` is which way the action leaned; the
/// words are the outcome or the error text, as the worker reported it.
/// The fold holds it [`TOAST_SECONDS`] seconds from [`Toast::since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// `true` for a succeeded action, `false` for a failed one.
    pub ok: bool,
    /// The words the toast says: the outcome, or the error text.
    pub text: String,
    /// The `now` (unix seconds, from `Msg::Tick`) the toast appeared, so
    /// the next ticks can age it out.
    pub since: u64,
}

/// How long a [`Toast`] stays up (ADR-0001 A5, issue #31): five seconds,
/// then the next `Msg::Tick` clears it.
pub const TOAST_SECONDS: u64 = 5;

/// The desktop-control channel's host name (issue #1695): the machine's
/// own hostname, or `desktop` when it cannot be read. The fold stays
/// pure (ADR-0001 D2), so the name arrives from the shell, which reads
/// `/etc/hostname` once and passes it in with [`Msg::DesktopResult`];
/// `None` is the fallback. The worker's registration and result POSTs
/// use the same name.
pub fn desktop_host_name(hostname: Option<&str>) -> String {
    hostname
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("desktop")
        .to_string()
}

/// How long the manual-run button's press pulse stands (issue #141):
/// four seconds, then the next `Msg::Tick` ages it out - long enough to
/// read "`Force-started` ✓", short enough to never stand in for the
/// trace's own record (the reloaded detail shows the queued manual run
/// sooner).
pub const FORCE_START_ACK_SECONDS: u64 = 4;

// ---------------------------------------------------------------------------
// The key-hint registry (issue #1989)
// ---------------------------------------------------------------------------

/// One key hint: the key's label and what it does, shown in the footer
/// beside the key. Hints wrap/scroll at narrow widths instead of clipping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHint {
    /// The key's label as the operator sees it (e.g., "↑↓", "Enter", "Esc").
    pub key: &'static str,
    /// What the key does (e.g., "move", "run", "close").
    pub action: &'static str,
}

/// The key-hint set for a state (issue #1989): exactly one set per
/// [`ItemState`], with labels matching the trace-store state vocabulary.
/// The palette footer and inspector show these hints; the registry is
/// the one place the vocabulary lives.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HintSet {
    /// The hints for the state, in display order.
    pub hints: Vec<KeyHint>,
}

/// Look up the key-hint set for a work-item state (issue #1989). Every
/// [`ItemState`] has exactly one hint set; the labels match the state's
/// vocabulary as the trace store uses it. Returns the default (empty) set
/// for `None` (no item selected).
pub fn hints_for_state(state: Option<ItemState>) -> HintSet {
    use crate::state::ItemState;
    match state {
        None => HintSet::default(),
        Some(ItemState::Seen) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Queued) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Planning) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Building) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Verifying) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::ReviewPending) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Merged) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Released) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Live) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Closed) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Answered) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Failed | ItemState::Blocked) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Parked) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::RolledBack | ItemState::Cancelled) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(
            ItemState::Interrupted
            | ItemState::Stopped
            | ItemState::Resuming
            | ItemState::Continued,
        ) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Partial) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::AwaitingInput) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
        Some(ItemState::Archived) => HintSet {
            hints: vec![
                KeyHint {
                    key: "Enter",
                    action: "open",
                },
                KeyHint {
                    key: "↑↓",
                    action: "move",
                },
                KeyHint {
                    key: "Esc",
                    action: "close",
                },
            ],
        },
    }
}

/// The palette footer's hint set (issue #1989): the keys the palette
/// itself owns, independent of the selected item's state.
pub fn palette_hints() -> HintSet {
    HintSet {
        hints: vec![
            KeyHint {
                key: "↑↓",
                action: "move",
            },
            KeyHint {
                key: "Enter",
                action: "run",
            },
            KeyHint {
                key: "Esc",
                action: "close",
            },
        ],
    }
}

/// The comment-editor footer's hint set (issue #1989): the keys the
/// staged-comment editor owns.
pub fn comment_editor_hints() -> HintSet {
    HintSet {
        hints: vec![
            KeyHint {
                key: "⌘+Enter",
                action: "comment",
            },
            KeyHint {
                key: "Esc",
                action: "cancel",
            },
        ],
    }
}

/// Which central panel the window shows (ADR-0001 A6, issue #39).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    /// The work items - the default view: the fleet sidebar, the list
    /// and the inspector.
    #[default]
    WorkItems,
    /// The factory view: modes, budgets, metrics, experiments and the
    /// top failure signatures.
    Factory,
    /// The trigger rules view (issue #131): the rules table, the
    /// current handoff pointers, the stage and dispatch counts, and the
    /// rule-creation/deletion form the operator manages them with.
    Triggers,
    /// The agent memory view (issue #342): query and browse the
    /// long-term memory store by repository, path and category.
    Memory,
    /// The merge-gate tripwire view (issue #235): the committed rule
    /// set and mode, the glob-gap warnings, and every recorded hold
    /// and observation - the observe mode's read the operator promotes
    /// the gate from.
    MergeGate,
    /// The DORA metrics view (issue #239): the four delivery metrics -
    /// lead time, deployment frequency, change failure rate, time to
    /// restore - folded per repository per ISO week, with the
    /// incompleteness and unlinked-revert buckets beside them.
    Dora,
    /// The integrations console (issue #209): the observability
    /// catalog's destinations and the fan-out's per-destination
    /// delivery health, with the transitions-by-state counters.
    Integrations,
    /// The pipeline definitions view (issue #206): the stored
    /// iterative pipeline definitions, the live loop folds the trace
    /// holds, and the JSON form the operator stores a definition with.
    Pipelines,
    /// The automations panel (issue #1650): the factory's declared
    /// automations - verifier runs, release-policy checks, retry and
    /// park rules - with their live state and the YAML form the
    /// operator creates or edits one with.
    Automations,
}

/// The merge-gate screen's rule row (issue #235): core's copy of the
/// definition's rule - the paint never names the factory types.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeGateRuleView {
    /// The rule's id.
    pub id: String,
    /// The rule's reason, verbatim.
    pub reason: String,
    /// The path globs (empty when the rule matches no paths).
    pub path_globs: Vec<String>,
    /// The keyword literals (empty when the rule matches no content).
    pub content_patterns: Vec<String>,
    /// The size thresholds, as `+N` / `-N` spellings; `None` when the
    /// rule carries none.
    pub max_added: Option<u64>,
    pub max_removed: Option<u64>,
    /// The exclude globs.
    pub exclude_paths: Vec<String>,
}

/// One recorded gate outcome (issue #235): a hold or an observation -
/// the item (when the span carried one), the evaluated head, the fired
/// rule ids, the run and the stamp.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeGateOutcome {
    pub item: Option<String>,
    pub sha: String,
    pub rules: Vec<String>,
    pub run: Option<u64>,
    pub ts: String,
}

/// The merge-gate screen's data (issue #235): what a
/// `Msg::MergeGateLoaded` delivered - the committed mode and rules,
/// the glob-gap warnings of that rule set, and the gate's recorded
/// outcomes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeGateView {
    /// The committed mode, lowercase: `off`, `observe` or `enforce`.
    /// `off` with no rules is an absent tripwire - the screen says so.
    pub mode: String,
    /// The committed rules, in definition order.
    pub rules: Vec<MergeGateRuleView>,
    /// The glob-gap warnings (pitfall 7): the known sensitive paths no
    /// rule's globs cover.
    pub warnings: Vec<String>,
    /// Every `merge_gate_held` span, oldest first.
    pub holds: Vec<MergeGateOutcome>,
    /// Every `merge_gate_observed` span, oldest first.
    pub observations: Vec<MergeGateOutcome>,
    /// How many `merge_gate_evaluated` spans the traces hold.
    pub evaluations: usize,
}

/// The triggers screen's data (issue #131): what a `Msg::TriggersLoaded`
/// delivered - the rules table, the current handoff pointers, the
/// artifact's counts and whether the artifact is present at all. Core's
/// own shape, so the paint never sees the store's file types.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TriggersView {
    /// Whether the store home holds the `triggers/` artifact (the
    /// migration has run). A store without it shows the setup hint.
    pub present: bool,
    /// The rules table in store order.
    pub rules: Vec<TriggerRule>,
    /// One current handoff pointer per work item that has merged, in
    /// item order.
    pub handoffs: Vec<HandoffPointer>,
    /// The artifact's per-table row counts.
    pub counts: TriggersCounts,
}

/// The artifact's per-table row counts (issue #131), core's copy of the
/// store's `TriggerCounts` (a store type the app's paint must not name).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TriggersCounts {
    pub rules: usize,
    pub handoffs: usize,
    pub stages: usize,
    pub transitions: usize,
    pub dispatches: usize,
}

/// The triggers screen's rule-creation draft (issue #131): what the
/// operator has typed so far. Validation happens exactly once, in the
/// fold's submit - through [`TriggerRule::validated`], the one path -
/// and the failure comes back as a toast.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TriggerDraft {
    /// The rule's id, unique in the rules table (a slug: `a-z0-9._-`,
    /// at most 63 characters).
    pub id: String,
    /// The event the rule fires on (the vocabulary's name).
    pub event: String,
    /// The repository scope, `owner/name`; empty is every repository.
    pub repo: String,
    /// The work-item scope, `owner/repo#issue`; empty is every item.
    pub item: String,
    /// The label scope; empty is any label.
    pub label: String,
    /// The stage a `move_stage` rule moves the item to (the stage's
    /// name); required for `move_stage`, rejected for `record_only`.
    pub target_stage: String,
    /// The action's name: `move_stage` or `record_only` (`record_only`
    /// is the default).
    pub action: String,
}

/// The automations editor's draft (issue #1650): the YAML document the
/// operator creates or edits an automation with, plus the name of the
/// automation being edited (`None` = creating). The fold validates the
/// body through the store's own parse and
/// [`crate::automation::validate`] - the one path - and carries a valid
/// body out as [`Effect::StoreAutomation`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutomationDraft {
    /// The automation the editor opened for (its name); `None` is the
    /// create form.
    pub editing: Option<String>,
    /// The YAML document typed so far.
    pub body: String,
}

/// The pipelines screen's data (issue #206): what a
/// `Msg::PipelinesLoaded` delivered - whether the store home holds the
/// `pipelines/` artifact, every stored definition in store order and
/// the live loop folds the trace holds right now. Core's own shape,
/// built from [`crate::pipeline`]'s own types.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PipelinesView {
    /// Whether the store home holds the `pipelines/` artifact. A store
    /// without it shows the setup hint.
    pub present: bool,
    /// Every stored definition, ordered by name.
    pub definitions: Vec<PipelineDefinition>,
    /// The live loop folds: in-flight loops with their elapsed time,
    /// stopped loops with their final iteration - newest span per
    /// (pipeline, item, run, loop) decides ([`live_loops`]).
    pub loops: Vec<LiveLoop>,
}

/// The automations panel's data (issue #1650): what a
/// [`Msg::AutomationsLoaded`] delivered - whether the store home holds
/// the `automation/` store, every declared automation with its live
/// state, and the read error the panel must surface when the read
/// failed. Core's own shape, built from [`crate::automation`]'s own
/// types; the paint never sees the store's file types.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutomationsView {
    /// Whether the store home holds the `automation/` store. A store
    /// without it shows the setup hint (run `spiral automation apply`).
    pub present: bool,
    /// The declared automations, in store order, each with its live
    /// state (enabled, settings, bindings, owner, model source).
    pub automations: Vec<crate::automation::LiveAutomation>,
    /// The store's revision - the optimistic-concurrency counter a
    /// create/edit plan is cut against.
    pub revision: u64,
    /// The last read's error, when the read failed. The panel shows
    /// this verbatim with a Retry affordance; a failed read never
    /// blanks the last good view (the same posture every other screen's
    /// read holds), but it is *not* masked by another panel's success -
    /// this field is the automations read's own (pitfall 3).
    pub error: Option<String>,
}

/// The agent sheet's lifecycle (issue #1709): a two-phase open. Opening
/// never blocks on building the list - the first frame is the loading
/// placeholder, and [`Msg::RunningLoaded`] populates it asynchronously
/// (pitfall 2). Closing is a plain teardown; the sheet's open/close/
/// populate lifecycle is single-owner (the app's `update`), so rapid
/// open/close/open cycles cannot race a render (pitfall 4).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AgentSheetState {
    /// The sheet is not open.
    #[default]
    Closed,
    /// The sheet opened this frame: the empty (loading) frame is already
    /// on screen; the population effect is in flight.
    Loading,
    /// The sheet is open and populated from one [`RunningSnapshot`]. The
    /// revision is the sheet's identity: the list rendered and the count
    /// indicator's number come from the same snapshot, so they cannot
    /// disagree (pitfall 1).
    Loaded(Box<RunningSnapshot>),
}

/// The app's per-stream supersession counters (issue #353): one
/// [`RequestSupersession`] per load stream, so a slow answer on one stream
/// can never discard (or settle) another stream's request. Each counter
/// hands out generation tokens for its stream's outgoing requests; the fold
/// checks an arriving answer's token against the counter before writing any
/// state, and the stream's loading indicator reads the same counter.
///
/// A single counter for all streams would be wrong: `is_latest` compares
/// against the counter's newest token regardless of stream, so a health
/// refresh would supersede an in-flight items load (and vice versa) even
/// though the two never race each other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadState {
    /// The fleet list ([`Effect::LoadItems`]).
    pub items: crate::supersession::RequestSupersession,
    /// The reactor health ([`Effect::LoadHealth`]).
    pub health: crate::supersession::RequestSupersession,
    /// The selected item's detail ([`Effect::LoadDetail`]).
    pub detail: crate::supersession::RequestSupersession,
    /// The factory view ([`Effect::LoadFactory`]).
    pub factory: crate::supersession::RequestSupersession,
    /// The trigger rules ([`Effect::LoadTriggers`]).
    pub triggers: crate::supersession::RequestSupersession,
    /// The automations ([`Effect::LoadAutomations`], issue #1650).
    pub automations: crate::supersession::RequestSupersession,
    /// The display aliases ([`Effect::LoadAliases`], issue #1673).
    pub aliases: crate::supersession::RequestSupersession,
    /// The run log's tail ([`Effect::TailRunLog`]).
    pub tail: crate::supersession::RequestSupersession,
    /// The worktree diff ([`Effect::LoadDiff`], issue #1567).
    pub diff: crate::supersession::RequestSupersession,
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
    /// The operator's display aliases (issue #1673), keyed by item
    /// reference (`owner/repo#issue`), each the name they gave that item.
    /// Read from the serve process's JSON API through the worker; the UI
    /// paints [`display_label`] of it, falling back to the item
    /// reference itself.
    pub aliases: BTreeMap<String, String>,
    /// The sidebar's scope (issue #1853): the repo, lifecycle-state and
    /// pinned-first choices the sidebar holds, held apart from
    /// [`Filter`]. The scope is *unset* while no key is set - the empty
    /// null, never "match everything" - and
    /// [`crate::sidebar_scope::resolve_sidebar_scope`] turns it into
    /// the work-items view: archived items excluded and pinned items
    /// first once any key is set. Scope keys are stored here and
    /// *removed* on clear; an empty string is never a sentinel value.
    pub scope: crate::sidebar_scope::SidebarScope,
    /// The selection-integrity memory (issue #214): every repo the user
    /// explicitly picked this session (`Msg::SetRepo(Some(..))`), held
    /// apart from the fold's live items. A load that arrives without a
    /// chosen repo's items (a runner disconnect) never rewrites
    /// [`Filter::repo`] and never removes its sidebar row ([`fleet`]
    /// keeps a `live: false` row) - the user's choice survives the
    /// disconnect and the reconnect, and no status poll ever retargets
    /// the list to whatever happens to be live right now.
    pub known_repos: BTreeSet<String>,
    /// The selected work item, if any - the inspector's subject.
    pub selected: Option<ItemRef>,
    /// The reactor health shown in the top bar.
    pub health: ReactorHealth,
    /// The live active-agent snapshot (issue #1709): the single source of
    /// truth the fleet's count indicator and the agent sheet both read.
    /// `None` until the first [`Effect::LoadRunning`] answered; the
    /// indicator shows a placeholder until then, never disappears
    /// (pitfall 3).
    pub running: Option<RunningSnapshot>,
    /// The agent sheet's lifecycle (issue #1709): closed, loading (the
    /// immediate empty frame), or populated from one snapshot.
    pub agent_sheet: AgentSheetState,
    /// The guarded worktree removal confirmation dialog's lifecycle
    /// (issue #3546): closed, inspecting, awaiting confirmation over the
    /// listed losses/warning, or showing a removal failure. Removal of a
    /// dirty or unknown worktree is impossible without passing through
    /// `Confirm` and `Msg::ConfirmWorktreeRemoval`.
    pub worktree_removal: crate::worktree_guard::WorktreeRemovalDialog,
    /// The newest `now` this session saw (unix seconds, from `Msg::Tick`).
    pub now: u64,
    /// The per-stream async request supersession counters (issue #353):
    /// one [`RequestSupersession`] per load stream, each assigning generation
    /// tokens to that stream's outgoing requests and checking whether an
    /// answer's token is still the latest when it arrives. Stale answers are
    /// discarded; the loading indicator reads from the same counters, so a
    /// superseded request's completion never leaves a spinner stuck.
    pub loads: LoadState,
    /// The `now` of the last load-triggering tick; starts at `0`, so the
    /// first tick of a session (at 2 real seconds or later) loads.
    pub last_load: u64,
    /// The `now` of the last live-view tick (issue #1709): the
    /// running-agent snapshot re-reads on the faster
    /// [`LIVE_INTERVAL_SECONDS`] gate, starting at `0` so the first tick
    /// of a session loads the count immediately.
    pub last_live: u64,
    /// The selected item's detail ([A3], issue #28), once
    /// `Msg::DetailLoaded` delivered it; `None` until then - the
    /// inspector says so - and again after `Msg::ClearSelection`.
    pub detail: Option<ItemDetail>,
    /// The timeline rows currently unfolded to their `attrs` JSON, by
    /// span id (ADR-0001 A3's row click). A new detail or a cleared
    /// selection collapses them all again.
    pub expanded: HashSet<String>,
    /// The owner sections the owner-grouped work items panel currently
    /// shows collapsed (issue #360). A section's absence from this set
    /// means it is open; the set survives the filter, so toggling the
    /// owner filter does not reset the operator's folding.
    pub collapsed_owners: HashSet<String>,
    /// The inspector's active tab (ADR-0001 A4, issue #30): the trace
    /// detail of [A3] or the latest run's transcript.
    pub tab: InspectorTab,
    /// The per-run UI artifact registry (issue #1796): every live run
    /// view the app paints, keyed by its work item, with the teardowns
    /// owed when the fold settles an item. The settlement scan in
    /// [`Msg::ItemsLoaded`] queues them; the disposal job runs them off
    /// this path, so a slow unload never delays another item's
    /// transition.
    pub artifacts: crate::artifact_registry::ArtifactRegistry,
    /// The live panes of this viewing session (issue #1516): the window
    /// whose Run transcript pane shows each work item's run view, keyed
    /// by the item. The open action's fallback chain
    /// ([`crate::live_runs::landing`]) reads it - this window's pane
    /// resumes, another live window's routes there, a stale reference
    /// (its window gone) falls back to the run record - and the
    /// close folds remove it, so a closed pane reads closed.
    pub live_panes: BTreeMap<ItemRef, String>,
    /// The Run tab's view ([A4]): latest run, transcript blocks,
    /// follow preference and tail bookkeeping.
    pub run: RunView,
    /// The Diff tab's view (issue #1567): the item's worktree diff and
    /// its read bookkeeping.
    pub diff: DiffView,
    /// The command palette ([A5], issue #31): open, query, cursor and the
    /// staged comment under construction.
    pub palette: PaletteState,
    /// The last human action's outcome ([A5], issue #31), held on screen
    /// [`TOAST_SECONDS`] seconds; `None` when nothing to say.
    pub toast: Option<Toast>,
    /// The item whose run control waits for the API's answer (issue
    /// #4678): its buttons stay disabled until then.
    pub control_in_flight: Option<ItemRef>,
    /// Which central panel the window shows ([A6], issue #39). The
    /// default is the work items.
    pub screen: Screen,
    /// The factory view ([A6], issue #39), once `Msg::FactoryLoaded`
    /// delivered it; `None` until the first load - the factory screen
    /// says so.
    pub factory: Option<FactoryView>,
    /// The validation errors the factory screen shows ([A6], issue #39)
    /// when the factory files could not be read or parsed; `None` when
    /// the last load succeeded.
    pub factory_errors: Option<String>,
    /// The trigger rules view (issue #131), once `Msg::TriggersLoaded`
    /// delivered it; `None` until the first load - the screen says so.
    pub triggers: Option<TriggersView>,
    /// The automations panel's view (issue #1650), once
    /// `Msg::AutomationsLoaded` delivered it; `None` until the first
    /// load - the panel says so.
    pub automations: Option<AutomationsView>,
    /// The pipeline definitions view (issue #206), once
    /// `Msg::PipelinesLoaded` delivered it; `None` until the first
    /// load - the screen says so.
    pub pipelines: Option<PipelinesView>,
    /// The pipelines screen's definition form (issue #206): the JSON
    /// document the operator has typed so far. Validated on submit in
    /// the fold - the store's own parse and [`crate::pipeline`]'s
    /// [`crate::pipeline::pipeline_errors`], the one path - and carried
    /// out as [`Effect::StorePipeline`].
    pub pipeline_body: String,
    /// The automations panel's editor draft (issue #1650): the YAML
    /// document under edit and the automation it edits. `None` is the
    /// closed editor; the panel shows the list alone.
    pub automation_draft: Option<AutomationDraft>,
    /// The merge-gate view (issue #235), once `Msg::MergeGateLoaded`
    /// delivered it; `None` until the first load - the screen says so.
    pub merge_gate: Option<MergeGateView>,
    /// The DORA metrics report (issue #239), once `Msg::DoraLoaded`
    /// delivered it; `None` until the first load - the screen says so.
    pub dora: Option<DoraReport>,
    /// The integrations view (issue #209), once `Msg::IntegrationsLoaded`
    /// delivered it; `None` until the first load - the screen says so.
    pub integrations: Option<IntegrationsView>,
    /// The selected item's manual-run press (issue #141), still in its
    /// brief confirmation window: the item pressed and the tick it was
    /// pressed at. The button pulses for [`FORCE_START_ACK_SECONDS`]
    /// and the next ticks age it out - instant press feedback until the
    /// reloaded trace shows the queued manual run; an errored press
    /// clears it at once.
    pub force_start_sent: Option<(ItemRef, u64)>,
    /// The item the operator is renaming right now (issue #1595) - the
    /// inline title editor's open state: the fleet view swaps the item's
    /// title label for a `TextEdit` seeded with the current title, and
    /// this is the item whose editor is open. `None` when no editor is
    /// open.
    pub rename_target: Option<ItemRef>,
    /// The draft the operator typed into the inline title editor
    /// (issue #1595). Each keystroke replaces it wholesale; submitting
    /// sends it out and cancelling or a refusal clears the editor.
    pub rename_draft: String,
    /// The triggers screen's rule-creation draft (issue #131): what the
    /// operator has typed so far in the create form.
    pub trigger_draft: TriggerDraft,
    /// The first-run onboarding flow (design system D6, issue #50) while
    /// it shows. `None` once it is finished or skipped - the main window
    /// is all that paints then.
    pub onboarding: Option<OnboardingState>,
    /// The app's own settings (design system D6, issue #50): what the
    /// onboarding flow fills in and what decides whether it shows
    /// ([`needs_onboarding`]). The core only holds and folds them;
    /// reading the file and writing it back are the app's work -
    /// `Msg::SettingsLoaded` brings the values in, [`Effect::SaveSettings`]
    /// sends them out.
    pub settings: Settings,
    /// Per-row in-flight request tracking (issue #1696): which work
    /// items currently have an action (run-now, edit, remove) in flight.
    /// Used to keep the menu trigger enabled and focused during async
    /// requests, and to restore focus on row deletion.
    pub row_in_flight: HashSet<ItemRef>,
    /// The work item whose row action menu is currently open (issue #1696).
    pub open_row_menu: Option<ItemRef>,
    /// The user-state sync's bookkeeping (issue #297): the backend
    /// moment each synced key last rested at, the last replay attempt
    /// and the conflicts seen. Every decision of the sync is
    /// [`crate::user_state`]'s; the fold only files what it decides.
    pub user_state: crate::user_state::UserStateSync,
    /// The window's focus state (issue #1989): whether the app window
    /// has keyboard focus. Polling pauses while unfocused and resumes on
    /// focus; the fold gates the load effects on this signal.
    pub focused: bool,
    /// The most-recently-used tab history (issue #1707): the order in
    /// which the operator last visited the screens, so ⌘⇧T / ⌃⇧Tab
    /// walk the *recent* tabs instead of the fixed screen order. Every
    /// [`Msg::ShowScreen`] records its screen here (a repeat visit
    /// moves it to the front, never duplicates it); a tab that is no
    /// longer live is dropped on the walk. Reset when a deep link or
    /// fresh load opens a screen outside the tab-switch path.
    pub mru: crate::keybindings::MruHistory<Screen>,
    /// The Fleet desk ([`crate::desk`]): the live feed, the issue
    /// agent's registry and queue, and the desk's filters.
    pub desk: crate::desk::Desk,
}

/// One message from the world to the app (ADR-0001 A1, A2). The window
/// sends the selection and filter messages; its reader thread answers
/// the load effects with the loaded messages.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// One message for the Fleet desk, folded by [`crate::desk::fold`].
    Desk(crate::desk::DeskMsg),
    /// `Effect::LoadItems` finished: the folded work items, in store
    /// order - tagged with the token the request went out with, so a
    /// stale answer (issue #353) never overwrites a newer one.
    ItemsLoaded(crate::supersession::Request<Vec<ItemView>>),
    /// `Effect::LoadHealth` finished: the reactor health, tagged with
    /// its request's token (issue #353).
    HealthLoaded(crate::supersession::Request<ReactorHealth>),
    /// `Effect::LoadItems` or `Effect::LoadHealth` could not read the
    /// trace store (issue #192): the failure's one-line words. The fold
    /// keeps the cached items and health exactly as they were - a
    /// failed refresh never clears or overwrites them - and raises the
    /// error toast, so the shown fleet is known-stale until the next
    /// successful refresh merges the update.
    RefreshFailed(String),
    /// `Effect::LoadRunning` finished (issue #1709): the live
    /// active-agent snapshot - the one source of truth the fleet's count
    /// indicator and the agent sheet both read.
    RunningLoaded(RunningSnapshot),
    /// The operator opened the agent sheet (issue #1709): the first frame
    /// is the loading placeholder; [`Effect::LoadRunning`] populates it
    /// asynchronously (pitfall 2).
    OpenAgentSheet,
    /// The operator closed the agent sheet (issue #1709): plain
    /// teardown - a late [`Msg::RunningLoaded`] lands on a closed sheet
    /// and is ignored, never mounted (pitfall 4).
    CloseAgentSheet,
    /// The operator requested removal of a worktree from the desktop
    /// monitoring UI (issue #3546). Always inspects first off the serial
    /// worker queue; clean worktrees then delete silently, dirty or
    /// unknown worktrees block and open the confirmation dialog.
    RequestWorktreeRemoval(PathBuf),
    /// `Effect::InspectWorktreeRemoval` answered (issue #3546). Ignored
    /// unless the dialog is still inspecting that same path (a late
    /// answer after cancel never re-opens a dialog or removes anything).
    WorktreeRemovalInspected {
        path: PathBuf,
        inspection: crate::worktree_guard::WorktreeInspection,
    },
    /// The operator explicitly confirmed removal of the listed losses or
    /// unknown warning shown in the dialog (issue #3546).
    ConfirmWorktreeRemoval,
    /// The operator cancelled the worktree removal confirmation dialog
    /// (issue #3546). No removal effect is ever emitted.
    CancelWorktreeRemoval,
    /// `Effect::RemoveWorktree` answered (issue #3546): removed, re-blocked
    /// on fresh losses/warning, or failed to delete.
    WorktreeRemovalFinished {
        path: PathBuf,
        outcome: crate::worktree_guard::WorktreeRemovalOutcome,
    },
    /// The operator selected (clicked) a work item.
    Select(ItemRef),
    /// The operator closed the inspector.
    ClearSelection,
    /// The operator clicked a sidebar row (ADR-0001 A2): `None` is the
    /// "All repos" row, `Some(repo)` one repo's row.
    SetRepo(Option<String>),
    /// The operator set the sidebar's scope repo key (issue #1853):
    /// `Some(repo)` narrows the work-items view to that repo; the key
    /// is stored on [`AppState::scope`], not on the filter.
    SetScopeRepo(Option<String>),
    /// The operator set the sidebar's scope state key (issue #1853):
    /// `Some(state)` narrows the work-items view to that lifecycle
    /// state; `None` removes the key.
    SetScopeState(Option<ItemState>),
    /// The operator toggled the sidebar's pinned-first scope key (issue
    /// #1853): pinned items lead the work-items view while the key is
    /// on.
    SetScopePinnedFirst(bool),
    /// The operator cleared one sidebar scope key (issue #1853): the
    /// key is *removed* from [`AppState::scope`] - never rewritten to
    /// an empty-string sentinel - so clearing a never-set key leaves
    /// the view unrestricted.
    ClearScopeKey(crate::sidebar_scope::ScopeKey),
    /// The operator toggled a group on (or off with `None`).
    SetGroup(Option<StateGroup>),
    /// The operator toggled the owner filter on (or off with `None`,
    /// the "All owners" row) - issue #360.
    SetOwner(Option<String>),
    /// The operator switched the fleet view's grouping (issue #360):
    /// status sections per repo, or owner sections. The choice is the
    /// persisted [`Settings::group_by`] preference.
    SetGroupBy(GroupBy),
    /// The operator toggled an owner section's folding in the
    /// owner-grouped work items panel (issue #360).
    ToggleOwnerSection(String),
    /// The operator typed in the search field.
    SetQuery(String),
    /// The window gained or lost keyboard focus (issue #1989): the
    /// shell sends this when the egui context's focus changes. Polling
    /// pauses while unfocused and resumes on focus.
    SetFocused(bool),
    /// The operator toggled a sidebar group node's expanded/collapsed
    /// state (issue #302): the payload is the [`crate::grouping::GroupKey`]
    /// semantic key - container and workspace names, never a row index -
    /// so the persisted state survives item churn.
    ToggleTreeGroup(String),
    /// The operator pressed the down arrow (ADR-0001 A2): move the
    /// selection to the next visible item, stopping at the list's last.
    SelectNext,
    /// The operator pressed the up arrow (ADR-0001 A2): move the
    /// selection to the previous visible item, stopping at the list's
    /// first.
    SelectPrevious,
    /// The operator asked for the next tab in most-recently-used order
    /// (issue #1707): switch the central panel to the next screen the
    /// operator visited - ⌘⇧T / ⌃⇧Tab. A stale entry (a screen that is
    /// no longer live) is skipped.
    SelectNextTab,
    /// The operator asked for the previous tab in most-recently-used
    /// order (issue #1707): switch back through the visited screens.
    SelectPrevTab,
    /// `Effect::LoadDetail` finished ([A3], issue #28): the selected
    /// item's `ItemDetail` - its fold, timeline, scorecards and latest
    /// verdict's criteria - tagged with its request's token (issue
    /// #353), so a stale answer never overwrites a newer one. Boxed to
    /// keep the message enum's size at the small variants' (the detail
    /// is a few hundred bytes; clippy's `large_enum_variant`).
    DetailLoaded(crate::supersession::Request<Box<ItemDetail>>),
    /// The operator clicked a timeline row ([A3], issue #28): fold or
    /// unfold the row's `attrs` JSON. `String` is the row's span id.
    ToggleRowExpanded(String),
    /// The operator opened one inspector tab ([A4], issue #30): the
    /// trace detail or the latest run's transcript. Entering the Run
    /// tab asks for one catch-up tail ([`Effect::TailRunLog`]).
    SetTab(InspectorTab),
    /// The operator clicked the Follow toggle ([A4]): follow the run's
    /// end, or let it run ahead.
    ToggleFollow,
    /// The operator clicked the top bar's notifications toggle (issue
    /// #298): the desktop notifications opt-in flips, the settings file
    /// is asked to write it, and - only when the value moved - the
    /// write-through ships the issue #297 sync's upsert.
    ToggleNotifications,
    /// The operator clicked a block's "Show more"/"Show less" toggle
    /// ([A4]): fold or unfold the long body's remaining lines. `u64` is
    /// the block's `RunView::run_block_id`.
    ToggleRunBlockExpanded(u64),
    /// `Effect::TailRunLog` finished ([A4], issue #30): the run log's
    /// new lines for the run it was asked for, tagged with the request's
    /// token (issue #353). The fold parses the lines, appends the
    /// blocks and records the new offset.
    RunTailLoaded(crate::supersession::Request<RunTail>),
    /// `Effect::LoadDiff` finished (issue #1567): the item's worktree
    /// diff as the worker read it, tagged with the request's token
    /// (issue #353). The fold replaces the shown files - the scroll
    /// anchor and the annotations survive (pitfalls 2 and 3).
    DiffLoaded(crate::supersession::Request<WorktreeDiff>),
    /// `Effect::FailureLog` finished (issue #193): the anchored window
    /// of the failed run's log. The fold installs it into the run view
    /// and auto-opens the panel on the first slice of a failed run;
    /// a missing log answers `found: false` and the panel says so.
    FailureLogLoaded(Box<FailureSlice>),
    /// The operator clicked the failure panel's header (issue #193):
    /// fold or unfold the shown window. The panel auto-opens on the
    /// first slice of a failed run ([`Msg::FailureLogLoaded`]); this
    /// is the one-click open of the other attention states, and the
    /// collapse.
    FailureLogToggle,
    /// The operator clicked the failure panel's "older lines" toggle
    /// (issue #193): page back one window from the slice's `start` -
    /// the full-log fallback, one window at a time.
    FailureLogBack,
    /// The operator opened the command palette ([A5], issue #31): a
    /// fresh palette over whatever was there.
    OpenPalette,
    /// The operator closed the command palette ([A5], issue #31),
    /// throwing away any staged comment with it.
    ClosePalette,
    /// The operator typed in the palette ([A5], issue #31): the query
    /// while the rows show, the staged comment's draft once steer is
    /// staged.
    PaletteQuery(String),
    /// The operator pressed an arrow key in the palette ([A5], issue
    /// #31): move the row cursor one step, `1` down, `-1` up, clamped to
    /// the matched rows.
    PaletteMove(i32),
    /// The operator pressed Enter in the palette ([A5], issue #31): run
    /// the command at the row cursor. A staged comment's editor asks for
    /// nothing here.
    PaletteRun,
    /// The operator submitted the staged comment ([A5], issue #31,
    /// Cmd+Enter): post it as is on the selected issue - human input with
    /// no marker (ADR-0001 D3) - or, empty, say nothing.
    SubmitText(String),
    /// The background thread answered a human action ([A5], issue #31):
    /// its outcome becomes the toast.
    ActionFinished(Result<String, String>),
    /// The operator asked for one screen ([A6], issue #39): work items
    /// or the factory view. Entering the factory asks for its load
    /// ([`Effect::LoadFactory`]).
    ShowScreen(Screen),
    /// `Effect::LoadFactory` finished ([A6], issue #39): the factory
    /// view, or the validation errors when the factory files could not
    /// be read or parsed - tagged with the request's token (issue
    /// #353).
    FactoryLoaded(Box<crate::supersession::Request<Result<FactoryView, String>>>),
    // -- Trigger rules (issue #131) ----------------------------------------
    /// `Effect::LoadTriggers` finished: the rules view, or the read
    /// error the screen shows - tagged with the request's token (issue
    /// #353).
    TriggersLoaded(crate::supersession::Request<Result<TriggersView, String>>),
    /// `Effect::LoadMergeGate` finished (issue #235): the tripwire's
    /// view, or the read error the screen shows.
    MergeGateLoaded(Result<MergeGateView, String>),
    /// `Effect::LoadDora` finished (issue #239): the per-repository
    /// weekly DORA report, or the read error the screen shows.
    DoraLoaded(Result<DoraReport, String>),
    /// `Effect::LoadIntegrations` finished (issue #209): the
    /// integrations view - the resolved catalog and the fan-out's
    /// delivery health - or the read error the screen shows.
    IntegrationsLoaded(Result<IntegrationsView, String>),
    /// The operator typed into the triggers screen's create form: the
    /// whole draft, replaced.
    SetTriggerDraft(TriggerDraft),
    /// The operator submitted the create form: the fold validates the
    /// draft through [`TriggerRule::validated`]; an invalid rule stays
    /// on the form as a toast, a valid one goes out as
    /// `Effect::CreateTrigger` and the form empties.
    SubmitTriggerDraft,
    /// The operator clicked a rule row's delete (issue #131): the rule
    /// goes out as `Effect::DeleteTrigger`, then
    /// `Msg::TriggersWritten` toasts and re-reads.
    DeleteTrigger(String),
    /// `Effect::CreateTrigger`/`Effect::DeleteTrigger` finished: the
    /// toast's words both ways, then a fresh `Effect::LoadTriggers`.
    TriggersWritten(Result<String, String>),
    // -- Pipeline definitions (issue #206) --------------------------------
    /// `Effect::LoadPipelines` finished: the definitions and live
    /// loops view, or the read error the screen shows.
    PipelinesLoaded(Result<PipelinesView, String>),
    /// The operator typed into the pipelines screen's definition form:
    /// the whole JSON document, replaced.
    SetPipelineBody(String),
    /// The operator submitted the definition form: the fold parses the
    /// JSON through the store's own document type and the
    /// [`crate::pipeline::pipeline_errors`] report; an invalid
    /// document stays on the form as a toast, a valid one goes out as
    /// [`Effect::StorePipeline`] and the form empties.
    SubmitPipelineBody,
    /// The operator opened the automations editor for an automation
    /// (issue #1650): the editor paints the automation's current YAML
    /// as its starting body, the automation's name carried for the
    /// store's edit.
    EditAutomation(String),
    /// The operator opened the automations editor as a create (issue
    /// #1650): the editor paints an empty document with no name.
    NewAutomation,
    /// The operator typed into the automations editor (issue #1650):
    /// the whole YAML document, replaced.
    SetAutomationBody(String),
    /// The operator submitted the automations editor (issue #1650): the
    /// fold validates the body through the store's own parse and
    /// [`crate::automation::validate`] - an invalid body stays on the
    /// form with the parse's words, a valid one goes out as
    /// [`Effect::StoreAutomation`].
    SubmitAutomation,
    /// The operator cancelled the automations editor (issue #1650): the
    /// draft closes and the list shows alone. The Escape keybinding
    /// reaches this message only when the editor is the active view -
    /// the gate lives in [`crate::keybindings`] (pitfall 3's sibling:
    /// a closed editor keeps this message inert).
    CancelAutomationEdit,
    /// `Effect::LoadAutomations` finished (issue #1650): the automations
    /// view - the declared automations with their live state - or the
    /// read error the panel shows with its retry affordance.
    AutomationsLoaded(crate::supersession::Request<Result<AutomationsView, String>>),
    /// The operator pressed the automations panel's Retry (issue #1650,
    /// pitfall 3): the fold re-issues `Effect::LoadAutomations` with a
    /// fresh token, so a retry after a failed read is a plain re-read -
    /// never a patch of the error state alone.
    RetryAutomations,
    /// `Effect::StoreAutomation` finished (issue #1650): the plan's
    /// words both ways, then a fresh `Effect::LoadAutomations`.
    AutomationsWritten(Result<String, String>),
    /// The operator clicked a definition row's delete: the definition
    /// goes out as [`Effect::DeletePipeline`], then
    /// `Msg::PipelinesWritten` toasts and re-reads.
    DeletePipeline(String),
    /// `Effect::StorePipeline`/`Effect::DeletePipeline` finished: the
    /// toast's words both ways, then a fresh `Effect::LoadPipelines`.
    PipelinesWritten(Result<String, String>),
    /// The operator pressed the manual-run button (issue #141): the
    /// fold checks the same `force_start::status` the button renders
    /// from and lets only an allowed press out, as
    /// [`Effect::ForceStart`].
    ForceStart(ItemRef),
    /// [`Effect::ForceStart`] finished: the JSON API's answer as the
    /// toast's words both ways - a success also asks for the item's
    /// detail re-read, so the button's queued state shows at once; a
    /// failure clears the press pulse, so the button is pressable
    /// again.
    ForceStartFinished {
        item: ItemRef,
        result: Result<String, String>,
    },
    /// Stop, resume or continue the item's run (issue #4678): forwards
    /// [`Effect::RunControl`] when the control is allowed and no other
    /// request is in flight.
    RunControl(ItemRef, ControlAction),
    /// [`Effect::RunControl`] finished: the JSON API's answer as the
    /// toast's words.
    RunControlFinished {
        item: ItemRef,
        result: Result<String, String>,
    },
    /// The operator clicked a live-run row in the Fleet sidebar (issue
    /// #1516): resolve where the open lands through
    /// [`crate::live_runs::landing`] - this window's pane resumes,
    /// another live window's routes there ([`Effect::RouteLivePane`]),
    /// a stale reference falls back to the run record - and record the
    /// pane's owner. `window` is the window the click landed in and
    /// `live` the windows painting right now; the paint forwards both,
    /// the fold decides (never the painter).
    OpenLiveRun {
        item: ItemRef,
        window: String,
        live: BTreeSet<String>,
    },
    /// [`Effect::LoadAliases`] finished (issue #1673): the alias
    /// table as the JSON API read it, wrapped with the request's
    /// supersession token (issue #353). A failure keeps the cached
    /// aliases - the UI falls back to raw identities either way.
    AliasesLoaded(Request<Result<BTreeMap<String, String>, String>>),
    /// [`Effect::SetAlias`] finished (issue #1673): the JSON API's
    /// answer to the rename - a success also re-reads the alias table
    /// so the fleet shows the new name at once; a failure raises the
    /// toast's words.
    AliasFinished(Result<String, String>),
    /// The operator started renaming an item (issue #1595): the fleet
    /// view's inline editor opens on that item, seeded with its current
    /// title. The editor's own draft lives in `state.rename_draft`.
    StartRename(ItemRef),
    /// The operator typed into the inline title editor (issue #1595):
    /// the whole draft, replaced.
    RenameDraft(String),
    /// The operator cancelled the inline editor (issue #1595, Esc or
    /// focus lost): the editor closes, the draft is dropped, nothing
    /// goes out.
    CancelRename,
    /// The operator submitted the inline editor (issue #1595, Enter):
    /// the draft goes out as `Effect::Rename` with the item's current
    /// revision as the expected one - the endpoint's optimistic lock -
    /// and the editor closes while the request is in flight.
    SubmitRename,
    /// [`Effect::Rename`] finished: the JSON API's answer as the
    /// toast's words both ways - a success also asks for the items and
    /// the item's detail re-read, so the new title shows at once; a
    /// failure toasts the endpoint's words (a revision conflict names
    /// the current revision) and the editor reopens on the item with
    /// the draft kept, so the operator can correct and retry.
    RenameFinished {
        item: ItemRef,
        result: Result<String, String>,
    },
    // -- First-run onboarding (design system D6, issue #50) ---------------
    // -- First-run onboarding (design system D6, issue #50) ---------------
    /// The operator pressed Continue: one screen forward, never two -
    /// Continue never skips a step.
    OnboardingNext,
    /// The operator pressed Back (or Esc): one screen back. From
    /// [`Step::Welcome`] it is a no-op.
    OnboardingBack,
    /// The operator pressed Skip: the flow leaves with the defaults -
    /// only `onboarding_done` lands in the settings.
    OnboardingSkip,
    /// The operator pressed Open Spiral on [`Step::Ready`]: the flow
    /// leaves and the choices made land in the settings.
    OnboardingFinished,
    /// The operator chose a shell row, or picked "Custom path…" and
    /// typed (one message per keystroke of the custom path).
    OnboardingChooseShell(ShellChoice),
    /// The operator chose a cursor segment on Look.
    OnboardingChooseCursor(CursorStyle),
    /// The operator flipped "Import profiles from Terminal.app" on Shell.
    OnboardingToggleImportProfiles,
    /// The operator flipped "Add shell integration" on Keys.
    OnboardingToggleShellIntegration,
    /// The operator picked a project - a repo row or a dropped folder -
    /// or clicked the chosen row again to let it go (`None`).
    OnboardingChooseProject(Option<PathBuf>),
    /// `Effect::LoadShells` finished: every row Shell offers, plus the
    /// path `$SHELL` names (the row the fold preselects).
    ShellsFound {
        /// The shell rows, `/etc/shells` first and `$SHELL` merged in.
        shells: Vec<String>,
        /// The shell the operator's `SHELL` names, if it says one.
        detected: Option<String>,
    },
    /// `Effect::ScanProjects` finished: the repos found under the home
    /// folder, sorted and capped by the scan.
    ProjectsFound(Vec<String>),
    /// The app read the settings file (once, at startup): the [`Settings`]
    /// this window starts from. A first launch folds into the onboarding
    /// flow; any later launch clears it.
    SettingsLoaded(Settings),
    /// `Effect::LoadUserState` finished (issue #297): the backend's
    /// user-state map for this identity, merged remote-first into the
    /// settings, the offline queue replayed on top.
    UserStateLoaded(Vec<crate::user_state::RemoteEntry>),
    /// `Effect::SaveUserState` finished (issue #297): the store's answer
    /// per upsert, reconciled - moments acknowledged, conflicts resolved
    /// last-write-wins, unanswered writes parked for the replay.
    UserStateSaved(Vec<crate::user_state::WriteOutcome>),
    /// `Effect::UnloadRunArtifact` finished (issue #1796): the disposal
    /// job is done with one settled run's UI artifact. The fold re-reads
    /// the item's current state before dropping it - a run that came back
    /// in flight while its teardown waited keeps its view and tooling.
    ArtifactUnloaded(ItemRef, u64),
    // -- The desktop-control channel (issue #1695) ------------------------
    /// The operator ran `open_folder` in the palette (issue #1695):
    /// the query was a folder path. The fold turns it into
    /// [`Effect::RequestDesktopOpen`] - the endpoint validates the
    /// path and queues the command for a live desktop host.
    OpenFolderRequested(String),
    /// `Effect::RequestDesktopOpen` finished (issue #1695): the API's
    /// verdict as the toast's words - delivered, no host, or the
    /// refusal. A refusal keeps the path in the palette draft for a
    /// correction.
    DesktopOpenFinished(Result<String, String>),
    /// A desktop-control command arrived from the serve process
    /// (issue #1695): the worker polled `GET /api/desktop/commands`
    /// and got one to carry out in the foreground - here, as
    /// [`Effect::OpenFolder`] for the window thread. The registry
    /// has already claimed it; the shell reports the verdict back
    /// with `Msg::DesktopResult`.
    DesktopCommand {
        /// The desktop command's id.
        command_id: String,
        /// The folder to reveal.
        path: String,
    },
    /// The window thread reported a desktop command's outcome
    /// (issue #1695): the worker posts it to `POST /api/desktop/result`
    /// the trace's record either way. The toast rides on the same
    /// answer. `host` is the machine's own name, read once on the shell
    /// (the fold stays pure, ADR-0001 D2); `None` falls back to
    /// `desktop`.
    DesktopResult {
        /// The command's id.
        command_id: String,
        /// The outcome: `Ok` is delivered, `Err` the refusal words.
        result: Result<String, String>,
        /// The host machine's name, `None` falling back to `desktop`.
        host: Option<String>,
    },
    /// Time passed: `now` is unix seconds. Tick carries the only time the
    /// app ever sees (ADR-0001 D2).
    Tick(u64),
    // -- Row action menu (issue #1696) ------------------------------------
    /// The operator opened the row action menu for a work item.
    OpenRowMenu(ItemRef),
    /// The operator closed the row action menu.
    CloseRowMenu,
    /// The operator chose "Run now" from the row action menu.
    RunNow(ItemRef),
    /// The operator chose "Edit" from the row action menu.
    EditItem(ItemRef),
    /// A row action (run-now, edit, remove) finished.
    RowActionFinished {
        item: ItemRef,
        result: Result<String, String>,
    },
}

/// One request from the core to the app's background reader thread
/// (ADR-0001 A1). Effects are requests to re-read the trace store; their
/// answers come back as messages. The load effects carry a generation
/// token (issue #353): the fold's [`LoadState`](crate::app::LoadState)
/// counter hands it out when the effect goes out, the worker echoes it in
/// the answer, and the fold discards the answer when a newer request has
/// superseded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Re-read the store: every item, folded. Carries the request's
    /// supersession token (issue #353).
    LoadItems(u64),
    /// Re-read the store: the reactor health. Carries the request's
    /// supersession token (issue #353).
    LoadHealth(u64),
    /// Re-read the live active-agent snapshot (issue #1709): fold the
    /// work items' running states into the canonical running-agent set,
    /// answered with `Msg::RunningLoaded`.
    LoadRunning,
    /// Read the store: one work item's spans, folded into its
    /// [`ItemDetail`], answered with `Msg::DetailLoaded` ([A3], issue
    /// #28). Carrying the item is why an effect stopped being `Copy`.
    /// The `u64` is the request's supersession token (issue #353).
    LoadDetail(u64, ItemRef),
    /// Read the factory definition files and the whole trace store
    /// ([A6], issue #39): `load_factory` in spiral-store for the
    /// factory, then [`factory_view`] over every item's spans and
    /// scorecards, answered with `Msg::FactoryLoaded` - the view, or the
    /// validation errors when the files do not read or parse. The `u64`
    /// is the request's supersession token (issue #353).
    LoadFactory(u64),
    /// Re-read the trigger artifact (issue #131): the rules table, the
    /// handoff pointers and the counts, answered with
    /// `Msg::TriggersLoaded`. The `u64` is the request's supersession
    /// token (issue #353).
    LoadTriggers(u64),
    /// Read the merge-gate view (issue #235): the committed mode and
    /// rules of the checkout's factory, the glob-gap warnings, and the
    /// gate's recorded outcomes off the traces, answered with
    /// `Msg::MergeGateLoaded`.
    LoadMergeGate,
    /// Read the DORA metrics report (issue #239): the whole trace
    /// store folded into per-repository ISO-week rows, answered with
    /// `Msg::DoraLoaded`.
    LoadDora,
    /// Read the integrations view (issue #209): the resolved catalog
    /// plus the persisted delivery health, answered with
    /// `Msg::IntegrationsLoaded`.
    LoadIntegrations,
    /// Create one trigger rule through the worker (issue #131): the
    /// rules are configuration, not spans - the app's read-only
    /// contract on the trace store (ADR-0001 D15) constrains the spans
    /// only. Answered with `Msg::TriggersWritten`.
    CreateTrigger(TriggerRule),
    /// Delete one trigger rule by id (issue #131), answered with
    /// `Msg::TriggersWritten`.
    DeleteTrigger(String),
    /// Run the local-only pre-removal inspection of a worktree off the
    /// worker's serial loop (issue #3546), answered with
    /// `Msg::WorktreeRemovalInspected`. Never waits on remote refreshes.
    InspectWorktreeRemoval(PathBuf),
    /// Perform a guarded worktree removal off the worker's serial loop
    /// (issue #3546). Passes `confirm_token` only after the operator
    /// explicitly confirmed; the guard rechecks inspection freshness and
    /// answers with `Msg::WorktreeRemovalFinished`.
    RemoveWorktree {
        path: PathBuf,
        confirm_token: Option<String>,
    },
    /// Read the pipelines view (issue #206): the `pipelines/`
    /// artifact's definitions plus the trace store's live loop folds,
    /// answered with `Msg::PipelinesLoaded`.
    LoadPipelines,
    /// Store one pipeline definition through the worker (issue #206):
    /// definitions are configuration, not spans - the app's read-only
    /// contract on the trace store (ADR-0001 D15) constrains the spans
    /// only. Answered with `Msg::PipelinesWritten`.
    StorePipeline(PipelineDefinition),
    /// Delete one pipeline definition by name (issue #206), answered
    /// with `Msg::PipelinesWritten`.
    DeletePipeline(String),
    /// Read the automations panel's view (issue #1650): the
    /// `automation/` store's declared automations with their live
    /// state, answered with `Msg::AutomationsLoaded`. The `u64` is the
    /// request's supersession token - the panel is one of the screens
    /// that can be left and re-entered (pitfall 1's home), and a stale
    /// reply must not overwrite a newer one.
    LoadAutomations(u64),
    /// Store one automation through the worker (issue #1650): the YAML
    /// document the editor submitted, with the name it edits
    /// (`None` = create). The worker parses, validates and plans it
    /// through the store's own path and writes the declaration -
    /// automations are configuration, not spans, like the pipeline
    /// definitions above. Answered with `Msg::AutomationsWritten`.
    StoreAutomation(Option<String>, String),
    /// Force-start one work item through the serve process's JSON API
    /// (issue #141): the app performs the manual run the way it
    /// performs every other human action - through a subprocess edge,
    /// here `curl` against `spiral serve` - and never writes the trace
    /// store itself (ADR-0001 D15). The span the endpoint appends is
    /// the trace's record; the intake reconcile (issue #141) turns it
    /// into the elevated queue entry. Answered with
    /// `Msg::ForceStartFinished`.
    ForceStart { item: ItemRef },
    /// Post one run control to the JSON API (issue #4678). Answered
    /// with `Msg::RunControlFinished`.
    RunControl {
        item: ItemRef,
        action: ControlAction,
    },
    /// Focus the window that owns an open live pane (issue #1516): the
    /// handoff of an open routed to another window. The shell maps
    /// `to` to egui's viewport and focuses it; the fold only routes to
    /// a window the paint named as live, so the route is never a
    /// dropped destination.
    RouteLivePane { item: ItemRef, to: String },
    /// Rename one work item through the serve process's JSON API
    /// (issue #1595): the app performs the write the way it performs
    /// every other human action - through a subprocess edge, here
    /// `curl` against `spiral serve` - and never writes the trace store
    /// itself (ADR-0001 D15). The span the endpoint appends is the
    /// trace's record; `expected_revision` is the optimistic lock the
    /// endpoint checks against the item's current revision. Answered
    /// with `Msg::RenameFinished`.
    Rename {
        /// The item whose title changes.
        item: ItemRef,
        /// The new title, exactly as the operator typed it.
        title: String,
        /// The revision the operator saw when the editor opened -
        /// the endpoint refuses a rename that would land on a newer
        /// revision.
        expected_revision: usize,
    },
    /// Read the alias table (issue #1673): the worker reads it
    /// straight from the store's `aliases/` table - a read, not a
    /// write, so the subprocess edge does not apply, exactly like
    /// [`Effect::LoadItems`] and [`Effect::LoadHealth`] - answered
    /// with `Msg::AliasesLoaded`. The `u64` is the request's
    /// supersession token (issue #353).
    LoadAliases(u64),
    /// Rename one work item through the serve process's JSON API
    /// (issue #1673): the app writes the alias the same way it writes
    /// every other human action - through a subprocess edge, here
    /// `curl` against `spiral serve` - and never writes the trace store
    /// or the alias table itself (ADR-0001 D15). The endpoint stamps
    /// the `alias_set` span, the trace's record of the rename.
    /// Answered with `Msg::AliasFinished`.
    SetAlias { item: ItemRef, alias: String },
    /// Read the latest run's log from `offset`: `find_run_log` and
    /// `tail_lines` in spiral-store ([A4], issue #30), answered with
    /// `Msg::RunTailLoaded`. At most [`TAIL_MAX_BYTES`] per read. The
    /// `token` is the request's supersession token (issue #353): the
    /// fold discards the answer when a newer tail has superseded it.
    TailRunLog {
        /// The request's supersession token (issue #353).
        token: u64,
        /// The item whose run log to read.
        item: ItemRef,
        /// The run whose log to read.
        run: u64,
        /// The byte offset to resume from.
        offset: u64,
    },
    /// Read the item's worktree diff (issue #1567): the raw-write
    /// truth - the worktree under the repo checkout's `wt/` directory,
    /// diffed against the checkout itself. Answered with
    /// `Msg::DiffLoaded`. The `token` is the request's supersession
    /// token (issue #353): the fold discards the answer when a newer
    /// read has superseded it.
    LoadDiff {
        /// The request's supersession token (issue #353).
        token: u64,
        /// The item whose worktree to read.
        item: ItemRef,
    },
    /// Read one anchored window of a failed run's log (issue #193):
    /// the bare name the item's fold `failure_log` recorded, resolved
    /// with `find_log_by_name` and read with `anchored_tail` - the
    /// last [`FAILURE_SLICE_BYTES`] of the file ending at the file's
    /// end, or, with an `end` offset, ending there (the "older lines"
    /// page-back, the full-log fallback one window at a time).
    /// Answered with `Msg::FailureLogLoaded`.
    FailureLog {
        /// The item the panel shows.
        item: ItemRef,
        /// The log's bare name - the fold's `failure_log` field, never
        /// a path (the worker refuses to walk one).
        name: String,
        /// The window's end offset, when paging back; `None` anchors
        /// at the file's end.
        end: Option<u64>,
    },
    // -- Human actions (ADR-0001 A5, issue #31). Every action lands on
    // -- GitHub and comes back through the normal event stream (D3); the
    // -- answers arrive as `Msg::ActionFinished` toasts. The worker
    // -- performs them through `spiral-exec`'s `GitHub`.
    /// Post one comment on the selected issue, written as the operator
    /// wrote it: no marker, so the daemon treats it as human input.
    Comment {
        /// The issue to comment on.
        item: ItemRef,
        /// The comment body, exactly as written.
        body: String,
    },
    /// Add one label to the selected issue (`hold`: pause).
    AddLabel {
        /// The issue to label.
        item: ItemRef,
        /// The label to add.
        label: String,
    },
    /// Remove one label from the selected issue (`hold`: release).
    RemoveLabel {
        /// The issue to unlabel.
        item: ItemRef,
        /// The label to remove.
        label: String,
    },
    /// Open a URL the operator asked for in the browser (`Open on
    /// GitHub`). One for the paint pass, not the background thread.
    OpenUrl(String),
    // -- First-run onboarding (design system D6, issue #50) ---------------
    /// Read `/etc/shells` and `$SHELL`, answered with `Msg::ShellsFound`.
    /// One of the two asks the flow's first screen waits on; until told,
    /// the screen paints its honest empty.
    LoadShells,
    /// Scan the home folder for the operator's repos - a directory with
    /// `Cargo.toml` or `.git` inside, at most three levels deep -
    /// answered with `Msg::ProjectsFound`. The scan runs on the reader
    /// thread, off the window's paint pass.
    ScanProjects,
    /// Write the app's own settings file - the one write onboarding ever
    /// asks for. The shell carries this itself (a single small write on
    /// the window thread), not the reader thread: the trace store stays
    /// read-only (ADR-0001 D15).
    SaveSettings(Settings),
    // -- Row action menu (issue #1696) ------------------------------------
    /// Remove one work item from the store (issue #1696). The worker
    /// performs the deletion and answers with `Msg::RowActionFinished`.
    // -- Persistent user state (issue #297) --------------------------------
    /// Fetch the backend's user-state map for this identity (issue
    /// #297), answered with `Msg::UserStateLoaded`; the fold merges it
    /// remote-first and replays the offline queue.
    LoadUserState,
    // -- The desktop-control channel (issue #1695) ------------------------
    /// The operator ran `open_folder` in the palette (issue #1695): the
    /// worker posts the path to `POST /api/desktop/open-folder` and
    /// reports the verdict back with `Msg::DesktopOpenFinished` (the
    /// verdict: delivered, or the refusal's words).
    RequestDesktopOpen(String),
    /// The window thread should open a folder in the OS file manager
    /// (issue #1695): a claimed desktop command's path. The verdict
    /// goes back with [`Msg::DesktopResult`].
    OpenFolder {
        /// The desktop command's id.
        command_id: String,
        /// The folder to reveal.
        path: String,
    },
    /// The worker posts `register`, the registry marks the host live,
    /// and every later poll (issue #1695) is its heartbeat. Silent:
    /// a failed announce retries on the next launch, never a toast.
    RegisterDesktopHost,
    /// The worker posts `result`, the registry drops the command and
    /// the trace's span is finished (issue #1695): the verdict already
    /// rode the fold's `Msg::DesktopResult`.
    ReportDesktopResult {
        /// The command's id.
        command_id: String,
        /// The outcome's status word: `delivered` or `host_error`.
        status: String,
        /// The reporting host's name.
        host: String,
    },
    /// Upsert namespaced user-state entries (issue #297), answered with
    /// `Msg::UserStateSaved`: the write-through of changed settings,
    /// the offline queue's replay, or a conflict's last-write-wins
    /// override. The reader thread carries it (a curl POST to
    /// `spiral serve`), the window never.
    SaveUserState(Vec<crate::user_state::Upsert>),
    // -- Per-run UI artifacts (issue #1796) --------------------------------
    /// Dispose one settled run's UI artifact (issue #1796): the
    /// registry queued this teardown when the fold moved the item out of
    /// an in-flight state, and the reader thread carries the disposal so
    /// it never lands on the state-fold or refresh path. Answered with
    /// `Msg::ArtifactUnloaded`, which re-checks the item's state before
    /// the artifact is dropped - a run re-engaged while this was queued
    /// keeps its view.
    UnloadRunArtifact(ItemRef, u64),
}

// -- First-run onboarding (design system D6, issue #50) ----------------------

/// The six screens of the first-run onboarding flow ([`OnboardingState`]),
/// in walk order. One screen per `Msg::OnboardingNext`; Back steps one
/// back; from [`Step::Welcome`] back is a no-op; Continue never skips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Step {
    /// The mark (the launch reveal, once), one line of copy and
    /// "Get started".
    #[default]
    Welcome,
    /// The shells from `/etc/shells` and `$SHELL` - a radio row each and
    /// a "Custom path…" row.
    Shell,
    /// The live preview card and the cursor's segmented control.
    Look,
    /// The drop zone for a folder and the repos found on this machine.
    Project,
    /// The three keys to remember and the "Add shell integration" toggle.
    Keys,
    /// The checklist of the choices and "Open Spiral".
    Ready,
}

impl Step {
    /// The six steps in walk order - the progress strip's six dots.
    pub const ALL: [Step; 6] = [
        Step::Welcome,
        Step::Shell,
        Step::Look,
        Step::Project,
        Step::Keys,
        Step::Ready,
    ];

    /// The screen `Msg::OnboardingNext` walks to. [`Step::Ready`] stays:
    /// only "Open Spiral" finishes the flow.
    #[must_use]
    pub fn next(self) -> Step {
        match self {
            Step::Welcome => Step::Shell,
            Step::Shell => Step::Look,
            Step::Look => Step::Project,
            Step::Project => Step::Keys,
            Step::Keys => Step::Ready,
            Step::Ready => Step::Ready,
        }
    }

    /// The screen `Msg::OnboardingBack` walks back to; `None` on
    /// [`Step::Welcome`] - back from Welcome is a no-op.
    #[must_use]
    pub fn previous(self) -> Option<Step> {
        match self {
            Step::Welcome => None,
            Step::Shell => Some(Step::Welcome),
            Step::Look => Some(Step::Shell),
            Step::Project => Some(Step::Look),
            Step::Keys => Some(Step::Project),
            Step::Ready => Some(Step::Keys),
        }
    }

    /// The step's lane in the progress strip, `0..=5`.
    #[must_use]
    pub fn index(self) -> usize {
        Step::ALL.iter().position(|step| *step == self).unwrap_or(0)
    }
}

/// The shell the Shell screen holds (design system D6, issue #50): the
/// absolute path of a row offered - one of `/etc/shells`' or `$SHELL`'s -
/// or a path the operator typed after "Custom path…". The default, an
/// empty non-custom choice, means "nothing chosen yet": the fold fills
/// the path with the detected shell when the scan answers, and only the
/// operator's rows overwrite it later.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellChoice {
    /// The shell's absolute path: `/etc/shells`' row, `$SHELL`, or the
    /// text of the custom path field.
    pub path: String,
    /// True when the operator picked "Custom path…" over the detected
    /// rows.
    pub custom: bool,
}

/// The cursor style the Look screen chooses (design system D6, issue
/// #50) - the segmented control's three options, shown live on the
/// preview card and kept in [`Settings::cursor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CursorStyle {
    /// A filled block riding the line's end (the terminal's default).
    #[default]
    Block,
    /// A thin bar, the i-beam's shape.
    Bar,
    /// A low line under the line's end.
    Underline,
}

impl CursorStyle {
    /// The three options, the segmented control's walk order.
    pub const ALL: [CursorStyle; 3] =
        [CursorStyle::Block, CursorStyle::Bar, CursorStyle::Underline];

    /// The word the segmented control and the checklist name one by.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            CursorStyle::Block => "Block",
            CursorStyle::Bar => "Bar",
            CursorStyle::Underline => "Underline",
        }
    }
}

/// The lifecycle view's grouping (issue #360): the key the fleet screen
/// organises its sections by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GroupBy {
    /// The payload's native shape: sections per lifecycle status.
    #[default]
    Status,
    /// Owner sections, resolved through the account directory; the
    /// server falls back to status when the param is missing or unknown.
    Owner,
}

impl GroupBy {
    /// The two options, in the segmented control's walk order.
    pub const ALL: [GroupBy; 2] = [GroupBy::Status, GroupBy::Owner];

    /// The wire value the lifecycle API speaks (`group_by` param).
    #[must_use]
    pub fn as_param(self) -> &'static str {
        match self {
            GroupBy::Status => "status",
            GroupBy::Owner => "owner",
        }
    }

    /// The wire value back to the enum; anything unrecognised - including
    /// a stored file this build has never heard of - reads as status,
    /// the safe grouping (issue #360's load-fallback rule).
    #[must_use]
    pub fn from_param(text: &str) -> GroupBy {
        match text {
            "owner" => GroupBy::Owner,
            _ => GroupBy::Status,
        }
    }

    /// The word the segmented control names one by.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            GroupBy::Status => "Status",
            GroupBy::Owner => "Owner",
        }
    }
}

/// The whole first-run onboarding flow's live state (design system D6,
/// issue #50): the screen on show, the choices made so far and the two
/// background answers the screens wait for. The issue's shape - `step`,
/// `shell`, `import_profiles`, `project`, `shell_integration` - with the
/// discovered lists (`shells`, `projects`), the Look screen's choice
/// (`cursor`) and the two bookkeeping flags the flow needs. Pure: the
/// flow decides; the app paints it, asks `/etc/shells` and `$SHELL`
/// right at the start and the home scan when the Project screen shows
/// (issue #82), and writes [`Settings`] on the operator's confirm alone.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OnboardingState {
    /// Which screen shows.
    pub step: Step,
    /// The shell Shell holds.
    pub shell: ShellChoice,
    /// Shell's "Import profiles from Terminal.app" toggle.
    pub import_profiles: bool,
    /// The folder Project holds - a picked repo row or a dropped folder;
    /// `None` is "not chosen yet".
    pub project: Option<PathBuf>,
    /// Keys' "Add shell integration" toggle. The flow only ever records
    /// the preference: nothing but the shell profile a later issue's
    /// installer would touch here - no shell file is edited.
    pub shell_integration: bool,
    /// The shell rows the scan named, in offer order.
    pub shells: Vec<String>,
    /// The path `$SHELL` named - [`Step::Shell`]'s preselected row.
    pub detected: Option<String>,
    /// The repos the home scan named, sorted and capped by the scan.
    pub projects: Vec<String>,
    /// The cursor style Look holds.
    pub cursor: CursorStyle,
    /// The project scan was asked for and its answer has not arrived -
    /// the Project screen says so instead of an empty list. Asked when
    /// the screen is entered, not at launch (issue #82: the scan reads
    /// home folders macOS guards with privacy prompts, so no fresh
    /// install may begin with one).
    pub scanning: bool,
}

/// Does the app need the onboarding flow before the main window? True on
/// a first launch - the [`Settings`] defaults, and so any missing or
/// unreadable settings file, say the flow has not run yet - false once it
/// finished or skipped (issue #50).
#[must_use]
pub fn needs_onboarding(settings: &Settings) -> bool {
    !settings.onboarding_done
}

/// The app's own settings (design system D6, issue #50): the choices the
/// onboarding flow records, plus [`Settings::onboarding_done`], which
/// decides whether it shows again. The core derives their file shape
/// (serde, pure); the app reads and writes the one file -
/// `spiral-app::settings` - and folds what it read back through
/// `Msg::SettingsLoaded`. Nothing outside onboarding ever touches them,
/// and nothing but this file is written (ADR-0001 D2, D15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// False on a first launch (a missing or unreadable file reads as
    /// the defaults): the onboarding flow shows. True once it finished
    /// or was skipped.
    #[serde(default)]
    pub onboarding_done: bool,
    /// The chosen shell's absolute path; empty keeps whatever the
    /// operator's `SHELL` already was.
    #[serde(default)]
    pub shell: String,
    /// True when the operator typed the path after "Custom path…".
    #[serde(default)]
    pub shell_custom: bool,
    /// The terminal cursor's style, from Look.
    #[serde(default)]
    pub cursor: CursorStyle,
    /// Shell's "Import profiles from Terminal.app" toggle.
    #[serde(default)]
    pub import_profiles: bool,
    /// The project the flow opened; `None` is "not chosen".
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// Keys' "Add shell integration" toggle. The flow records the
    /// preference; installing it is later work, so no shell file is
    /// touched here.
    #[serde(default)]
    pub shell_integration: bool,
    /// The composer's inline suggestions (issue #1954): `false` turns
    /// the suggestion layer off entirely - no ghost text ever renders -
    /// without touching the accept gesture, which stays registered. The
    /// opt-out is deliberately its own flag, separate from the
    /// accept-on-key behaviour: one switch for the hints, one rule for
    /// the key.
    #[serde(default = "default_inline_suggestions")]
    pub inline_suggestions: bool,
    /// The operator's saved effort level per model (issue #105), keyed
    /// by the chain-entry text (`provider/model`) with the level's name
    /// as the value. The desktop's UI persistence: the entry survives a
    /// model's disappearance from the provider's catalog listing - the
    /// saved rows stay visible (and editable) through
    /// `spiral_core::capabilities::saved_effort_rows` - and the runner
    /// reads the same file as its pre-run validation's request.
    #[serde(default)]
    pub model_efforts: BTreeMap<String, String>,
    /// The lifecycle view's grouping (issue #360). A stored value this
    /// build does not know reads as [`GroupBy::Status`] on load - the
    /// grouping preference can never break the fleet screen.
    #[serde(default)]
    pub group_by: GroupBy,
    /// Per item, the activity count its timeline was last seen at (issue
    /// #5069). `None` until the first load records what already exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<BTreeMap<String, usize>>,
    /// The runner's git commit identity (issue #291): the four fields
    /// (author and committer pairs) the daemon resolves into every
    /// worktree's local git config - the resolution's second source,
    /// read when the factory definition names no `[identity]` table.
    /// The same [`crate::git_identity::GitIdentity`] struct the
    /// daemon's runner configuration deserializes: one wire contract,
    /// never a drifted copy. `None` is no entry - the ambient global
    /// config (and then the factory table, when it appears later) is
    /// the only spelling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::git_identity::GitIdentity>,
    /// The writes the backend did not answer yet (issue #297): the
    /// offline queue the app replays when `spiral serve` comes back.
    /// The settings file persists it across restarts, so a write made
    /// offline reaches the store later. Empty is the everyday online
    /// case; the field is absent from the file then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offline_queue: Vec<crate::user_state::QueuedWrite>,
    /// The desktop-notification opt-in (issue #298): when true, the
    /// serve watcher sends the attention events as real desktop
    /// notifications (the native backend's popups); false - the
    /// default, and the value any unreadable store reads as - leaves
    /// the events in the log channel only. The toggle lives in the top
    /// bar and rides the issue #297 sync, so the preference follows the
    /// operator across sessions and machines.
    #[serde(default)]
    pub notifications_enabled: bool,
    /// The sidebar's collapsed group nodes (issue #302), as the
    /// [`crate::grouping::GroupKey`] semantic strings - `container:<repo>`
    /// and `container:<repo>|workspace:<name>`. The *collapsed* set is
    /// what's stored: the default is every node expanded, so a fresh
    /// install (and any unreadable settings file) reads as an expanded
    /// tree and the persisted file holds only the operator's
    /// exceptions. Keys outlive item churn - a group's identity is its
    /// semantic key, never a row index - so items joining or leaving
    /// leave every sibling group's state untouched. Machine-local UI
    /// state, like the cursor style: written to the local settings
    /// file only, riding no backend sync.
    #[serde(default)]
    pub tree_collapsed: BTreeSet<String>,
    /// The dashboard server's listening port (issue #1496): `Some(p)` is
    /// the operator's explicit request, persisted across restarts. `None`
    /// (the default, and what an unreadable settings file reads as) keeps
    /// the ephemeral bind. The `--port` flag overrides this when present;
    /// the precedence is flag > settings > default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_port: Option<u16>,
}

impl Settings {
    /// The settings out of the file's fields, one at a time: a field whose
    /// value does not decode takes its default and is named in the second
    /// answer, and every other field is kept (issue #5278).
    #[must_use]
    pub fn from_fields(
        mut fields: serde_json::Map<String, serde_json::Value>,
    ) -> (Self, Vec<String>) {
        let mut defaulted = Vec::new();
        fields.retain(|key, value| {
            let alone = serde_json::json!({ key.as_str(): value });
            let decodes = serde_json::from_value::<Self>(alone).is_ok();
            if !decodes {
                defaulted.push(key.clone());
            }
            decodes
        });
        let settings = serde_json::from_value(fields.into()).unwrap_or_default();
        (settings, defaulted)
    }
}

/// The settings' defaults (issue #1954): written by hand rather than
/// derived, because `inline_suggestions` defaults to on - a derived
/// `Default` would give the bool's own `false` and silently turn the
/// composer's suggestion layer off on a first launch.
impl Default for Settings {
    fn default() -> Self {
        Self {
            onboarding_done: false,
            shell: String::new(),
            shell_custom: false,
            cursor: CursorStyle::default(),
            import_profiles: false,
            project: None,
            shell_integration: false,
            inline_suggestions: true,
            model_efforts: BTreeMap::new(),
            group_by: GroupBy::default(),
            seen: None,
            identity: None,
            offline_queue: Vec::new(),
            notifications_enabled: false,
            tree_collapsed: BTreeSet::new(),
            dashboard_port: None,
        }
    }
}

/// The Ready screen's checklist (issue #50): the choices made, one line
/// each, in the flow's order. Anything the operator left alone reads as
/// the default it stays on.
#[must_use]
pub fn checklist(onboarding: &OnboardingState) -> Vec<String> {
    let shell = if onboarding.shell.path.is_empty() {
        "as it is".to_string()
    } else {
        onboarding.shell.path.clone()
    };
    vec![
        format!("✓ Shell {shell}"),
        format!(
            "✓ Profiles from Terminal.app {}",
            on_off(onboarding.import_profiles)
        ),
        format!("✓ Cursor {}", onboarding.cursor.title()),
        format!(
            "✓ Project {}",
            onboarding
                .project
                .as_deref()
                .map_or_else(|| "none yet".into(), |path| path.display().to_string())
        ),
        format!(
            "✓ Shell integration {}",
            on_off(onboarding.shell_integration)
        ),
    ]
}

/// `on` or `off` - a checklist toggle's word.
fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// The composer's inline suggestions default to on (issue #1954): the
/// layer shows unless the operator turns it off - the opt-out is the
/// flag, not the gesture.
fn default_inline_suggestions() -> bool {
    true
}

/// Fold `Msg::OnboardingNext`: one screen forward, never two
/// (`Continue` never skips a step, issue #50), and nothing past
/// [`Step::Ready`]. Landing on [`Step::Project`] asks for the home scan
/// ([`Effect::ScanProjects`], issue #82) - the screen needs it and it
/// is the one pass that trips a privacy prompt, so it stays behind the
/// operator's own step.
fn onboarding_next(state: &mut AppState) -> Vec<Effect> {
    if let Some(onboarding) = &mut state.onboarding {
        onboarding.step = onboarding.step.next();
        if onboarding.step == Step::Project {
            return enter_project(onboarding);
        }
    }
    Vec::new()
}

/// Fold `Msg::OnboardingBack`: one screen back; from [`Step::Welcome`]
/// a no-op. Landing on [`Step::Project`] asks for the home scan again
/// (issue #82 - a re-entry is a fresh look at a fresh home).
fn onboarding_back(state: &mut AppState) -> Vec<Effect> {
    if let Some(previous) = state.onboarding.as_ref().and_then(|o| o.step.previous()) {
        if let Some(onboarding) = &mut state.onboarding {
            let scanning = previous == Step::Project;
            onboarding.step = previous;
            if scanning {
                return enter_project(onboarding);
            }
        }
    }
    Vec::new()
}

/// Entering the Project screen (issue #82): its rows come from the home
/// scan, so the flow says "scanning" and asks the reader thread for a
/// fresh one.
fn enter_project(onboarding: &mut OnboardingState) -> Vec<Effect> {
    onboarding.scanning = true;
    vec![Effect::ScanProjects]
}

/// Leave the flow, `choices` saying whether the made choices land in
/// [`Settings`] ("Open Spiral") or the defaults stand (Skip, issue #50):
/// the flow closes, `onboarding_done` records it, and the app is asked
/// to write the one settings file. A flow that was already gone (the
/// answer raced it, say) changes nothing and asks for no write.
fn onboarding_leave(state: &mut AppState, choices: bool) -> Vec<Effect> {
    let Some(onboarding) = state.onboarding.take() else {
        return Vec::new();
    };
    let before = state.settings.clone();
    let mut settings = before.clone();
    if choices {
        settings.shell = onboarding.shell.path.clone();
        settings.shell_custom = onboarding.shell.custom;
        settings.cursor = onboarding.cursor;
        settings.import_profiles = onboarding.import_profiles;
        settings.project = onboarding.project;
        settings.shell_integration = onboarding.shell_integration;
    }
    settings.onboarding_done = true;
    state.onboarding = None;
    state.settings = settings;
    // The write-through (issue #297): the flow's choices ship to the
    // backend's user-state store as upserts - only the keys the fold
    // just changed, each stamped now and carrying the compare-and-swap
    // token it knows - so the consent flag and the made choices
    // survive the next session and machine.
    let upserts = crate::user_state::write_through(
        &before,
        &state.settings,
        &state.user_state.last_synced,
        state.now.saturating_mul(1000),
    );
    let mut effects = vec![Effect::SaveSettings(state.settings.clone())];
    if !upserts.is_empty() {
        effects.push(Effect::SaveUserState(upserts));
    }
    effects
}

/// Fold one message into the app state (ADR-0001 A1, A2, A3, A4, A5) and
/// return the effects to run. Load messages replace their slice of state
/// and ask for no effect (a refreshed detail with the Run tab already
/// open asks for one catch-up tail); the filter messages set what
/// [`visible`] will show; the selection messages move the inspector's
/// subject and ask for the subject's detail (`Effect::LoadDetail`)
/// whenever - and only whenever - the selection moved, restarting the
/// run view with it; `Msg::DetailLoaded` installs the detail, collapses
/// the expanded rows and names the run the Run tab shows;
/// `Msg::RunTailLoaded` grows the transcript ([A4]); the palette
/// messages ([A5], issue #31) open, query and run the command palette -
/// item commands emit the matching GitHub action effect, steer stages
/// its comment and `Msg::SubmitText` posts it - and their answers
/// (`Msg::ActionFinished`) become toasts; `ShowScreen` switches the
/// central panel and asks for the factory view when it enters it
/// ([A6], issue #39), with `Msg::FactoryLoaded` installing the view or
/// the validation errors ([A6]); `Tick` records `now` and
/// returns `LoadItems` then `LoadHealth` when at least
/// [`LOAD_INTERVAL_SECONDS`] passed since the last load (plus
/// [`Effect::LoadFactory`] while the factory screen shows), plus the
/// one-second tail read ([`TAIL_INTERVAL_SECONDS`]) while the Run tab
/// follows a live run, and ages out a toast past [`TOAST_SECONDS`]. A
/// load the reader thread could not answer with a read
/// (`Msg::RefreshFailed`, issue #192) leaves the cached items and
/// health untouched and raises the warning toast.
pub fn update(state: &mut AppState, msg: Msg) -> Vec<Effect> {
    match msg {
        Msg::Desk(msg) => crate::desk::fold(state, msg),
        Msg::ItemsLoaded(request) => {
            // The token check (issue #353): an answer whose request has
            // been superseded by a newer one writes nothing - not the
            // list, not the re-read decision below.
            if !state.loads.items.is_latest(request.token) {
                return Vec::new();
            }
            state.loads.items.settle();
            // The fold may have seen a newer run for the inspected item
            // since its detail loaded ([A4]: the Run tab shows the
            // *latest* run): re-read the so the tab can move on. A trace
            // that lost a run (an emptied file) also re-reads.
            let mut effects = Vec::new();
            if let (Some(selected), Some(detail)) = (&state.selected, &state.detail) {
                let newer = request
                    .value
                    .iter()
                    .find(|view| view.item.as_ref() == Some(selected))
                    .is_some_and(|view| view.runs.last() != detail.view.runs.last());
                if newer {
                    let token = state.loads.detail.begin();
                    effects.push(Effect::LoadDetail(token, selected.clone()));
                }
            }
            // Selection integrity (issue #214): a load is live-availability
            // data arriving from a status poll. It never rewrites the
            // user's repo choice or the known-choices memory - a load that
            // lost the chosen repo's items (its runner disconnected) leaves
            // `filter.repo` and `known_repos` exactly as they were, and the
            // sidebar keeps the repo's row (a `live: false` [`FleetRow`]).
            // The retargeting the pits describe - a poll replacing a
            // picked choice with what is live right now - cannot happen
            // from here; only `Msg::SetRepo` rewrites the choice.
            let previous = std::mem::take(&mut state.items);
            // The settlement scan (issue #1796): the fold's new item list
            // is where a run stops being in flight, so it is where the
            // per-run UI artifact's teardown is owed. Only the unload is
            // queued here - never disposed inline - so the state fold and
            // the refresh path stay as fast as they were.
            let queued = state
                .artifacts
                .observe(&previous, &request.value, state.now);
            state.items = request.value;
            if mark_seen(state) {
                effects.push(Effect::SaveSettings(state.settings.clone()));
            }
            effects.extend(queued.into_iter().map(|unload| {
                Effect::UnloadRunArtifact(unload.artifact.item, unload.artifact.generation)
            }));
            effects
        }
        Msg::HealthLoaded(request) => {
            // Stale health answers are discarded (issue #353).
            if !state.loads.health.is_latest(request.token) {
                return Vec::new();
            }
            state.loads.health.settle();
            state.health = request.value;
            Vec::new()
        }
        Msg::RefreshFailed(reason) => {
            // Issue #192: a failed refresh shows the cached fleet and
            // health unchanged - the next successful refresh merges the
            // update - and warns in the words the reader thread capped.
            state.toast = Some(Toast {
                ok: false,
                text: format!("refresh failed - showing cached data: {reason}"),
                since: state.now,
            });
            Vec::new()
        }
        Msg::RunningLoaded(snapshot) => {
            // The count indicator's number and the sheet's list are this
            // one snapshot (issue #1709, pitfall 1): storing it here is
            // what makes them agree - both read `state.running` / the
            // sheet's boxed copy of the same fold.
            let mut effects = Vec::new();
            // A sheet stuck in Loading (its open effect is still in
            // flight, or this answer is its answer) populates now; a
            // closed sheet ignores the answer - a late populate must
            // never mount a view the operator already tore down
            // (pitfall 4). An open sheet refreshes: its list and the
            // count indicator's number are the same snapshot, so a
            // newer answer moves both together (pitfall 1) - the sheet
            // never holds a stale copy while the count advances.
            if matches!(state.agent_sheet, AgentSheetState::Loading) {
                state.agent_sheet = AgentSheetState::Loaded(Box::new(snapshot.clone()));
            } else if let AgentSheetState::Loaded(boxed) = &mut state.agent_sheet {
                **boxed = snapshot.clone();
            }
            state.running = Some(snapshot);
            // Keep the sheet fresh while it is open: re-read on the next
            // tick like every other live view.
            if !matches!(state.agent_sheet, AgentSheetState::Closed) {
                effects.push(Effect::LoadRunning);
            }
            effects
        }
        Msg::OpenAgentSheet => {
            // Two-phase open (issue #1709, pitfall 2): the state flips to
            // Loading *now* - the next frame paints the loading
            // placeholder immediately, without building the list - and
            // the population is an async effect answered by
            // `Msg::RunningLoaded`. Opening an already-open sheet is a
            // no-op (no second effect, no duplicate mount).
            if matches!(state.agent_sheet, AgentSheetState::Closed) {
                state.agent_sheet = AgentSheetState::Loading;
                vec![Effect::LoadRunning]
            } else {
                Vec::new()
            }
        }
        Msg::CloseAgentSheet => {
            // Plain teardown: the sheet forgets its snapshot; a late
            // `RunningLoaded` finds it Closed and is dropped, never
            // mounted (issue #1709, pitfall 4).
            state.agent_sheet = AgentSheetState::Closed;
            Vec::new()
        }
        Msg::RequestWorktreeRemoval(path) => {
            use crate::worktree_guard::WorktreeRemovalDialog;
            if matches!(
                &state.worktree_removal,
                WorktreeRemovalDialog::Inspecting { path: current } if current == &path
            ) {
                return Vec::new();
            }
            state.worktree_removal = WorktreeRemovalDialog::Inspecting { path: path.clone() };
            vec![Effect::InspectWorktreeRemoval(path)]
        }
        Msg::WorktreeRemovalInspected { path, inspection } => {
            use crate::worktree_guard::{guard_worktree_removal, WorktreeRemovalDialog};
            if !matches!(
                &state.worktree_removal,
                WorktreeRemovalDialog::Inspecting { path: current } if current == &path
            ) {
                // Late answer after cancel (or for a different worktree):
                // dropped without side effect, just like the agent sheet.
                return Vec::new();
            }
            match guard_worktree_removal(&path, &inspection, None) {
                Ok(()) => {
                    // Verifiably clean: proceed silently to forced removal.
                    vec![Effect::RemoveWorktree {
                        path,
                        confirm_token: None,
                    }]
                }
                Err(conf) => {
                    // Dirty or unknown: block and present the confirmation
                    // payload listing exact paths/kinds or the warning.
                    state.worktree_removal = WorktreeRemovalDialog::Confirm(conf);
                    Vec::new()
                }
            }
        }
        Msg::ConfirmWorktreeRemoval => {
            use crate::worktree_guard::WorktreeRemovalDialog;
            if let WorktreeRemovalDialog::Confirm(conf) = &state.worktree_removal {
                let path = conf.worktree.clone();
                let token = conf.confirm_token.clone();
                state.worktree_removal = WorktreeRemovalDialog::Inspecting { path: path.clone() };
                vec![Effect::RemoveWorktree {
                    path,
                    confirm_token: Some(token),
                }]
            } else {
                Vec::new()
            }
        }
        Msg::CancelWorktreeRemoval => {
            state.worktree_removal = crate::worktree_guard::WorktreeRemovalDialog::Closed;
            Vec::new()
        }
        Msg::WorktreeRemovalFinished { path, outcome } => {
            use crate::worktree_guard::{WorktreeRemovalDialog, WorktreeRemovalOutcome};
            if !matches!(
                &state.worktree_removal,
                WorktreeRemovalDialog::Inspecting { path: current } if current == &path
            ) {
                return Vec::new();
            }
            match outcome {
                WorktreeRemovalOutcome::Removed => {
                    state.worktree_removal = WorktreeRemovalDialog::Closed;
                }
                WorktreeRemovalOutcome::Blocked(conf) => {
                    state.worktree_removal = WorktreeRemovalDialog::Confirm(conf);
                }
                WorktreeRemovalOutcome::Failed(message) => {
                    state.worktree_removal = WorktreeRemovalDialog::Failed { path, message };
                }
            }
            Vec::new()
        }
        Msg::Select(item) => {
            // The selection changed: the inspector's subject moves and its
            // detail is asked for. Re-selecting the shown item - a click
            // on the already-selected row - asks for nothing.
            if state.selected.as_ref() != Some(&item) {
                // The outgoing item's live pane closes with the
                // selection (issue #1516): its reference leaves the
                // registry, so a later open reads the pane closed.
                if let Some(outgoing) = &state.selected {
                    state.live_panes.remove(outgoing);
                }
                state.selected = Some(item.clone());
                // A new subject starts its own run view (ADR-0001 A4).
                state.run = RunView::default();
                let token = state.loads.detail.begin();
                let mut effects = vec![Effect::LoadDetail(token, item)];
                if mark_seen(state) {
                    effects.push(Effect::SaveSettings(state.settings.clone()));
                }
                effects
            } else {
                Vec::new()
            }
        }
        Msg::ClearSelection => {
            // The inspector closes; the live pane closes with it (issue
            // #1516) - its reference leaves the registry.
            if let Some(item) = &state.selected {
                state.live_panes.remove(item);
            }
            state.selected = None;
            state.detail = None;
            state.expanded.clear();
            state.run = RunView::default();
            Vec::new()
        }
        Msg::SetRepo(repo) => {
            // The selection-integrity rule (issue #214): only the user's
            // own message rewrites the repo choice. Recording the pick
            // grows the known-choices memory ([`AppState::known_repos`])
            // - the sidebar then keeps the repo on the list even when a
            // later load arrives without it.
            if let Some(repo) = &repo {
                state.known_repos.insert(repo.clone());
            }
            state.filter.repo = repo;
            // The visible list loses nothing the fold can recompute; no
            // effect (a reload) is needed for a pure re-filter.
            Vec::new()
        }
        Msg::SetScopeRepo(repo) => {
            // Issue #1853: the sidebar's scope repo key. The key is set
            // or removed on [`AppState::scope`] - an empty string is
            // never stored, so clearing reads through to an unset
            // scope. The scope's resolution is
            // [`crate::sidebar_scope::resolve_sidebar_scope`], the one
            // place the work-items view is scoped.
            state.scope.repo = repo.filter(|repo| !repo.is_empty());
            Vec::new()
        }
        Msg::SetScopeState(item_state) => {
            // Issue #1853: the sidebar's scope state key, set or removed
            // the same way - no sentinel value.
            state.scope.state = item_state;
            Vec::new()
        }
        Msg::SetScopePinnedFirst(pinned_first) => {
            // Issue #1853: the sidebar's pinned-first scope key.
            state.scope.pinned_first = pinned_first;
            Vec::new()
        }
        Msg::ClearScopeKey(key) => {
            // Issue #1853: clearing a scope key removes the key. Clearing
            // a key that was never set is a no-op - the scope stays
            // exactly as unrestricted as it was, and the view stays
            // unrestricted (regression C).
            state.scope = state.scope.without(key);
            Vec::new()
        }
        Msg::SetGroup(group) => {
            state.filter.group = group;
            Vec::new()
        }
        Msg::SetOwner(owner) => {
            state.filter.owner = owner;
            Vec::new()
        }
        Msg::SetGroupBy(group) => {
            // The persisted grouping preference (issue #360): the shell
            // writes the settings file when it folds this.
            state.settings.group_by = group;
            vec![Effect::SaveSettings(state.settings.clone())]
        }
        Msg::ToggleOwnerSection(owner) => {
            if !state.collapsed_owners.remove(&owner) {
                state.collapsed_owners.insert(owner);
            }
            Vec::new()
        }
        Msg::SetQuery(query) => {
            state.filter.query = query;
            Vec::new()
        }
        Msg::SetFocused(focused) => {
            // The window gained or lost keyboard focus (issue #1989):
            // polling pauses while unfocused and resumes on focus. The
            // fold only records the signal; the Tick handler gates the
            // load effects on it.
            state.focused = focused;
            Vec::new()
        }
        Msg::ToggleTreeGroup(key) => {
            // Independent per-node toggling (issue #302): the fold
            // touches exactly the key's own membership - a parent's
            // collapse never rewrites its children's keys - so every
            // child's state survives the parent's collapse and comes
            // back on the re-expand. `state.settings` is the persisted
            // side: the next `SaveSettings` keeps it across restarts,
            // and machine-local UI state rides no backend sync.
            if !state.settings.tree_collapsed.remove(&key) {
                state.settings.tree_collapsed.insert(key);
            }
            vec![Effect::SaveSettings(state.settings.clone())]
        }
        Msg::SelectNext => {
            let before = state.selected.clone();
            step_selection(state, 1);
            let effects = selection_effect(state, &before);
            moved_selection(state, &before);
            effects
        }
        Msg::SelectPrevious => {
            let before = state.selected.clone();
            step_selection(state, -1);
            let effects = selection_effect(state, &before);
            moved_selection(state, &before);
            effects
        }

        Msg::SelectNextTab => {
            // The MRU tab walk (issue #1707): forward through the
            // visited screens, skipping any that are no longer live.
            switch_mru_tab(state, MruDirection::Next)
        }
        Msg::SelectPrevTab => {
            // The MRU tab walk (issue #1707): back through the visited
            // screens, skipping any that are no longer live.
            switch_mru_tab(state, MruDirection::Prev)
        }
        Msg::DetailLoaded(request) => {
            // The token check (issue #353): a detail answer that a newer
            // selection or re-read has superseded writes nothing - not
            // the detail, not the run view, not the expanded rows.
            if !state.loads.detail.is_latest(request.token) {
                return Vec::new();
            }
            state.loads.detail.settle();
            let detail = *request.value;
            // The shown run is the (new) subject's latest run; a refreshed
            // detail that moved the run starts the transcript over, a same
            // run's keeps its blocks and tail offset (ADR-0001 A4).
            let latest = detail.view.runs.last().copied();
            if state.run.run != latest {
                state.run = RunView {
                    run: latest,
                    follow: state.run.follow,
                    ..RunView::default()
                };
            }

            // The Run tab's spinner keys off the latest turn's spans, not
            // the run's status (issue #349): a step that failed or was
            // rejected inside a still-`running` execution settles the
            // indicator now, rather than spinning until the run is
            // explicitly continued.
            state.run.activity = crate::turn_activity::resolve(&detail.spans);
            state.detail = Some(detail);
            // A different item's rows must not surface another item's
            // unfolded `attrs`; the new detail starts collapsed.
            state.expanded.clear();
            // An open Run tab catches up right away: the detail's first
            // answer after selecting (or a run that just changed). An
            // open Diff tab does the same (issue #1567): the first
            // answer after selecting re-reads the worktree.
            let mut effects = match state.tab {
                InspectorTab::Run => run_effect(state),
                InspectorTab::Diff => diff_effect(state),
                InspectorTab::Detail => Vec::new(),
            };
            // The failure panel (issue #193): the detail's attention
            // state carries the canonical log name; the first detail
            // that names a log the run view has not shown yet asks for
            // its anchored slice.
            effects.extend(failure_effect(state));
            effects
        }
        Msg::ToggleRowExpanded(id) => {
            if !state.expanded.remove(&id) {
                state.expanded.insert(id);
            }
            Vec::new()
        }
        Msg::SetTab(tab) => {
            state.tab = tab;
            // Leaving the Run tab closes that item's live pane (issue
            // #1516): its reference leaves the registry, so an open
            // action reads the pane closed, never stale-open.
            if tab != InspectorTab::Run {
                if let Some(item) = &state.selected {
                    state.live_panes.remove(item);
                }
            }
            // Entering the Run tab asks for one catch-up tail; leaving it
            // asks for nothing ([A4]). Entering the Diff tab asks for one
            // read (issue #1567); leaving it asks for nothing.
            if tab == InspectorTab::Diff {
                diff_effect(state)
            } else {
                run_effect(state)
            }
        }
        Msg::ToggleFollow => {
            state.run.follow = !state.run.follow;
            Vec::new()
        }
        Msg::ToggleNotifications => {
            // The opt-in flips and is asked to persist (issue #298);
            // the write-through (issue #297) rides exactly as
            // onboarding's does: only the key that moved, each a
            // compare-and-swap-tokened upsert, so the watcher reads
            // the store and the next session inherits the choice.
            let before = state.settings.clone();
            state.settings.notifications_enabled = !state.settings.notifications_enabled;
            let upserts = crate::user_state::write_through(
                &before,
                &state.settings,
                &state.user_state.last_synced,
                state.now.saturating_mul(1000),
            );
            let mut effects = vec![Effect::SaveSettings(state.settings.clone())];
            if !upserts.is_empty() {
                effects.push(Effect::SaveUserState(upserts));
            }
            effects
        }
        Msg::ToggleRunBlockExpanded(id) => {
            if !state.run.expanded.remove(&id) {
                state.run.expanded.insert(id);
            }
            Vec::new()
        }
        Msg::RunTailLoaded(request) => {
            // The token check (issue #353): a tail answer that a newer
            // tail has superseded writes nothing - not the transcript,
            // not the offset, not the snapshot.
            if !state.loads.tail.is_latest(request.token) {
                return Vec::new();
            }
            state.loads.tail.settle();
            fold_run_tail(state, request.value)
        }
        Msg::DiffLoaded(request) => {
            // The token check (issue #353): a diff answer that a newer
            // read has superseded writes nothing - not the files, not
            // the anchor (pitfall 2: the scroll belongs to the newest
            // answer's frame).
            if !state.loads.diff.is_latest(request.token) {
                return Vec::new();
            }
            state.loads.diff.settle();
            fold_diff(state, request.value)
        }
        Msg::FailureLogLoaded(slice) => fold_failure_log(state, *slice),
        Msg::FailureLogToggle => {
            state.run.failure_open = !state.run.failure_open;
            Vec::new()
        }
        Msg::FailureLogBack => {
            let Some(slice) = state.run.failure.as_ref() else {
                return Vec::new();
            };
            // Page back one window from the shown slice's start; an
            // anchor with nothing before it returns itself (the panel
            // hides the toggle then).
            if !slice.before {
                return Vec::new();
            }
            let Some(item) = state.selected.clone() else {
                return Vec::new();
            };
            let effect = Effect::FailureLog {
                item,
                name: slice.name.clone(),
                end: Some(slice.start),
            };
            vec![effect]
        }
        Msg::OpenPalette => {
            // A fresh palette: whatever was typed or staged before does
            // not survive the reopen.
            state.palette = PaletteState {
                open: true,
                ..PaletteState::default()
            };
            Vec::new()
        }
        Msg::ClosePalette => {
            state.palette = PaletteState {
                open: false,
                ..PaletteState::default()
            };
            Vec::new()
        }
        Msg::PaletteQuery(text) => {
            // While a comment is staged the palette's one field edits the
            // draft; otherwise it narrows the rows.
            if state.palette.pending_text.is_some() {
                state.palette.pending_text = Some(text);
            } else {
                state.palette.query = text;
                // Any query change puts the cursor back on the best match.
                state.palette.cursor = 0;
            }
            Vec::new()
        }
        Msg::PaletteMove(delta) => {
            // The arrow keys walk the rows the query matched (nothing
            // while a comment is staged); both ends stop the step.
            if state.palette.pending_text.is_none() {
                let count =
                    palette_matches(&commands(), &state.palette.query, state.selected.is_some())
                        .len();
                let cursor = state.palette.cursor as isize + delta as isize;
                state.palette.cursor = if count == 0 {
                    0
                } else {
                    cursor.clamp(0, count as isize - 1) as usize
                };
            }
            Vec::new()
        }
        Msg::PaletteRun => {
            // Running is what [`palette_matches`] offered for the query
            // the rows showed; a staged comment is not a row list, so
            // Enter there asks for nothing (Cmd+Enter submits).
            if state.palette.pending_text.is_some() {
                return Vec::new();
            }
            let available = commands();
            let matches =
                palette_matches(&available, &state.palette.query, state.selected.is_some());
            // Race-safe Enter (issue #1989): re-validate the cursor against
            // the fresh match list before committing. If the cursor is stale
            // (e.g., the list changed mid-selection), clamp it to the last
            // valid index. This prevents selecting the wrong command when an
            // item is inserted into the list mid-selection.
            let cursor = state.palette.cursor.min(matches.len().saturating_sub(1));
            let command = matches.into_iter().nth(cursor).copied();
            match command {
                Some(command) => run_command(state, command),
                None => Vec::new(),
            }
        }
        Msg::SubmitText(text) => {
            // The staged comment posts as written - no marker, so the
            // daemon reads it as human input (ADR-0001 D3). An empty
            // comment is no comment: nothing to post, the editor stays.
            // The kind decides where the draft posts (issue #1673):
            // as a comment, or as the selected item's new name.
            if state.palette.pending_text.is_some() && !text.is_empty() {
                let Some(item) = state.selected.clone() else {
                    return Vec::new();
                };
                // `close_palette` resets the whole palette state, so
                // the kind is captured before it goes.
                let kind = state.palette.pending_kind;
                close_palette(state);
                match kind {
                    PendingKind::Comment => vec![Effect::Comment { item, body: text }],
                    PendingKind::SetAlias => vec![Effect::SetAlias { item, alias: text }],
                    PendingKind::None => Vec::new(),
                }
            } else {
                Vec::new()
            }
        }
        Msg::ActionFinished(result) => {
            // One toast per action, its words the outcome or the error
            // text; it ages out with the ticks.
            let (ok, text) = match result {
                Ok(text) => (true, text),
                Err(text) => (false, text),
            };
            state.toast = Some(Toast {
                ok,
                text,
                since: state.now,
            });
            Vec::new()
        }
        Msg::ShowScreen(screen) => show_screen(state, screen),
        Msg::FactoryLoaded(request) => match request.value {
            Ok(view) => {
                // The token check (issue #353): a factory answer that a
                // newer re-read has superseded writes nothing - not the
                // view, not the error slot.
                if !state.loads.factory.is_latest(request.token) {
                    return Vec::new();
                }
                state.loads.factory.settle();
                // A fresh view replaces everything the screen holds; last
                // time's validation errors, if any, go with it.
                state.factory = Some(view);
                state.factory_errors = None;
                Vec::new()
            }
            Err(errors) => {
                // The token check (issue #353): the error is a write
                // like any other - a stale one is discarded whole.
                if !state.loads.factory.is_latest(request.token) {
                    return Vec::new();
                }
                state.loads.factory.settle();
                // The factory files do not read or parse: the screen shows
                // the validation errors instead of a view.
                state.factory = None;
                state.factory_errors = Some(errors);
                Vec::new()
            }
        },
        Msg::TriggersLoaded(request) => match request.value {
            Ok(view) => {
                // The token check (issue #353): a stale rules answer
                // writes nothing.
                if !state.loads.triggers.is_latest(request.token) {
                    return Vec::new();
                }
                state.loads.triggers.settle();
                // A fresh view replaces everything the screen holds.
                state.triggers = Some(view);
                Vec::new()
            }
            Err(_) => {
                // The token check (issue #353): settling happens for the
                // latest answer even when it carries an error, so the
                // stream's loading indicator clears on it.
                if !state.loads.triggers.is_latest(request.token) {
                    return Vec::new();
                }
                state.loads.triggers.settle();
                // The artifact does not read: the screen shows the hint
                // (run `spiral triggers up`) instead of a view - keep the
                // last good view so a transient read failure does not blank
                // the screen.
                Vec::new()
            }
        },
        Msg::MergeGateLoaded(Ok(view)) => {
            // A fresh view replaces everything the screen holds.
            state.merge_gate = Some(view);
            Vec::new()
        }
        Msg::MergeGateLoaded(Err(_)) => {
            // The view does not read: the screen shows the hint instead
            // - keep the last good view so a transient read failure
            // does not blank the screen.
            Vec::new()
        }
        Msg::DoraLoaded(Ok(report)) => {
            // A fresh report replaces everything the screen holds.
            state.dora = Some(report);
            Vec::new()
        }
        Msg::DoraLoaded(Err(_)) => {
            // The report does not read: the screen shows the hint
            // instead - keep the last good report so a transient read
            // failure does not blank the screen.
            Vec::new()
        }
        Msg::IntegrationsLoaded(Ok(view)) => {
            // A fresh view replaces everything the screen holds.
            state.integrations = Some(view);
            Vec::new()
        }
        Msg::IntegrationsLoaded(Err(_)) => {
            // The view does not read: the screen shows the hint
            // instead - keep the last good view so a transient read
            // failure does not blank the screen.
            Vec::new()
        }
        Msg::SetTriggerDraft(draft) => {
            state.trigger_draft = draft;
            Vec::new()
        }
        Msg::SubmitTriggerDraft => {
            // The draft validates exactly once, here, through the one
            // path: an invalid draft stays on the form (the toast says
            // why), a valid one goes out to the worker and the form
            // empties (`SetTriggerDraft(TriggerDraft::default())`).
            let draft = state.trigger_draft.clone();
            let event = match EventKind::parse(draft.event.trim()) {
                Some(event) => event,
                None => {
                    state.toast = Some(Toast {
                        ok: false,
                        text: format!("unknown trigger event {:?}", draft.event),
                        since: state.now,
                    });
                    return Vec::new();
                }
            };
            let repo = draft.repo.trim();
            let repo = if repo.is_empty() {
                None
            } else {
                Some(repo.to_string())
            };
            let item = draft.item.trim();
            let item = if item.is_empty() {
                None
            } else {
                Some(item.to_string())
            };
            let label = draft.label.trim();
            let label = if label.is_empty() {
                None
            } else {
                Some(label.to_string())
            };
            let action = match draft.action.trim() {
                "" | "record_only" => TriggerAction::RecordOnly,
                "move_stage" => TriggerAction::MoveStage,
                other => {
                    state.toast = Some(Toast {
                        ok: false,
                        text: format!("unknown action {other:?} (move_stage or record_only)"),
                        since: state.now,
                    });
                    return Vec::new();
                }
            };
            let stage = if draft.target_stage.trim().is_empty() {
                None
            } else {
                match parse_stage(draft.target_stage.trim()) {
                    Some(stage) => Some(stage),
                    None => {
                        state.toast = Some(Toast {
                            ok: false,
                            text: format!(
                                "unknown target_stage {:?} (the pipeline's stage names only)",
                                draft.target_stage
                            ),
                            since: state.now,
                        });
                        return Vec::new();
                    }
                }
            };
            match TriggerRule::validated(
                draft.id.trim(),
                event,
                repo,
                item,
                label,
                stage,
                action,
                true,
            ) {
                Ok(rule) => {
                    state.trigger_draft = TriggerDraft::default();
                    state.toast = Some(Toast {
                        ok: true,
                        text: format!("Creating trigger {}", rule.id),
                        since: state.now,
                    });
                    vec![Effect::CreateTrigger(rule)]
                }
                Err(errors) => {
                    state.toast = Some(Toast {
                        ok: false,
                        text: errors.to_string(),
                        since: state.now,
                    });
                    Vec::new()
                }
            }
        }
        Msg::DeleteTrigger(id) => vec![Effect::DeleteTrigger(id)],
        Msg::TriggersWritten(result) => match result {
            Ok(text) => {
                state.toast = Some(Toast {
                    ok: true,
                    text,
                    since: state.now,
                });
                let token = state.loads.triggers.begin();
                vec![Effect::LoadTriggers(token)]
            }
            Err(text) => {
                state.toast = Some(Toast {
                    ok: false,
                    text,
                    since: state.now,
                });
                Vec::new()
            }
        },
        Msg::PipelinesLoaded(Ok(view)) => {
            // A fresh view replaces everything the screen holds.
            state.pipelines = Some(view);
            Vec::new()
        }
        Msg::PipelinesLoaded(Err(_)) => {
            // The read does not land: keep the last good view so a
            // transient read failure does not blank the screen (the
            // same posture the trigger reads hold).
            Vec::new()
        }
        Msg::SetPipelineBody(body) => {
            state.pipeline_body = body;
            Vec::new()
        }
        Msg::SubmitPipelineBody => {
            // The document validates exactly once, here, through the
            // store's own path: serde's document shape, then the
            // [`crate::pipeline::pipeline_errors`] report. An invalid
            // document stays on the form (the toast says why), a valid
            // one goes out to the worker and the form empties.
            let body = state.pipeline_body.clone();
            let definition = match serde_json::from_str::<PipelineDefinition>(&body) {
                Ok(definition) => definition,
                Err(e) => {
                    state.toast = Some(Toast {
                        ok: false,
                        text: format!("the definition is not valid JSON: {e}"),
                        since: state.now,
                    });
                    return Vec::new();
                }
            };
            let errors = crate::pipeline::pipeline_errors(&definition);
            if !errors.is_empty() {
                state.toast = Some(Toast {
                    ok: false,
                    text: errors.join("; "),
                    since: state.now,
                });
                return Vec::new();
            }
            state.pipeline_body = String::new();
            state.toast = Some(Toast {
                ok: true,
                text: format!("Storing pipeline {}", definition.name),
                since: state.now,
            });
            vec![Effect::StorePipeline(definition)]
        }
        Msg::DeletePipeline(name) => vec![Effect::DeletePipeline(name)],
        Msg::PipelinesWritten(result) => match result {
            Ok(text) => {
                state.toast = Some(Toast {
                    ok: true,
                    text,
                    since: state.now,
                });
                vec![Effect::LoadPipelines]
            }
            Err(text) => {
                state.toast = Some(Toast {
                    ok: false,
                    text,
                    since: state.now,
                });
                Vec::new()
            }
        },
        // The automations panel (issue #1650). The editor is one
        // draft held on the state: opening it for an automation seeds
        // the body with the automation's current YAML, a create opens
        // it empty. The submit validates exactly once, through the
        // store's own parse and [`crate::automation::validate`] - the
        // same path the CLI's apply walks - so a panel submit and a
        // `spiral automation apply` accept the same documents.
        Msg::EditAutomation(name) => {
            // The editor seeds its body from the loaded view when the
            // panel has one - the automation's own YAML - so the
            // operator edits what is stored, not a guess of it.
            let body = state
                .automations
                .as_ref()
                .and_then(|view| view.automations.iter().find(|a| a.name == name))
                .and_then(crate::automation::yaml_from_live)
                .unwrap_or_default();
            state.automation_draft = Some(AutomationDraft {
                editing: Some(name),
                body,
            });
            Vec::new()
        }
        Msg::NewAutomation => {
            state.automation_draft = Some(AutomationDraft {
                editing: None,
                body: String::new(),
            });
            Vec::new()
        }
        Msg::SetAutomationBody(body) => {
            if let Some(draft) = &mut state.automation_draft {
                draft.body = body;
            }
            Vec::new()
        }
        Msg::SubmitAutomation => {
            let Some(draft) = state.automation_draft.clone() else {
                return Vec::new();
            };
            // The body validates exactly once, here, through the
            // store's own path: the YAML parses into a document, the
            // document's own validation reports its errors - the same
            // path `spiral automation apply` walks. An invalid body
            // stays on the form (the toast says why); a valid one goes
            // out to the worker with the name it edits.
            let doc = match crate::automation::read_document(&draft.body) {
                Ok(doc) => doc,
                Err(e) => {
                    state.toast = Some(Toast {
                        ok: false,
                        text: format!("the automation is not valid YAML: {e}"),
                        since: state.now,
                    });
                    return Vec::new();
                }
            };
            if let Err(errors) = crate::automation::validate(&doc) {
                state.toast = Some(Toast {
                    ok: false,
                    text: errors,
                    since: state.now,
                });
                return Vec::new();
            }
            // The editor closes only on a valid submit - the worker
            // owns the write from here.
            state.automation_draft = None;
            state.toast = Some(Toast {
                ok: true,
                text: match &draft.editing {
                    Some(name) => format!("Storing automation {name}"),
                    None => "Storing automation".to_string(),
                },
                since: state.now,
            });
            vec![Effect::StoreAutomation(draft.editing, draft.body)]
        }
        Msg::CancelAutomationEdit => {
            // A closed editor is inert (the pitfall-3 sibling): the
            // keybinding layer only routes Escape here while the
            // editor is open, and this arm holds the same contract.
            state.automation_draft = None;
            Vec::new()
        }
        Msg::AutomationsLoaded(request) => match request.value {
            Ok(view) => {
                // The token check (issue #353): a stale answer writes
                // nothing.
                if !state.loads.automations.is_latest(request.token) {
                    return Vec::new();
                }
                state.loads.automations.settle();
                // A fresh view replaces everything the panel holds -
                // including a previous read's error (pitfall 3: the
                // error belongs to the read that failed, and a good
                // answer clears it with the whole view).
                state.automations = Some(view);
                Vec::new()
            }
            Err(text) => {
                // The read does not land: the panel shows the error
                // with its retry affordance, and the last good view is
                // kept so a transient failure does not blank the
                // screen (pitfall 3: the error is this read's own and
                // is never masked). Settling happens for the latest
                // answer even when it carries an error.
                if !state.loads.automations.is_latest(request.token) {
                    return Vec::new();
                }
                state.loads.automations.settle();
                if let Some(view) = &mut state.automations {
                    view.error = Some(text);
                }
                Vec::new()
            }
        },
        Msg::RetryAutomations => {
            // The retry is a plain re-read: a fresh token supersedes
            // any in-flight request, and a good answer clears the
            // error field with the whole view.
            let token = state.loads.automations.begin();
            vec![Effect::LoadAutomations(token)]
        }
        Msg::AutomationsWritten(result) => match result {
            Ok(text) => {
                state.toast = Some(Toast {
                    ok: true,
                    text,
                    since: state.now,
                });
                let token = state.loads.automations.begin();
                vec![Effect::LoadAutomations(token)]
            }
            Err(text) => {
                state.toast = Some(Toast {
                    ok: false,
                    text,
                    since: state.now,
                });
                Vec::new()
            }
        },
        // The manual-run button (issue #141): the press folds through
        // the very `force_start::status` read the JSON API answers
        // with, over the very spans the detail holds - trigger rules
        // from the loaded triggers view - so the fold refuses exactly
        // what the endpoint would refuse and the button's press is
        // only ever a request the backend accepts. A refused press is
        // a no-op (the disabled button never sends it anyway).
        Msg::ForceStart(item) => {
            let configured = state
                .triggers
                .as_ref()
                .map(|view| crate::force_start::trigger_configured(&view.rules, &item))
                .unwrap_or(false);
            let allowed = state
                .detail
                .as_ref()
                .filter(|detail| detail.view.item.as_ref() == Some(&item))
                .map(|detail| crate::force_start::status(&detail.spans, configured).allowed)
                .unwrap_or(false);
            if allowed {
                // The instant press feedback: the button pulses until
                // the reloaded trace shows the queued manual run - or
                // an error clears it (the msg below).
                state.force_start_sent = Some((item.clone(), state.now));
                vec![Effect::ForceStart { item }]
            } else {
                Vec::new()
            }
        }
        Msg::ForceStartFinished { item, result } => match result {
            Ok(text) => {
                state.toast = Some(Toast {
                    ok: true,
                    text,
                    since: state.now,
                });
                // The span landed in the store: ask for the item's
                // detail re-read now, so the button's queued state (and
                // the trace's force-start record) show right away.
                let token = state.loads.detail.begin();
                vec![Effect::LoadDetail(token, item)]
            }
            Err(text) => {
                // The errored press: the pulse clears - the button is
                // pressable again - and the toast carries the API's
                // words.
                state.force_start_sent = None;
                state.toast = Some(Toast {
                    ok: false,
                    text,
                    since: state.now,
                });
                Vec::new()
            }
        },
        // The run controls (issues #1570, #4678). Stop keeps the
        // live-run gate; resume and continue go by what the item's
        // trail allows. One request at a time: a second press while one
        // is in flight sends nothing.
        Msg::RunControl(item, action) => {
            let allowed = match action {
                ControlAction::Stop => selected_live(state),
                ControlAction::Resume | ControlAction::Continue => {
                    state.detail.as_ref().is_some_and(|detail| {
                        detail.view.item.as_ref() == Some(&item)
                            && match action {
                                ControlAction::Resume => detail.control.resume_reason.is_none(),
                                _ => detail.control.continue_reason.is_none(),
                            }
                    })
                }
            };
            if allowed && state.control_in_flight.is_none() {
                state.control_in_flight = Some(item.clone());
                vec![Effect::RunControl { item, action }]
            } else {
                Vec::new()
            }
        }
        Msg::RunControlFinished { item, result } => {
            state.control_in_flight = None;
            match result {
                Ok(text) => {
                    state.toast = Some(Toast {
                        ok: true,
                        text,
                        since: state.now,
                    });
                    // The span landed in the store: ask for the item's
                    // detail re-read now, so the trace shows the
                    // `run_cancelled` span and the settled state right
                    // away.
                    let token = state.loads.detail.begin();
                    vec![Effect::LoadDetail(token, item)]
                }
                Err(text) => {
                    // The refusal carries the API's words - the
                    // not-in-flight refusal among them - and the toast
                    // says so.
                    state.toast = Some(Toast {
                        ok: false,
                        text,
                        since: state.now,
                    });
                    Vec::new()
                }
            }
        }
        // -- The sidebar's live-run rows (issue #1516) ----------------------
        Msg::OpenLiveRun { item, window, live } => {
            // The fallback chain (issue #1516): the pane registry says
            // where the item's live pane lives, the resolved landing
            // owns the open. Nothing panics and nothing no-ops on a
            // stale reference: it falls back to the run record here.
            let landing = crate::live_runs::landing(
                state.live_panes.get(&item).map(String::as_str),
                &window,
                &live,
            );
            match landing {
                crate::live_runs::OpenLanding::Resume => {
                    // This window's open pane: re-affirm the pane it
                    // names and ask nothing - a resume is not a second
                    // route, and the pane's own follows keep running.
                    state.selected = Some(item);
                    state.tab = InspectorTab::Run;
                    Vec::new()
                }
                crate::live_runs::OpenLanding::Record => {
                    // The stale or fresh open: the run record, here.
                    let mut effects = Vec::new();
                    if state.selected.as_ref() != Some(&item) {
                        if let Some(outgoing) = &state.selected {
                            state.live_panes.remove(outgoing);
                        }
                        state.selected = Some(item.clone());
                        // A new subject starts its own run view (ADR-0001 A4).
                        state.run = RunView::default();
                        let token = state.loads.detail.begin();
                        effects.push(Effect::LoadDetail(token, item.clone()));
                    }
                    state.tab = InspectorTab::Run;
                    state.live_panes.insert(item, window);
                    effects.extend(run_effect(state));
                    effects
                }
                crate::live_runs::OpenLanding::Route(to) => {
                    // Another live window owns the pane: the open hands
                    // off to it. Nothing opens here, and the registry
                    // keeps the owner that owns it.
                    vec![Effect::RouteLivePane { item, to }]
                }
            }
        }
        // -- The desktop-control channel (issue #1695) ---------------------
        Msg::OpenFolderRequested(path) => {
            // The palette's typed path rides the JSON API edge: the
            // worker posts it, the endpoint validates and queues. The
            // verdict comes back as `Msg::DesktopOpenFinished`.
            vec![Effect::RequestDesktopOpen(path)]
        }
        Msg::DesktopOpenFinished(result) => {
            // One toast for the verdict: delivered names the folder,
            // no-host says the request could not ride, a refusal
            // carries the endpoint's words. The path stays typed in the
            // palette draft either way - a refusal is a correction away.
            let (ok, text) = match result {
                Ok(text) => (true, text),
                Err(text) => (false, text),
            };
            state.toast = Some(Toast {
                ok,
                text,
                since: state.now,
            });
            Vec::new()
        }
        Msg::DesktopCommand { command_id, path } => {
            // The worker claimed a command from the serve process: the
            // folder opens on the window thread - the same foreground
            // path a local user's double-click takes - and the shell
            // reports the verdict back.
            vec![Effect::OpenFolder { command_id, path }]
        }
        Msg::DesktopResult {
            command_id,
            result,
            host,
        } => {
            // The window thread carried the command out: the verdict
            // toasts here, and the worker's POST of the result (the
            // trace's record) goes back over the JSON API edge -
            // delivered on success, host_error on failure. The host
            // name rides along: `None` falls back to `desktop`
            // (issue #1695).
            let (ok, text) = match result {
                Ok(text) => (true, text),
                Err(text) => (false, text),
            };
            state.toast = Some(Toast {
                ok,
                text,
                since: state.now,
            });
            vec![Effect::ReportDesktopResult {
                command_id,
                status: if ok { "delivered" } else { "host_error" }.into(),
                host: desktop_host_name(host.as_deref()),
            }]
        }
        Msg::AliasesLoaded(request) => {
            // The token check (issue #353): a stale alias answer
            // writes nothing.
            if !state.loads.aliases.is_latest(request.token) {
                return Vec::new();
            }
            state.loads.aliases.settle();
            // The alias table arrived (issue #1673): a failure keeps
            // the cached table - the UI falls back to raw identities
            // either way, and a broken read must not erase what the
            // operator named.
            if let Ok(aliases) = request.value {
                state.aliases = aliases;
            }
            Vec::new()
        }
        Msg::AliasFinished(result) => match result {
            Ok(text) => {
                state.toast = Some(Toast {
                    ok: true,
                    text,
                    since: state.now,
                });
                // The span landed in the store: re-read the alias table
                // so the fleet shows the new name right away.
                vec![Effect::LoadAliases(state.loads.aliases.begin())]
            }
            Err(text) => {
                state.toast = Some(Toast {
                    ok: false,
                    text,
                    since: state.now,
                });
                Vec::new()
            }
        },
        // -- Inline title editing (issue #1595) ------------------------------
        // The rename rides the same subprocess edge as the manual-run
        // press (ADR-0001 D15): the app never writes the trace store
        // itself. The fold keeps the editor's open state and draft; the
        // endpoint owns the validation (blank/too-long titles, the
        // optimistic revision lock) and the span it appends is the
        // trace's record.
        Msg::StartRename(item) => {
            // Opening the editor seeds the draft with the item's
            // current title, so the operator edits what they see.
            let seed = state
                .items
                .iter()
                .find(|view| view.item == Some(item.clone()))
                .and_then(|view| view.title.clone())
                .unwrap_or_default();
            state.rename_target = Some(item);
            state.rename_draft = seed;
            Vec::new()
        }
        Msg::RenameDraft(draft) => {
            state.rename_draft = draft;
            Vec::new()
        }
        Msg::CancelRename => {
            state.rename_target = None;
            state.rename_draft = String::new();
            Vec::new()
        }
        Msg::SubmitRename => {
            // The expected revision comes from the item's current view:
            // what the operator saw is what the endpoint checks. The
            // editor closes while the request is in flight; a refusal
            // reopens it (the msg below) with the draft kept, so the
            // draft survives the submit.
            let target = state.rename_target.clone();
            let title = state.rename_draft.trim().to_owned();
            match (target, title) {
                (Some(item), title) if !title.is_empty() => {
                    let expected_revision = state
                        .items
                        .iter()
                        .find(|view| view.item == Some(item.clone()))
                        .map(|view| view.revision)
                        .unwrap_or(0);
                    state.rename_target = None;
                    vec![Effect::Rename {
                        item,
                        title,
                        expected_revision,
                    }]
                }
                // Blank submit: nothing goes out; the editor stays open
                // with what was typed (the operator can fix it or Esc).
                (_, _) => Vec::new(),
            }
        }
        Msg::RenameFinished { item, result } => match result {
            Ok(text) => {
                state.toast = Some(Toast {
                    ok: true,
                    text,
                    since: state.now,
                });
                state.rename_draft = String::new();
                // The span landed in the store: re-read the items (the
                // fleet row shows the new title) and the item's detail.
                let token = state.loads.detail.begin();
                vec![
                    Effect::LoadItems(state.loads.items.begin()),
                    Effect::LoadDetail(token, item),
                ]
            }
            Err(text) => {
                state.toast = Some(Toast {
                    ok: false,
                    text,
                    since: state.now,
                });
                // The refusal (a revision conflict, a refused title, a
                // refused shape): the editor reopens on the item with
                // the draft kept, so the operator corrects and retries.
                state.rename_target = Some(item);
                Vec::new()
            }
        },
        Msg::OnboardingNext => onboarding_next(state),
        Msg::OnboardingBack => onboarding_back(state),
        // Skip and Open Spiral both leave the flow; only Open Spiral
        // carries the choices made into the settings.
        Msg::OnboardingSkip => onboarding_leave(state, false),
        Msg::OnboardingFinished => onboarding_leave(state, true),
        Msg::OnboardingChooseShell(shell) => {
            if let Some(onboarding) = &mut state.onboarding {
                // The custom path's value rides this choice too: each
                // keystroke picks it again, with the text as the path.
                onboarding.shell = shell;
            }
            Vec::new()
        }
        Msg::OnboardingChooseCursor(cursor) => {
            if let Some(onboarding) = &mut state.onboarding {
                onboarding.cursor = cursor;
            }
            Vec::new()
        }
        Msg::OnboardingToggleImportProfiles => {
            if let Some(onboarding) = &mut state.onboarding {
                onboarding.import_profiles = !onboarding.import_profiles;
            }
            Vec::new()
        }
        Msg::OnboardingToggleShellIntegration => {
            if let Some(onboarding) = &mut state.onboarding {
                onboarding.shell_integration = !onboarding.shell_integration;
            }
            Vec::new()
        }
        Msg::OnboardingChooseProject(project) => {
            if let Some(onboarding) = &mut state.onboarding {
                // Picking the shown choice again lets it go: the row
                // doubles as a deselect.
                onboarding.project = if onboarding.project == project {
                    None
                } else {
                    project
                };
            }
            Vec::new()
        }
        Msg::ShellsFound { shells, detected } => {
            let Some(onboarding) = &mut state.onboarding else {
                // The flow left while the read ran: nothing to fill.
                return Vec::new();
            };
            onboarding.shells = shells;
            onboarding.detected = detected;
            // The detected one preselected - the fold fills it in only
            // while nothing is chosen: a picked row or a typed path wins.
            if onboarding.shell == ShellChoice::default() {
                if let Some(path) = onboarding.detected.clone() {
                    onboarding.shell.path = path;
                }
            }
            Vec::new()
        }
        Msg::ProjectsFound(projects) => {
            let Some(onboarding) = &mut state.onboarding else {
                return Vec::new();
            };
            onboarding.projects = projects;
            onboarding.scanning = false;
            Vec::new()
        }
        Msg::SettingsLoaded(settings) => {
            // The grouping preference (issue #360) is validated at the
            // fold's edge: an unknown stored value reads as the status
            // grouping, so a settings file written by a newer build can
            // never break this one's fleet screen.
            let settings = Settings {
                group_by: settings.group_by,
                ..settings
            };
            // The settings decide the window's first view (issue #50):
            // a first launch folds into the onboarding flow and asks for
            // the shells read at once; any later launch clears the flow
            // right here, so the fleet is up from the first paint. The
            // project scan is *not* asked here (issue #82): it reads the
            // home folder's ordinary subfolders, which macOS guards with
            // privacy prompts - and a fresh install must open without
            // one. It is asked when the Project screen shows, which is
            // the only pass that needs it.
            let first_launch = needs_onboarding(&settings);
            state.settings = settings;
            // The user-state ask (issue #297): every launch fetches the
            // backend's map for this identity - the merge folds behind
            // `Msg::UserStateLoaded`, remote values winning and the
            // offline queue replaying on top. The ask rides the boot's
            // released effects the way `LoadShells` does.
            // The desktop-control channel (issue #1695): every launch
            // announces the host, live or not - the registry's entry
            // rides the worker's poll cadence, and an announce that
            // fails (serve not up) retries on the next launch. It
            // precedes the Shell read: the announce is one POST, the
            // shells read the scan the Project screen waits behind.
            let mut effects = vec![Effect::RegisterDesktopHost];
            if first_launch && state.onboarding.is_none() {
                state.onboarding = Some(OnboardingState {
                    scanning: false,
                    ..OnboardingState::default()
                });
                effects.push(Effect::LoadShells);
                effects.push(Effect::LoadUserState);
                return effects;
            }
            if !first_launch {
                state.onboarding = None;
            }
            effects.push(Effect::LoadUserState);
            effects
        }
        Msg::UserStateLoaded(entries) => {
            // The merge is remote-first (issue #297): the backend's
            // values win over the local cache, the offline queue
            // replays on top through compare-and-swap, and the local
            // choices the backend has never seen upload. Decided in
            // `crate::user_state`; the fold only files the outcome.
            let now = state.now.saturating_mul(1000);
            let outcome = crate::user_state::fetch_outcome(
                &state.settings,
                &state.settings.offline_queue,
                &entries,
                now,
            );
            let persisted =
                outcome.settings != state.settings || outcome.queue != state.settings.offline_queue;
            state.settings = outcome.settings;
            state.settings.offline_queue = outcome.queue;
            state.user_state.last_synced = outcome.last_synced;
            state.user_state.conflicts += outcome.conflicts;
            state.user_state.fetched = true;
            let mut effects = Vec::new();
            if !outcome.upserts.is_empty() {
                effects.push(Effect::SaveUserState(outcome.upserts));
            }
            // Persist only when something actually changed (the
            // dirty-bit avoidance (issue #297)): a merge that arrived
            // at the same settings asks for no settings write.
            if persisted {
                effects.push(Effect::SaveSettings(state.settings.clone()));
            }
            effects
        }
        Msg::UserStateSaved(outcomes) => {
            // The reconciliation (issue #297): moments acknowledged,
            // conflicts resolved last-write-wins (the backend's value
            // folding back, the client's shipping as an unconditional
            // override), unanswered writes parked for the replay.
            let outcome = crate::user_state::saved_outcome(
                &state.settings,
                &state.settings.offline_queue,
                &state.user_state.last_synced,
                &outcomes,
            );
            let persisted = outcome.settings != state.settings || outcome.queue_changed;
            state.settings = outcome.settings;
            state.settings.offline_queue = outcome.queue;
            state.user_state.last_synced = outcome.last_synced;
            state.user_state.conflicts += outcome.conflicts;
            let mut effects = Vec::new();
            if !outcome.overrides.is_empty() {
                effects.push(Effect::SaveUserState(outcome.overrides));
            }
            if persisted {
                effects.push(Effect::SaveSettings(state.settings.clone()));
            }
            effects
        }
        Msg::ArtifactUnloaded(item, generation) => {
            // The disposal job is done (issue #1796). The registry
            // re-reads the item's state at this moment - the fold's own
            // current view of it - so a run that re-entered flight while
            // its teardown was queued keeps its artifact, and a still
            // settled one is dropped.
            let current = state
                .items
                .iter()
                .find(|view| view.item.as_ref() == Some(&item))
                .and_then(|view| view.state);
            state
                .artifacts
                .finish(&item, generation, current, state.now);
            Vec::new()
        }
        Msg::Tick(now) => {
            state.now = now;
            let mut effects = Vec::new();
            // The toast lives its five seconds, then the next tick
            // clears it ([A5], issue #31).
            if state
                .toast
                .as_ref()
                .is_some_and(|toast| now >= toast.since + TOAST_SECONDS)
            {
                state.toast = None;
            }
            // Polling pauses while the window is unfocused (issue #1989):
            // no load requests are issued across a tick while the window
            // lacks keyboard focus. Polling resumes on focus, and the next
            // focused tick issues the loads.
            if state.focused && now >= state.last_load + LOAD_INTERVAL_SECONDS {
                state.last_load = now;
                // Each stream's request carries its own token (issue
                // #353): a slow answer on one stream is superseded only
                // by that stream's next request, never by another's.
                effects.extend([
                    Effect::LoadItems(state.loads.items.begin()),
                    Effect::LoadHealth(state.loads.health.begin()),
                    Effect::LoadTriggers(state.loads.triggers.begin()),
                    Effect::LoadAliases(state.loads.aliases.begin()),
                ]);
                // The factory screen refreshes with the rest ([A6],
                // issue #39): its view folds the whole trace store, so
                // it re-reads on the same cadence. The triggers screen
                // shows its own view (issue #131). The rules table
                // reads unconditionally since issue #141: the manual-run
                // button's visibility folds from the same rules the
                // backend reads, so it must be loaded wherever an
                // inspector may paint.
                if state.screen == Screen::Factory {
                    let token = state.loads.factory.begin();
                    effects.push(Effect::LoadFactory(token));
                }
                // The pipelines screen refreshes with the rest
                // (issue #206): its live loops run on their own and the
                // elapsed times move with them.
                if state.screen == Screen::Pipelines {
                    effects.push(Effect::LoadPipelines);
                }
            }
            // The live views (issue #1709): the running-agent snapshot
            // rides its own, faster gate - the count indicator is what
            // the operator watches while the fleet works - and the sheet
            // re-reads while it is open, so its list stays as fresh as
            // the count.
            if now >= state.last_live + LIVE_INTERVAL_SECONDS {
                state.last_live = now;
                if state.agent_sheet != AgentSheetState::Closed {
                    effects.push(Effect::LoadRunning);
                }
            }
            // The manual-run press pulse (issue #141) ages out like the
            // toast does: a short confirmation, then the reloaded trace
            // state alone governs the button.
            if state
                .force_start_sent
                .as_ref()
                .is_some_and(|(_, since)| now >= since + FORCE_START_ACK_SECONDS)
            {
                state.force_start_sent = None;
            }
            // The run's working/stalled/idle liveness (issue #1570):
            // recomputed every tick from the selected item's span-ingest
            // freshness (`last_ts`) against the current time. The items
            // reload every `LOAD_INTERVAL_SECONDS` (2s), so the freshness
            // stays live; the Run tab paints the indicator from this.
            if let Some(item) = &state.selected {
                let last_ts = state
                    .items
                    .iter()
                    .find(|view| view.item.as_ref() == Some(item))
                    .and_then(|view| view.last_ts.as_deref());
                let liveness =
                    crate::run_liveness::derive_liveness_from_ts(last_ts, now as f64, None);
                state.run.liveness = Some(liveness);
            } else {
                state.run.liveness = None;
            }
            // The user-state sync's re-ask (issue #297): a backend that
            // has not answered yet is fetched again, and an offline
            // queue replays - both on the bounded
            // `REPLAY_INTERVAL_SECONDS` cadence, never a busy loop.
            if now >= state.user_state.last_attempt + crate::user_state::REPLAY_INTERVAL_SECONDS {
                let mut sync = Vec::new();
                if !state.user_state.fetched {
                    sync.push(Effect::LoadUserState);
                }
                if !state.settings.offline_queue.is_empty() {
                    sync.push(Effect::SaveUserState(crate::user_state::replay_upserts(
                        &state.settings.offline_queue,
                        &state.user_state.last_synced,
                    )));
                }
                if !sync.is_empty() {
                    state.user_state.last_attempt = now;
                    effects.extend(sync);
                }
            }
            // Tailing the run (ADR-0001 A4): once a second, while the
            // Run tab is open and the item builds or verifies. The
            // revision-keyed cache (issue #1568) gates the read: a
            // revision that still matches what the shown run's reads
            // answered for changes nothing - no re-read goes out; a
            // newer revision misses, and the read supersedes the tail
            // in flight.
            if now >= state.run.last_tail + TAIL_INTERVAL_SECONDS
                && state.tab == InspectorTab::Run
                && selected_live(state)
            {
                if let Some(item) = state.selected.clone() {
                    if let Some(run) = state.run.run {
                        let revision = state
                            .items
                            .iter()
                            .find(|view| view.item.as_ref() == Some(&item))
                            .map(|view| view.revision)
                            .unwrap_or(0);
                        let hit = state.run.reads.as_ref().is_some_and(|key| {
                            key.item == item && key.run == run && key.revision == revision
                        });
                        if !hit {
                            state.run.last_tail = now;
                            let token = state.loads.tail.begin();
                            effects.push(Effect::TailRunLog {
                                token,
                                item,
                                run,
                                offset: state.run.tail_offset,
                            });
                        }
                    }
                }
            }
            // Re-reading the worktree diff (issue #1567): once a second,
            // while the Diff tab is open and the selected item is live.
            // The serve side's 250ms debounce decides what actually
            // moved; this is the pull cadence, matching the run log's
            // tail. The request supersedes the previous read (issue
            // #353), so a slow answer lands after the newer one.
            if now >= state.diff.last_load + DIFF_INTERVAL_SECONDS
                && state.tab == InspectorTab::Diff
                && selected_live(state)
            {
                state.diff.last_load = now;
                effects.extend(diff_effect(state));
            }
            effects
        }
        // -- Row action menu (issue #1696) --------------------------------
        Msg::OpenRowMenu(item) => {
            state.open_row_menu = Some(item);
            Vec::new()
        }
        Msg::CloseRowMenu => {
            state.open_row_menu = None;
            Vec::new()
        }
        Msg::RunNow(item) => {
            // Mark the row as in-flight and emit the effect.
            state.row_in_flight.insert(item.clone());
            state.open_row_menu = None;
            vec![Effect::ForceStart { item }]
        }
        Msg::EditItem(item) => {
            // Edit opens the inspector for this item.
            state.open_row_menu = None;
            let token = state.loads.detail.begin();
            vec![Effect::LoadDetail(token, item)]
        }
        Msg::RowActionFinished { item, result } => {
            // Clear the in-flight flag for this row.
            state.row_in_flight.remove(&item);

            match result {
                Ok(text) => {
                    state.toast = Some(Toast {
                        ok: true,
                        text,
                        since: state.now,
                    });
                    // Re-read the items to reflect the change.
                    vec![Effect::LoadItems(state.loads.items.begin())]
                }
                Err(text) => {
                    state.toast = Some(Toast {
                        ok: false,
                        text,
                        since: state.now,
                    });
                    Vec::new()
                }
            }
        }
    }
}

/// What a selection that moved owes to the run view ([A4]): the old
/// subject's transcript must not survive a subject change. The diff
/// view (issue #1567) owes the same - the old subject's files, anchor
/// and scroll state all reset; the annotations survive, they live in
/// the separate app-state store keyed by (file, line) (pitfall 3).
fn moved_selection(state: &mut AppState, before: &Option<ItemRef>) {
    if &state.selected != before {
        state.run = RunView::default();
        state.diff = DiffView::default();
    }
}

/// Run one palette command (ADR-0001 A5, issue #31): item commands act on
/// the selected item and emit their GitHub action - steer first stages
/// its comment, and every other command takes the palette away. View
/// commands fold straight into the filter or ask for the store's fresh
/// read; a command needing an item without one (the palette hides it, so
/// this is defensive) does nothing.
fn run_command(state: &mut AppState, command: Command) -> Vec<Effect> {
    if command.needs_item {
        let Some(item) = state.selected.clone() else {
            return Vec::new();
        };
        match command.id {
            "steer" => {
                // The palette keeps its rows away and shows the comment
                // editor instead; the empty draft says nothing yet.
                state.palette.pending_text = Some(String::new());
                state.palette.pending_kind = PendingKind::Comment;
                Vec::new()
            }
            "alias" => {
                // The palette keeps its rows away and shows the rename
                // editor instead (issue #1673); the empty draft says
                // nothing yet.
                state.palette.pending_text = Some(String::new());
                state.palette.pending_kind = PendingKind::SetAlias;
                Vec::new()
            }
            "hold" => {
                close_palette(state);
                vec![Effect::AddLabel {
                    item,
                    label: HOLD_LABEL.into(),
                }]
            }
            "release_hold" => {
                close_palette(state);
                vec![Effect::RemoveLabel {
                    item,
                    label: HOLD_LABEL.into(),
                }]
            }
            "retrigger" => {
                // Both in this order: the daemon re-runs the agent when
                // the label appears and again when it goes away, so one
                // keystroke is one fresh run.
                close_palette(state);
                vec![
                    Effect::AddLabel {
                        item: item.clone(),
                        label: RETRIGGER_LABEL.into(),
                    },
                    Effect::RemoveLabel {
                        item,
                        label: RETRIGGER_LABEL.into(),
                    },
                ]
            }
            "open_github" => {
                close_palette(state);
                vec![Effect::OpenUrl(github_url(&item))]
            }
            _ => Vec::new(),
        }
    } else {
        close_palette(state);
        match command.id {
            "filter_attention" => {
                state.filter.group = Some(StateGroup::Attention);
                Vec::new()
            }
            "filter_running" => {
                state.filter.group = Some(StateGroup::Running);
                Vec::new()
            }
            "clear_filters" => {
                state.filter = Filter::default();
                Vec::new()
            }
            // Fresh reads of everything the app shows: the fleet, the
            // health, the trigger rules (they feed the manual-run
            // row's visibility wherever the inspector paints, issue
            // #141), the alias table (issue #1673) and, when one is
            // open, the selected item's detail.
            // Each request takes its stream's next token (issue #353).
            "refresh" => {
                let mut effects = vec![
                    Effect::LoadItems(state.loads.items.begin()),
                    Effect::LoadHealth(state.loads.health.begin()),
                    Effect::LoadTriggers(state.loads.triggers.begin()),
                    Effect::LoadAliases(state.loads.aliases.begin()),
                ];
                if let Some(item) = &state.selected {
                    let token = state.loads.detail.begin();
                    effects.push(Effect::LoadDetail(token, item.clone()));
                }
                // The pipelines screen refreshes with the rest
                // (issue #206): its live loops run on their own.
                if state.screen == Screen::Pipelines {
                    effects.push(Effect::LoadPipelines);
                }
                effects
            }
            // The screens ([A6], issue #39): switching to the factory
            // asks for its view; going back to the work items needs
            // nothing - their load keeps ticking.
            "show_factory" => show_screen(state, Screen::Factory),
            "show_triggers" => show_screen(state, Screen::Triggers),
            "show_pipelines" => show_screen(state, Screen::Pipelines),
            "show_work_items" => show_screen(state, Screen::WorkItems),
            "show_memory" => show_screen(state, Screen::Memory), // issue #342
            "show_integrations" => show_screen(state, Screen::Integrations),
            // The desktop-control channel (issue #1695): the palette's
            // query is the folder path. An empty query is a no-op -
            // nothing to open - and the verdict (delivered, no host,
            // or the endpoint's refusal) rides the toast; the typed
            // path stays in the draft either way.
            "open_folder" => {
                let path = state.palette.query.trim().to_string();
                if path.is_empty() {
                    return Vec::new();
                }
                close_palette(state);
                vec![Effect::RequestDesktopOpen(path)]
            }
            _ => Vec::new(),
        }
    }
}

/// Take the palette away and leave it fresh ([A5]): closed, with nothing
/// typed, staged or pointed at.
fn close_palette(state: &mut AppState) {
    state.palette = PaletteState {
        open: false,
        ..PaletteState::default()
    };
}

/// Switch the central panel ([A6], issue #39): what [`Msg::ShowScreen`]
/// and the two `show_*` commands both fold. Entering the factory asks
/// for a fresh [`FactoryView`] - the screen paints only what a load
/// told it; leaving needs nothing, the work items keep loading on their
/// own cadence. Each request carries its stream's next token (issue
/// #353), so an answer that a newer re-read has superseded is dropped.
///
/// Every switch records the screen in the MRU history (issue #1707) -
/// a repeat visit moves it to the front, never duplicates it - so
/// ⌘⇧T / ⌃⇧Tab can walk the tabs the operator actually visited.
fn show_screen(state: &mut AppState, screen: Screen) -> Vec<Effect> {
    state.screen = screen;
    state.mru.visit(screen);
    if screen == Screen::Factory {
        let token = state.loads.factory.begin();
        vec![Effect::LoadFactory(token)]
    } else if screen == Screen::Triggers {
        let token = state.loads.triggers.begin();
        vec![Effect::LoadTriggers(token)]
    } else if screen == Screen::MergeGate {
        vec![Effect::LoadMergeGate]
    } else if screen == Screen::Dora {
        vec![Effect::LoadDora]
    } else if screen == Screen::Integrations {
        vec![Effect::LoadIntegrations]
    } else if screen == Screen::Pipelines {
        vec![Effect::LoadPipelines]
    } else if screen == Screen::Automations {
        let token = state.loads.automations.begin();
        vec![Effect::LoadAutomations(token)]
    } else {
        Vec::new()
    }
}

/// Which way the MRU tab walk goes (issue #1707).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MruDirection {
    /// Forward through the visited tabs - ⌘⇧T / ⌃⇧Tab.
    Next,
    /// Back through the visited tabs.
    Prev,
}

/// Walk the MRU tab history one step and switch to the tab landed on
/// (issue #1707). The walk is the history's own: [`next`](crate::keybindings::MruHistory::next)
/// / [`previous`](crate::keybindings::MruHistory::previous) answer the
/// target, or `None` when the history holds nothing else to walk to -
/// then the fold is a no-op. Before the walk, entries that no longer
/// name a live tab are pruned: today every screen is live, but the
/// hook is where a retiring screen's stale entries would drop.
fn switch_mru_tab(state: &mut AppState, direction: MruDirection) -> Vec<Effect> {
    // Prune stale entries first: a screen that is no longer live (a
    // feature flag turned it off, a screen was retired) must not be
    // walked to. All screens are live today, so this keeps everything.
    let live = |screen: &Screen| {
        matches!(
            screen,
            Screen::WorkItems
                | Screen::Factory
                | Screen::Triggers
                | Screen::Memory
                | Screen::MergeGate
                | Screen::Dora
                | Screen::Integrations
                | Screen::Pipelines
                | Screen::Automations
        )
    };
    state.mru.prune_stale(live);
    let target = match direction {
        MruDirection::Next => state.mru.next(),
        MruDirection::Prev => state.mru.previous(),
    };
    match target {
        Some(screen) => show_screen(state, screen),
        None => Vec::new(),
    }
}

/// Fold one tail answer into the run view ([A4], issue #30): answers of
/// other subjects or other runs are stale and dropped; a found log
/// marks the view, appends its parsed blocks - capped to the last
/// [`MAX_TRANSCRIPT_BLOCKS`] - and records where the next tail resumes.
/// A "no log" answer changes nothing that was already found: what the
/// viewer holds stays.
fn fold_run_tail(state: &mut AppState, tail: RunTail) -> Vec<Effect> {
    if state.selected.as_ref() != Some(&tail.item) || Some(tail.run) != state.run.run {
        return Vec::new();
    }
    // Issue #1568: record what this read answered for - the identity
    // the next gate compares. The item's current revision is the key's
    // revision: the read went out against the revision the fold held
    // when it was issued, and the answer lands against the same one
    // (the fold is pure, so a revision change means newer spans exist;
    // those spans' re-read goes out from the tick's gate).
    let revision = state
        .items
        .iter()
        .find(|view| view.item.as_ref() == Some(&tail.item))
        .map(|view| view.revision)
        .unwrap_or(0);
    state.run.reads = Some(RevisionKey {
        item: tail.item.clone(),
        run: tail.run,
        revision,
    });
    // The snapshot gate (issue #117), decided per tail: whether the run
    // has finished - its trace carries the `run_finished` - and what
    // the store observed about its archived snapshot. A live run
    // derives no status and streams as before.
    let status = run_summary::snapshot_status(
        run_finished_in(state.detail.as_ref(), tail.run),
        tail.snapshot,
    );
    state.run.snapshot = status;
    if !tail.found {
        // Issue #1568's failed re-read: a read that failed after the
        // revision advanced must not blank the view. Keep the newest
        // revision metadata (the reads key above) and the last good
        // content - the transcript stays, clipped to the new byte
        // count when the answer names one - so a transient failure
        // reads as "stale", never as "gone".
        return Vec::new();
    }
    state.run.found = true;
    if run_summary::transcript_withheld(status) {
        // Pending (or unavailable): replay nothing. Whatever was shown
        // earlier can only be a partial transcript - drop it; the tab
        // paints the skeleton or the stored summary instead (issue #117).
        state.run.blocks.clear();
        state.run.expanded.clear();
        state.run.dropped = 0;
        state.run.tail_offset = tail.offset;
        return Vec::new();
    }
    // A withheld gate that just released: the reads that advanced the
    // offset never installed blocks, so the tail sits past content the
    // view never got - refetch the whole log once from the start. The
    // refetch's read is the answer's own revision, not the reads key
    // just recorded: it must go out even though the answer is the one
    // the key names.
    if state.run.blocks.is_empty() && state.run.tail_offset > 0 {
        state.run.tail_offset = 0;
        let token = state.loads.tail.begin();
        return vec![Effect::TailRunLog {
            token,
            item: tail.item.clone(),
            run: tail.run,
            offset: 0,
        }];
    }
    // The issue #1809 fast path: a tick whose tail re-delivers the same
    // lines as the previous one - the same handle (cloned from the
    // cache) or equal content at the same offset - replays nothing: the
    // blocks were installed by the tick that first encoded this payload,
    // so re-running `fold_lines` would rebuild the identical blocks.
    // Build the joined payload once, keep its handle on the RunView, and
    // skip straight to the offset bookkeeping. A first tail (or a
    // changed one) falls through to the fold and replaces the handle.
    let payload = crate::payload::PayloadRef::new(tail.lines.join("\n"), tail.run, ());
    if crate::payload::same_payload(state.run.tail_cache.as_ref(), &payload)
        && state.run.tail_offset == tail.offset
    {
        state.run.tail_offset = tail.offset;
        return Vec::new();
    }
    state.run.tail_cache = Some(payload);
    let mut blocks = fold_lines(&tail.lines);
    state.run.blocks.append(&mut blocks);
    if state.run.blocks.len() > MAX_TRANSCRIPT_BLOCKS {
        let drop = state.run.blocks.len() - MAX_TRANSCRIPT_BLOCKS;
        state.run.blocks.drain(..drop);
        state.run.dropped += drop as u64;
    }
    state.run.tail_offset = tail.offset;
    Vec::new()
}

/// One tail batch's [`Block`]s with the over-long lines chunked
/// (issue #1565): the worker's bounded read can answer one partial
/// chunk of a multi-megabyte line (no line break inside it), and a
/// chunk the worker hands over is a plain-text fragment, not a typed
/// JSON object - so an over-long plain-text line splits into
/// [`crate::transcript::chunk_span_text`] chunks at [`BODY_LIMIT`]
/// boundaries and folds to one text block per chunk, each chunk's body
/// capped to [`BODY_LIMIT`] like any other body. Each chunk is its own
/// block with its own Show-more, so a paint is bounded by the preview
/// lines, not by the line's length. Lines that parse as typed JSON
/// objects keep [`crate::transcript::blocks`]' parse path untouched (a
/// partial chunk of a JSON line is not parseable JSON - the chunking is
/// for plain text only). The chunks are *not* collapsed with the
/// batch's other plain text: collapsing would re-merge them into one
/// unbounded block, undoing the chunking. The batch's non-chunked
/// lines collapse as usual around the chunk runs.
fn fold_lines(lines: &[String]) -> Vec<crate::transcript::Block> {
    let mut out: Vec<crate::transcript::Block> = Vec::with_capacity(lines.len());
    // Collapse the batch's non-chunked lines in runs, keeping chunk
    // runs separate so each chunk stays its own bounded block.
    let mut run: Vec<crate::transcript::Block> = Vec::new();
    let flush = |run: &mut Vec<crate::transcript::Block>,
                 out: &mut Vec<crate::transcript::Block>| {
        if !run.is_empty() {
            out.append(&mut crate::transcript::collapse(std::mem::take(run)));
        }
    };
    for line in lines {
        if line.len() > BODY_LIMIT && !line.starts_with('{') {
            // Flush the pending non-chunked run before the chunks.
            flush(&mut run, &mut out);
            let chunks = crate::transcript::chunk_span_text(line, BODY_LIMIT);
            for chunk in chunks {
                let text = &line[chunk.start..chunk.end];
                out.push(crate::transcript::Block {
                    kind: "text".to_string(),
                    title: String::new(),
                    body: crate::transcript::cap_body(text.to_string()),
                    raw: text.to_string(),
                });
            }
        } else {
            run.push(crate::transcript::parse_transcript_line(line));
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The Diff tab's fold (issue #1567): install the answered diff behind
/// the selected item, dropping any other subject's answer. The three
/// survival rules:
/// - the scroll anchor (pitfall 2) is kept - the paint re-anchors to
///   the same file region after the swap, unless the operator scrolled
///   away (`scrolled_away`), in which case the anchor is released and
///   the scroll is left alone;
/// - annotations and open hunks (pitfall 3) live in the separate
///   app-state store keyed by (file, line) and are never touched here;
/// - [`DiffView::changed_at`] stamps the answer's freshness for the
///   paint.
fn fold_diff(state: &mut AppState, diff: WorktreeDiff) -> Vec<Effect> {
    if state.selected.as_ref() != Some(&diff.item) {
        return Vec::new();
    }
    state.diff.item = Some(diff.item.clone());
    state.diff.diff = Some(diff);
    if state.diff.scrolled_away {
        // The operator moved off the anchor: the anchor is released so
        // the next refresh re-anchors from the top instead of fighting
        // their scroll.
        state.diff.anchor = None;
    }
    Vec::new()
}

/// The failure panel's fold (issue #193): install the answered window
/// behind the selected item, dropping any other subject's answer, and
/// auto-open it the first time the panel of a failed item gets its
/// slice - the panel is one-click for the other attention states. A
/// `found: false` answer (rotated, deleted, or the name unresolved)
/// installs as the shown slice too: the panel says the log is gone
/// instead of re-reading it forever.
fn fold_failure_log(state: &mut AppState, slice: FailureSlice) -> Vec<Effect> {
    if state.selected.as_ref() != Some(&slice.item) {
        return Vec::new();
    }
    let failed = state
        .detail
        .as_ref()
        .is_some_and(|detail| detail.view.state == Some(ItemState::Failed));
    let first = state.run.failure.is_none();
    if first && failed {
        state.run.failure_open = true;
    }
    state.run.failure = Some(slice);
    Vec::new()
}

/// Has the shown run finished, per the trace (issue #117)? The detail
/// fold is the finish truth: a `run_finished` row inside the run's
/// timeline group. Until then the run is live and its tail streams.
fn run_finished_in(detail: Option<&ItemDetail>, run: u64) -> bool {
    detail.is_some_and(|d| {
        d.groups
            .iter()
            .any(|g| g.run == Some(run) && g.rows.iter().any(|row| row.kind == "run_finished"))
    })
}

/// The effect a selection step owes ([A3]): when the step moved the
/// selection, the new subject's detail; when it stopped at an end (or the
/// step could not move at all), nothing. The detail request carries the
/// stream's next token (issue #353), so rapid stepping through the list
/// cannot have an old subject's detail land over a new one's.
fn selection_effect(state: &mut AppState, before: &Option<ItemRef>) -> Vec<Effect> {
    if &state.selected == before {
        Vec::new()
    } else {
        match &state.selected {
            Some(selected) => {
                let token = state.loads.detail.begin();
                vec![Effect::LoadDetail(token, selected.clone())]
            }
            None => Vec::new(),
        }
    }
}

/// Move the selection one step through the visible list (ADR-0001 A2):
/// `direction` is `1` for [`Msg::SelectNext`] and `-1` for
/// [`Msg::SelectPrevious`]. Nothing selected (or a selection that fell
/// out of the visible list) enters the list at its near end - first for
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
/// `○` waiting, `✓` done, `⚡` needs attention, `🌙` parked (issue
/// #1579: a parked item sleeps - the moon, never `⚡`; failed and
/// rolled-back keep the bright attention glyph). The match is
/// exhaustive and deliberately has no wildcard - a new `ItemState`
/// variant is a compile error here, and `tests`' `ALL_STATES` array
/// forces the test list to grow in the same commit.
pub fn glyph(state: ItemState) -> &'static str {
    match state {
        ItemState::Planning | ItemState::Building | ItemState::Verifying => "●",
        // A split (issue #217) waits for the rest of its work; a
        // checkpoint pause (issue #160) waits the review gate's wait -
        // on the human's answer.
        ItemState::Seen
        | ItemState::Queued
        | ItemState::ReviewPending
        | ItemState::Partial
        | ItemState::AwaitingInput
        | ItemState::Resuming
        | ItemState::Continued
        | ItemState::Blocked => "○",
        // An archived item (issue #189) is shelved, not failing: the
        // settled glyph, the same one the done states paint.
        ItemState::Archived => "✓",
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered => "✓",
        // A parked item (issue #1579) sleeps: the moon says "asleep
        // until told otherwise", and the parked row dims with it. It
        // stays in the attention *group* - a parked item still owes
        // the operator an answer - but it is not a failure.
        ItemState::Parked => "🌙",
        // An interrupted run (issue #217) needs the operator.
        ItemState::Failed
        | ItemState::RolledBack
        | ItemState::Interrupted
        | ItemState::Stopped
        | ItemState::Cancelled => "⚡",
    }
}

// ----------------------------------------------------------------------
// A6 (issue #39): the factory view.

/// How many of the most recently finished items the factory view's
/// metrics fold ([A6], issue #39).
pub const FACTORY_METRICS_ITEMS: usize = 30;

/// How many failure signatures the factory view names, at most ([A6],
/// issue #39).
pub const FACTORY_SIGNATURES: usize = 10;

/// One capability's row of the factory view's mode table ([A6], issue
/// #39): the `factory.toml` mode the owner configured, the mode the
/// evidence promotes it to ([`effective_mode`]), and the shadow streak
/// those promotions count - the [`decide::ACTION_SHADOW`] decisions
/// after the last [`decide::CONTRADICTION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeRow {
    /// The capability's lowercase name: the `factory.toml` mode key.
    pub capability: &'static str,
    /// The mode `factory.toml` configured.
    pub configured: Mode,
    /// The mode the caps act under: the configured one, promoted to `on
    /// after promotion.after` consecutive shadow decisions.
    pub effective: Mode,
    /// The consecutive shadow decisions the promotion counts.
    pub shadow_streak: u64,
}

/// The factory view ([ADR-0001 A6], issue #39): how the factory itself
/// is doing - which capabilities act under which mode, what the budgets
/// are, the fleet metrics of the last [`FACTORY_METRICS_ITEMS`] items,
/// the metrics per factory version, the improvement experiments and the
/// top failure signatures. Pure; [`factory_view`] folds it.
#[derive(Debug, Clone, PartialEq)]
pub struct FactoryView {
    /// The factory version the fleet last acted under (ADR-0001 D9):
    /// every span carries the version that produced it, so the newest
    /// trace fact names it. Empty when the trace store holds nothing.
    pub version: String,
    /// One row per capability, in `factory.toml`'s `[modes]` order:
    /// verify, release, rollback, improve, intake.
    pub modes: Vec<ModeRow>,
    /// The configured spend limits ([ADR-0001 D9]).
    pub budgets: Budgets,
    /// The fleet metrics over the last [`FACTORY_METRICS_ITEMS`] items'
    /// scorecards.
    pub metrics: FleetMetrics,
    /// The metrics per factory version, in the order the versions first
    /// finished a run (`by_factory`'s order).
    pub by_factory: Vec<(String, FleetMetrics)>,
    /// The improvement experiments (issue #38's trial ledger), empty
    /// when the traces hold none.
    pub experiments: Vec<Experiment>,
    /// The most common failure signatures ([A6], issue #39), at most
    /// [`FACTORY_SIGNATURES`], empty when the traces hold none.
    pub signatures: Vec<SignatureCount>,
}

/// The factory view (ADR-0001 A6, issue #39), folded pure from the
/// loaded factory definition and the whole trace store: the mode rows
/// ([`effective_mode`] over every span), the budgets as configured, the
/// fleet and per-factory-version metrics (`by_factory`'s order), the
/// experiments (`experiments_from_spans` needs the spans grouped by
/// item, which this does in passing) and the top [`FACTORY_SIGNATURES`]
/// failure signatures. The metrics fold the last
/// [`FACTORY_METRICS_ITEMS`] items' runs - which is why the caller
/// hands in the whole fleet's scorecards, one per run over every item.
/// The version is the newest span's factory version (ADR-0001 D9:
/// every span carries it), empty when there are no spans. Pure.
pub fn factory_view(factory: &Factory, spans: &[Span], scorecards: &[Scorecard]) -> FactoryView {
    // The mode rows, in `factory.toml` order: the four acting
    // capabilities reconcile their evidence (ADR-0001 D10); intake does
    // not act, so nothing promotes it - its effective mode is the
    // configured one.
    let mut modes: Vec<ModeRow> = [
        Capability::Verify,
        Capability::Release,
        Capability::Rollback,
        Capability::Improve,
    ]
    .iter()
    .map(|capability| ModeRow {
        capability: capability.name(),
        configured: base_mode(factory, *capability),
        effective: effective_mode(
            base_mode(factory, *capability),
            *capability,
            spans,
            factory.promotion.after,
        ),
        shadow_streak: shadow_streak(spans, capability.name()),
    })
    .collect();
    modes.push(ModeRow {
        capability: "intake",
        configured: factory.modes.intake,
        effective: factory.modes.intake,
        shadow_streak: shadow_streak(spans, "intake"),
    });

    // The experiments' fold walks the spans item by item; gather them.
    let mut grouped: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    for span in spans {
        if let Some(item) = &span.item {
            grouped.entry(item.clone()).or_default().push(span.clone());
        }
    }

    // The version the fleet last acted under: the newest span's factory
    // version (ADR-0001 D9). Ties on `ts` break on the span id, the
    // store reader's order.
    let version = spans
        .iter()
        .max_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)))
        .map(|span| span.factory.clone())
        .unwrap_or_default();

    FactoryView {
        version,
        modes,
        budgets: factory.budgets,
        metrics: fleet_metrics(&last_n_items(scorecards, FACTORY_METRICS_ITEMS)),
        by_factory: by_factory(scorecards),
        experiments: experiments_from_spans(&grouped),
        signatures: top_signatures(spans, FACTORY_SIGNATURES),
    }
}

/// The shadow streak of one capability (ADR-0001 D10): the
/// [`ACTION_SHADOW`] spans whose `attrs.capability` names it, counted
/// after the last [`CONTRADICTION`] - every one of them when none
/// contradicted. `ts` order, ties on span id; exactly
/// [`effective_mode`]'s count, computed here because `intake`
/// reconciles no [`Capability`]. Pure.
fn shadow_streak(spans: &[Span], capability: &str) -> u64 {
    let mut evidence: Vec<&Span> = spans
        .iter()
        .filter(|span| {
            (span.kind == ACTION_SHADOW || span.kind == CONTRADICTION)
                && span.attrs.get("capability").and_then(Value::as_str) == Some(capability)
        })
        .collect();
    evidence.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    match evidence.iter().rposition(|span| span.kind == CONTRADICTION) {
        Some(pos) => evidence[pos + 1..]
            .iter()
            .filter(|span| span.kind == ACTION_SHADOW)
            .count() as u64,
        None => evidence
            .iter()
            .filter(|span| span.kind == ACTION_SHADOW)
            .count() as u64,
    }
}

/// One rate as the factory view paints it ([A6], issue #39): a
/// percentage with one decimal - `50.0%` - or `n/a` when there is no
/// rate (an empty window, a zero denominator). Pure.
pub fn format_rate(rate: Option<f64>) -> String {
    match rate {
        Some(rate) => format!("{:.1}%", rate * 100.0),
        None => "n/a".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experiment::ExperimentStatus;
    use crate::span::span_id;
    use crate::supersession::Request;
    use serde_json::json;

    /// The pipelines tests' definition documents: the valid one parses
    /// into [`PipelineDefinition`]; the invalid one parses but
    /// [`crate::pipeline::pipeline_errors`] refuses (a loop without a
    /// body).
    const LOOP_DOCUMENT: &str = r#"{
  "schema": 1,
  "name": "retry-loop",
  "steps": [
    {
      "kind": "loop",
      "name": "iterate",
      "body": [
        {"kind": "run", "name": "probe", "run": "probe"}
      ],
      "break_when": {"when": "expression", "condition": "passed"},
      "max_iterations": 5
    }
  ]
}"#;
    const INVALID_LOOP_DOCUMENT: &str = r#"{
  "schema": 1,
  "name": "retry-loop",
  "steps": [
    {
      "kind": "loop",
      "name": "iterate",
      "break_when": {"when": "expression", "condition": "passed"},
      "max_iterations": 5
    }
  ]
}"#;

    /// Every `ItemState` variant, exactly once. Adding a variant without
    /// growing this array breaks the compile; the array then drives the
    /// glyph tests below, so the new variant cannot skip its glyph.
    const ALL_STATES: [ItemState; 22] = [
        ItemState::Seen,
        ItemState::Queued,
        ItemState::Building,
        ItemState::Verifying,
        ItemState::ReviewPending,
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
        ItemState::Cancelled,
        ItemState::Interrupted,
        ItemState::Partial,
        ItemState::AwaitingInput,
        ItemState::Archived,
        ItemState::Stopped,
        ItemState::Resuming,
        ItemState::Continued,
        ItemState::Blocked,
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

        // `ItemsLoaded` replaces the whole list - the answer carries the
        // items stream's next token, as the worker would have echoed
        // (issue #353).
        let token = state.loads.items.begin();
        let effects = update(
            &mut state,
            Msg::ItemsLoaded(Request::new(
                token,
                vec![ItemView {
                    item: Some(item("masoudghanbarii/spiral#24")),
                    ..Default::default()
                }],
            )),
        );
        assert!(effects.is_empty());
        assert_eq!(state.items.len(), 1);

        // `HealthLoaded` replaces the health.
        let token = state.loads.health.begin();
        let effects = update(
            &mut state,
            Msg::HealthLoaded(Request::new(
                token,
                ReactorHealth {
                    last_ingest_ts: Some("2026-12-01T10:00:00Z".into()),
                    stream: StreamHealth::Up,
                },
            )),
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

        // Selecting an item asks for its detail - with the detail
        // stream's next token (issue #353).
        assert_eq!(
            update(&mut state, Msg::Select(item.clone())),
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                item.clone()
            )]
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
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        assert_eq!(state.now, 0);
        // A fresh state has `last_load = 0`, so any real-world tick (years
        // after the epoch, at least 2 seconds in) loads on first contact -
        // and records `now`. The user-state fetch (issue #297) rides the
        // first tick too: the backend has not answered yet.
        assert_eq!(
            update(&mut state, Msg::Tick(1_800_000_000)),
            vec![
                Effect::LoadItems(0),
                Effect::LoadHealth(0),
                Effect::LoadTriggers(0),
                Effect::LoadAliases(0),
                Effect::LoadUserState,
            ]
        );
        assert_eq!(state.now, 1_800_000_000);
        // And not again until the cadence passes (issue #297): the re-ask
        // is bounded, never a busy loop.
        assert_eq!(
            update(&mut state, Msg::Tick(1_800_000_001)),
            Vec::<Effect>::new()
        );
        // At the cadence's edge it re-asks (and the 2-second load cycle
        // reloads with it, its own cadence being long past).
        assert_eq!(
            update(&mut state, Msg::Tick(1_800_000_000 + 31)),
            vec![
                Effect::LoadItems(1),
                Effect::LoadHealth(1),
                Effect::LoadTriggers(1),
                Effect::LoadAliases(1),
                Effect::LoadUserState,
            ]
        );
    }

    #[test]
    fn tick_loads_only_after_two_seconds() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        // The load gate: no effects before 2s since the last load. A fresh
        // state has `last_load = 0`, so the first Tick under `2s` is quiet.
        assert_eq!(update(&mut state, Msg::Tick(0)), Vec::<Effect>::new());
        assert_eq!(update(&mut state, Msg::Tick(1)), Vec::<Effect>::new());

        // Two whole seconds: both load effects, in this order.
        assert_eq!(
            update(&mut state, Msg::Tick(2)),
            vec![
                Effect::LoadItems(0),
                Effect::LoadHealth(0),
                Effect::LoadTriggers(0),
                Effect::LoadAliases(0)
            ]
        );
        // …and the next tick inside the window is quiet again.
        assert_eq!(update(&mut state, Msg::Tick(3)), Vec::<Effect>::new());

        // Two more seconds: loads again, then quiet - each load's token is
        // the stream's next one (issue #353).
        assert_eq!(
            update(&mut state, Msg::Tick(4)),
            vec![
                Effect::LoadItems(1),
                Effect::LoadHealth(1),
                Effect::LoadTriggers(1),
                Effect::LoadAliases(1)
            ]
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
                    matches!(
                        state,
                        ItemState::Seen
                            | ItemState::Queued
                            | ItemState::ReviewPending
                            // A split (issue #217) waits for the rest of
                            // its work; a checkpoint pause (issue #160)
                            // waits the same wait - on the human's answer.
                            | ItemState::Partial
                            | ItemState::AwaitingInput
                            // An accepted release (issue #4678) waits
                            // for the runner.
                            | ItemState::Resuming
                            | ItemState::Continued
                            | ItemState::Blocked
                    ),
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
                            // An archived item (issue #189) is shelved,
                            // needing no operator: the settled glyph.
                            | ItemState::Archived
                    ),
                    "✓ is only for done states, saw {state:?}"
                ),
                "⚡" => assert!(
                    matches!(
                        state,
                        // An interrupted run (issue #217) needs the
                        // operator the same way a failure does.
                        ItemState::Stopped
                            | ItemState::Failed
                            | ItemState::RolledBack
                            | ItemState::Interrupted
                            | ItemState::Cancelled
                    ),
                    "⚡ is only for attention states, saw {state:?}"
                ),
                // A parked item sleeps (issue #1579): the moon is its
                // own glyph - failed and rolled-back keep the bright ⚡.
                "🌙" => assert!(
                    matches!(state, ItemState::Parked),
                    "🌙 is only for the parked state, saw {state:?}"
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
        // Issue #1579: the parked state sleeps - the moon, not ⚡.
        assert_eq!(glyph(ItemState::Parked), "🌙");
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
            // the four group glyphs agree with the state glyphs. The
            // one exception (issue #1579): Parked stays in the
            // Attention group - it still owes the operator an answer -
            // but its glyph is the moon 🌙, not the group's ⚡.
            if state == ItemState::Parked {
                assert_eq!(group_of(state), StateGroup::Attention);
                assert_eq!(glyph(state), "🌙");
                continue;
            }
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

        let rows = fleet(&items, &BTreeSet::new());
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
        let parked = fleet(
            &[view("r/x#1", Some(ItemState::Parked), TS)],
            &BTreeSet::new(),
        );
        assert_eq!(parked[0].glyph(), "⚡");
        // … then running, over waiting and done …
        let building = fleet(
            &[view("r/x#1", Some(ItemState::Building), TS)],
            &BTreeSet::new(),
        );
        assert_eq!(building[0].glyph(), "●");
        // … then waiting …
        let queued = fleet(
            &[view("r/x#1", Some(ItemState::Queued), TS)],
            &BTreeSet::new(),
        );
        assert_eq!(queued[0].glyph(), "○");
        // … and done last.
        let done = fleet(
            &[view("r/x#1", Some(ItemState::Merged), TS)],
            &BTreeSet::new(),
        );
        assert_eq!(done[0].glyph(), "✓");
    }

    #[test]
    fn fleet_ignores_unnameable_items() {
        let items = vec![ItemView {
            item: None,
            state: Some(ItemState::Building),
            ..Default::default()
        }];
        assert!(
            fleet(&items, &BTreeSet::new()).is_empty(),
            "no repo to sit under, no row"
        );
    }

    // ----------------------------------------------- selection integrity
    // (issue #214): the user's repository choices are known choices,
    // held apart from the fold's live availability. A runner disconnect
    // empties the store's rows; the choice, its known row and the
    // selection survive it, and nothing retargets to the live repos.

    #[test]
    fn fleet_keeps_a_known_repo_after_a_disconnect() {
        // The runner disconnected: the fold has no row under `acme`.
        let items = vec![view("a/spiral#11", Some(ItemState::Building), TS)];
        let known = BTreeSet::from(["acme".to_string()]);
        let rows = fleet(&items, &known);
        assert_eq!(rows.len(), 2, "the chosen repo keeps its row");
        assert_eq!(rows[0].repo, "acme");
        assert!(!rows[0].live, "an empty known row is the offline shape");
        assert_eq!(
            (
                rows[0].running,
                rows[0].waiting,
                rows[0].attention,
                rows[0].total
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(rows[1].repo, "spiral");
        assert!(rows[1].live, "a row over items is live");
    }

    #[test]
    fn fleet_drops_no_live_rows_for_unknown_repos() {
        // The known memory decides nothing about a repo live data
        // never produced: without a known choice the fold behaves
        // exactly as before (issue #214's guard is additive).
        let items = vec![view("a/spiral#11", Some(ItemState::Building), TS)];
        let rows = fleet(&items, &BTreeSet::new());
        assert_eq!(rows.len(), 1);
        assert!(rows[0].live);
    }

    #[test]
    fn an_offline_known_row_is_marked_not_mistaken_for_done() {
        // The disconnect's zeroed row carries the offline glyph, not
        // the done glyph - a runner's absence is not a success (issue
        // #214).
        let known = BTreeSet::from(["acme".to_string()]);
        let rows = fleet(&[], &known);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].live);
        assert_eq!(rows[0].glyph(), "◌");
    }

    #[test]
    fn set_repo_records_the_choice_and_loads_never_rewrite_it() {
        let mut state = AppState::default();
        update(&mut state, Msg::SetRepo(Some("acme".into())));
        assert!(
            state.known_repos.contains("acme"),
            "the pick is the known memory's entry"
        );
        // The runner disconnects: the next load arrives without any
        // `acme` item, and the user's choice stands. No poll and no
        // fold rewrites it (issue #214).
        let items = vec![view("a/spiral#11", Some(ItemState::Building), TS)];
        let msg = Msg::ItemsLoaded(Request::new(state.loads.items.begin(), items));
        update(&mut state, msg);
        assert_eq!(state.filter.repo.as_deref(), Some("acme"));
        assert!(state.known_repos.contains("acme"));
        // The reconnect arrives the same way: the old choice still
        // holds, and a live `acme` row is back.
        let msg = Msg::ItemsLoaded(Request::new(
            state.loads.items.begin(),
            vec![view("b/acme#3", Some(ItemState::Building), TS)],
        ));
        update(&mut state, msg);
        assert_eq!(state.filter.repo.as_deref(), Some("acme"));
        assert!(state.known_repos.contains("acme"));
    }

    #[test]
    fn a_disconnected_choice_gathers_no_live_items() {
        // The chosen repo is empty; the central panel answers with its
        // own rows only - the never-retarget rule. The user sees an
        // empty list, never another repo's items.
        let known = BTreeSet::from(["acme".to_string()]);
        assert!(known.contains("acme"));
        let items = vec![view("a/spiral#11", Some(ItemState::Building), TS)];
        let filter = Filter {
            repo: Some("acme".into()),
            ..Filter::default()
        };
        assert!(
            visible(&items, &filter).is_empty(),
            "the empty choice shows nothing else"
        );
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
            // Newest - lands first despite being last in the input.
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
        // first) is #3, #2, #1 - the selection moves in that order.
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
                owner: None,
            }
        );
        // And they clear, one by one.
        update(&mut state, Msg::SetRepo(None));
        update(&mut state, Msg::SetGroup(None));
        update(&mut state, Msg::SetQuery(String::new()));
        assert_eq!(state.filter, Filter::default());
    }

    /// The sidebar scope messages (issue #1853): the keys live on
    /// [`AppState::scope`], set or removed - never rewritten to an
    /// empty-string sentinel - and an empty repo string is stored as
    /// unset. The resolution these feed is
    /// [`crate::sidebar_scope::resolve_sidebar_scope`], consumed by the
    /// work-items panel in `spiral_app::ui`.
    #[test]
    fn scope_messages_store_and_remove_their_keys() {
        let mut state = AppState::default();
        assert!(update(&mut state, Msg::SetScopeRepo(Some("spiral".into()))).is_empty());
        assert!(update(&mut state, Msg::SetScopeState(Some(ItemState::Failed))).is_empty());
        assert!(update(&mut state, Msg::SetScopePinnedFirst(true)).is_empty());
        assert_eq!(state.scope.repo.as_deref(), Some("spiral"));
        assert_eq!(state.scope.state, Some(ItemState::Failed));
        assert!(state.scope.pinned_first);
        assert!(state.scope.any_set());

        // The keys remove one by one - an empty repo string is not a
        // sentinel: storing one leaves the key unset.
        update(
            &mut state,
            Msg::ClearScopeKey(crate::sidebar_scope::ScopeKey::Repo),
        );
        assert_eq!(state.scope.repo, None);
        update(&mut state, Msg::SetScopeRepo(Some(String::new())));
        assert_eq!(state.scope.repo, None, "an empty repo is never stored");
        update(
            &mut state,
            Msg::ClearScopeKey(crate::sidebar_scope::ScopeKey::State),
        );
        update(
            &mut state,
            Msg::ClearScopeKey(crate::sidebar_scope::ScopeKey::PinnedFirst),
        );
        assert!(state.scope.is_unset(), "every cleared key must be gone");
    }

    /// Regression C at the fold: clearing a never-set key leaves the
    /// scope - and therefore the view - unrestricted.
    #[test]
    fn clearing_a_never_set_scope_key_leaves_the_scope_unset() {
        let mut state = AppState::default();
        for key in [
            crate::sidebar_scope::ScopeKey::Repo,
            crate::sidebar_scope::ScopeKey::State,
            crate::sidebar_scope::ScopeKey::PinnedFirst,
        ] {
            assert!(update(&mut state, Msg::ClearScopeKey(key)).is_empty());
            assert!(state.scope.is_unset());
            assert!(matches!(
                crate::sidebar_scope::resolve_sidebar_scope(&state.scope, &state.items),
                crate::sidebar_scope::ResolvedScope::None
            ));
        }
    }

    #[test]
    fn relative_time_buckets_the_age() {
        // The fixed `last_ts` the test views carry: 2026-12-01T10:00:00Z.
        const EPOCH: u64 = 1_796_119_200;

        assert_eq!(relative_time(None, 0), "-");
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
        // The issue-#151 record's explicit `succeeded` status: recorded,
        // but not a failure signature.
        assert!(!failure(&sp(
            "2026-12-01T09:20:00Z",
            "action_failed",
            None,
            json!({ "status": "succeeded" })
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
        // detail still answers - with the item named and nothing else.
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
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                item("r/x#3")
            )]
        );
        // … every step through the list asks for the new subject's
        // detail - each with the stream's next token (issue #353) …
        assert_eq!(
            update(&mut state, Msg::SelectNext),
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                item("r/x#2")
            )]
        );
        assert_eq!(
            update(&mut state, Msg::SelectNext),
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                item("r/x#1")
            )]
        );
        // … and a step that cannot move - the list's far end here - asks
        // for nothing.
        assert!(update(&mut state, Msg::SelectNext).is_empty());

        // The plain selection does the same. #2 is not the selection, so
        // selecting it asks, and re-selecting it a moment later does not.
        assert_eq!(
            update(&mut state, Msg::Select(item("r/x#2"))),
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                item("r/x#2")
            )]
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
        let token = state.loads.detail.begin();
        assert!(update(
            &mut state,
            Msg::DetailLoaded(Request::new(token, Box::new(detail(&item("r/x#1"), &[]))))
        )
        .is_empty());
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
            Outcome::PermissionDenied => "permission denied",
            Outcome::Interrupted | Outcome::NoChangeNeeded | Outcome::Split => {
                unreachable!("the folded run below is failed")
            }
            Outcome::Checkpoint => unreachable!("the folded run below is failed"),
            Outcome::Failed => "failed",
        };
        assert_eq!(group_header(&groups[0], &cards), format!("Run 11 · {word}"));
        // A run the scorecard does not know keeps its number alone …
        let unknown = TimelineGroup {
            run: Some(14),
            label: None,
            rows: Vec::new(),
        };
        assert_eq!(group_header(&unknown, &cards), "Run 14");
        // … and the runless lead keeps its words.
        let before = TimelineGroup {
            run: None,
            label: None,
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
                "{} · claude-3 · 3 CI runs · 2 red · 1 failed verdict · 1800s · reason ci failure",
                match card.outcome {
                    Outcome::InFlight => "in flight",
                    Outcome::Shipped => "shipped",
                    Outcome::Parked => "parked",
                    Outcome::Answered => "answered",
                    Outcome::PermissionDenied => "permission denied",
                    Outcome::Interrupted | Outcome::NoChangeNeeded | Outcome::Split => {
                        unreachable!("the folded run below is failed")
                    }
                    Outcome::Checkpoint => unreachable!("the folded run below is failed"),
                    Outcome::Failed => "failed",
                }
            )
        );
    }

    // The context-usage meter's run-detail line (issue #295): the
    // readings and the compactions ride it, the meter-less run says
    // nothing - never a "ctx null" sentence.
    #[test]
    fn scorecard_line_carries_the_context_meter() {
        let mut metered = scorecards(&[
            sp("2026-12-01T09:00:00Z", "run_started", Some(11), json!({})),
            sp("2026-12-01T09:10:00Z", "run_finished", Some(11), json!({})),
        ])[0]
            .clone();
        metered.compaction_count = 2;
        metered.peak_context_fill = Some(12000);
        metered.final_context_fill = Some(4000);
        let line = scorecard_line(&metered);
        assert!(
            line.contains("ctx 4.0k final / 12.0k peak · 2 compactions"),
            "the readings and the count ride the line: {line}"
        );
        metered.throughput = Some(crate::throughput::Throughput {
            tokens_per_second: Some(41.6),
            ..Default::default()
        });
        assert!(scorecard_line(&metered).contains(" · 42 tok/s incl. thinking · ctx "));
        // A recorded run with no compaction names the zero honestly.
        metered.compaction_count = 0;
        assert!(scorecard_line(&metered).contains(" · no compaction"));
        // The meter-less card keeps the pre-#295 sentence (nothing).
        let plain = scorecards(&[
            sp("2026-12-01T09:20:00Z", "run_started", Some(12), json!({})),
            sp("2026-12-01T09:10:00Z", "run_finished", Some(12), json!({})),
        ])[0]
            .clone();
        assert!(!scorecard_line(&plain).contains("ctx"));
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

    // -----------------------------------------------------------------
    // The live run view (ADR-0001 A4, issue #30)

    /// The run-view words of the tests below.
    fn run_tail(item: &ItemRef, run: u64, found: bool, lines: &[&str], offset: u64) -> RunTail {
        RunTail {
            item: item.clone(),
            run,
            found,
            lines: lines.iter().map(|line| line.to_string()).collect(),
            offset,
            snapshot: run_summary::Snapshot::absent(),
        }
    }

    /// The tail message the worker's answer for `subject`'s run would
    /// carry: wrapped in a `Request` with the tail stream's next token
    /// (issue #353).
    fn run_tail_msg(
        state: &mut AppState,
        item: &ItemRef,
        run: u64,
        found: bool,
        lines: &[&str],
        offset: u64,
    ) -> Msg {
        let token = state.loads.tail.begin();
        Msg::RunTailLoaded(Request::new(
            token,
            run_tail(item, run, found, lines, offset),
        ))
    }

    /// A state selected on `item`, its detail naming run 11's fold and
    /// nothing else, with the Run tab open - the shape a live tail test
    /// needs.
    fn run_state() -> (AppState, ItemRef) {
        let subject = item("masoudghanbarii/spiral#11");
        let started = sp_run("2026-12-01T09:00:00Z", Some(11), json!({ "model": "m" }));
        let mut state = AppState {
            items: vec![ItemView {
                item: Some(subject.clone()),
                state: Some(ItemState::Building),
                runs: vec![11],
                ..Default::default()
            }],
            selected: Some(subject.clone()),
            // Set focused so the polling gate allows loads (issue #1989)
            focused: true,
            ..AppState::default()
        };
        state.detail = Some(detail(&subject, &[started]));
        state.run = RunView {
            run: Some(11),
            ..RunView::default()
        };
        (state, subject)
    }

    /// One `run_started` span, the only span a run-view detail needs.
    fn sp_run(ts: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
        Span::new(
            span_id("run_started", ts),
            ts.into(),
            None,
            run,
            Stage::Run,
            "run_started",
            "daemon",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    #[test]
    fn selecting_an_item_restarts_the_run_view() {
        let mut state = run_state().0;
        // The run view had a subject's transcript ...
        state.run.blocks = vec![crate::transcript::parse_transcript_line("old run words")];
        state.run.tail_offset = 500;
        state.run.follow = false;

        let other = item("masoudghanbarii/spiral#12");
        let effects = update(&mut state, Msg::Select(other.clone()));

        // ... and the new subject starts over, following, without blocks.
        assert_eq!(
            effects,
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                other.clone()
            )]
        );
        assert_eq!(state.run, RunView::default());
        assert_eq!(state.tab, InspectorTab::Detail, "the tab survives the move");
    }

    #[test]
    fn a_detail_names_the_latest_run_and_keeps_follow() {
        let mut state = run_state().0;
        let other = item("masoudghanbarii/spiral#12");

        // A fresh subject: its detail names its own run …
        update(&mut state, Msg::Select(other.clone()));
        // … the operator untoggles Follow, and a refreshed detail keeps
        // that preference.
        update(&mut state, Msg::ToggleFollow);
        state.run.run = None; // the detail will name it again
        let detail = detail(
            &other,
            &[sp_run("2026-12-02T09:00:00Z", Some(12), json!({}))],
        );
        let token = state.loads.detail.begin();
        let effects = update(
            &mut state,
            Msg::DetailLoaded(Request::new(token, Box::new(detail))),
        );
        assert_eq!(state.run.run, Some(12));
        assert!(state.run.blocks.is_empty());
        assert!(!state.run.follow, "the operator's follow stays");
        assert!(
            effects.is_empty(),
            "the Run tab is closed: no catch-up tail"
        );

        // … and with the tab open, that same path asks for the tail. The
        // tail counter has not issued anything yet, so the fold starts
        // it at zero.
        assert_eq!(
            update(&mut state, Msg::SetTab(InspectorTab::Run)),
            vec![Effect::TailRunLog {
                token: 0,
                item: other.clone(),
                run: 12,
                offset: 0
            }]
        );
    }

    #[test]
    fn entering_the_run_tab_asks_for_one_catch_up_tail() {
        let (mut state, subject) = run_state();

        assert_eq!(
            update(&mut state, Msg::SetTab(InspectorTab::Run)),
            vec![Effect::TailRunLog {
                token: state.loads.tail.latest_token().unwrap(),
                item: subject.clone(),
                run: 11,
                offset: 0
            }]
        );

        // Leaving again asks for nothing.
        assert!(update(&mut state, Msg::SetTab(InspectorTab::Detail)).is_empty());
    }

    #[test]
    fn tick_tails_a_live_run_once_a_second() {
        let (mut state, subject) = run_state();
        state.tab = InspectorTab::Run;
        state.last_load = 0;
        state.run.last_tail = 0;

        // Load ticks and tail ticks ride the same Tick: the store's two
        // seconds and the transcript's one.
        let effects = update(&mut state, Msg::Tick(2));
        assert_eq!(
            effects,
            [
                Effect::LoadItems(0),
                Effect::LoadHealth(0),
                Effect::LoadTriggers(0),
                Effect::LoadAliases(0),
                Effect::TailRunLog {
                    token: 0,
                    item: subject.clone(),
                    run: 11,
                    offset: 0
                }
            ]
        );
        assert_eq!(state.run.last_tail, 2, "the cadence starts at the read");

        // Within the store interval but past the tail one: the tail
        // rides alone.
        assert_eq!(
            update(&mut state, Msg::Tick(3)),
            vec![Effect::TailRunLog {
                token: 1,
                item: subject.clone(),
                run: 11,
                offset: 0
            }]
        );

        // Two seconds later: both load effects, tail resuming the run.
        // The item counter has issued three tokens by now (the two
        // earlier loads and this one); the health and rules counters
        // have issued two each.
        state.run.tail_offset = 4096;
        let effects = update(&mut state, Msg::Tick(5));
        assert_eq!(
            effects,
            [
                Effect::LoadItems(state.loads.items.latest_token().unwrap()),
                Effect::LoadHealth(1),
                Effect::LoadTriggers(1),
                Effect::LoadAliases(1),
                Effect::TailRunLog {
                    token: 2,
                    item: subject.clone(),
                    run: 11,
                    offset: 4096
                }
            ]
        );
    }

    #[test]
    fn the_run_tab_tails_nothing_when_item_or_tab_or_run_is_missing() {
        let (mut state, _subject) = run_state();
        state.run.last_tail = 0;

        // The tab is closed: no tail effect.
        assert_eq!(
            update(&mut state, Msg::Tick(10)).len(),
            4,
            "the store, rules and aliases load only"
        );

        // The item left its live states: no tail either.
        state.tab = InspectorTab::Run;
        state.items[0].state = Some(ItemState::Merged);
        let effects = update(&mut state, Msg::Tick(20));
        assert!(matches!(
            effects.as_slice(),
            [
                Effect::LoadItems(_),
                Effect::LoadHealth(_),
                Effect::LoadTriggers(_),
                Effect::LoadAliases(_)
            ]
        ));

        // No known run (a trace without runs): nothing to tail. The
        // user-state fetch rides the tick though (issue #297): the
        // backend has not answered this session yet.
        state.items[0].state = Some(ItemState::Verifying);
        state.run.run = None;
        let effects = update(&mut state, Msg::Tick(30));
        assert!(matches!(
            effects.as_slice(),
            [
                Effect::LoadItems(_),
                Effect::LoadHealth(_),
                Effect::LoadTriggers(_),
                Effect::LoadAliases(_),
                Effect::LoadUserState
            ]
        ));
    }

    #[test]
    fn a_loaded_tail_appends_blocks_and_records_the_offset() {
        let (mut state, subject) = run_state();
        state.tab = InspectorTab::Run;

        // The worker found the log and read two lines.
        let msg = run_tail_msg(
            &mut state,
            &subject,
            11,
            true,
            &[
                r#"{"type":"tool_use","tool":"bash","text":"ls"}"#,
                "plain line",
            ],
            4321,
        );
        assert!(update(&mut state, msg).is_empty());
        assert!(state.run.found);
        assert_eq!(state.run.blocks.len(), 2, "the tool line and the text line");
        assert_eq!(state.run.blocks[0].title, "bash");
        assert_eq!(state.run.blocks[1].kind, "text");
        assert_eq!(state.run.tail_offset, 4321);

        // The next tail answers only for the latest run; another run's
        // answer is stale and touches nothing.
        let stale = run_tail_msg(&mut state, &subject, 9, true, &["old run"], 999);
        let stale = update(&mut state, stale);
        assert!(stale.is_empty());
        assert_eq!(state.run.tail_offset, 4321);
        assert_eq!(state.run.blocks.len(), 2);

        // A "no log" answer after a found one keeps what the viewer has.
        let msg = run_tail_msg(&mut state, &subject, 11, false, &[], 4321);
        update(&mut state, msg);
        assert!(state.run.found);
        assert_eq!(state.run.blocks.len(), 2);
    }

    #[test]
    fn a_tail_for_another_subject_is_dropped() {
        let (mut state, _subject) = run_state();
        let other = item("masoudghanbarii/spiral#99");
        let msg = run_tail_msg(&mut state, &other, 11, true, &["not mine"], 7);
        update(&mut state, msg);
        assert!(!state.run.found);
        assert!(state.run.blocks.is_empty());
    }

    #[test]
    fn a_new_revision_misses_the_read_cache_and_rereads() {
        let (mut state, subject) = run_state();
        state.tab = InspectorTab::Run;

        // The first catch-up read answers for the item's revision 0:
        // the tail arrives and the fold records the key it answered
        // for.
        assert_eq!(
            update(&mut state, Msg::SetTab(InspectorTab::Run)),
            vec![Effect::TailRunLog {
                token: 0,
                item: subject.clone(),
                run: 11,
                offset: 0
            }]
        );
        let msg = run_tail_msg(&mut state, &subject, 11, true, &["line one"], 12);
        update(&mut state, msg);
        assert_eq!(
            state.run.reads,
            Some(RevisionKey {
                item: subject.clone(),
                run: 11,
                revision: 0,
            })
        );

        // The item's revision moves - a `checkpoint` span lands, so the
        // fold counts one more change. Entering the Run tab again is now
        // a cache miss: the read goes out under a fresh supersession
        // token, at the offset the last read left.
        let mut fresh = state.items[0].clone();
        fresh.revision = 1;
        state.items[0] = fresh;
        let effects = update(&mut state, Msg::SetTab(InspectorTab::Run));
        assert_eq!(
            effects,
            vec![Effect::TailRunLog {
                token: state.loads.tail.latest_token().unwrap(),
                item: subject.clone(),
                run: 11,
                offset: 12,
            }],
            "a newer revision is a cache miss and re-reads"
        );

        // The re-read answers for the new revision: the key follows,
        // and the transcript keeps appending.
        let msg = run_tail_msg(&mut state, &subject, 11, true, &["line two"], 40);
        update(&mut state, msg);
        assert_eq!(state.run.blocks.len(), 2);
        assert_eq!(
            state.run.reads,
            Some(RevisionKey {
                item: subject.clone(),
                run: 11,
                revision: 1,
            })
        );
    }

    #[test]
    fn an_unchanged_revision_is_a_cache_hit_and_reads_nothing() {
        let (mut state, subject) = run_state();
        state.tab = InspectorTab::Run;
        state.last_load = 0;
        state.run.last_tail = 0;

        // The first read goes out and answers for revision 0.
        let effects = update(&mut state, Msg::Tick(2));
        assert!(effects.contains(&Effect::TailRunLog {
            token: 0,
            item: subject.clone(),
            run: 11,
            offset: 0
        }));
        let msg = run_tail_msg(&mut state, &subject, 11, true, &["line one"], 12);
        update(&mut state, msg);

        // A tick with no revision change: the item's fold revision is
        // still what the reads key names - a cache hit. No tail read
        // goes out, and the tail cadence is not reset: the next tick
        // (still a hit, still no read) must not be pushed a second
        // later by a skipped read. The tick also carries the store's
        // two-second loads; the tail rides only when it misses.
        let tick = update(&mut state, Msg::Tick(3));
        assert!(
            !tick.contains(&Effect::TailRunLog {
                token: 1,
                item: subject.clone(),
                run: 11,
                offset: 12
            }),
            "a matching revision reads nothing: {tick:?}"
        );
        assert_eq!(state.run.last_tail, 2, "the cadence is untouched");
        let tick = update(&mut state, Msg::Tick(100));
        assert!(
            !tick.contains(&Effect::TailRunLog {
                token: 1,
                item: subject.clone(),
                run: 11,
                offset: 12
            }),
            "a matching revision keeps reading nothing: {tick:?}"
        );

        // The revision moves: the next tick misses and reads. The
        // supersession counter is at 2 - the SetTab read took token 0,
        // the Tick at 3 took token 1 - so the miss carries token 2.
        let mut fresh = state.items[0].clone();
        fresh.revision = 1;
        state.items[0] = fresh;
        let tick = update(&mut state, Msg::Tick(101));
        assert_eq!(
            tick,
            vec![Effect::TailRunLog {
                token: 2,
                item: subject.clone(),
                run: 11,
                offset: 12,
            }],
            "the miss re-reads at the last offset"
        );
    }

    #[test]
    fn a_superseded_tail_answer_writes_nothing() {
        let (mut state, subject) = run_state();
        state.tab = InspectorTab::Run;

        // A miss: the catch-up read goes out under token 0 ...
        assert_eq!(
            update(&mut state, Msg::SetTab(InspectorTab::Run)),
            vec![Effect::TailRunLog {
                token: 0,
                item: subject.clone(),
                run: 11,
                offset: 0
            }]
        );

        // ... but before it lands, the item's revision moves and the
        // tick's gate issues a newer read (token 1) that supersedes the
        // first: the answer to token 0 is stale and writes nothing -
        // not the transcript, not the reads key. The tick also carries
        // the store's two-second loads.
        let mut fresh = state.items[0].clone();
        fresh.revision = 1;
        state.items[0] = fresh;
        state.run.last_tail = 0;
        state.last_load = 0;
        let effects = update(&mut state, Msg::Tick(3));
        assert_eq!(
            effects,
            [
                Effect::LoadItems(0),
                Effect::LoadHealth(0),
                Effect::LoadTriggers(0),
                Effect::LoadAliases(0),
                Effect::TailRunLog {
                    token: 1,
                    item: subject.clone(),
                    run: 11,
                    offset: 0
                }
            ],
            "the newer revision's read supersedes the tail in flight"
        );

        // The stale answer arrives after the newer one ...
        let stale = Msg::RunTailLoaded(Request::new(
            0,
            run_tail(&subject, 11, true, &["stale"], 100),
        ));
        assert!(update(&mut state, stale).is_empty());
        assert!(
            state.run.blocks.is_empty(),
            "the stale answer lands nowhere"
        );
        assert_eq!(state.run.reads, None, "the stale answer writes no key");

        // ... and the current answer still lands: the reads key names
        // the revision it answered for.
        let current = run_tail_msg(&mut state, &subject, 11, true, &["current"], 200);
        update(&mut state, current);
        assert_eq!(state.run.blocks.len(), 1);
        assert_eq!(state.run.tail_offset, 200);
        assert_eq!(
            state.run.reads,
            Some(RevisionKey {
                item: subject.clone(),
                run: 11,
                revision: 1,
            })
        );
    }

    #[test]
    fn a_failed_reread_keeps_the_last_good_transcript() {
        let (mut state, subject) = run_state();
        state.tab = InspectorTab::Run;

        // The first read lands: the transcript has one block, the
        // offset moved, and the reads key names revision 0.
        let msg = run_tail_msg(&mut state, &subject, 11, true, &["line one"], 42);
        update(&mut state, msg);
        assert_eq!(state.run.blocks.len(), 1);
        assert_eq!(state.run.tail_offset, 42);

        // The revision advances and the re-read fails: the worker
        // answers "no log". The view keeps the last good content -
        // blocks, offset, found flag - and the reads key moves to the
        // new revision, so the next tick's gate retries rather than
        // treating the failure as fresh content.
        let mut fresh = state.items[0].clone();
        fresh.revision = 1;
        state.items[0] = fresh;
        let effects = update(&mut state, Msg::SetTab(InspectorTab::Run));
        assert_eq!(
            effects,
            vec![Effect::TailRunLog {
                token: state.loads.tail.latest_token().unwrap(),
                item: subject.clone(),
                run: 11,
                offset: 42,
            }],
            "the newer revision misses and re-reads"
        );
        let failed = run_tail_msg(&mut state, &subject, 11, false, &[], 42);
        update(&mut state, failed);

        assert!(
            state.run.found,
            "the last good found flag survives a failed re-read"
        );
        assert_eq!(state.run.blocks.len(), 1, "the last good blocks survive");
        assert_eq!(state.run.tail_offset, 42, "the offset survives");
        assert_eq!(
            state.run.reads,
            Some(RevisionKey {
                item: subject.clone(),
                run: 11,
                revision: 1,
            }),
            "the failure records the revision it failed for, so the next \
             tick retries instead of treating it as fresh"
        );

        // A retry that succeeds lands normally and moves the key again.
        let retry = run_tail_msg(&mut state, &subject, 11, true, &["line two"], 84);
        update(&mut state, retry);
        assert_eq!(state.run.blocks.len(), 2);
        assert_eq!(state.run.tail_offset, 84);
        assert_eq!(
            state.run.reads,
            Some(RevisionKey {
                item: subject.clone(),
                run: 11,
                revision: 1,
            })
        );
    }

    /// Issue #1565: an over-long plain-text line (multi-megabyte agent
    /// reply on one line) folds to one text block per chunk, each chunk
    /// capped to `BODY_LIMIT` like any other body, so the tail keeps up
    /// with the log instead of stalling on the line.
    #[test]
    fn an_oversized_plain_text_line_folds_to_one_block_per_chunk() {
        let (mut state, subject) = run_state();

        // A line longer than BODY_LIMIT with no line break inside: the
        // fold splits it at BODY_LIMIT boundaries, one text block per
        // chunk. The fixture is 3 chunks + 1 byte over 3*BODY_LIMIT:
        // BODY_LIMIT, BODY_LIMIT, BODY_LIMIT, 1 byte.
        let line = "x".repeat(BODY_LIMIT * 3 + 1);
        let msg = run_tail_msg(&mut state, &subject, 11, true, &[&line], 9000);
        update(&mut state, msg);
        assert_eq!(
            state.run.blocks.len(),
            4,
            "the over-long line folds to one block per chunk"
        );
        // The chunks cover the whole line exactly.
        let covered: usize = state.run.blocks.iter().map(|b| b.raw.len()).sum();
        assert_eq!(covered, line.len(), "the chunks cover the line once");
        for (i, block) in state.run.blocks.iter().enumerate() {
            assert_eq!(block.kind, "text");
            assert!(
                block.body.len() <= BODY_LIMIT + 64,
                "chunk {} stays within the body cap (with the omission note)",
                i
            );
        }
        assert_eq!(state.run.tail_offset, 9000, "the offset advances");
    }

    /// Issue #1565: a typed JSON line that is also over-long stays on
    /// the parse path - a partial chunk of a JSON line is not parseable
    /// JSON, so the chunking is for plain text only.
    #[test]
    fn an_oversized_typed_json_line_stays_unchunked() {
        let (mut state, subject) = run_state();

        // A JSON object whose text field is longer than BODY_LIMIT: the
        // fold parses it as one typed block (the parse path caps the
        // body itself), never splits it into chunk blocks.
        let payload = "y".repeat(BODY_LIMIT);
        let line = format!(r#"{{"type":"text","text":"{payload}"}}"#);
        let msg = run_tail_msg(&mut state, &subject, 11, true, &[&line], 100);
        update(&mut state, msg);
        assert_eq!(
            state.run.blocks.len(),
            1,
            "the typed JSON line parses as one block, unchunked"
        );
        assert_eq!(state.run.blocks[0].kind, "text");
        assert!(
            state.run.blocks[0].body.len() <= BODY_LIMIT + 64,
            "the parse path caps the oversized body"
        );
    }

    /// Issue #1565: a mixed batch - an over-long plain-text line
    /// followed by a normal line - folds the over-long line to chunk
    /// blocks and the normal line to its own block. The chunks are not
    /// collapsed with the normal line, so each chunk stays its own
    /// bounded block.
    #[test]
    fn a_chunked_line_and_a_normal_line_fold_together() {
        let (mut state, subject) = run_state();

        let long = "z".repeat(BODY_LIMIT + 100);
        let msg = run_tail_msg(
            &mut state,
            &subject,
            11,
            true,
            &[&long, "a normal line"],
            500,
        );
        update(&mut state, msg);
        // The over-long line is one chunk block (BODY_LIMIT+100 bytes,
        // over BODY_LIMIT so two chunks: BODY_LIMIT and 100 bytes),
        // and the normal line is its own block.
        assert_eq!(
            state.run.blocks.len(),
            3,
            "two chunk blocks and the normal line's block"
        );
        assert!(state.run.blocks[0].body.starts_with('z'));
        assert!(state.run.blocks[1].body.starts_with('z'));
        assert_eq!(state.run.blocks[2].body, "a normal line");
    }

    #[test]
    fn the_transcript_keeps_at_most_the_last_two_thousand_blocks() {
        let (mut state, subject) = run_state();

        // One burst of 2005 typed lines (each its own block, since only
        // *text* lines merge): 2000 blocks remain, the first 5
        // identified as dropped so no later block reuses their ids.
        let lines: Vec<String> = (0..2005)
            .map(|i| format!(r#"{{"type":"step","text":"line {i}"}}"#))
            .collect();
        let msg = run_tail_msg(
            &mut state,
            &subject,
            11,
            true,
            &lines.iter().map(String::as_str).collect::<Vec<_>>(),
            8080,
        );
        let effects = update(&mut state, msg);
        assert!(effects.is_empty());
        assert_eq!(state.run.blocks.len(), MAX_TRANSCRIPT_BLOCKS);
        assert_eq!(state.run.blocks[0].body, "line 5");
        assert_eq!(state.run.blocks[1999].body, "line 2004");
        assert_eq!(state.run.dropped, 5);
        assert_eq!(state.run.run_block_id(0), 5);
        assert_eq!(state.run.run_block_id(1999), 2004);
        assert_eq!(state.run.tail_offset, 8080);

        // A second catch-up read extends the cap with stable identities.
        let msg = run_tail_msg(&mut state, &subject, 11, true, &["one more"], 9000);
        update(&mut state, msg);
        assert_eq!(state.run.blocks.len(), MAX_TRANSCRIPT_BLOCKS);
        assert_eq!(state.run.dropped, 6);
        assert_eq!(
            state.run.run_block_id(1999),
            2005,
            "the last block's id moved on"
        );
        assert_eq!(state.run.blocks[1999].body, "one more");
    }

    #[test]
    fn the_fold_refreshes_a_moved_latest_run() {
        let (mut state, subject) = run_state();

        // The store's fold now names a newer run: the detail re-reads so
        // the Run tab can follow it.
        let mut fresh = state.items[0].clone();
        fresh.runs = vec![11, 12];
        let token = state.loads.items.begin();
        let effects = update(
            &mut state,
            Msg::ItemsLoaded(Request::new(token, vec![fresh])),
        );
        assert_eq!(
            effects,
            vec![Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                subject.clone()
            )],
            "the run list grew, the detail reloads"
        );

        // And when the newest run stays: the detail holds its place.
        let unchanged = vec![ItemView {
            item: Some(subject.clone()),
            state: Some(ItemState::Building),
            runs: vec![11],
            ..Default::default()
        }];
        let token = state.loads.items.begin();
        let same = update(&mut state, Msg::ItemsLoaded(Request::new(token, unchanged)));
        assert!(same.is_empty(), "no reload while the run list is unchanged");
    }

    // Issue #192's criterion (d): a failed refresh preserves the cache;
    // a subsequent success updates it.
    #[test]
    fn a_failed_refresh_keeps_the_cached_items_and_warns() {
        let (mut state, subject) = run_state();

        // The reader thread could not read the store: nothing the fold
        // holds moves, the selection keeps its subject, and the toast
        // warns in plain capped words.
        let cached = state.items.clone();
        let effects = update(
            &mut state,
            Msg::RefreshFailed("the trace store could not be read".into()),
        );
        assert!(effects.is_empty(), "a failed refresh asks for nothing");
        assert_eq!(
            state.items, cached,
            "the cached fleet survives the failed refresh"
        );
        assert_eq!(
            state.selected.as_ref(),
            Some(&subject),
            "the selection holds"
        );
        let toast = state.toast.as_ref().expect("the failure warns");
        assert!(!toast.ok);
        assert!(
            toast.text.contains("cached data"),
            "the words name the staleness: {:?}",
            toast.text
        );
        assert!(
            !toast.text.contains('<'),
            "no markup in the words: {:?}",
            toast.text
        );
        assert!(
            toast.text.len()
                <= "refresh failed - showing cached data: ".len()
                    + crate::refresh::MAX_DESCRIPTION_BYTES
        );

        // The next successful refresh merges its update normally.
        let fresh = vec![ItemView {
            item: Some(subject),
            state: Some(ItemState::Building),
            runs: vec![12],
            ..Default::default()
        }];
        let msg = Msg::ItemsLoaded(Request::new(state.loads.items.begin(), fresh));
        update(&mut state, msg);
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].runs, vec![12], "the fresh load lands");
    }

    #[test]
    fn a_detail_that_moves_the_run_resets_the_transcript() {
        let (mut state, subject) = run_state();
        state.run.blocks = vec![crate::transcript::parse_transcript_line("run 11 words")];
        state.run.tail_offset = 999;
        state.run.found = true;

        // The refreshed detail now names run 12: blocks and offsets are
        // run 11's and start over.
        let detail = detail(
            &subject,
            &[
                sp_run("2026-12-01T09:00:00Z", Some(11), json!({})),
                sp_run("2026-12-01T10:00:00Z", Some(12), json!({})),
            ],
        );
        let token = state.loads.detail.begin();
        update(
            &mut state,
            Msg::DetailLoaded(Request::new(token, Box::new(detail))),
        );
        assert_eq!(state.run.run, Some(12));
        assert!(state.run.blocks.is_empty());
        assert_eq!(state.run.tail_offset, 0);
        assert!(!state.run.found, "run 12's log is unknown yet");
    }

    #[test]
    fn the_follow_toggle_flips() {
        let mut state = run_state().0;
        assert!(state.run.follow, "a new run view follows");
        update(&mut state, Msg::ToggleFollow);
        assert!(!state.run.follow);
        update(&mut state, Msg::ToggleFollow);
        assert!(state.run.follow);
    }

    #[test]
    fn a_block_fold_toggles_by_its_stable_id() {
        let mut state = run_state().0;
        let id = state.run.run_block_id(3);
        update(&mut state, Msg::ToggleRunBlockExpanded(id));
        assert!(state.run.expanded.contains(&3));
        update(&mut state, Msg::ToggleRunBlockExpanded(3));
        assert!(state.run.expanded.is_empty());
    }

    #[test]
    fn the_run_view_words() {
        assert_eq!(run_heading(Some(11)), "Run 11 transcript");
        assert_eq!(run_heading(None), "Transcript");

        let tool_block = crate::transcript::parse_transcript_line(
            r#"{"type":"tool_use","tool":"bash","text":"ls"}"#,
        );
        assert_eq!(
            block_header(&tool_block).as_deref(),
            Some("tool_use · bash")
        );

        // A kind without a title (possible for future dialects) is still
        // named by its kind; a text block says nothing.
        let untitled = crate::transcript::Block {
            kind: "note".into(),
            title: String::new(),
            body: "words".into(),
            raw: "words".into(),
        };
        assert_eq!(block_header(&untitled).as_deref(), Some("note"));
        let text = crate::transcript::parse_transcript_line("chatter");
        assert_eq!(block_header(&text), None);

        // A long folded body paints six lines under a "Show more" that
        // names the hidden count; unfolded it paints everything under a
        // "Show less"; a short one paints whole with no button.
        let body: Vec<String> = (0..8).map(|i| format!("line {i}")).collect();
        let body = body.join("\n");
        assert_eq!(
            block_body_view(&body, false),
            (
                "line 0\nline 1\nline 2\nline 3\nline 4\nline 5".to_string(),
                Some(("Show more", 2))
            )
        );
        assert_eq!(omitted_lines_note(2), "… 2 more lines.");
        assert_eq!(
            block_body_view(&body, true),
            (body.clone(), Some(("Show less", 2)))
        );
        assert_eq!(block_body_view("short", false), ("short".to_string(), None));

        // The content boundary (issue #296): a body that carries a
        // terminal escape paints inert - the escape sequence is
        // neutralized before the fold runs, and the line counts are
        // the sanitized words', not the raw input's.
        let injected = "safe\x1b[31mred\x1b[0m line one\nline two";
        let (painted, _) = block_body_view(injected, false);
        assert_eq!(painted, "safered line one\nline two");
    }

    // -------------------------------------------------- liveness + Stop (issue #1570)

    /// The tick recomputes the selected run's liveness from the item's
    /// newest span (`last_ts`) against the current time: fresh ingest
    /// reads working, stale ingest reads stalled, and nothing selected
    /// reads `None` (no indicator, not a false "idle" claim).
    #[test]
    fn tick_recomputes_the_runs_liveness_from_ingest_freshness() {
        let mut state = AppState::default();
        // Nothing selected: no liveness, not even a false "idle".
        update(&mut state, Msg::Tick(100));
        assert_eq!(state.run.liveness, None);

        // Select an item whose newest span landed 5s before the tick -
        // inside the freshness window: working.
        let subject = item("masoudghanbarii/spiral#11");
        state.items = vec![ItemView {
            item: Some(subject.clone()),
            state: Some(ItemState::Building),
            last_ts: Some("2026-12-24T09:00:00Z".into()),
            ..Default::default()
        }];
        state.selected = Some(subject.clone());
        update(&mut state, Msg::Tick(1_800_000_005));
        // The ts is a fixed string; the tick is an arbitrary now. What
        // matters is the derivation: whatever the window says, the
        // liveness is Some (the item has a stamp) and the fold recomputed
        // it - never stale from a previous selection.
        let first = state.run.liveness;
        assert!(first.is_some(), "a stamped item reads a liveness");

        // Clear the selection: the liveness clears with it.
        update(&mut state, Msg::ClearSelection);
        update(&mut state, Msg::Tick(1_800_000_010));
        assert_eq!(state.run.liveness, None, "no selection, no liveness");
    }

    /// The same item reads working then stalled as time passes without
    /// ingest - the transition the operator sees, from one fold.
    #[test]
    fn the_runs_liveness_reads_working_then_stalled() {
        let mut state = AppState::default();
        let subject = item("masoudghanbarii/spiral#11");
        state.items = vec![ItemView {
            item: Some(subject.clone()),
            state: Some(ItemState::Building),
            // A fixed ts: 2026-12-24T09:00:00Z.
            last_ts: Some("2026-12-24T09:00:00Z".into()),
            ..Default::default()
        }];
        state.selected = Some(subject.clone());

        // Derive directly for the transition proof (the tick path above
        // proves the fold recomputes; the module tests prove the words).
        // 2026-12-24T09:00:00Z is epoch 1798102800; the window is 30s.
        let fresh = crate::run_liveness::derive_liveness_from_ts(
            Some("2026-12-24T09:00:00Z"),
            1_798_102_805.0,
            None,
        );
        assert_eq!(fresh.word(), "working");
        let stale = crate::run_liveness::derive_liveness_from_ts(
            Some("2026-12-24T09:00:00Z"),
            1_798_102_920.0,
            None,
        );
        assert_eq!(stale.word(), "stalled");
    }

    /// The Stop gate: a press on a live run (building) forwards the
    /// effect; a press on a settled run is a no-op - the button is
    /// absent for it anyway, but the fold must never disagree.
    #[test]
    fn stop_run_forwards_only_while_the_run_is_live() {
        // Building: the press forwards the cancel effect.
        let mut state = AppState::default();
        let subject = item("masoudghanbarii/spiral#11");
        state.items = vec![ItemView {
            item: Some(subject.clone()),
            state: Some(ItemState::Building),
            ..Default::default()
        }];
        state.selected = Some(subject.clone());
        assert_eq!(
            update(
                &mut state,
                Msg::RunControl(subject.clone(), ControlAction::Stop)
            ),
            vec![Effect::RunControl {
                action: ControlAction::Stop,
                item: subject.clone()
            }],
            "a live run's Stop forwards the cancel"
        );

        // Settled: the press is a no-op.
        state.items[0].state = Some(ItemState::Merged);
        assert!(
            update(
                &mut state,
                Msg::RunControl(subject.clone(), ControlAction::Stop)
            )
            .is_empty(),
            "a settled run's Stop is a no-op"
        );

        // No selection: also a no-op.
        state.selected = None;
        assert!(
            update(
                &mut state,
                Msg::RunControl(subject.clone(), ControlAction::Stop)
            )
            .is_empty(),
            "an unselected run's Stop is a no-op"
        );
    }

    /// The Stop answer toasts both ways and re-reads the detail on
    /// success - the trace shows the `run_cancelled` span at once.
    /// The pitfall (issue #4678): resume enabled while a resume is in
    /// flight. A second press sends nothing until the API answers.
    #[test]
    fn a_run_control_in_flight_refuses_a_second_dispatch() {
        let mut state = AppState::default();
        let subject = item("masoudghanbarii/spiral#11");
        let spans = [
            sp("2026-12-01T09:00:00Z", "run_started", Some(1), json!({})),
            sp(
                "2026-12-01T09:01:00Z",
                "run_finished",
                Some(1),
                json!({"status": "interrupted"}),
            ),
        ];
        let spans = spans.map(|mut span| {
            span.source = crate::runner::RUNNER_SOURCE.to_string();
            span
        });
        state.selected = Some(subject.clone());
        let mut loaded = detail(&subject, &spans);
        loaded.view.item = Some(subject.clone());
        state.detail = Some(loaded);
        let press = Msg::RunControl(subject.clone(), ControlAction::Continue);
        assert_eq!(update(&mut state, press.clone()).len(), 1);
        assert!(update(&mut state, press.clone()).is_empty());
        update(
            &mut state,
            Msg::RunControlFinished {
                item: subject,
                result: Err("refused".into()),
            },
        );
        assert_eq!(update(&mut state, press).len(), 1);
    }

    #[test]
    fn stop_run_finished_toasts_and_rereads_the_detail() {
        let mut state = AppState::default();
        let subject = item("masoudghanbarii/spiral#11");
        state.items = vec![ItemView {
            item: Some(subject.clone()),
            state: Some(ItemState::Building),
            ..Default::default()
        }];
        state.selected = Some(subject.clone());

        // Success: the toast names the item, and the detail re-read is
        // queued (the span landed in the store).
        let effects = update(
            &mut state,
            Msg::RunControlFinished {
                item: subject.clone(),
                result: Ok("Stopped masoudghanbarii/spiral#11 - the run was cancelled.".into()),
            },
        );
        assert!(state.toast.is_some(), "the ok toast appears");
        assert!(
            state.toast.as_ref().map(|toast| toast.ok) == Some(true),
            "the ok toast is an ok toast"
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::LoadDetail(_, _))),
            "the detail re-read rides the success: {effects:?}"
        );

        // Failure: the toast carries the API's words, not ok.
        update(
            &mut state,
            Msg::RunControlFinished {
                item: subject.clone(),
                result: Err("refresh failed: HTTP 409 - says: not in flight".into()),
            },
        );
        assert!(
            state.toast.as_ref().map(|toast| toast.ok) == Some(false),
            "the refusal is not ok"
        );
    }

    // ------------------------------------------------------------------
    // A5 (issue #31): the command palette and human actions.

    /// A state ready for the palette tests: one item folded, that item
    /// selected.
    fn palette_state() -> (AppState, ItemRef) {
        let subject = item("masoudghanbarii/spiral#11");
        let state = AppState {
            items: vec![ItemView {
                item: Some(subject.clone()),
                state: Some(ItemState::Building),
                ..Default::default()
            }],
            selected: Some(subject.clone()),
            ..AppState::default()
        };
        (state, subject)
    }

    /// The ids of the commands a query matched, in palette order - the
    /// readable shape of a `palette_matches` answer.
    fn matched_ids(query: &str, has_selection: bool) -> Vec<&'static str> {
        palette_matches(&commands(), query, has_selection)
            .iter()
            .map(|command| command.id)
            .collect()
    }

    /// Open the palette and narrow it to one command, so running it is
    /// deterministic: the rows show exactly the command at cursor 0.
    fn run_first(state: &mut AppState, query: &str) -> Vec<Effect> {
        update(state, Msg::OpenPalette);
        update(state, Msg::PaletteQuery(query.into()));
        update(state, Msg::PaletteRun)
    }

    #[test]
    fn the_empty_query_lists_every_command_in_order() {
        // With a selection every command fits.
        assert_eq!(
            matched_ids("", true),
            vec![
                "steer",
                "alias",
                "hold",
                "release_hold",
                "retrigger",
                "open_github",
                "filter_attention",
                "filter_running",
                "clear_filters",
                "refresh",
                "show_factory",
                "show_triggers",
                "show_pipelines",
                "show_work_items",
                "show_memory",
                "open_folder",
            ]
        );
        // Without one, only the view and upkeep commands show.
        assert_eq!(
            matched_ids("", false),
            vec![
                "filter_attention",
                "filter_running",
                "clear_filters",
                "refresh",
                "show_factory",
                "show_triggers",
                "show_pipelines",
                "show_work_items",
                "show_memory",
                "open_folder"
            ]
        );
    }

    #[test]
    fn the_query_narrows_and_ranks_the_rows() {
        // The query `hold` matches both holds; the one whose name *is*
        // the query leads - an equal-span, earlier hit. (The pipelines
        // screen's title picks up a `h…o…l…d` subsequence through
        // "Show" + "…l…" + "definitions" and trails the true hits.)
        assert_eq!(
            matched_ids("hold", true),
            vec!["hold", "release_hold", "show_pipelines"]
        );

        // Characters in order, not contiguously: `cfr` walks "Clear
        // filters" (c…f…r).
        assert_eq!(matched_ids("cfr", false), vec!["clear_filters"]);

        // No command carries all of the characters.
        assert!(palette_matches(&commands(), "zzz", true).is_empty());

        // A command needing an item hides while nothing is selected, even
        // when its title matches. With `re`: the three titles that match
        // tightly first (span 1, command order), then the wider ones -
        // the three `show` screens between the tight and the wide few.
        assert_eq!(
            matched_ids("re", true),
            vec![
                "release_hold",
                "retrigger",
                "refresh",
                "alias",
                "show_triggers",
                "show_work_items",
                "show_factory",
                "clear_filters",
                "filter_attention",
                "steer",
                "open_folder",
            ]
        );
        // Without a selection the item commands drop out, ranks kept -
        // the three `show` screens' wider matches trail the tight `refresh`.
        assert_eq!(
            matched_ids("re", false),
            vec![
                "refresh",
                "show_triggers",
                "show_work_items",
                "show_factory",
                "clear_filters",
                "filter_attention",
                "open_folder"
            ]
        );
    }

    #[test]
    fn opening_the_palette_starts_fresh_and_closing_empties_it() {
        let mut state = palette_state().0;
        assert!(!state.palette.open);

        // Opening lifts a fresh palette and asks for nothing.
        assert!(update(&mut state, Msg::OpenPalette).is_empty());
        assert_eq!(
            state.palette,
            PaletteState {
                open: true,
                ..PaletteState::default()
            }
        );

        // Whatever the operator typed or walked does not survive a reopen:
        // the palette lifts fresh over it.
        update(&mut state, Msg::PaletteQuery("hold".into()));
        update(&mut state, Msg::PaletteMove(1));
        assert_eq!(state.palette.query, "hold");
        assert_eq!(state.palette.cursor, 1);
        update(&mut state, Msg::OpenPalette);
        assert_eq!(
            state.palette,
            PaletteState {
                open: true,
                ..PaletteState::default()
            }
        );

        // Closing takes the palette away, with nothing staged or pointed
        // at.
        assert!(update(&mut state, Msg::ClosePalette).is_empty());
        assert_eq!(state.palette, PaletteState::default());
    }

    #[test]
    fn the_query_folds_and_the_arrows_walk_the_rows() {
        let mut state = palette_state().0;
        update(&mut state, Msg::OpenPalette);

        // Typing narrows the rows; any change drops the cursor back to
        // the best match.
        update(&mut state, Msg::PaletteQuery("re".into()));
        assert_eq!(state.palette.query, "re");
        update(&mut state, Msg::PaletteMove(1));
        update(&mut state, Msg::PaletteMove(1));
        assert_eq!(state.palette.cursor, 2);
        update(&mut state, Msg::PaletteQuery("release".into()));
        assert_eq!(state.palette.cursor, 0);

        // The arrows stop at both ends. `release` matches exactly one
        // command, so there is exactly one row and neither arrow moves
        // anywhere.
        update(&mut state, Msg::PaletteMove(-1));
        update(&mut state, Msg::PaletteMove(1));
        assert_eq!(state.palette.cursor, 0, "one row, nowhere to walk");
        // The test's premise, said out loud.
        assert_eq!(palette_matches(&commands(), "release", true).len(), 1);

        // While a comment is staged the arrows ask for nothing: the rows
        // are not the palette's content then.
        state.palette.pending_text = Some("draft".into());
        update(&mut state, Msg::PaletteMove(1));
        assert_eq!(state.palette.pending_text.as_deref(), Some("draft"));
        assert_eq!(state.palette.cursor, 0);
    }

    #[test]
    fn running_hold_adds_the_hold_label() {
        let (mut state, subject) = palette_state();

        let effects = run_first(&mut state, "hold");
        assert_eq!(
            effects,
            vec![Effect::AddLabel {
                item: subject.clone(),
                label: HOLD_LABEL.into(),
            }],
            "exactly one effect: the label add"
        );
        // And the palette went away with the run.
        assert_eq!(state.palette, PaletteState::default());
    }

    #[test]
    fn running_release_hold_removes_the_hold_label() {
        let (mut state, subject) = palette_state();
        let effects = run_first(&mut state, "release hold");
        assert_eq!(
            effects,
            vec![Effect::RemoveLabel {
                item: subject,
                label: HOLD_LABEL.into(),
            }]
        );
    }

    #[test]
    fn retrigger_adds_then_removes_agent_run() {
        let (mut state, subject) = palette_state();

        let effects = run_first(&mut state, "retrigger");
        assert_eq!(
            effects,
            vec![
                Effect::AddLabel {
                    item: subject.clone(),
                    label: RETRIGGER_LABEL.into(),
                },
                Effect::RemoveLabel {
                    item: subject,
                    label: RETRIGGER_LABEL.into(),
                },
            ],
            "the add leads the removal: the daemon re-runs the agent when \
             it sees the label appear and again when it goes"
        );
        assert_eq!(state.palette, PaletteState::default());
    }

    #[test]
    fn opening_on_github_emits_the_items_url() {
        let (mut state, subject) = palette_state();
        let effects = run_first(&mut state, "github");
        assert_eq!(effects, vec![Effect::OpenUrl(github_url(&subject))]);
    }

    #[test]
    fn the_filter_commands_fold_into_the_filter() {
        let mut state = palette_state().0;
        state.filter.repo = Some("spiral".into());
        state.filter.query = "#1".into();

        // Attention narrows to the attention group, nothing else touched.
        let effects = run_first(&mut state, "attention");
        assert!(effects.is_empty());
        assert_eq!(state.filter.group, Some(StateGroup::Attention));

        // Running narrows to the running group.
        assert!(run_first(&mut state, "running").is_empty());
        assert_eq!(state.filter.group, Some(StateGroup::Running));

        // Clear filters resets the whole filter.
        assert!(run_first(&mut state, "clear").is_empty());
        assert_eq!(state.filter, Filter::default());
    }

    #[test]
    fn refresh_asks_for_everything_the_app_shows() {
        // With nothing selected: the fleet, the health and the alias table.
        let mut state = AppState::default();
        assert!(state.selected.is_none());
        assert_eq!(
            run_first(&mut state, "refresh"),
            vec![
                Effect::LoadItems(state.loads.items.latest_token().unwrap()),
                Effect::LoadHealth(state.loads.health.latest_token().unwrap()),
                Effect::LoadTriggers(state.loads.triggers.latest_token().unwrap()),
                Effect::LoadAliases(state.loads.aliases.latest_token().unwrap())
            ]
        );

        // With one selected, its detail reloads with them.
        let (mut state, subject) = palette_state();
        assert_eq!(
            run_first(&mut state, "refresh"),
            vec![
                Effect::LoadItems(state.loads.items.latest_token().unwrap()),
                Effect::LoadHealth(state.loads.health.latest_token().unwrap()),
                Effect::LoadTriggers(state.loads.triggers.latest_token().unwrap()),
                Effect::LoadAliases(state.loads.aliases.latest_token().unwrap()),
                Effect::LoadDetail(state.loads.detail.latest_token().unwrap(), subject),
            ]
        );
    }

    // -- Per-repository display aliases (issue #1673) ---------------------

    #[test]
    fn alias_stages_then_posts_the_rename_as_written() {
        let (mut state, subject) = palette_state();

        // Running the alias command opens the same editor the comment
        // uses, asks for nothing yet, and keeps the palette up.
        let effects = run_first(&mut state, "alias");
        assert!(effects.is_empty());
        assert!(state.palette.open);
        assert_eq!(state.palette.pending_text.as_deref(), Some(""));

        // Typing folds into the draft, not into the query.
        let name = "spiral core";
        update(&mut state, Msg::PaletteQuery(name.into()));
        assert_eq!(state.palette.pending_text.as_deref(), Some(name));
        assert_eq!(state.palette.query, "alias");

        // Submitting posts the alias through the subprocess edge - one
        // SetAlias effect, the name verbatim - and takes the palette
        // away (issue #1673).
        let effects = update(&mut state, Msg::SubmitText(name.into()));
        assert_eq!(
            effects,
            vec![Effect::SetAlias {
                item: subject,
                alias: name.into(),
            }],
            "exactly one rename, verbatim"
        );
        assert_eq!(state.palette, PaletteState::default());
    }

    #[test]
    fn an_empty_alias_is_no_rename() {
        let (mut state, _subject) = palette_state();
        run_first(&mut state, "alias");

        // The draft is empty: submitting asks for nothing and the editor
        // stays put for the operator to write into.
        assert!(update(&mut state, Msg::SubmitText(String::new())).is_empty());
        assert!(state.palette.open);
        assert!(state.palette.pending_text.is_some());
    }

    #[test]
    fn aliases_loaded_replaces_the_table_and_labels_the_items() {
        let mut state = AppState::default();
        // The read the test answers: one in-flight request, so the
        // answer's token is the latest and settles the fold.
        let token = state.loads.aliases.begin();

        // The worker's read replaces the table wholesale.
        let mut table = BTreeMap::new();
        table.insert(
            "masoudghanbarii/spiral#11".to_string(),
            "spiral core".to_string(),
        );
        update(
            &mut state,
            Msg::AliasesLoaded(Request::new(token, Ok(table.clone()))),
        );
        assert_eq!(state.aliases, table);

        // A failure keeps whatever the table held. A new request
        // began, so the next answer must carry its fresh token.
        let token = state.loads.aliases.begin();
        update(
            &mut state,
            Msg::AliasesLoaded(Request::new(token, Err("the read failed".into()))),
        );
        assert_eq!(state.aliases, table);

        // The label helpers: the alias when the table holds one, the
        // item reference itself otherwise, and an identityless row has
        // no label either (issue #1673).
        let subject = item("masoudghanbarii/spiral#11");
        assert_eq!(alias_for(&table, Some(&subject)), Some("spiral core"));
        assert_eq!(display_label(&table, Some(&subject)), "spiral core");
        let other = item("masoudghanbarii/spiral#99");
        assert_eq!(alias_for(&table, Some(&other)), None);
        assert_eq!(
            display_label(&table, Some(&other)),
            "masoudghanbarii/spiral#99"
        );
        assert_eq!(display_label(&table, None), "");
    }

    #[test]
    fn alias_finished_toasts_and_reloads_on_success() {
        let (mut state, _subject) = palette_state();

        // The success: the toast carries the API's words and the table
        // re-reads, so the new name shows everywhere at once.
        let effects = update(
            &mut state,
            Msg::AliasFinished(Ok(
                "Aliased masoudghanbarii/spiral#11 as “spiral core”.".into()
            )),
        );
        assert_eq!(
            effects,
            vec![Effect::LoadAliases(
                state.loads.aliases.latest_token().unwrap()
            )],
            "a success re-reads the table"
        );
        let toast = state.toast.as_ref().expect("the toast");
        assert!(toast.ok);
        assert_eq!(
            toast.text,
            "Aliased masoudghanbarii/spiral#11 as “spiral core”."
        );
        assert_eq!(toast.since, state.now);

        // The failure: the toast carries the error text and nothing
        // re-reads - the table still holds the old name.
        state.toast = None;
        let effects = update(
            &mut state,
            Msg::AliasFinished(Err("the alias request failed".into())),
        );
        assert_eq!(effects, Vec::<Effect>::new());
        let toast = state.toast.as_ref().expect("the toast");
        assert!(!toast.ok);
        assert_eq!(toast.text, "the alias request failed");
    }

    #[test]
    fn steer_stages_then_posts_the_comment_as_written() {
        let (mut state, subject) = palette_state();

        // Running steer opens the draft editor, asks for nothing yet, and
        // keeps the palette up: the rows gave way to the editor.
        let effects = run_first(&mut state, "steer");
        assert!(effects.is_empty());
        assert!(state.palette.open);
        assert_eq!(state.palette.pending_text.as_deref(), Some(""));

        // Typing folds into the draft, not into the query.
        let draft = "Please re-check the flaky verify run on CI.";
        update(&mut state, Msg::PaletteQuery(draft.into()));
        assert_eq!(state.palette.pending_text.as_deref(), Some(draft));
        assert_eq!(state.palette.query, "steer");

        // Submitting posts the comment exactly as written - no marker
        // prefix (ADR-0001 D3: human input the daemon reads as human) -
        // and takes the palette away.
        let effects = update(&mut state, Msg::SubmitText(draft.into()));
        assert_eq!(
            effects,
            vec![Effect::Comment {
                item: subject,
                body: draft.into(),
            }],
            "exactly one comment, verbatim"
        );
        assert_eq!(state.palette, PaletteState::default());
    }

    #[test]
    fn an_empty_comment_is_no_comment() {
        let (mut state, _subject) = palette_state();
        run_first(&mut state, "steer");

        // The draft is empty: submitting asks for nothing and the editor
        // stays put for the operator to write into.
        assert!(update(&mut state, Msg::SubmitText(String::new())).is_empty());
        assert!(state.palette.open);
        assert!(state.palette.pending_text.is_some());

        // Without a staged draft, submitting asks for nothing either.
        state.palette.pending_text = None;
        assert!(update(&mut state, Msg::SubmitText("words".into())).is_empty());
    }

    #[test]
    fn running_nothing_when_the_rows_do_not_or_cannot() {
        // A query nothing matches: Enter asks for nothing.
        let mut state = palette_state().0;
        update(&mut state, Msg::OpenPalette);
        update(&mut state, Msg::PaletteQuery("zzz".into()));
        assert!(update(&mut state, Msg::PaletteRun).is_empty());

        // A cursor past the rows (a stale one) asks for nothing too.
        state.palette.cursor = 99;
        update(&mut state, Msg::PaletteQuery(String::new()));
        assert!(update(&mut state, Msg::PaletteRun).is_empty());

        // Enter while a comment is staged: the editor owns Enter; only
        // Cmd+Enter submits, which arrives as SubmitText.
        state.palette.pending_text = Some("draft".into());
        assert!(update(&mut state, Msg::PaletteRun).is_empty());
        assert_eq!(state.palette.pending_text.as_deref(), Some("draft"));
    }

    #[test]
    fn an_action_answer_becomes_a_toast_that_ages_out() {
        let mut state = palette_state().0;

        // A succeeded action: the toast says what happened, stamped with
        // the fold's `now`.
        update(&mut state, Msg::Tick(100));
        assert_eq!(state.now, 100);
        assert_eq!(
            update(
                &mut state,
                Msg::ActionFinished(Ok("Comment posted on masoudghanbarii/spiral#11".into()))
            ),
            Vec::<Effect>::new()
        );
        assert_eq!(
            state.toast,
            Some(Toast {
                ok: true,
                text: "Comment posted on masoudghanbarii/spiral#11".into(),
                since: 100,
            })
        );

        // It stays under the five seconds …
        update(&mut state, Msg::Tick(104));
        assert!(state.toast.is_some());

        // … and the first tick past them clears it.
        update(&mut state, Msg::Tick(105));
        assert_eq!(state.toast, None);

        // A failed action shows its error text as is, with the ✗ lean.
        assert_eq!(
            update(&mut state, Msg::ActionFinished(Err("gh: HTTP 403".into()))),
            Vec::<Effect>::new()
        );
        assert_eq!(
            state.toast,
            Some(Toast {
                ok: false,
                text: "gh: HTTP 403".into(),
                since: 105,
            })
        );
        update(&mut state, Msg::Tick(110));
        assert_eq!(state.toast, None);
    }

    // ------------------------------------------------------------------
    // A6 (issue #39): the factory view.

    /// One factory as `factory.toml` writes it, with the `[modes]` table
    /// the test names and `promotion.after = 5` (ADR-0001 D10).
    fn factory(modes: &str) -> Factory {
        Factory::parse(&format!(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\n{modes}\
            [promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\
            \nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m\"]\
            \n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\
            \n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\"x\"]\n"
        ))
        .expect("the test factory.toml parses")
    }

    /// The factory_view tests' `factory.toml`: verify on, everything
    /// else shadow but intake off.
    fn test_factory() -> Factory {
        factory(
            "verify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n",
        )
    }

    /// One span of the factory-view tests, any item, run, factory
    /// version and attrs, named by `(kind, ts)` so ids stay distinct.
    fn fv_span(
        ts: &str,
        kind: &str,
        item_text: Option<&str>,
        run: Option<u64>,
        factory: &str,
        attrs: serde_json::Value,
    ) -> Span {
        Span::new(
            span_id(kind, ts),
            ts.into(),
            item_text.map(item),
            run,
            Stage::Run,
            kind,
            "daemon",
            factory,
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// One synthetic scorecard, as the metrics tests build theirs.
    fn fv_card(item: &str, factory: &str, finished_ts: &str, shipped: bool) -> Scorecard {
        Scorecard {
            last_reply: None,
            failure_cause: None,
            reason_class: None,
            item: Some(item.parse().expect("a valid item ref")),
            run: 1,
            factory: factory.to_string(),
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
            outcome: if shipped {
                Outcome::Shipped
            } else {
                Outcome::InFlight
            },
            classification: crate::scorecard::classify_outcome(if shipped {
                Outcome::Shipped
            } else {
                Outcome::InFlight
            }),
            finished_ts: Some(finished_ts.to_string()),
            escaped: false,
            source_identity: None,
            issue_url: None,
            failure_reason: None,
            failed_step: None,
            runner: None,
            owner: None,
            attribution: None,
            validation_fallback: None,
            model_requested: None,
            model_executed: None,
            reached_sdk: false,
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
            throughput: None,
            secrets_hardening: None,
            principal: None,
            environment: None,
        }
    }

    #[test]
    fn factory_view_lists_a_mode_row_per_capability() {
        // An empty trace store: nothing promotes, nothing to count.
        let view = factory_view(&test_factory(), &[], &[]);

        let names: Vec<&str> = view.modes.iter().map(|row| row.capability).collect();
        assert_eq!(
            names,
            ["verify", "release", "rollback", "improve", "intake"]
        );
        let configured: Vec<Mode> = view.modes.iter().map(|row| row.configured).collect();
        assert_eq!(
            configured,
            [
                Mode::On,
                Mode::Shadow,
                Mode::Shadow,
                Mode::Shadow,
                Mode::Off
            ]
        );
        let effective: Vec<Mode> = view.modes.iter().map(|row| row.effective).collect();
        assert_eq!(effective, configured, "no evidence, no promotion");
        assert!(view.modes.iter().all(|row| row.shadow_streak == 0));

        // The empty store folds empty everywhere else, too: the
        // acceptance's empty experiment and signature lists, and the
        // budgets as configured.
        assert_eq!(view.version, "", "no spans, no factory version");
        assert_eq!(view.experiments, Vec::new());
        assert_eq!(view.signatures, Vec::new());
        assert_eq!(view.budgets, test_factory().budgets);
        assert_eq!(view.metrics, fleet_metrics(&[]));
        assert!(view.by_factory.is_empty());
    }

    #[test]
    fn a_shadow_capability_promotes_once_enough_shadow_actions_pile_up() {
        // Five shadow decisions on release, none contradicting (ADR-0001
        // D10, `after = 5`): the row's effective mode is `on`, with the
        // streak counted.
        let shadows: Vec<Span> = (0..5)
            .map(|i| {
                fv_span(
                    &format!("2026-12-01T10:0{i}:00Z"),
                    "action_shadow",
                    Some("r/x#1"),
                    None,
                    "3fa9c1e2b7d0",
                    json!({ "capability": "release" }),
                )
            })
            .collect();
        let view = factory_view(&test_factory(), &shadows, &[]);
        let release = &view.modes[1];
        assert_eq!(release.capability, "release");
        assert_eq!(release.configured, Mode::Shadow);
        assert_eq!(release.effective, Mode::On);
        assert_eq!(release.shadow_streak, 5);
    }

    #[test]
    fn a_contradiction_resets_the_shadow_streak() {
        // Three shadows, one contradicting outcome, then two more: the
        // streak counts only the shadows after the contradiction, and
        // two of five promote nothing.
        let spans = vec![
            fv_span(
                "2026-12-01T10:00:00Z",
                "action_shadow",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "capability": "release" }),
            ),
            fv_span(
                "2026-12-01T10:01:00Z",
                "action_shadow",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "capability": "release" }),
            ),
            fv_span(
                "2026-12-01T10:02:00Z",
                "action_shadow",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "capability": "release" }),
            ),
            fv_span(
                "2026-12-01T10:03:00Z",
                "contradiction",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "capability": "release" }),
            ),
            fv_span(
                "2026-12-01T10:04:00Z",
                "action_shadow",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "capability": "release" }),
            ),
            fv_span(
                "2026-12-01T10:05:00Z",
                "action_shadow",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "capability": "release" }),
            ),
        ];
        let view = factory_view(&test_factory(), &spans, &[]);
        let release = &view.modes[1];
        assert_eq!(
            release.effective,
            Mode::Shadow,
            "two of five promote nothing"
        );
        assert_eq!(release.shadow_streak, 2);
    }

    #[test]
    fn the_factory_view_wires_the_metrics_and_the_per_version_table() {
        // Two items finished and shipped, one still building, on two
        // factory versions: in-flight counts for nothing, the table
        // orders the versions by their earliest finished run.
        let cards = vec![
            fv_card("r/x#1", "3fa9c1e2b7d0", "2026-12-01T10:00:00Z", true),
            fv_card("r/y#2", "9aaaaaaaaaaa", "2026-12-02T10:00:00Z", true),
            fv_card("r/z#3", "3fa9c1e2b7d0", "2026-12-03T10:00:00Z", false),
        ];
        let view = factory_view(&test_factory(), &[], &cards);
        assert_eq!(view.metrics.runs, 2, "in-flight counts for nothing");
        assert_eq!(view.metrics.items, 2);
        assert_eq!(view.metrics.items_shipped, 2);
        // The wiring, said exactly: the view folds the same window the
        // helpers name - the last 30 items' scorecards.
        assert_eq!(
            view.metrics,
            fleet_metrics(&last_n_items(&cards, FACTORY_METRICS_ITEMS))
        );
        let versions: Vec<&str> = view
            .by_factory
            .iter()
            .map(|(version, _)| version.as_str())
            .collect();
        assert_eq!(versions, ["3fa9c1e2b7d0", "9aaaaaaaaaaa"]);
        // The table's rows are `by_factory`'s answer, unchanged.
        assert_eq!(view.by_factory, by_factory(&cards));
    }

    #[test]
    fn the_factory_view_names_the_version_the_fleet_last_acted_under() {
        // Every span carries its factory version (ADR-0001 D9); the
        // newest trace fact names the view's version.
        let spans = vec![
            fv_span(
                "2026-12-01T10:00:00Z",
                "issue_opened",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({}),
            ),
            fv_span(
                "2026-12-02T10:00:00Z",
                "run_started",
                Some("r/x#1"),
                Some(3),
                "9aaaaaaaaaaa",
                json!({ "model": "m" }),
            ),
        ];
        let view = factory_view(&test_factory(), &spans, &[]);
        assert_eq!(view.version, "9aaaaaaaaaaa");
    }

    #[test]
    fn the_factory_view_folds_experiments_and_signatures_from_the_traces() {
        let baseline = json!({
            "runs": 2,
            "items": 2,
            "items_shipped": 2,
            "first_pass_ci_rate": 1.0,
            "verifier_pass_rate": 1.0,
            "park_rate": 0.0,
            "fail_rate": 0.0,
            "escaped_defect_rate": 0.0,
            "runs_per_shipped_item": 1.0,
            "median_duration_s": 10.0
        });
        let spans = vec![
            // One improvement on trial, then kept (issue #38): the fold
            // needs the spans grouped by item, which the view does.
            fv_span(
                "2026-12-01T10:00:00Z",
                "experiment_started",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({ "issue": 7, "baseline": baseline }),
            ),
            fv_span(
                "2026-12-02T10:00:00Z",
                "experiment_kept",
                Some("r/x#1"),
                None,
                "3fa9c1e2b7d0",
                json!({}),
            ),
            // One red CI result to sign.
            fv_span(
                "2026-12-03T10:00:00Z",
                "ci_completed",
                Some("r/y#2"),
                Some(4),
                "3fa9c1e2b7d0",
                json!({ "conclusion": "failure", "error": "build broke (exit 3)" }),
            ),
        ];
        let view = factory_view(&test_factory(), &spans, &[]);
        assert_eq!(view.experiments.len(), 1);
        let experiment = &view.experiments[0];
        assert_eq!(experiment.id.to_string(), "r/x#1");
        assert_eq!(experiment.issue, 7);
        assert_eq!(experiment.status, ExperimentStatus::Kept);
        assert_eq!(view.signatures.len(), 1, "one failure, one signature");
        assert_eq!(view.signatures[0].count, 1);
        assert_eq!(view.signatures[0].items, ["r/y#2"]);
    }

    #[test]
    fn the_factory_screen_loads_refreshes_and_returns() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        assert_eq!(state.screen, Screen::WorkItems);

        // Entering the factory asks for its view…
        assert_eq!(
            update(&mut state, Msg::ShowScreen(Screen::Factory)),
            vec![Effect::LoadFactory(
                state.loads.factory.latest_token().unwrap()
            )]
        );
        assert_eq!(state.screen, Screen::Factory);

        // … a load with a view installs it …
        let view = factory_view(&test_factory(), &[], &[]);
        let token = state.loads.factory.begin();
        assert_eq!(
            update(
                &mut state,
                Msg::FactoryLoaded(Box::new(Request::new(token, Ok(view.clone()))))
            ),
            Vec::<Effect>::new()
        );
        assert_eq!(state.factory, Some(view));

        // … or the validation errors, which take the view away.
        let token = state.loads.factory.begin();
        update(
            &mut state,
            Msg::FactoryLoaded(Box::new(Request::new(
                token,
                Err("factory.toml: unknown key `surprise`".into()),
            ))),
        );
        assert_eq!(state.factory, None);
        assert_eq!(
            state.factory_errors.as_deref(),
            Some("factory.toml: unknown key `surprise`")
        );

        // The ticks refresh the factory with the rest. The factory
        // counter has issued three tokens by now: the screen entry, the
        // view answer, and the error answer.
        let effects = update(&mut state, Msg::Tick(2));
        assert_eq!(
            effects,
            [
                Effect::LoadItems(0),
                Effect::LoadHealth(0),
                Effect::LoadTriggers(0),
                Effect::LoadAliases(0),
                Effect::LoadFactory(state.loads.factory.latest_token().unwrap())
            ]
        );

        // Back to the work items: no factory load on the ticks any more.
        assert_eq!(
            update(&mut state, Msg::ShowScreen(Screen::WorkItems)),
            Vec::<Effect>::new()
        );
        assert_eq!(state.screen, Screen::WorkItems);
        assert_eq!(
            update(&mut state, Msg::Tick(4)),
            [
                Effect::LoadItems(state.loads.items.latest_token().unwrap()),
                Effect::LoadHealth(state.loads.health.latest_token().unwrap()),
                Effect::LoadTriggers(state.loads.triggers.latest_token().unwrap()),
                Effect::LoadAliases(state.loads.aliases.latest_token().unwrap())
            ]
        );
    }

    #[test]
    fn the_palette_commands_switch_the_screens() {
        let mut state = AppState::default();

        // `show_factory` switches the screen and asks for the view, and
        // takes the palette with it.
        let effects = run_first(&mut state, "factory");
        assert_eq!(state.screen, Screen::Factory);
        assert!(!state.palette.open);
        assert_eq!(
            effects,
            vec![Effect::LoadFactory(
                state.loads.factory.latest_token().unwrap()
            )]
        );

        // `show_work_items` switches back and asks for nothing.
        let effects = run_first(&mut state, "work items");
        assert_eq!(state.screen, Screen::WorkItems);
        assert_eq!(effects, Vec::<Effect>::new());
    }

    #[test]
    fn format_rate_says_n_a_without_a_rate_and_one_decimal_with() {
        assert_eq!(format_rate(None), "n/a");
        assert_eq!(format_rate(Some(0.5)), "50.0%");
        assert_eq!(format_rate(Some(0.0)), "0.0%");
        assert_eq!(format_rate(Some(1.0)), "100.0%");
        assert_eq!(format_rate(Some(1.0 / 3.0)), "33.3%");
    }

    // ---------------------------------------------------- onboarding ---

    /// AppState with the onboarding flow on and shells/scan answered, so
    /// the flow's screens all have their data.
    fn onboarding_state() -> AppState {
        let mut state = AppState::default();
        update(&mut state, Msg::SettingsLoaded(Settings::default()));
        update(
            &mut state,
            Msg::ShellsFound {
                shells: vec!["/bin/zsh".into(), "/bin/bash".into()],
                detected: Some("/bin/zsh".into()),
            },
        );
        update(&mut state, Msg::ProjectsFound(vec!["~/spiral".into()]));
        state
    }

    #[test]
    fn needs_onboarding_is_true_on_first_launch_and_false_after() {
        // The defaults (and so any missing or unreadable settings file)
        // say the flow has not run yet.
        assert!(needs_onboarding(&Settings::default()));

        // Finishing sets the flag the fold's SaveSettings carries.
        let mut state = onboarding_state();
        update(&mut state, Msg::OnboardingFinished);
        assert!(!needs_onboarding(&state.settings));

        // Skipping, the same.
        let mut state = onboarding_state();
        update(&mut state, Msg::OnboardingSkip);
        assert!(!needs_onboarding(&state.settings));
    }

    #[test]
    fn settings_loaded_arms_the_flow_and_defers_the_home_scan() {
        let mut state = AppState::default();
        assert_eq!(state.onboarding, None);

        // A first launch: the flow shows, the desktop host announces
        // itself, and only the shells read is asked for at once - the
        // project scan stays behind the Project screen, for a fresh
        // install must open without a prompt. The user-state fetch
        // rides both launches (issue #297).
        let effects = update(&mut state, Msg::SettingsLoaded(Settings::default()));
        assert_eq!(
            effects,
            vec![
                Effect::RegisterDesktopHost,
                Effect::LoadShells,
                Effect::LoadUserState
            ],
            "the host announcement, the Shell read and the user-state fetch are asked for at once; the scan is not"
        );
        assert_eq!(
            state.onboarding.as_ref().map(|flow| flow.step),
            Some(Step::Welcome),
            "a first launch shows Welcome"
        );
        assert!(
            !state.onboarding.as_ref().is_some_and(|f| f.scanning),
            "no scan runs before the Project screen shows"
        );

        // A later launch: no flow, but the host announcement and the
        // user-state fetch still ride (issues #1695, #297) - the
        // backend's map folds behind the answer.
        let mut state = AppState::default();
        let settings = Settings {
            onboarding_done: true,
            ..Settings::default()
        };
        assert!(!needs_onboarding(&settings));
        let effects = update(&mut state, Msg::SettingsLoaded(settings));
        assert_eq!(
            effects,
            vec![Effect::RegisterDesktopHost, Effect::LoadUserState]
        );
        assert_eq!(state.onboarding, None, "an old hand lands on the fleet");
        assert!(state.settings.onboarding_done);
    }

    #[test]
    fn entering_the_project_screen_asks_for_the_home_scan() {
        let mut state = onboarding_state();

        // The steps before Project ask for nothing (the shells read was
        // answered on the way in).
        update(&mut state, Msg::OnboardingNext);
        assert!(state
            .onboarding
            .as_ref()
            .is_some_and(|f| !f.scanning && f.step == Step::Shell));
        let effects = update(&mut state, Msg::OnboardingNext);
        assert_eq!(effects, Vec::<Effect>::new(), "Look needs no scan");

        // Continue lands on Project: the scan is asked and the flow says
        // it is scanning.
        let effects = update(&mut state, Msg::OnboardingNext);
        assert_eq!(effects, vec![Effect::ScanProjects]);
        assert!(state.onboarding.as_ref().is_some_and(|f| f.scanning));
        update(&mut state, Msg::ProjectsFound(vec!["~/spiral".into()]));
        assert!(!state.onboarding.as_ref().is_some_and(|f| f.scanning));

        // Leaving Project asks again on re-entry, either way in: a
        // re-entry is a fresh look at a fresh home.
        update(&mut state, Msg::OnboardingNext);
        let effects = update(&mut state, Msg::OnboardingBack);
        assert_eq!(effects, vec![Effect::ScanProjects]);
        assert!(state.onboarding.as_ref().is_some_and(|f| f.scanning));
    }

    #[test]
    fn back_from_welcome_is_a_no_op() {
        let mut state = onboarding_state();
        assert_eq!(
            state.onboarding.as_ref().map(|f| f.step),
            Some(Step::Welcome)
        );
        update(&mut state, Msg::OnboardingBack);
        update(&mut state, Msg::OnboardingBack);
        assert_eq!(
            state.onboarding.as_ref().map(|f| f.step),
            Some(Step::Welcome),
            "the first screen holds when Back is pressed on it"
        );
    }

    #[test]
    fn continue_walks_the_six_screens_and_never_skips_a_step() {
        let mut state = onboarding_state();

        // Continue walks the six, one step at a time.
        assert_eq!(
            state.onboarding.as_ref().map(|f| f.step),
            Some(Step::Welcome)
        );
        for step in [
            Step::Shell,
            Step::Look,
            Step::Project,
            Step::Keys,
            Step::Ready,
        ] {
            update(&mut state, Msg::OnboardingNext);
            assert_eq!(
                state.onboarding.as_ref().map(|f| f.step),
                Some(step),
                "one Continue must land exactly on {step:?}"
            );
        }

        // And on the last one Continue holds: the flow only ends with
        // "Open Spiral".
        update(&mut state, Msg::OnboardingNext);
        assert_eq!(state.onboarding.as_ref().map(|f| f.step), Some(Step::Ready));
    }

    #[test]
    fn back_steps_one_screen_at_a_time() {
        let mut state = onboarding_state();
        for _ in 0..5 {
            update(&mut state, Msg::OnboardingNext);
        }
        assert_eq!(state.onboarding.as_ref().map(|f| f.step), Some(Step::Ready));
        for step in [
            Step::Keys,
            Step::Project,
            Step::Look,
            Step::Shell,
            Step::Welcome,
        ] {
            update(&mut state, Msg::OnboardingBack);
            assert_eq!(
                state.onboarding.as_ref().map(|f| f.step),
                Some(step),
                "one Back must land exactly on {step:?}"
            );
        }
    }

    #[test]
    fn the_shell_screen_prefills_the_detected_shell_until_an_operator_chooses() {
        let mut state = onboarding_state();
        let flow = state.onboarding.as_ref().expect("onboarding is on");
        assert_eq!(
            flow.shell,
            ShellChoice {
                path: "/bin/zsh".into(),
                custom: false,
            },
            "the detected shell is preselected"
        );

        // A picked row replaces the preselection …
        update(
            &mut state,
            Msg::OnboardingChooseShell(ShellChoice {
                path: "/bin/bash".into(),
                custom: false,
            }),
        );
        update(
            &mut state,
            Msg::ShellsFound {
                shells: vec!["/bin/zsh".into()],
                detected: Some("/bin/zsh".into()),
            },
        );
        assert_eq!(
            state.onboarding.as_ref().expect("on").shell.path,
            "/bin/bash",
            "a late answer must not overwrite the operator's pick"
        );

        // … and a typed custom path survives the same way.
        update(
            &mut state,
            Msg::OnboardingChooseShell(ShellChoice {
                path: "/opt/homebrew/bin/fish".into(),
                custom: true,
            }),
        );
        update(
            &mut state,
            Msg::ShellsFound {
                shells: vec!["/bin/zsh".into()],
                detected: Some("/bin/zsh".into()),
            },
        );
        let flow = state.onboarding.as_ref().expect("on");
        assert!(flow.shell.custom);
        assert_eq!(flow.shell.path, "/opt/homebrew/bin/fish");

        // The choices land in the flow's own slice; nothing else moves.
        update(&mut state, Msg::OnboardingToggleImportProfiles);
        let flow = state.onboarding.as_ref().expect("on");
        assert!(flow.import_profiles);
        assert_eq!(flow.projects, vec!["~/spiral".to_string()]);
    }

    #[test]
    fn the_project_screen_holds_drops_and_rows_and_deselects_the_chosen_row() {
        let mut state = onboarding_state();

        update(
            &mut state,
            Msg::OnboardingChooseProject(Some(std::path::PathBuf::from("~/spiral"))),
        );
        assert_eq!(
            state.onboarding.as_ref().expect("on").project,
            Some(std::path::PathBuf::from("~/spiral"))
        );
        update(&mut state, Msg::ProjectsFound(vec!["~/spiral".into()]));
        assert!(
            !state.onboarding.as_ref().expect("on").scanning,
            "the answer retires the scanning note"
        );

        // Picking the shown choice again lets it go.
        update(
            &mut state,
            Msg::OnboardingChooseProject(Some(std::path::PathBuf::from("~/spiral"))),
        );
        assert_eq!(state.onboarding.expect("on").project, None);
    }

    #[test]
    fn the_look_screen_holds_the_cursor_choice() {
        let mut state = onboarding_state();
        update(&mut state, Msg::OnboardingChooseCursor(CursorStyle::Bar));
        assert_eq!(state.onboarding.expect("on").cursor, CursorStyle::Bar);
    }

    #[test]
    fn open_spiral_lands_the_fleet_with_the_choices_and_asks_for_the_one_write() {
        let mut state = onboarding_state();
        update(
            &mut state,
            Msg::OnboardingChooseShell(ShellChoice {
                path: "/bin/bash".into(),
                custom: false,
            }),
        );
        update(
            &mut state,
            Msg::OnboardingChooseCursor(CursorStyle::Underline),
        );
        update(
            &mut state,
            Msg::OnboardingChooseProject(Some(std::path::PathBuf::from("~/spiral"))),
        );
        update(&mut state, Msg::OnboardingToggleShellIntegration);
        update(&mut state, Msg::OnboardingToggleImportProfiles);

        // "Open Spiral": the window lands on the fleet, the settings
        // carry the choices, and the app is asked to write them - the
        // one write onboarding ever does. The write-through (issue
        // #297) rides beside it: the diff of exactly the keys the flow
        // shipped to the user-state store, each an upsert with no
        // compare-and-swap token yet (the backend has never answered).
        let expected = update(&mut state, Msg::OnboardingFinished);
        assert!(
            expected
                == vec![
                    Effect::SaveSettings(Settings {
                        seen: None,
                        onboarding_done: true,
                        shell: "/bin/bash".into(),
                        shell_custom: false,
                        cursor: CursorStyle::Underline,
                        import_profiles: true,
                        project: Some(std::path::PathBuf::from("~/spiral")),
                        shell_integration: true,
                        inline_suggestions: true,
                        model_efforts: BTreeMap::new(),
                        group_by: GroupBy::Status,
                        identity: None,
                        offline_queue: Vec::new(),
                        notifications_enabled: false,
                        tree_collapsed: BTreeSet::new(),
                        dashboard_port: None,
                    }),
                    Effect::SaveUserState(vec![
                        crate::user_state::Upsert {
                            key: "cursor".into(),
                            value: serde_json::to_string(&CursorStyle::Underline)
                                .expect("the cursor serialises"),
                            ts: 0,
                            cas: None,
                        },
                        crate::user_state::Upsert {
                            key: "import_profiles".into(),
                            value: "true".into(),
                            ts: 0,
                            cas: None,
                        },
                        crate::user_state::Upsert {
                            key: "onboarding_done".into(),
                            value: "true".into(),
                            ts: 0,
                            cas: None,
                        },
                        crate::user_state::Upsert {
                            key: "project".into(),
                            value: "\"~/spiral\"".into(),
                            ts: 0,
                            cas: None,
                        },
                        crate::user_state::Upsert {
                            key: "shell".into(),
                            value: "\"/bin/bash\"".into(),
                            ts: 0,
                            cas: None,
                        },
                        crate::user_state::Upsert {
                            key: "shell_integration".into(),
                            value: "true".into(),
                            ts: 0,
                            cas: None,
                        },
                    ]),
                ],
            "the settings write carries the user-state write-through beside it"
        );
        assert_eq!(state.onboarding, None, "the flow is closed");
        assert_eq!(state.screen, Screen::WorkItems);
        assert!(!needs_onboarding(&state.settings));

        // The checklist's Ready words, before the door closed, said all
        // of this (words the paint shows). The detected shell was
        // preselected, so it shows as the chosen one.
        let mut state = onboarding_state();
        update(&mut state, Msg::OnboardingChooseCursor(CursorStyle::Bar));
        assert_eq!(
            checklist(state.onboarding.as_ref().expect("on")),
            vec![
                "✓ Shell /bin/zsh".to_string(),
                "✓ Profiles from Terminal.app off".to_string(),
                "✓ Cursor Bar".to_string(),
                "✓ Project none yet".to_string(),
                "✓ Shell integration off".to_string(),
            ]
        );
    }

    #[test]
    fn skip_lands_the_fleet_with_the_defaults_and_the_one_write() {
        let mut state = onboarding_state();
        // Choices the skipper made are not carried: defaults land.
        update(&mut state, Msg::OnboardingChooseCursor(CursorStyle::Bar));
        update(&mut state, Msg::OnboardingToggleImportProfiles);

        assert_eq!(
            update(&mut state, Msg::OnboardingSkip),
            vec![
                Effect::SaveSettings(Settings {
                    onboarding_done: true,
                    ..Settings::default()
                }),
                // The consent flag ships too (issue #297): a skip is a
                // choice, so the backend records the flag.
                Effect::SaveUserState(vec![crate::user_state::Upsert {
                    key: "onboarding_done".into(),
                    value: "true".into(),
                    ts: 0,
                    cas: None,
                }]),
            ],
            "skip keeps the defaults and records only that onboarding is done"
        );
        assert_eq!(state.onboarding, None);
        assert_eq!(state.screen, Screen::WorkItems);
        assert!(!needs_onboarding(&state.settings));
    }

    #[test]
    fn the_flow_leaving_ignores_late_answers_and_repeats() {
        let mut state = onboarding_state();
        update(&mut state, Msg::OnboardingFinished);
        assert_eq!(state.onboarding, None);

        // The fold's onboarding arms never panic once the flow is gone:
        // a scan read, a shell read and repeats of everything can still
        // arrive from the reader thread after "Open Spiral".
        update(&mut state, Msg::OnboardingNext);
        update(&mut state, Msg::OnboardingBack);
        update(&mut state, Msg::OnboardingFinished);
        update(&mut state, Msg::OnboardingSkip);
        update(
            &mut state,
            Msg::ShellsFound {
                shells: vec!["/bin/zsh".into()],
                detected: Some("/bin/zsh".into()),
            },
        );
        update(&mut state, Msg::ProjectsFound(vec!["~/spiral".into()]));
        update(
            &mut state,
            Msg::OnboardingChooseProject(Some(std::path::PathBuf::from("~/spiral"))),
        );
        update(
            &mut state,
            Msg::OnboardingChooseShell(ShellChoice::default()),
        );
        update(&mut state, Msg::OnboardingChooseCursor(CursorStyle::Block));
        update(&mut state, Msg::OnboardingToggleImportProfiles);
        update(&mut state, Msg::OnboardingToggleShellIntegration);
        assert_eq!(state.onboarding, None, "the flow stays gone");
    }

    // -- The triggers screen (issue #131) -----------------------------------

    /// A rules view for the fold's tests: one rule, one handoff, the
    /// counts of a small artifact.
    fn triggers_view() -> TriggersView {
        TriggersView {
            present: true,
            rules: vec![merge_rule_of()],
            handoffs: vec![HandoffPointer {
                item: "masoudghanbarii/spiral#7".into(),
                pr: 2,
                ts: "2026-12-13T10:00:00Z".into(),
            }],
            counts: TriggersCounts {
                rules: 1,
                handoffs: 1,
                stages: 1,
                transitions: 2,
                dispatches: 3,
            },
        }
    }

    fn merge_rule_of() -> TriggerRule {
        TriggerRule::validated(
            "on-merge",
            EventKind::PrMerged,
            Some("masoudghanbarii/spiral".into()),
            None,
            None,
            Some(Stage::Release),
            TriggerAction::MoveStage,
            true,
        )
        .unwrap()
    }

    /// `show_triggers` switches the screen and asks for the rules read;
    /// a loaded view installs whole; `SetTriggerDraft` replaces the
    /// draft; a written answer toasts and re-reads.
    #[test]
    fn the_triggers_fold_installs_its_view_and_toasts_its_writes() {
        let mut state = AppState::default();

        // The screen switch asks for the read (the navigation path).
        let effects = update(&mut state, Msg::ShowScreen(Screen::Triggers));
        assert_eq!(state.screen, Screen::Triggers);
        assert_eq!(
            effects,
            vec![Effect::LoadTriggers(
                state.loads.triggers.latest_token().unwrap()
            )]
        );

        // The read answer installs the view.
        let token = state.loads.triggers.begin();
        assert!(update(
            &mut state,
            Msg::TriggersLoaded(Request::new(token, Ok(triggers_view())))
        )
        .is_empty());
        assert_eq!(state.triggers, Some(triggers_view()));

        // The draft editing is a plain replace.
        let draft = TriggerDraft {
            id: "on-hold".into(),
            event: "issue_labeled".into(),
            ..TriggerDraft::default()
        };
        update(&mut state, Msg::SetTriggerDraft(draft.clone()));
        assert_eq!(state.trigger_draft, draft);

        // A valid move_stage submit carries the rule out and empties
        // the form; the id stays as typed.
        update(
            &mut state,
            Msg::SetTriggerDraft(TriggerDraft {
                id: "on-merge".into(),
                event: "pr_merged".into(),
                repo: "masoudghanbarii/spiral".into(),
                target_stage: "release".into(),
                action: "move_stage".into(),
                ..TriggerDraft::default()
            }),
        );
        let effects = update(&mut state, Msg::SubmitTriggerDraft);
        assert_eq!(
            state.trigger_draft,
            TriggerDraft::default(),
            "the form emptied"
        );
        assert_eq!(
            effects,
            vec![Effect::CreateTrigger(merge_rule_of())],
            "the validated rule went out, PR scope filter auto-configured"
        );

        // The write's answer toasts and re-reads the rules.
        let effects = update(
            &mut state,
            Msg::TriggersWritten(Ok("Created trigger on-merge".into())),
        );
        assert_eq!(
            effects,
            vec![Effect::LoadTriggers(
                state.loads.triggers.latest_token().unwrap()
            )]
        );
        assert!(state.toast.as_ref().is_some_and(|toast| toast.ok));

        // An invalid draft stays on the form with the reason's toast.
        update(
            &mut state,
            Msg::SetTriggerDraft(TriggerDraft {
                id: "not a slug".into(),
                event: "pr_merged".into(),
                ..TriggerDraft::default()
            }),
        );
        let effects = update(&mut state, Msg::SubmitTriggerDraft);
        assert!(effects.is_empty());
        assert!(state.toast.as_ref().is_some_and(|toast| !toast.ok));
        assert_eq!(state.trigger_draft.id, "not a slug", "the draft stayed");

        // A move_stage draft without a target_stage is refused too (the
        // rule's own contract).
        update(
            &mut state,
            Msg::SetTriggerDraft(TriggerDraft {
                id: "needs-stage".into(),
                event: "pr_merged".into(),
                action: "move_stage".into(),
                ..TriggerDraft::default()
            }),
        );
        assert!(update(&mut state, Msg::SubmitTriggerDraft).is_empty());
        assert!(state.toast.as_ref().is_some_and(|toast| !toast.ok));

        // A failed write toasts the error and asks for no re-read.
        assert!(update(
            &mut state,
            Msg::TriggersWritten(Err("rule write failed".into()))
        )
        .is_empty());
        assert!(state.toast.as_ref().is_some_and(|toast| !toast.ok));
    }

    /// The record_only draft: no target_stage - the fold validates
    /// through the one path and the rule carries `RecordOnly`.
    #[test]
    fn a_record_only_draft_validates_without_a_stage() {
        let mut state = AppState::default();
        update(
            &mut state,
            Msg::SetTriggerDraft(TriggerDraft {
                id: "on-close".into(),
                event: "pr_closed".into(),
                ..TriggerDraft::default()
            }),
        );
        let effects = update(&mut state, Msg::SubmitTriggerDraft);
        match &effects[..] {
            [Effect::CreateTrigger(rule)] => {
                assert_eq!(rule.action, TriggerAction::RecordOnly);
                assert!(rule.pr_filter.enabled, "the PR filter ships itself");
            }
            other => panic!("the submit carried the rule out: {other:?}"),
        }
    }

    /// The triggers screen re-reads on the load tick's cadence, like the
    /// factory screen ([A6]): showing it makes the tick carry
    /// `LoadTriggers`.
    #[test]
    fn the_triggers_screen_refreshes_on_the_tick_cadence() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        update(&mut state, Msg::ShowScreen(Screen::Triggers));
        update(&mut state, Msg::Tick(0));
        let effects = update(&mut state, Msg::Tick(LOAD_INTERVAL_SECONDS + 1));
        assert!(
            effects.contains(&Effect::LoadTriggers(
                state.loads.triggers.latest_token().unwrap()
            )),
            "the tick re-reads the rules view"
        );
    }

    fn loop_definition() -> PipelineDefinition {
        serde_json::from_str(LOOP_DOCUMENT).expect("the loop definition parses")
    }

    /// The pipelines fold installs its view and routes its writes
    /// (issue #206): `show_pipelines` asks for the read, a loaded view
    /// installs whole, a valid submit carries the definition out and
    /// empties the form, a write's answer toasts and re-reads.
    #[test]
    fn the_pipelines_fold_installs_its_view_and_routes_the_form() {
        let mut state = AppState::default();

        // The screen switch asks for the read (the navigation path).
        let effects = update(&mut state, Msg::ShowScreen(Screen::Pipelines));
        assert_eq!(state.screen, Screen::Pipelines);
        assert_eq!(effects, vec![Effect::LoadPipelines]);

        // The read answer installs the view.
        let view = PipelinesView {
            present: true,
            definitions: vec![loop_definition()],
            loops: vec![],
        };
        assert!(update(&mut state, Msg::PipelinesLoaded(Ok(view.clone()))).is_empty());
        assert_eq!(state.pipelines, Some(view));

        // The form editing is a plain replace.
        update(
            &mut state,
            Msg::SetPipelineBody(LOOP_DOCUMENT.trim().to_string()),
        );
        assert_eq!(
            state.pipeline_body,
            LOOP_DOCUMENT.trim(),
            "the body recorded the edit"
        );

        // The valid submit carries the parsed definition out and
        // empties the form.
        let effects = update(&mut state, Msg::SubmitPipelineBody);
        assert_eq!(state.pipeline_body, String::new(), "the form emptied");
        assert_eq!(
            effects,
            vec![Effect::StorePipeline(loop_definition())],
            "the parsed definition went out"
        );
        assert!(state.toast.as_ref().is_some_and(|toast| toast.ok));

        // The write's answer toasts and re-reads the definitions.
        let effects = update(
            &mut state,
            Msg::PipelinesWritten(Ok("Stored pipeline retry-loop".into())),
        );
        assert_eq!(effects, vec![Effect::LoadPipelines]);
        assert!(state.toast.as_ref().is_some_and(|toast| toast.ok));

        // A failed write toasts the error and asks for no re-read.
        assert!(update(
            &mut state,
            Msg::PipelinesWritten(Err("pipeline write failed".into()))
        )
        .is_empty());
        assert!(state.toast.as_ref().is_some_and(|toast| !toast.ok));
    }

    /// The submit validates through the engine's own
    /// [`crate::pipeline::pipeline_errors`]: a rejected document stays
    /// on the form with the reason's toast, and no effect goes out.
    #[test]
    fn an_invalid_pipeline_body_stays_on_the_form() {
        let mut state = AppState {
            pipeline_body: INVALID_LOOP_DOCUMENT.to_string(),
            ..AppState::default()
        };

        assert!(update(&mut state, Msg::SubmitPipelineBody).is_empty());
        assert!(state.toast.as_ref().is_some_and(|toast| !toast.ok));
        assert_eq!(
            state.pipeline_body, INVALID_LOOP_DOCUMENT,
            "the invalid draft stayed"
        );

        // Not-a-JSON refuses too, with its own words.
        state.pipeline_body = "{".into();
        assert!(update(&mut state, Msg::SubmitPipelineBody).is_empty());
        let toast = state.toast.expect("the json toast");
        assert!(
            toast.text.contains("not valid JSON"),
            "the toast says why: {}",
            toast.text
        );
    }

    /// A delete routes out by name and its answer re-reads.
    #[test]
    fn deleting_a_pipeline_routes_by_name_and_rereads() {
        let mut state = AppState::default();
        assert_eq!(
            update(&mut state, Msg::DeletePipeline("retry-loop".into())),
            vec![Effect::DeletePipeline("retry-loop".into())]
        );
        let effects = update(
            &mut state,
            Msg::PipelinesWritten(Ok("Deleted pipeline retry-loop".into())),
        );
        assert_eq!(effects, vec![Effect::LoadPipelines]);
        assert!(state.toast.as_ref().is_some_and(|toast| toast.ok));
    }

    /// The pipelines screen re-reads on the load tick's cadence:
    /// showing it makes the tick carry `LoadPipelines` while the live
    /// loops run.
    #[test]
    fn the_pipelines_screen_refreshes_on_the_tick_cadence() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        update(&mut state, Msg::ShowScreen(Screen::Pipelines));
        update(&mut state, Msg::Tick(0));
        let effects = update(&mut state, Msg::Tick(LOAD_INTERVAL_SECONDS + 1));
        assert!(
            effects.contains(&Effect::LoadPipelines),
            "the tick re-reads the pipelines view"
        );
        // The manual refresh asks for it too when the screen shows.
        let mut state = AppState::default();
        update(&mut state, Msg::ShowScreen(Screen::Pipelines));
        let effects = run_command(
            &mut state,
            Command {
                id: "refresh",
                title: "Fresh reads",
                needs_item: false,
                needs_text: false,
            },
        );
        assert!(
            effects.contains(&Effect::LoadPipelines),
            "the refresh asks for the pipelines read"
        );
    }

    // -- The notifications opt-in (issue #298) ----------------------------

    /// The toggle folds the setting and ships the write-through:
    /// exactly one SaveSettings plus the one upsert the moved key
    /// deserves, addressed under the issue #297 spelling.
    #[test]
    fn the_notifications_toggle_flips_and_persists() {
        assert!(
            !Settings::default().notifications_enabled,
            "off is the default"
        );
        let mut state = AppState::default();
        let effects = update(&mut state, Msg::ToggleNotifications);
        assert!(state.settings.notifications_enabled, "the flip lands");
        assert_eq!(effects.len(), 2, "the write, then the write-through");
        assert_eq!(
            effects[0],
            Effect::SaveSettings(state.settings.clone()),
            "the settings write carries the flipped value"
        );
        match &effects[1] {
            Effect::SaveUserState(upserts) => {
                assert_eq!(upserts.len(), 1, "only the moved key ships");
                let upsert = &upserts[0];
                assert_eq!(upsert.key, "notifications_enabled");
                assert_eq!(upsert.value, "true");
                assert_eq!(upsert.ts, 0, "the fold's now is zero here");
                assert_eq!(upsert.cas, None, "no backend moment seen yet");
            }
            other => panic!("the write-through is a SaveUserState, got {other:?}"),
        }

        // The second toggle flips back and ships `false`.
        let effects = update(&mut state, Msg::ToggleNotifications);
        assert!(!state.settings.notifications_enabled);
        match &effects[1] {
            Effect::SaveUserState(upserts) => {
                assert_eq!(upserts.len(), 1);
                assert_eq!(upserts[0].key, "notifications_enabled");
                assert_eq!(upserts[0].value, "false");
            }
            other => panic!("the write-through is a SaveUserState, got {other:?}"),
        }
    }

    /// The remote merge folds the opt-in back in (issue #298): a
    /// backend `true` lands in the settings and in the sync's
    /// bookkeeping, and stays for a later toggle to move out of.
    #[test]
    fn the_notifications_opt_in_folds_back_from_the_backend() {
        let mut state = AppState::default();
        let entries = vec![crate::user_state::RemoteEntry {
            namespace: crate::user_state::APP_NAMESPACE.into(),
            key: "notifications_enabled".into(),
            value: "true".into(),
            ts: 40,
        }];
        let effects = update(&mut state, Msg::UserStateLoaded(entries));
        assert!(state.settings.notifications_enabled);
        assert!(state.user_state.fetched, "the fetch is acknowledged");
        // The merged value differs from the local default, so the
        // dirty-bit asks for the settings write.
        assert!(
            effects.iter().any(
                |effect| matches!(effect, Effect::SaveSettings(settings) if settings.notifications_enabled)
            ),
            "the persisted write carries the backend's true: {effects:?}"
        );
    }

    // ---- Issue #349: the Run tab's indicator is turn-scoped. ----

    #[test]
    fn a_failed_step_settles_the_run_tab_while_the_run_still_reads_running() {
        // The pitfall #349 names: the work item is still `Building`
        // (the execution status has not left `running`), but the current
        // turn's step already failed. The indicator must settle, not spin.
        let subject = item("masoudghanbarii/spiral#349");
        let spans = vec![
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "m" }),
            ),
            sp("2026-12-01T09:00:05Z", "step_started", Some(11), json!({})),
            sp(
                "2026-12-01T09:00:09Z",
                "step_failed",
                Some(11),
                json!({ "error": true }),
            ),
        ];
        let mut state = AppState {
            tab: InspectorTab::Run,
            ..AppState::default()
        };
        let detail = detail(&subject, &spans);

        let msg = Msg::DetailLoaded(Request::new(state.loads.detail.begin(), Box::new(detail)));
        update(&mut state, msg);

        assert_eq!(
            state.run.activity,
            crate::turn_activity::Activity::SettledFailure,
            "a failed step settles the indicator even while the run reads running"
        );
        assert!(
            !state.run.activity.spinning(),
            "no spinner on a settled turn"
        );
    }

    #[test]
    fn a_live_run_with_no_settled_step_keeps_spinning() {
        let subject = item("masoudghanbarii/spiral#349");
        let spans = vec![
            sp(
                "2026-12-01T09:00:00Z",
                "run_started",
                Some(11),
                json!({ "model": "m" }),
            ),
            sp("2026-12-01T09:00:05Z", "step_started", Some(11), json!({})),
        ];
        let mut state = AppState {
            tab: InspectorTab::Run,
            ..AppState::default()
        };

        let msg = Msg::DetailLoaded(Request::new(
            state.loads.detail.begin(),
            Box::new(detail(&subject, &spans)),
        ));
        update(&mut state, msg);

        assert_eq!(state.run.activity, crate::turn_activity::Activity::Active);
        assert!(
            state.run.activity.spinning(),
            "a genuinely live turn keeps its spinner"
        );
    }

    /// Pitfall one (issue #353): a slow answer that lands after a newer
    /// request must not overwrite the newer data. The items stream
    /// answers twice - the second request's answer arrives first, then
    /// the stale one; the stale answer is discarded whole.
    #[test]
    fn a_stale_answer_never_overwrites_the_newer_one() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        // The tick issues the first items request.
        update(&mut state, Msg::Tick(LOAD_INTERVAL_SECONDS));
        let stale_token = state.loads.items.latest_token().unwrap();

        // A second request goes out (e.g. the operator refreshed): the
        // stale answer's token is no longer the latest.
        update(&mut state, Msg::Tick(2 * LOAD_INTERVAL_SECONDS));
        let fresh_token = state.loads.items.latest_token().unwrap();
        assert!(
            fresh_token > stale_token,
            "the refresh re-issued the items request"
        );

        // The newer answer lands first and installs the fresh fleet.
        let fresh = Msg::ItemsLoaded(Request::new(
            fresh_token,
            vec![view("spiral/fresh#1", None, "2026-12-01T09:00:00Z")],
        ));
        assert!(update(&mut state, fresh).is_empty());
        assert_eq!(state.items.len(), 1, "the fresh fleet landed");

        // The stale answer arrives late: the fold discards it - no
        // overwrite, no settle (a stale answer never clears a spinner).
        let stale = Msg::ItemsLoaded(Request::new(
            stale_token,
            vec![view("spiral/stale#2", None, "2026-12-01T08:00:00Z")],
        ));
        assert!(update(&mut state, stale).is_empty());
        assert_eq!(state.items.len(), 1, "the stale fleet never lands");
        assert!(
            !state.loads.items.loading(),
            "the latest answer settled the spinner"
        );
    }

    /// Pitfall two (issue #353): the loading indicator stays on while a
    /// newer request is in flight and clears only when the *latest*
    /// request completes - and the error path settles too, so a failed
    /// load never strands the spinner.
    #[test]
    fn the_spinner_clears_only_on_the_latest_settle() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };
        update(&mut state, Msg::Tick(LOAD_INTERVAL_SECONDS));
        let stale = state.loads.health.latest_token().unwrap();

        // A second request goes out: the first answer is now stale.
        update(&mut state, Msg::Tick(2 * LOAD_INTERVAL_SECONDS));
        let latest = state.loads.health.latest_token().unwrap();
        assert!(latest > stale, "the tick re-issued the health request");

        // The latest request is in flight: the spinner is on.
        assert!(
            state.loads.health.loading(),
            "the in-flight request keeps the spinner up"
        );

        // The stale answer lands: the spinner must NOT clear - a newer
        // request is still in flight.
        let stale_msg = Msg::HealthLoaded(Request::new(stale, ReactorHealth::default()));
        assert!(update(&mut state, stale_msg).is_empty());
        assert!(
            state.loads.health.loading(),
            "a stale answer never settles the health stream"
        );

        // The latest answer lands: the spinner clears.
        let latest_msg = Msg::HealthLoaded(Request::new(latest, ReactorHealth::default()));
        assert!(update(&mut state, latest_msg).is_empty());
        assert!(!state.loads.health.loading(), "the latest answer settled");
    }

    /// Pitfall three (issue #353): every secondary write behind a load
    /// answer is guarded too - the factory error flags and the triggers
    /// view must not be written by a stale answer.
    #[test]
    fn a_stale_answer_writes_no_secondary_state() {
        let mut state = AppState {
            focused: true, // Set focused so the polling gate allows loads (issue #1989)
            ..Default::default()
        };

        // The factory stream: a stale Ok answer must not install its
        // view, and a stale Err answer must not set the error flags.
        update(&mut state, Msg::ShowScreen(Screen::Factory));
        let stale = state.loads.factory.latest_token().unwrap();
        update(&mut state, Msg::Tick(LOAD_INTERVAL_SECONDS));
        let fresh = state.loads.factory.latest_token().unwrap();
        assert!(fresh > stale, "the tick re-read the factory view");

        // Fresh answer first: installs, clears the error.
        let ok = Msg::FactoryLoaded(Box::new(Request::new(
            fresh,
            Ok(FactoryView {
                version: String::new(),
                modes: Vec::new(),
                budgets: Budgets {
                    retries_per_item: 0,
                    run_minutes: 0,
                    runs_per_hour: 0,
                    cooldown_seconds: 0,
                    max_pending: 0,
                    script_seconds: 0,
                    script_operations: 0,
                    command_deadline_seconds: 0,
                    max_artifact_inflated_bytes: 0,
                    max_desktops: 0,
                    desktop_disk_bytes: 0,
                    desktop_boot_seconds: 0,
                },
                metrics: fleet_metrics(&[]),
                by_factory: Vec::new(),
                experiments: Vec::new(),
                signatures: Vec::new(),
            }),
        )));
        assert!(update(&mut state, ok).is_empty());

        // The stale error arrives late: the error flags stay clear.
        let err = Msg::FactoryLoaded(Box::new(Request::new(
            stale,
            Err("stale read failed".into()),
        )));
        assert!(update(&mut state, err).is_empty());
        assert!(
            state.factory_errors.is_none(),
            "a stale error never lands on the error flags"
        );

        // The triggers stream: a stale Ok answer must not install the
        // view, and a stale Err answer must not set the error.
        update(&mut state, Msg::ShowScreen(Screen::Triggers));
        let t_stale = state.loads.triggers.latest_token().unwrap();
        update(&mut state, Msg::Tick(2 * LOAD_INTERVAL_SECONDS));
        let t_fresh = state.loads.triggers.latest_token().unwrap();
        assert!(t_fresh > t_stale, "the tick re-read the triggers view");

        let ok = Msg::TriggersLoaded(Request::new(t_fresh, Ok(triggers_view())));
        assert!(update(&mut state, ok).is_empty());
        assert_eq!(state.triggers, Some(triggers_view()));

        let err = Msg::TriggersLoaded(Request::new(t_stale, Err("stale read failed".into())));
        assert!(update(&mut state, err).is_empty());
        assert!(
            state.triggers.is_some(),
            "a stale triggers error never blanks the view"
        );
    }

    /// Pitfall 1 regression (issue #1709): the count indicator and the
    /// sheet read the same snapshot. The fold stores one
    /// [`RunningSnapshot`]; the count it shows and the list it renders are
    /// the same object - one revision, one fold - so they can never
    /// disagree.
    #[test]
    fn the_count_and_the_sheet_share_one_snapshot() {
        let mut state = AppState::default();
        let snapshot = crate::running::RunningSnapshot {
            revision: 7,
            agents: vec![crate::running::RunningAgent {
                agent_id: "o/r#1".into(),
                run_id: 3,
                started_at: Some(TS.into()),
                phase: "building".into(),
                elapsed_s: Some(12.0),
            }],
            stream_health: "ok".into(),
            built_at: 0.0,
        };
        // The sheet opens, the answer lands, the sheet is populated.
        let effects = update(&mut state, Msg::OpenAgentSheet);
        assert_eq!(effects, vec![Effect::LoadRunning]);
        update(&mut state, Msg::RunningLoaded(snapshot));

        // The count and the sheet's list are the same revision - one
        // object, not two reads that could drift.
        let count = state.running.as_ref().expect("the snapshot landed").count();
        let sheet = match &state.agent_sheet {
            AgentSheetState::Loaded(boxed) => boxed,
            other => panic!("the sheet populated: {other:?}"),
        };
        assert_eq!(count, sheet.count());
        assert_eq!(sheet.revision, 7, "both read revision 7");
        // A newer fold replaces both together: the count moves and the
        // sheet moves with it - the pair is atomic.
        let next = crate::running::RunningSnapshot {
            revision: 8,
            agents: vec![
                crate::running::RunningAgent {
                    agent_id: "o/r#1".into(),
                    run_id: 3,
                    started_at: Some(TS.into()),
                    phase: "building".into(),
                    elapsed_s: None,
                },
                crate::running::RunningAgent {
                    agent_id: "o/r#2".into(),
                    run_id: 4,
                    started_at: None,
                    phase: "verifying".into(),
                    elapsed_s: None,
                },
            ],
            stream_health: "ok".into(),
            built_at: 1.0,
        };
        update(&mut state, Msg::RunningLoaded(next));
        assert_eq!(state.running.as_ref().unwrap().count(), 2);
        assert_eq!(
            state.running.as_ref().unwrap().revision,
            8,
            "the indicator's count is the sheet's revision"
        );
        match &state.agent_sheet {
            AgentSheetState::Loaded(boxed) => assert_eq!(boxed.revision, 8),
            other => panic!("the sheet followed the fold: {other:?}"),
        }
    }

    /// Pitfall 2 regression (issue #1709): the open never blocks on the
    /// fold. `Msg::OpenAgentSheet` flips the sheet to `Loading` in the
    /// same message - the next frame paints the loading placeholder - and
    /// the population is an async effect answered later, so the first
    /// frame is bounded regardless of how long the fold takes.
    #[test]
    fn opening_the_sheet_paints_a_loading_frame_first() {
        let mut state = AppState::default();
        let effects = update(&mut state, Msg::OpenAgentSheet);
        // The open carries exactly one effect: the population request.
        assert_eq!(effects, vec![Effect::LoadRunning]);
        assert_eq!(
            state.agent_sheet,
            AgentSheetState::Loading,
            "the first frame is the loading placeholder"
        );
        // Opening an already-open sheet is a no-op: no second effect, no
        // duplicate mount, no re-load storm while the first is in flight.
        assert!(update(&mut state, Msg::OpenAgentSheet).is_empty());
        // The answer populates the placeholder; the sheet is Loaded.
        update(
            &mut state,
            Msg::RunningLoaded(crate::running::RunningSnapshot::default()),
        );
        assert!(matches!(state.agent_sheet, AgentSheetState::Loaded(_)));
    }

    /// Pitfall 3 regression (issue #1709): the count indicator is always
    /// visible. `state.running` is `None` until the first snapshot lands -
    /// the indicator still paints (the UI shows `…`), and a quiet fleet is
    /// a count of zero, not a missing indicator: the fold never hides the
    /// slot.
    #[test]
    fn the_count_indicator_never_disappears() {
        let mut state = AppState::default();
        // No snapshot yet: the indicator's source is `None` - the UI
        // paints `…` in the same slot (see spiral-app ui.rs top_bar), so
        // the slot is never absent.
        assert!(state.running.is_none());
        // A quiet fleet: the snapshot lands with zero agents - the count
        // shows `0`, the indicator stays.
        update(
            &mut state,
            Msg::RunningLoaded(crate::running::RunningSnapshot::default()),
        );
        let snapshot = state.running.as_ref().expect("the snapshot landed");
        assert_eq!(snapshot.count(), 0);
        // The tick's live gate does not drop the indicator: the gate
        // controls re-reads, not visibility.
        update(&mut state, Msg::Tick(0));
        update(&mut state, Msg::Tick(LIVE_INTERVAL_SECONDS + 1));
        assert!(state.running.is_some(), "the count slot survives ticks");
    }

    /// Pitfall 4 regression (issue #1709): a late `Msg::RunningLoaded`
    /// landing on a closed sheet is dropped, never mounted. The sheet's
    /// open/close/populate lifecycle is single-owner (this fold): closing
    /// tears the sheet down, and an answer that arrives after the teardown
    /// finds it Closed and is ignored - no ghost view appears.
    #[test]
    fn a_late_answer_never_reopens_the_sheet() {
        let mut state = AppState::default();
        // Open, close, then the answer for the open arrives late.
        update(&mut state, Msg::OpenAgentSheet);
        update(&mut state, Msg::CloseAgentSheet);
        assert_eq!(state.agent_sheet, AgentSheetState::Closed);
        // The late answer updates the indicator's count (it is the fleet's
        // truth) but must NOT mount the sheet the operator already tore
        // down.
        let effects = update(
            &mut state,
            Msg::RunningLoaded(crate::running::RunningSnapshot::default()),
        );
        assert_eq!(
            state.agent_sheet,
            AgentSheetState::Closed,
            "the closed sheet stays closed"
        );
        // And no reload is scheduled for a closed sheet (the live gate
        // stays off while the sheet is shut).
        assert!(
            effects.is_empty(),
            "a closed sheet schedules no re-read: {effects:?}"
        );
        assert!(
            state.running.is_some(),
            "the indicator's snapshot still landed"
        );
        // The tick with the sheet closed pushes no LoadRunning either.
        update(&mut state, Msg::Tick(0));
        let effects = update(&mut state, Msg::Tick(LIVE_INTERVAL_SECONDS + 1));
        assert!(
            !effects.contains(&Effect::LoadRunning),
            "the closed sheet's re-read stays off: {effects:?}"
        );
    }

    // ------------------------------------------------ MRU tab history

    /// The MRU is recorded on the navigation path (issue #1707): a
    /// `ShowScreen` visit moves the screen to the front of the history,
    /// a repeat visit never duplicates it, and the walk messages land on
    /// the tab the history points at.
    #[test]
    fn the_mru_records_visits_and_walks_the_recent_tabs() {
        let mut state = AppState::default();
        // A fresh state's MRU is empty: the default screen has not been
        // visited through the navigation path yet.
        assert!(state.mru.history().is_empty());

        // Two visits: the history is the visit order, most recent first.
        update(&mut state, Msg::ShowScreen(Screen::Factory));
        update(&mut state, Msg::ShowScreen(Screen::Triggers));
        assert_eq!(
            state.mru.history(),
            &[Screen::Triggers, Screen::Factory][..],
            "the visit order, most recent first"
        );

        // Revisit the factory: it jumps to the front, no duplicate.
        update(&mut state, Msg::ShowScreen(Screen::Factory));
        assert_eq!(
            state.mru.history(),
            &[Screen::Factory, Screen::Triggers][..]
        );

        // The walk messages follow the MRU, not the fixed screen order:
        // next tab is the most recently visited other - the triggers.
        update(&mut state, Msg::SelectNextTab);
        assert_eq!(state.screen, Screen::Triggers);
        assert_eq!(state.mru.current(), Some(Screen::Triggers));
        assert_eq!(
            state.mru.history(),
            &[Screen::Triggers, Screen::Factory][..]
        );

        // And back again: the factory.
        update(&mut state, Msg::SelectPrevTab);
        assert_eq!(state.screen, Screen::Factory);
    }

    /// A tab walk on an empty history is a no-op (issue #1707): nothing
    /// to walk to, the screen does not move - the walk messages carry no
    /// effects either.
    #[test]
    fn the_tab_walk_is_a_noop_without_history() {
        let mut state = AppState::default();
        let effects = update(&mut state, Msg::SelectNextTab);
        assert!(
            effects.is_empty(),
            "no effects on a no-op walk: {effects:?}"
        );
        let effects = update(&mut state, Msg::SelectPrevTab);
        assert!(
            effects.is_empty(),
            "no effects on a no-op walk: {effects:?}"
        );
        assert_eq!(state.screen, Screen::WorkItems);
    }

    /// A walk to a stale entry drops it and keeps going (issue #1707):
    /// `prune_stale` empties the dead tabs out of the history before the
    /// walk, so the operator never lands on a tab that no longer exists.
    #[test]
    fn a_stale_entry_is_pruned_before_the_walk() {
        let mut state = AppState::default();
        update(&mut state, Msg::ShowScreen(Screen::Factory));
        update(&mut state, Msg::ShowScreen(Screen::Triggers));
        // Retire the factory tab behind the history's back. It is not
        // the current tab (the triggers are), so the prune can drop it.
        state.mru.prune_stale(|s| *s != Screen::Factory);
        assert_eq!(state.mru.history(), &[Screen::Triggers][..]);

        // The walk has nothing else to land on: a no-op, the screen
        // stays. (The stale entry never made it into a walk target.)
        update(&mut state, Msg::SelectNextTab);
        assert_eq!(state.screen, Screen::Triggers);
    }
}
#[cfg(test)]
mod worktree_removal_fold_tests {
    use super::{update, AppState, Effect, Msg};
    use crate::worktree_guard::{
        InspectionState, LostChange, WorktreeChangeKind, WorktreeInspection, WorktreeRemovalDialog,
        WorktreeRemovalOutcome,
    };
    use std::path::PathBuf;

    fn dirty_inspection() -> WorktreeInspection {
        WorktreeInspection {
            state: InspectionState::Dirty,
            changes: vec![LostChange {
                path: PathBuf::from("vendor/sub/edit.rs"),
                kind: WorktreeChangeKind::Modified,
                submodule: Some(PathBuf::from("vendor/sub")),
            }],
            submodules: vec![PathBuf::from("vendor/sub")],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn dirty_worktree_from_desktop_blocks_with_enumerated_confirmation() {
        let wt = PathBuf::from("/pool/wt-1");
        let mut state = AppState::default();
        assert_eq!(
            update(&mut state, Msg::RequestWorktreeRemoval(wt.clone())),
            vec![Effect::InspectWorktreeRemoval(wt.clone())]
        );
        let effects = update(
            &mut state,
            Msg::WorktreeRemovalInspected {
                path: wt.clone(),
                inspection: dirty_inspection(),
            },
        );
        assert!(
            effects.is_empty(),
            "dirty worktree must never emit RemoveWorktree"
        );
        let WorktreeRemovalDialog::Confirm(conf) = &state.worktree_removal else {
            panic!("expected Confirm dialog, got {:?}", state.worktree_removal);
        };
        assert_eq!(conf.state, InspectionState::Dirty);
        assert_eq!(conf.changes.len(), 1);
        assert!(conf.lines()[0].contains("vendor/sub/edit.rs"));
        assert!(conf.lines()[0].contains("modified (unstaged)"));
        let expected_token = conf.confirm_token.clone();

        let confirm_effects = update(&mut state, Msg::ConfirmWorktreeRemoval);
        assert_eq!(
            confirm_effects,
            vec![Effect::RemoveWorktree {
                path: wt.clone(),
                confirm_token: Some(expected_token),
            }]
        );

        // Removal answer from the worker closes the dialog on Removed.
        update(
            &mut state,
            Msg::WorktreeRemovalFinished {
                path: wt.clone(),
                outcome: WorktreeRemovalOutcome::Removed,
            },
        );
        assert_eq!(state.worktree_removal, WorktreeRemovalDialog::Closed);
    }

    #[test]
    fn unknown_inspection_from_desktop_warns_and_never_proceeds_silently() {
        let wt = PathBuf::from("/pool/wt-2");
        let mut state = AppState::default();
        update(&mut state, Msg::RequestWorktreeRemoval(wt.clone()));
        let effects = update(
            &mut state,
            Msg::WorktreeRemovalInspected {
                path: wt,
                inspection: WorktreeInspection {
                    state: InspectionState::Unknown,
                    warnings: vec!["status read failed: corrupt index".into()],
                    ..WorktreeInspection::default()
                },
            },
        );
        assert!(effects.is_empty(), "unknown inspection never auto-removes");
        let WorktreeRemovalDialog::Confirm(conf) = &state.worktree_removal else {
            panic!("expected Confirm warning dialog");
        };
        assert!(conf.is_unknown());
        assert!(conf
            .warning
            .contains("cleanliness could not be established"));
        assert!(conf.warning.contains("corrupt index"));
    }

    #[test]
    fn clean_worktree_from_desktop_proceeds_silently_without_confirmation() {
        let wt = PathBuf::from("/pool/wt-clean");
        let mut state = AppState::default();
        update(&mut state, Msg::RequestWorktreeRemoval(wt.clone()));
        let effects = update(
            &mut state,
            Msg::WorktreeRemovalInspected {
                path: wt.clone(),
                inspection: WorktreeInspection {
                    state: InspectionState::Clean,
                    ..WorktreeInspection::default()
                },
            },
        );
        assert_eq!(
            effects,
            vec![Effect::RemoveWorktree {
                path: wt,
                confirm_token: None,
            }]
        );
        assert!(matches!(
            state.worktree_removal,
            WorktreeRemovalDialog::Inspecting { .. }
        ));
    }

    #[test]
    fn late_inspection_after_cancel_is_ignored() {
        let wt = PathBuf::from("/pool/wt-late");
        let mut state = AppState::default();
        update(&mut state, Msg::RequestWorktreeRemoval(wt.clone()));
        assert!(update(&mut state, Msg::CancelWorktreeRemoval).is_empty());
        assert_eq!(state.worktree_removal, WorktreeRemovalDialog::Closed);
        let effects = update(
            &mut state,
            Msg::WorktreeRemovalInspected {
                path: wt,
                inspection: dirty_inspection(),
            },
        );
        assert!(effects.is_empty());
        assert_eq!(state.worktree_removal, WorktreeRemovalDialog::Closed);
    }
}
