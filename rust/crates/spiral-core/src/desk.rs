//! The Fleet desk: the pure state and view models behind the GPUI Fleet
//! screen. The shell sends [`DeskMsg`]s and paints what [`rows`],
//! [`agents`] and [`feed_status`] return; every filter, sort and grouping
//! decision is made here (AGENTS.md, "Crate layout").
//!
//! The trace store is history. What runs *now* and what waits *now* is the
//! issue agent's own registry and queue ([`DaemonSnapshot`]), so a run the
//! trace never saw finish does not read as "building" forever.

use std::collections::{BTreeMap, BTreeSet};

use crate::app::{relative_time, AppState, Effect, Toast};
use crate::run_diff::Change;
use crate::run_log::{self, Card, LogChunk, RunLog};
use crate::scorecard::rfc3339_utc_to_epoch;
use crate::span::{ts_key, ItemRef};
use crate::state::{ItemState, ItemView, RunChild};

/// An ingest pass older than this no longer counts as a live feed.
pub const FEED_STALE_SECONDS: u64 = 60;

/// A traced run the issue agent does not know, quiet for this long, has
/// stopped. The agent traces a running job at least every ten minutes.
pub const RUN_QUIET_SECONDS: u64 = 900;

/// How long the first click on "Stop run" waits for the second.
pub const STOP_CONFIRM_SECONDS: u64 = 5;

/// One run the issue agent has in flight.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveRun {
    pub item: ItemRef,
    pub run: u64,
    /// Unix seconds the run started at.
    pub started: u64,
    /// The model working on it, when the run log names one.
    pub agent: Option<String>,
}

/// The issue agent's own view of now: what runs and what waits, in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DaemonSnapshot {
    pub live: Vec<LiveRun>,
    pub queue: Vec<ItemRef>,
}

/// What GitHub says about one open issue.
#[derive(Debug, Clone, PartialEq)]
pub struct IssueFacts {
    pub number: u64,
    pub title: String,
    pub labels: Vec<String>,
}

/// The stage chip's choices, in the order a click walks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StageFilter {
    #[default]
    All,
    NotStarted,
    Queued,
    Building,
    Verifying,
    Review,
    Attention,
    Done,
}

impl StageFilter {
    const ORDER: [StageFilter; 8] = [
        StageFilter::All,
        StageFilter::NotStarted,
        StageFilter::Queued,
        StageFilter::Building,
        StageFilter::Verifying,
        StageFilter::Review,
        StageFilter::Attention,
        StageFilter::Done,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StageFilter::All => "All stages",
            StageFilter::NotStarted => "Not started",
            StageFilter::Queued => "Queued",
            StageFilter::Building => "Building",
            StageFilter::Verifying => "Verifying",
            StageFilter::Review => "Review",
            StageFilter::Attention => "Attention",
            StageFilter::Done => "Done",
        }
    }

    pub fn next(self) -> StageFilter {
        let at = Self::ORDER.iter().position(|s| *s == self).unwrap_or(0);
        Self::ORDER[(at + 1) % Self::ORDER.len()]
    }

    fn matches(self, state: Option<ItemState>) -> bool {
        self == StageFilter::All || self == stage_of(state)
    }
}

/// The stage a state belongs to; never [`StageFilter::All`].
fn stage_of(state: Option<ItemState>) -> StageFilter {
    match state {
        None | Some(ItemState::Seen) => StageFilter::NotStarted,
        Some(ItemState::Queued) => StageFilter::Queued,
        Some(ItemState::Planning | ItemState::Building) => StageFilter::Building,
        Some(ItemState::Verifying) => StageFilter::Verifying,
        Some(ItemState::ReviewPending | ItemState::Partial | ItemState::AwaitingInput) => {
            StageFilter::Review
        }
        Some(
            ItemState::Failed | ItemState::Parked | ItemState::RolledBack | ItemState::Interrupted,
        ) => StageFilter::Attention,
        Some(
            ItemState::Merged
            | ItemState::Released
            | ItemState::Live
            | ItemState::Closed
            | ItemState::Answered
            | ItemState::Archived,
        ) => StageFilter::Done,
    }
}

/// What moves first in the stage sort: running, then what needs a person,
/// then what waits.
fn stage_rank(stage: StageFilter) -> u8 {
    match stage {
        StageFilter::Building => 0,
        StageFilter::Verifying => 1,
        StageFilter::Review => 2,
        StageFilter::Queued => 3,
        StageFilter::Attention => 4,
        StageFilter::NotStarted | StageFilter::All => 5,
        StageFilter::Done => 6,
    }
}

/// The sort chip's choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    Stage,
    Recent,
    Newest,
}

impl SortBy {
    pub fn label(self) -> &'static str {
        match self {
            SortBy::Stage => "stage",
            SortBy::Recent => "recent",
            SortBy::Newest => "newest issue",
        }
    }

    pub fn next(self) -> SortBy {
        match self {
            SortBy::Stage => SortBy::Recent,
            SortBy::Recent => SortBy::Newest,
            SortBy::Newest => SortBy::Stage,
        }
    }
}

/// The desk's slice of [`AppState`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Desk {
    /// Unix seconds of the last ingest pass that succeeded.
    pub last_ingest: Option<u64>,
    /// Why the newest ingest pass failed; `None` after a success.
    pub ingest_error: Option<String>,
    /// `None` until the issue agent's files were read once, and again when
    /// they cannot be read: the trace alone then decides.
    pub daemon: Option<DaemonSnapshot>,
    /// Open issues by `owner/repo`; a repo is absent until it was read.
    pub issues: BTreeMap<String, BTreeMap<u64, IssueFacts>>,
    pub stage: StageFilter,
    pub sort: SortBy,
    /// Only this agent's items; `None` shows every agent.
    pub agent: Option<String>,
    /// The Fleet sidebar's search text.
    pub agent_query: String,
    /// Items with an assign or stop on its way: a second click waits.
    pub pending: BTreeSet<ItemRef>,
    /// The run a first "Stop run" click named, and when.
    pub stop_armed: Option<(u64, u64)>,
    /// What replaced the Work items list, if anything.
    pub pane: Option<Pane>,
    pub follow: Follow,
    pub review: Review,
    /// The work items whose run drill-down is open (issue #1545), keyed
    /// by item — the list re-orders between ingests, so indices are no
    /// key, and the full item ref keeps two repos' issue numbers apart.
    pub expanded: BTreeSet<ItemRef>,
}

/// A screen over the selected item, in the Work items list's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Conversation,
    Diff,
}

/// The selected item's change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Review {
    pub item: Option<ItemRef>,
    reading: bool,
    /// Unix seconds of the last read that ended.
    read: Option<u64>,
    /// What was last read; a failed read keeps it.
    pub change: Option<Change>,
    /// Counts the reads that changed something: a new list to paint.
    revision: u64,
}

/// The selected item's newest run log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Follow {
    pub item: Option<ItemRef>,
    /// A read is on its way; the next one waits for it.
    reading: bool,
    /// The first read ended: an empty log now means there is none.
    pub read: bool,
    pub log: RunLog,
}

/// What the desk asks its worker to do. An action answers with
/// [`DeskMsg::ActionFinished`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeskEffect {
    /// Put the `agent-ready` label on the issue: the issue agent queues it.
    Assign(ItemRef),
    /// Move a queued issue to the front of the issue agent's queue.
    RunNext(ItemRef),
    /// End this run, and take `agent-ready` off so it does not come back.
    Stop { item: ItemRef, run: u64 },
    /// Read what the item's newest run log gained after `next` in `file`;
    /// answered with [`DeskMsg::LogRead`].
    ReadLog {
        item: ItemRef,
        file: String,
        next: u64,
    },
    /// Read what the item changed: in `worktree` while its run works
    /// there, else in its pull request; answered with
    /// [`DeskMsg::ChangeRead`].
    ReadChange {
        item: ItemRef,
        worktree: Option<String>,
        pull: Option<u64>,
    },
}

/// One message to the desk.
#[derive(Debug, Clone, PartialEq)]
pub enum DeskMsg {
    /// An ingest pass ended at `at` (unix seconds).
    IngestFinished {
        at: u64,
        result: Result<(), String>,
    },
    /// The issue agent's registry and queue were read.
    DaemonLoaded(Option<DaemonSnapshot>),
    /// One repository's open issues were read.
    IssuesLoaded {
        repo: String,
        result: Result<Vec<IssueFacts>, String>,
    },
    CycleStage,
    CycleSort,
    /// Filter to one agent; the same agent again clears the filter.
    ToggleAgent(String),
    SetAgentQuery(String),
    /// Assign the selected item, or run it next when it already waits.
    Assign,
    /// Stop the selected item's run; it takes two clicks.
    Stop,
    /// An assign or stop ended, with the words for the footer.
    ActionFinished {
        item: ItemRef,
        result: Result<String, String>,
    },
    /// Read on in the selected item's run log; sent about once a second.
    Follow,
    LogRead {
        item: ItemRef,
        /// `None` when the item has no run log.
        chunk: Option<LogChunk>,
    },
    ChangeRead {
        item: ItemRef,
        /// `None` when the item has neither a worktree nor a pull request.
        result: Result<Option<Change>, String>,
    },
    /// Open the item's pull request on GitHub, or its issue.
    OpenOnGitHub,
    /// Show or leave a screen over the selected item.
    TogglePane(Pane),
    ClosePane,
    /// Open or close one item's run drill-down (issue #1545).
    ToggleExpanded(ItemRef),
}

/// Fold one desk message into the state.
pub fn fold(state: &mut AppState, msg: DeskMsg) -> Vec<Effect> {
    match msg {
        DeskMsg::IngestFinished { at, result } => match result {
            Ok(()) => {
                state.desk.last_ingest = Some(at);
                state.desk.ingest_error = None;
            }
            Err(error) => {
                // One toast per outage, not one per failed pass.
                if state.desk.ingest_error.is_none() {
                    warn(state, format!("Live data stopped: {error}"));
                }
                state.desk.ingest_error = Some(error);
            }
        },
        DeskMsg::DaemonLoaded(snapshot) => state.desk.daemon = snapshot,
        DeskMsg::IssuesLoaded { repo, result } => match result {
            Ok(issues) => {
                let facts = issues.into_iter().map(|i| (i.number, i)).collect();
                state.desk.issues.insert(repo, facts);
            }
            Err(error) => warn(state, format!("Issue titles for {repo}: {error}")),
        },
        DeskMsg::CycleStage => state.desk.stage = state.desk.stage.next(),
        DeskMsg::CycleSort => state.desk.sort = state.desk.sort.next(),
        DeskMsg::ToggleAgent(agent) => {
            state.desk.agent = if state.desk.agent.as_ref() == Some(&agent) {
                None
            } else {
                Some(agent)
            };
        }
        DeskMsg::SetAgentQuery(query) => state.desk.agent_query = query,
        DeskMsg::Assign => return assign(state),
        DeskMsg::Stop => return stop(state),
        DeskMsg::ActionFinished { item, result } => {
            state.desk.pending.remove(&item);
            match result {
                Ok(text) => say(state, true, text),
                Err(text) => warn(state, text),
            }
        }
        DeskMsg::Follow => {
            let mut effects = follow(state);
            effects.extend(review(state));
            return effects;
        }
        DeskMsg::ChangeRead { item, result } => {
            if state.desk.review.item.as_ref() != Some(&item) {
                return Vec::new();
            }
            let review = &mut state.desk.review;
            review.reading = false;
            review.read = Some(state.now);
            match result {
                Ok(change) => {
                    if review.change != change {
                        review.change = change;
                        review.revision += 1;
                    }
                }
                Err(error) => warn(state, format!("The change of {item}: {error}")),
            }
        }
        DeskMsg::OpenOnGitHub => {
            return state.selected.as_ref().map_or_else(Vec::new, |item| {
                let (kind, number) = match pull_of(state, item) {
                    Some(pull) => ("pull", pull),
                    None => ("issues", item.issue),
                };
                vec![Effect::OpenUrl(format!(
                    "https://github.com/{}/{kind}/{number}",
                    repo_of(item)
                ))]
            });
        }
        DeskMsg::LogRead { item, chunk } => {
            let follow = &mut state.desk.follow;
            if follow.item.as_ref() == Some(&item) {
                follow.reading = false;
                follow.read = true;
                if let Some(chunk) = chunk {
                    follow.log.apply(chunk);
                }
            }
        }
        DeskMsg::TogglePane(pane) => {
            state.desk.pane = if state.desk.pane == Some(pane) || state.selected.is_none() {
                None
            } else {
                Some(pane)
            };
        }
        DeskMsg::ClosePane => state.desk.pane = None,
        DeskMsg::ToggleExpanded(item) => {
            if !state.desk.expanded.insert(item.clone()) {
                state.desk.expanded.remove(&item);
            }
        }
    }
    Vec::new()
}

/// Read on in the selected item's log, from the start for a new selection.
fn follow(state: &mut AppState) -> Vec<Effect> {
    if state.selected.is_none() {
        state.desk.pane = None;
    }
    let follow = &mut state.desk.follow;
    if follow.item != state.selected {
        *follow = Follow {
            item: state.selected.clone(),
            ..Follow::default()
        };
    }
    let Some(item) = follow.item.clone().filter(|_| !follow.reading) else {
        return Vec::new();
    };
    follow.reading = true;
    vec![Effect::Desk(DeskEffect::ReadLog {
        item,
        file: follow.log.file.clone(),
        next: follow.log.next,
    })]
}

/// How often an open diff, or a live run's, is read again.
pub const REVIEW_EVERY_SECONDS: u64 = 20;

/// Read the selected item's change when it is due. A live run's worktree
/// is on this computer, so the Inspector always knows it; GitHub is asked
/// only for a diff that is open.
fn review(state: &mut AppState) -> Vec<Effect> {
    let now = state.now;
    if state.desk.review.item != state.selected {
        state.desk.review = Review {
            item: state.selected.clone(),
            revision: state.desk.review.revision + 1,
            ..Review::default()
        };
    }
    let Some(item) = state.selected.clone() else {
        return Vec::new();
    };
    let worktree = live_run(state, &item)
        .and(state.desk.follow.log.worktree.clone())
        .filter(|_| state.desk.follow.item.as_ref() == Some(&item));
    let wanted = worktree.is_some() || state.desk.pane == Some(Pane::Diff);
    let pull = pull_of(state, &item);
    let review = &mut state.desk.review;
    let due = review
        .read
        .is_none_or(|at| now.saturating_sub(at) >= REVIEW_EVERY_SECONDS);
    if !wanted || !due || review.reading {
        return Vec::new();
    }
    review.reading = true;
    vec![Effect::Desk(DeskEffect::ReadChange {
        item,
        worktree,
        pull,
    })]
}

/// The item's pull request: as just read, else as the trace has it.
fn pull_of(state: &AppState, item: &ItemRef) -> Option<u64> {
    change_of(state, item)
        .and_then(|change| change.pull.as_ref())
        .map(|pull| pull.number)
        .or_else(|| {
            state
                .items
                .iter()
                .find(|view| view.item.as_ref() == Some(item))
                .and_then(|view| view.pr)
        })
}

fn change_of<'a>(state: &'a AppState, item: &ItemRef) -> Option<&'a Change> {
    let review = &state.desk.review;
    review
        .change
        .as_ref()
        .filter(|_| review.item.as_ref() == Some(item))
}

/// `building · 03:12` while a run is in flight on the item.
fn live_words(state: &AppState, item: &ItemRef) -> Option<String> {
    let run = live_run(state, item)?;
    let elapsed = duration(state.now.saturating_sub(run.started));
    Some(format!("building · {elapsed}"))
}

/// A screen over the selected item, ready to paint.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneView {
    pub pane: Pane,
    pub title: String,
    /// Said beside the title: what the cards are of.
    pub subtitle: String,
    pub cards: Vec<Card>,
    /// Names the list: while it stays, cards only leave at the front and
    /// arrive at the end.
    pub key: String,
    /// Cards that already left at the front.
    pub dropped: u64,
    /// Said in place of the cards while there are none.
    pub empty: &'static str,
}

/// The open screen; `None` shows the Work items list.
pub fn pane(state: &AppState) -> Option<PaneView> {
    let pane = state.desk.pane?;
    let item = state.selected.as_ref()?;
    let follow = &state.desk.follow;
    let known = follow.item.as_ref() == Some(item);
    let live = live_words(state, item);
    match pane {
        Pane::Diff => {
            let review = &state.desk.review;
            let change = change_of(state, item);
            let read = review.read.is_some() && review.item.as_ref() == Some(item);
            Some(PaneView {
                pane,
                title: title(state, Some(item)),
                subtitle: change.map(Change::summary).unwrap_or_default(),
                cards: change.map(|c| c.cards.clone()).unwrap_or_default(),
                key: format!("{item} diff {}", review.revision),
                dropped: 0,
                empty: match (read, change) {
                    (false, _) => "Reading the change…",
                    (true, Some(_)) => "Nothing changed yet",
                    (true, None) => "No worktree or pull request for this item",
                },
            })
        }
        Pane::Conversation => Some(PaneView {
            pane,
            title: title(state, Some(item)),
            subtitle: match (&live, follow.log.cut || follow.log.dropped > 0) {
                (Some(words), false) => words.clone(),
                (Some(words), true) => format!("{words} · newest blocks"),
                (None, false) => "last run".into(),
                (None, true) => "last run · newest blocks".into(),
            },
            cards: if known {
                run_log::cards(&follow.log, live.as_deref())
            } else {
                Vec::new()
            },
            key: format!("{item} {}", follow.log.file),
            dropped: follow.log.dropped,
            empty: if known && follow.read {
                "No run log for this item"
            } else {
                "Reading the run log…"
            },
        }),
    }
}

/// Hand the selected item to the issue agent, or say why not.
fn assign(state: &mut AppState) -> Vec<Effect> {
    let Some(item) = state.selected.clone() else {
        warn(state, "Select a work item to assign".into());
        return Vec::new();
    };
    if state.desk.pending.contains(&item) {
        return Vec::new();
    }
    let refusal = if live_run(state, &item).is_some() {
        Some("is already running")
    } else if queue_position(state, &item) == Some(1) {
        Some("is already next in the queue")
    } else if is_closed(state, &item) {
        Some("is closed on GitHub")
    } else {
        None
    };
    if let Some(why) = refusal {
        warn(state, format!("{item} {why}"));
        return Vec::new();
    }
    state.desk.pending.insert(item.clone());
    vec![Effect::Desk(if queue_position(state, &item).is_some() {
        DeskEffect::RunNext(item)
    } else {
        DeskEffect::Assign(item)
    })]
}

/// The first click arms, a second within [`STOP_CONFIRM_SECONDS`] stops.
fn stop(state: &mut AppState) -> Vec<Effect> {
    let Some(item) = state.selected.clone() else {
        return Vec::new();
    };
    let Some(run) = live_run(state, &item).map(|live| live.run) else {
        warn(state, format!("{item} has no run to stop"));
        return Vec::new();
    };
    if state.desk.pending.contains(&item) {
        return Vec::new();
    }
    if !stop_is_armed(state, run) {
        state.desk.stop_armed = Some((run, state.now));
        return Vec::new();
    }
    state.desk.stop_armed = None;
    state.desk.pending.insert(item.clone());
    vec![Effect::Desk(DeskEffect::Stop { item, run })]
}

fn stop_is_armed(state: &AppState, run: u64) -> bool {
    state.desk.stop_armed.is_some_and(|(armed, at)| {
        armed == run && state.now.saturating_sub(at) <= STOP_CONFIRM_SECONDS
    })
}

/// The Work items header button for the selection.
pub fn assign_label(state: &AppState) -> &'static str {
    match &state.selected {
        Some(item) if state.desk.pending.contains(item) => "Working…",
        Some(item) if queue_position(state, item).is_some_and(|at| at > 1) => "Run next",
        _ => "+ Assign",
    }
}

/// The Inspector's stop button; `None` while nothing runs on the item.
fn stop_label(state: &AppState, item: &ItemRef) -> Option<&'static str> {
    let run = live_run(state, item)?.run;
    Some(if state.desk.pending.contains(item) {
        "Stopping…"
    } else if stop_is_armed(state, run) {
        "Click again to stop"
    } else {
        "Stop run"
    })
}

fn warn(state: &mut AppState, text: String) {
    say(state, false, text);
}

fn say(state: &mut AppState, ok: bool, text: String) {
    state.toast = Some(Toast {
        ok,
        text,
        since: state.now,
    });
}

/// The feed as the title bar and the sidebar footer show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedStatus {
    /// `None` until the first ingest pass ended.
    pub healthy: Option<bool>,
    /// Seconds since the last ingest pass that succeeded.
    pub age: Option<u64>,
}

/// Healthy means an ingest pass succeeded within [`FEED_STALE_SECONDS`]:
/// reading an old store is not a live feed.
pub fn feed_status(state: &AppState) -> FeedStatus {
    let age = state
        .desk
        .last_ingest
        .map(|at| state.now.saturating_sub(at));
    let healthy = match (age, &state.desk.ingest_error) {
        (None, None) => None,
        (Some(age), None) => Some(age <= FEED_STALE_SECONDS),
        (_, Some(_)) => Some(false),
    };
    FeedStatus { healthy, age }
}

fn repo_of(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

/// The issue's facts, when its repository was read and it is open.
pub fn issue_facts<'a>(state: &'a AppState, item: &ItemRef) -> Option<&'a IssueFacts> {
    state.desk.issues.get(&repo_of(item))?.get(&item.issue)
}

/// Whether GitHub says the issue is closed; unknown reads as open.
fn is_closed(state: &AppState, item: &ItemRef) -> bool {
    state.desk.issues.contains_key(&repo_of(item)) && issue_facts(state, item).is_none()
}

/// The run in flight on this item, if any.
pub fn live_run<'a>(state: &'a AppState, item: &ItemRef) -> Option<&'a LiveRun> {
    let daemon = state.desk.daemon.as_ref()?;
    daemon.live.iter().find(|run| run.item == *item)
}

/// The item's one-based place in the issue agent's queue.
pub fn queue_position(state: &AppState, item: &ItemRef) -> Option<usize> {
    let daemon = state.desk.daemon.as_ref()?;
    daemon.queue.iter().position(|q| q == item).map(|at| at + 1)
}

/// What the item is doing now: the issue agent's registry and queue first,
/// then the trace, corrected where the trace only holds a stale promise.
pub fn state_now(state: &AppState, view: &ItemView) -> Option<ItemState> {
    let index = QueueIndex::new(state);
    state_with(state, &index, view)
}

/// The queue as a set, so a whole list resolves without rescanning it.
struct QueueIndex<'a>(std::collections::HashSet<&'a ItemRef>);

impl<'a> QueueIndex<'a> {
    fn new(state: &'a AppState) -> Self {
        QueueIndex(
            state
                .desk
                .daemon
                .iter()
                .flat_map(|daemon| daemon.queue.iter())
                .collect(),
        )
    }
}

fn state_with(state: &AppState, queue: &QueueIndex, view: &ItemView) -> Option<ItemState> {
    let (Some(item), Some(_)) = (&view.item, &state.desk.daemon) else {
        return view.state;
    };
    if live_run(state, item).is_some() {
        // Verifying is a finer word for the same live run.
        return Some(match view.state {
            Some(ItemState::Verifying) => ItemState::Verifying,
            _ => ItemState::Building,
        });
    }
    if queue.0.contains(item) {
        return Some(ItemState::Queued);
    }
    let closed = state
        .desk
        .issues
        .get(&repo_of(item))
        .is_some_and(|open| !open.contains_key(&item.issue));
    let quiet = view
        .last_ts
        .as_deref()
        .and_then(rfc3339_utc_to_epoch)
        .is_none_or(|at| state.now as f64 - at > RUN_QUIET_SECONDS as f64);
    match view.state {
        // Only words that promise movement can go stale.
        None | Some(ItemState::Seen | ItemState::Queued) if closed => Some(ItemState::Closed),
        Some(ItemState::Queued) => Some(ItemState::Seen),
        Some(ItemState::Planning | ItemState::Building | ItemState::Verifying) if quiet => {
            Some(if closed {
                ItemState::Closed
            } else {
                ItemState::Interrupted
            })
        }
        other => other,
    }
}

/// The item's name: the operator's alias, the issue's title, or its number.
pub fn title(state: &AppState, item: Option<&ItemRef>) -> String {
    let Some(item) = item else {
        return "Work item".to_string();
    };
    crate::app::alias_for(&state.aliases, Some(item))
        .map(str::to_string)
        .or_else(|| issue_facts(state, item).map(|facts| facts.title.clone()))
        .unwrap_or_else(|| format!("Work item #{}", item.issue))
}

/// The agent on an item: the run in flight, then the trace.
pub fn agent_of(state: &AppState, view: &ItemView) -> Option<String> {
    view.item
        .as_ref()
        .and_then(|item| live_run(state, item))
        .and_then(|run| run.agent.clone())
        .or_else(|| view.agent.clone())
}

const UNASSIGNED: &str = "unassigned";

/// One work row, ready to paint.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskRow {
    pub item: ItemRef,
    pub title: String,
    pub state: Option<ItemState>,
    /// Time in the run in flight; `None` while nothing runs.
    pub elapsed: Option<String>,
    /// The run's child entities (issue #1545): agent attempts, model
    /// fallback steps, verification stages. Painted under the row only
    /// while `expanded`; the row itself stays a direct affordance.
    pub children: Vec<RunChild>,
    /// Whether the row's drill-down is open (issue #1545).
    pub expanded: bool,
    /// A live run with no child span carries no children but must still
    /// resolve to one named marker row, never a falsely busy aggregate
    /// (issue #1545, pitfall 2).
    pub indeterminate: bool,
}

impl DeskRow {
    /// Whether the row offers a drill-down: it has child spans, or it is
    /// the indeterminate run that resolves to one named marker row.
    pub fn expandable(&self) -> bool {
        !self.children.is_empty() || self.indeterminate
    }
}

/// The Work items list: filtered by stage, agent and search, then sorted.
pub fn rows(state: &AppState) -> Vec<DeskRow> {
    let terms: Vec<String> = state
        .filter
        .query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let queue = QueueIndex::new(state);
    let mut found: Vec<(&ItemView, DeskRow)> = Vec::new();
    for view in &state.items {
        let Some(item) = &view.item else { continue };
        let now = state_with(state, &queue, view);
        if !state.desk.stage.matches(now) {
            continue;
        }
        let agent = agent_of(state, view);
        if let Some(wanted) = &state.desk.agent {
            if agent.as_deref().unwrap_or(UNASSIGNED) != wanted {
                continue;
            }
        }
        let title = title(state, Some(item));
        if !terms.is_empty() {
            let text = format!(
                "{title} {item} {} {}",
                agent.as_deref().unwrap_or(""),
                now.map(|s| s.as_name().replace('_', " "))
                    .unwrap_or_default()
            )
            .to_lowercase();
            if !terms.iter().all(|term| text.contains(term.as_str())) {
                continue;
            }
        }
        let elapsed =
            live_run(state, item).map(|run| duration(state.now.saturating_sub(run.started)));
        found.push((
            view,
            DeskRow {
                item: item.clone(),
                title,
                state: now,
                elapsed,
                children: view.children.clone(),
                expanded: state.desk.expanded.contains(item),
                indeterminate: view.indeterminate,
            },
        ));
    }
    let recent = |view: &ItemView| ts_key(view.last_ts.as_deref().unwrap_or(""));
    match state.desk.sort {
        SortBy::Stage => {
            let place: BTreeMap<&ItemRef, usize> = state
                .desk
                .daemon
                .iter()
                .flat_map(|daemon| daemon.queue.iter().enumerate())
                .map(|(at, item)| (item, at))
                .collect();
            found.sort_by_cached_key(|(view, row)| {
                (
                    stage_rank(stage_of(row.state)),
                    place.get(&row.item).copied().unwrap_or(usize::MAX),
                    std::cmp::Reverse(recent(view)),
                )
            });
        }
        SortBy::Recent => found.sort_by_cached_key(|(view, _)| std::cmp::Reverse(recent(view))),
        SortBy::Newest => found.sort_by_cached_key(|(_, row)| std::cmp::Reverse(row.item.issue)),
    }
    found.into_iter().map(|(_, row)| row).collect()
}

/// `03:12` under an hour, `1h04` above it.
pub fn duration(seconds: u64) -> String {
    if seconds < 3600 {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}", seconds / 3600, seconds % 3600 / 60)
    }
}

/// Everything the Inspector paints for the selected item.
#[derive(Debug, Clone, PartialEq)]
pub struct InspectorView {
    pub item: ItemRef,
    pub title: String,
    pub state: Option<ItemState>,
    pub elapsed: Option<String>,
    pub agent: Option<String>,
    /// The Details rows, in order. `None` paints the frame's dash.
    pub details: Vec<(&'static str, Option<String>)>,
    /// The stop button's words; `None` while nothing runs.
    pub stop: Option<&'static str>,
    /// The newest block of the item's run.
    pub block: Option<Card>,
}

/// The Inspector for the selected item; `None` while nothing is selected.
pub fn inspector(state: &AppState) -> Option<InspectorView> {
    let item = state.selected.clone()?;
    let unknown = ItemView {
        item: Some(item.clone()),
        ..ItemView::default()
    };
    let view = state
        .items
        .iter()
        .find(|view| view.item.as_ref() == Some(&item))
        .unwrap_or(&unknown);
    let live = live_run(state, &item);
    let agent = agent_of(state, view);
    let log = Some(&state.desk.follow)
        .filter(|follow| follow.item.as_ref() == Some(&item))
        .map(|follow| &follow.log);
    let worktree = log
        .and_then(|log| log.worktree.as_deref())
        .and_then(|path| path.rsplit('/').next())
        .map(str::to_string);
    // The frame's rows first; the facts it does not draw follow only when
    // there is something to say.
    let mut details = vec![
        ("Issue", Some(format!("{}#{}", item.repo, item.issue))),
        ("Agent", agent.clone()),
        (
            "Branch",
            change_of(state, &item).and_then(|c| c.branch.clone()),
        ),
        ("Worktree", worktree),
        ("Diff", change_of(state, &item).map(Change::summary)),
        (
            "Stream",
            log.and_then(|log| log.stream(state.now, live.is_some())),
        ),
        (
            "Tokens",
            log.and_then(|log| log.context)
                .map(|count| format!("{} in context", run_log::compact_count(count))),
        ),
    ];
    let mut also = |name, value: Option<String>| {
        if value.is_some() {
            details.push((name, value));
        }
    };
    also(
        "Queue place",
        queue_position(state, &item).map(|at| at.to_string()),
    );
    also(
        "Last activity",
        view.last_ts
            .as_deref()
            .map(|ts| relative_time(Some(ts), state.now)),
    );
    also(
        "Pull request",
        pull_of(state, &item).map(|pr| format!("#{pr}")),
    );
    also(
        "Head",
        view.head_sha
            .as_deref()
            .map(|sha| sha.chars().take(10).collect()),
    );
    Some(InspectorView {
        title: title(state, Some(&item)),
        state: state_now(state, view),
        elapsed: live.map(|run| duration(state.now.saturating_sub(run.started))),
        agent,
        details,
        stop: stop_label(state, &item),
        block: log.and_then(|log| run_log::latest(log, live_words(state, &item).as_deref())),
        item,
    })
}

/// One Fleet sidebar row: an agent, its newest item and how many it has.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskAgent {
    pub name: String,
    pub state: Option<ItemState>,
    pub item: Option<ItemRef>,
    pub count: usize,
}

/// Every agent with items, live ones first, then by name.
pub fn agents(state: &AppState) -> Vec<DeskAgent> {
    type Newest = (bool, Option<(u64, u64, u64, u64, u64, u64, u64)>);
    let needle = state.desk.agent_query.to_lowercase();
    let queue = QueueIndex::new(state);
    let mut by_name: BTreeMap<String, (DeskAgent, Newest)> = BTreeMap::new();
    for view in &state.items {
        let name = agent_of(state, view).unwrap_or_else(|| UNASSIGNED.to_string());
        if !name.to_lowercase().contains(&needle) {
            continue;
        }
        let live = view
            .item
            .as_ref()
            .is_some_and(|item| live_run(state, item).is_some());
        let newest = (live, view.last_ts.as_deref().and_then(ts_key));
        let entry = by_name.entry(name.clone()).or_insert_with(|| {
            (
                DeskAgent {
                    name,
                    state: None,
                    item: None,
                    count: 0,
                },
                (false, None),
            )
        });
        entry.0.count += 1;
        if entry.0.item.is_none() || newest > entry.1 {
            entry.0.item = view.item.clone();
            entry.0.state = state_with(state, &queue, view);
            entry.1 = newest;
        }
    }
    let mut agents: Vec<_> = by_name.into_values().collect();
    agents.sort_by_key(|(_, (live, _))| !live);
    agents.into_iter().map(|(agent, _)| agent).collect()
}

/// Building / verifying / queued counts for the sidebar footer.
pub fn counts(state: &AppState) -> (u32, u32, u32) {
    let queue = QueueIndex::new(state);
    let mut counts = (0, 0, 0);
    for view in &state.items {
        match state_with(state, &queue, view) {
            Some(ItemState::Building) => counts.0 += 1,
            Some(ItemState::Verifying) => counts.1 += 1,
            Some(ItemState::Queued) => counts.2 += 1,
            _ => {}
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{update, Msg};

    fn item(issue: u64) -> ItemRef {
        ItemRef {
            owner: "o".into(),
            repo: "r".into(),
            issue,
        }
    }

    fn view(issue: u64, state: ItemState, ts: &str) -> ItemView {
        ItemView {
            item: Some(item(issue)),
            state: Some(state),
            last_ts: Some(ts.into()),
            ..Default::default()
        }
    }

    /// 2026-12-24T12:00:00Z.
    const NOW: u64 = 1_798_113_600;

    fn desk_state() -> AppState {
        let mut state = AppState {
            now: NOW,
            items: vec![
                view(1, ItemState::Building, "2026-12-24T11:59:00Z"),
                view(2, ItemState::Building, "2026-12-12T09:00:00Z"),
                view(3, ItemState::Queued, "2026-12-24T11:00:00Z"),
                view(4, ItemState::Queued, "2026-12-24T11:30:00Z"),
                view(5, ItemState::Merged, "2026-12-24T10:00:00Z"),
            ],
            ..AppState::default()
        };
        state.desk.daemon = Some(DaemonSnapshot {
            live: vec![LiveRun {
                item: item(1),
                run: 9,
                started: NOW - 192,
                agent: Some("qwen4".into()),
            }],
            queue: vec![item(4)],
        });
        state
    }

    fn send(state: &mut AppState, msg: DeskMsg) {
        assert!(update(state, Msg::Desk(msg)).is_empty());
    }

    fn issues_of(rows: &[DeskRow]) -> Vec<u64> {
        rows.iter().map(|row| row.item.issue).collect()
    }

    #[test]
    fn the_issue_agent_decides_what_runs_and_waits_now() {
        let state = desk_state();
        let now: Vec<_> = state.items.iter().map(|v| state_now(&state, v)).collect();
        assert_eq!(
            now,
            vec![
                Some(ItemState::Building),
                Some(ItemState::Interrupted), // no such run, quiet for days
                Some(ItemState::Seen),        // left the queue
                Some(ItemState::Queued),
                Some(ItemState::Merged),
            ]
        );
        assert_eq!(counts(&state), (1, 0, 1));
        assert_eq!(queue_position(&state, &item(4)), Some(1));
    }

    #[test]
    fn without_the_issue_agent_the_trace_decides() {
        let mut state = desk_state();
        state.desk.daemon = None;
        assert_eq!(
            state_now(&state, &state.items[1]),
            Some(ItemState::Building)
        );
    }

    #[test]
    fn an_issue_that_is_no_longer_open_reads_closed() {
        let mut state = desk_state();
        send(
            &mut state,
            DeskMsg::IssuesLoaded {
                repo: "o/r".into(),
                result: Ok(vec![IssueFacts {
                    number: 1,
                    title: "Fix the gate".into(),
                    labels: vec![],
                }]),
            },
        );
        assert_eq!(state_now(&state, &state.items[2]), Some(ItemState::Closed));
        assert_eq!(title(&state, Some(&item(1))), "Fix the gate");
        assert_eq!(title(&state, Some(&item(3))), "Work item #3");
    }

    #[test]
    fn rows_put_moving_work_first_and_time_the_live_run() {
        let state = desk_state();
        let rows = rows(&state);
        assert_eq!(issues_of(&rows), vec![1, 4, 2, 3, 5]);
        assert_eq!(rows[0].elapsed.as_deref(), Some("03:12"));
    }

    #[test]
    fn stage_agent_and_search_narrow_the_rows() {
        let mut state = desk_state();
        send(&mut state, DeskMsg::CycleStage);
        assert_eq!(state.desk.stage, StageFilter::NotStarted);
        assert_eq!(issues_of(&rows(&state)), vec![3]);
        state.desk.stage = StageFilter::All;

        send(&mut state, DeskMsg::ToggleAgent("qwen4".into()));
        assert_eq!(issues_of(&rows(&state)), vec![1]);
        send(&mut state, DeskMsg::ToggleAgent("qwen4".into()));
        assert_eq!(rows(&state).len(), 5);

        update(&mut state, Msg::SetQuery("r#5 merged".into()));
        assert_eq!(issues_of(&rows(&state)), vec![5]);
    }

    #[test]
    fn every_stage_is_reachable_and_the_chip_comes_back_round() {
        let mut stage = StageFilter::All;
        for _ in 0..StageFilter::ORDER.len() {
            stage = stage.next();
        }
        assert_eq!(stage, StageFilter::All);
    }

    #[test]
    fn agents_group_items_and_lead_with_the_live_one() {
        let mut state = desk_state();
        let found = agents(&state);
        assert_eq!(found[0].name, "qwen4");
        assert_eq!(found[0].item, Some(item(1)));
        assert_eq!((found[1].name.as_str(), found[1].count), (UNASSIGNED, 4));
        send(&mut state, DeskMsg::SetAgentQuery("QWEN".into()));
        assert_eq!(agents(&state).len(), 1);
    }

    #[test]
    fn the_feed_is_healthy_only_while_passes_succeed() {
        let mut state = desk_state();
        assert_eq!(feed_status(&state).healthy, None);
        send(
            &mut state,
            DeskMsg::IngestFinished {
                at: NOW - 5,
                result: Ok(()),
            },
        );
        assert_eq!(
            feed_status(&state),
            FeedStatus {
                healthy: Some(true),
                age: Some(5)
            }
        );
        state.now += FEED_STALE_SECONDS;
        assert_eq!(feed_status(&state).healthy, Some(false));
        state.now = NOW;
        send(
            &mut state,
            DeskMsg::IngestFinished {
                at: NOW,
                result: Err("no spiral".into()),
            },
        );
        assert_eq!(feed_status(&state).healthy, Some(false));
        assert!(state.toast.is_some());
    }

    #[test]
    fn the_inspector_follows_the_selection() {
        let mut state = desk_state();
        assert!(inspector(&state).is_none());
        update(&mut state, Msg::Select(item(4)));
        let Some(view) = inspector(&state) else {
            panic!("an inspector for the selected item")
        };
        assert_eq!(view.state, Some(ItemState::Queued));
        assert!(view.details.contains(&("Queue place", Some("1".into()))));
        assert_eq!(view.elapsed, None);
    }

    fn click(state: &mut AppState, msg: DeskMsg) -> Vec<Effect> {
        update(state, Msg::Desk(msg))
    }

    #[test]
    fn assign_labels_or_moves_and_refuses_what_cannot_run() {
        let mut state = desk_state();
        assert!(click(&mut state, DeskMsg::Assign).is_empty());
        assert!(state.toast.is_some());

        state.selected = Some(item(3));
        let sent = click(&mut state, DeskMsg::Assign);
        assert_eq!(sent, vec![Effect::Desk(DeskEffect::Assign(item(3)))]);
        // A second click while the first is on its way does nothing.
        assert_eq!(assign_label(&state), "Working…");
        assert!(click(&mut state, DeskMsg::Assign).is_empty());
        let done = DeskMsg::ActionFinished {
            item: item(3),
            result: Ok("done".into()),
        };
        send(&mut state, done);
        assert_eq!(state.toast.as_ref().map(|t| t.ok), Some(true));
        assert_eq!(assign_label(&state), "+ Assign");

        // Running, first in the queue, or closed: nothing to do.
        for issue in [1, 4] {
            state.selected = Some(item(issue));
            assert!(click(&mut state, DeskMsg::Assign).is_empty());
        }
        state.desk.issues.insert("o/r".into(), BTreeMap::new());
        state.selected = Some(item(3));
        assert!(click(&mut state, DeskMsg::Assign).is_empty());

        if let Some(daemon) = &mut state.desk.daemon {
            daemon.queue = vec![item(4), item(3)];
        }
        state.desk.issues.clear();
        assert_eq!(assign_label(&state), "Run next");
        let sent = click(&mut state, DeskMsg::Assign);
        assert_eq!(sent, vec![Effect::Desk(DeskEffect::RunNext(item(3)))]);
    }

    #[test]
    fn stop_takes_two_clicks_in_time() {
        let mut state = desk_state();
        state.selected = Some(item(4));
        assert!(click(&mut state, DeskMsg::Stop).is_empty());
        assert!(state.desk.stop_armed.is_none());

        state.selected = Some(item(1));
        assert!(click(&mut state, DeskMsg::Stop).is_empty());
        state.now += STOP_CONFIRM_SECONDS + 1;
        // Too late: this click arms again.
        assert!(click(&mut state, DeskMsg::Stop).is_empty());
        let words = inspector(&state).and_then(|view| view.stop);
        assert_eq!(words, Some("Click again to stop"));
        let sent = click(&mut state, DeskMsg::Stop);
        let stop = DeskEffect::Stop {
            item: item(1),
            run: 9,
        };
        assert_eq!(sent, vec![Effect::Desk(stop)]);
    }

    #[test]
    fn the_log_follows_the_selection_one_read_at_a_time() {
        let mut state = desk_state();
        assert!(click(&mut state, DeskMsg::Follow).is_empty());
        state.selected = Some(item(1));
        let read = |issue, file: &str, next| {
            vec![Effect::Desk(DeskEffect::ReadLog {
                item: item(issue),
                file: file.into(),
                next,
            })]
        };
        assert_eq!(click(&mut state, DeskMsg::Follow), read(1, "", 0));
        assert!(click(&mut state, DeskMsg::Follow).is_empty());
        send(&mut state, DeskMsg::TogglePane(Pane::Conversation));
        assert_eq!(pane(&state).map(|p| p.empty), Some("Reading the run log…"));
        let chunk = LogChunk {
            file: "a.log".into(),
            next: 40,
            lines: vec!["worktree /w/issue-1-5".into()],
            ..LogChunk::default()
        };
        let answer = |issue, chunk| DeskMsg::LogRead {
            item: item(issue),
            chunk,
        };
        send(&mut state, answer(1, Some(chunk.clone())));
        let cards = pane(&state).map(|p| p.cards).unwrap_or_default();
        assert_eq!(cards[0].meta, "building · 03:12");
        let details = inspector(&state).map(|v| v.details).unwrap_or_default();
        assert!(details.contains(&("Worktree", Some("issue-1-5".into()))));
        let next = click(&mut state, DeskMsg::Follow);
        assert_eq!(next[..1], read(1, "a.log", 40));

        // A new selection starts over; the old answer is not its log.
        state.selected = Some(item(4));
        assert_eq!(click(&mut state, DeskMsg::Follow), read(4, "", 0));
        send(&mut state, answer(1, Some(chunk)));
        send(&mut state, answer(4, None));
        assert_eq!(
            pane(&state).map(|p| p.empty),
            Some("No run log for this item")
        );
        state.selected = None;
        click(&mut state, DeskMsg::Follow);
        assert!(state.desk.pane.is_none());
    }

    #[test]
    fn a_diff_is_read_when_open_or_live_and_keeps_its_place() {
        let mut state = desk_state();
        let reads = |effects: Vec<Effect>| -> Vec<(Option<String>, Option<u64>)> {
            effects
                .into_iter()
                .filter_map(|effect| match effect {
                    Effect::Desk(DeskEffect::ReadChange { worktree, pull, .. }) => {
                        Some((worktree, pull))
                    }
                    _ => None,
                })
                .collect()
        };
        // Nothing runs on it and no diff is open: GitHub is not asked.
        state.items[4].pr = Some(12);
        state.selected = Some(item(5));
        assert!(reads(click(&mut state, DeskMsg::Follow)).is_empty());
        send(&mut state, DeskMsg::TogglePane(Pane::Diff));
        assert_eq!(
            reads(click(&mut state, DeskMsg::Follow)),
            [(None, Some(12))]
        );
        assert!(reads(click(&mut state, DeskMsg::Follow)).is_empty());
        let diff = "diff --git a/x b/x\n@@ -1 +1 @@\n+a\n";
        let answer = |issue| DeskMsg::ChangeRead {
            item: item(issue),
            result: Ok(Some(Change::new(Some("fix".into()), None, diff))),
        };
        send(&mut state, answer(5));
        let first = pane(&state);
        assert_eq!(
            first.as_ref().map(|p| p.subtitle.as_str()),
            Some("+1 -0 · 1 file")
        );
        state.now += REVIEW_EVERY_SECONDS;
        assert_eq!(reads(click(&mut state, DeskMsg::Follow)).len(), 1);
        send(&mut state, answer(5));
        assert_eq!(pane(&state), first);
        let url = click(&mut state, DeskMsg::OpenOnGitHub);
        let wanted = "https://github.com/o/r/pull/12".to_string();
        assert_eq!(url, vec![Effect::OpenUrl(wanted)]);

        // A live run is read from its worktree, open or not.
        send(&mut state, DeskMsg::ClosePane);
        state.selected = Some(item(1));
        assert!(reads(click(&mut state, DeskMsg::Follow)).is_empty());
        state.desk.follow.log.worktree = Some("/w/1".into());
        assert_eq!(
            reads(click(&mut state, DeskMsg::Follow)),
            [(Some("/w/1".into()), None)]
        );
        send(&mut state, answer(5));
        assert!(state.desk.review.change.is_none());
    }

    #[test]
    fn durations_read_like_the_frame() {
        assert_eq!(duration(107), "01:47");
        assert_eq!(duration(3900), "1h05");
    }
}
