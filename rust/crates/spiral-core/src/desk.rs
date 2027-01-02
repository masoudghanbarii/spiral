//! The Fleet desk: the pure state and view models behind the GPUI Fleet
//! screen. The shell sends [`DeskMsg`]s and paints what [`rows`],
//! [`agents`] and [`feed_status`] return; every filter, sort and grouping
//! decision is made here (AGENTS.md, "Crate layout").
//!
//! The trace store is history. What runs *now* and what waits *now* is the
//! issue agent's own registry and queue ([`DaemonSnapshot`]), so a run the
//! trace never saw finish does not read as "building" forever.

use crate::quota_hold::PauseState;
use std::collections::{BTreeMap, BTreeSet};

use crate::app::{relative_time, AppState, Effect, Toast};
use crate::scorecard::rfc3339_utc_to_epoch;
use crate::span::{ts_key, ItemRef};
use crate::state::{ItemState, ItemView, RunChild};

/// An ingest pass older than this no longer counts as a live feed.
pub const FEED_STALE_SECONDS: u64 = 60;

/// A traced run the issue agent does not know, quiet for this long, has
/// stopped. The agent traces a running job at least every ten minutes.
pub const RUN_QUIET_SECONDS: u64 = 900;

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
        Some(ItemState::Queued | ItemState::Resuming | ItemState::Continued) => StageFilter::Queued,
        Some(ItemState::Planning | ItemState::Building | ItemState::Settling) => {
            StageFilter::Building
        }
        Some(ItemState::Verifying) => StageFilter::Verifying,
        Some(
            ItemState::ReviewPending
            | ItemState::Partial
            | ItemState::AwaitingInput
            | ItemState::Blocked,
        ) => StageFilter::Review,
        Some(
            ItemState::Failed
            | ItemState::Parked
            | ItemState::RolledBack
            | ItemState::Interrupted
            | ItemState::Stopped
            | ItemState::Cancelled,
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

/// The order of the stages inside one [`ActivityTier`] in the stage sort.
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
    /// Archived work items are listed too (issue #5180); hidden by default.
    pub show_archived: bool,
    /// Only this agent's items; `None` shows every agent.
    pub agent: Option<String>,
    /// The work items whose run drill-down is open (issue #1545), keyed
    /// by item - the list re-orders between ingests, so indices are no
    /// key, and the full item ref keeps two repos' issue numbers apart.
    pub expanded: BTreeSet<ItemRef>,
    /// The Projects sidebar's search text.
    pub project_query: String,
    /// The projects a click opened or closed, by `owner/repo`.
    pub open_projects: BTreeMap<String, bool>,
    /// The projects with a folder on this machine, by `owner/repo`.
    pub folders: BTreeMap<String, crate::projects::ProjectFolder>,
    /// The project new sessions start in, as `folders` names it.
    pub place: Option<String>,
    /// The project of the first folder added.
    pub home: Option<String>,
    /// `folders` has been read. Until then nobody knows what is missing.
    pub folders_read: bool,
    /// The window's own conversations and Terminals.
    pub own: Vec<crate::projects::OwnSession>,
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
    /// Show or hide the archived work items (issue #5180).
    ToggleArchived,
    /// Filter to one agent; the same agent again clears the filter.
    ToggleAgent(String),
    /// Open or close one item's run drill-down (issue #1545).
    ToggleExpanded(ItemRef),
    SetProjectQuery(String),
    /// Open or close one project of the sidebar.
    ToggleProject(String),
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
        DeskMsg::ToggleArchived => state.desk.show_archived = !state.desk.show_archived,
        DeskMsg::ToggleAgent(agent) => {
            state.desk.agent = if state.desk.agent.as_ref() == Some(&agent) {
                None
            } else {
                Some(agent)
            };
        }
        DeskMsg::ToggleExpanded(item) => {
            if !state.desk.expanded.insert(item.clone()) {
                state.desk.expanded.remove(&item);
            }
        }
        DeskMsg::SetProjectQuery(query) => state.desk.project_query = query,
        DeskMsg::ToggleProject(key) => {
            let open = crate::projects::projects(state)
                .iter()
                .any(|project| project.key == key && project.open);
            state.desk.open_projects.insert(key, !open);
        }
    }
    Vec::new()
}

fn warn(state: &mut AppState, text: String) {
    state.toast = Some(Toast {
        ok: false,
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

pub(crate) fn repo_of(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

/// The issue's facts, when its repository was read and it is open.
pub fn issue_facts<'a>(state: &'a AppState, item: &ItemRef) -> Option<&'a IssueFacts> {
    state.desk.issues.get(&repo_of(item))?.get(&item.issue)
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

/// Whether an item shown as `state` waits out a usage limit, which reads
/// otherwise than a question waiting for the operator (issue #5279). A
/// pause that needs the operator's confirmation is such a question.
pub fn usage_limited(state: Option<ItemState>, view: &ItemView) -> bool {
    state == Some(ItemState::Blocked)
        && view
            .quota_pause
            .as_ref()
            .is_some_and(|pause| pause.state != PauseState::AwaitingConfirmation)
}

/// How much an item needs watching (issue #4877), most urgent first: the
/// fleet list's primary sort key and the `activity_tier` of the JSON API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityTier {
    Running,
    AwaitingApproval,
    AwaitingInput,
    Idle,
    Terminal,
}

/// The tier of a state. Exhaustive: a new state has to pick one.
fn tier_of(state: ItemState) -> ActivityTier {
    match state {
        ItemState::Planning | ItemState::Building | ItemState::Verifying | ItemState::Settling => {
            ActivityTier::Running
        }
        ItemState::ReviewPending => ActivityTier::AwaitingApproval,
        ItemState::AwaitingInput => ActivityTier::AwaitingInput,
        ItemState::Seen
        | ItemState::Queued
        | ItemState::Resuming
        | ItemState::Continued
        | ItemState::Blocked
        | ItemState::Partial
        | ItemState::Failed
        | ItemState::Parked
        | ItemState::Interrupted
        | ItemState::Stopped
        | ItemState::Cancelled => ActivityTier::Idle,
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered
        | ItemState::RolledBack
        | ItemState::Archived => ActivityTier::Terminal,
    }
}

/// An item's activity tier (issue #4877). A usage limit waits on the clock,
/// not on a person, so it is idle; so is an item with no state yet.
pub fn activity_tier(state: Option<ItemState>, view: &ItemView) -> ActivityTier {
    match state {
        Some(state) if !usage_limited(Some(state), view) => tier_of(state),
        _ => ActivityTier::Idle,
    }
}

/// What a row says while its item sits out a usage limit (issue #4861):
/// when it moves next, in UTC, and the limit's marker. `None` for every
/// other item.
pub fn wait_line(state: Option<ItemState>, view: &ItemView) -> Option<String> {
    if !matches!(state, Some(ItemState::AwaitingInput | ItemState::Blocked)) {
        return None;
    }
    let pause = view.quota_pause.as_ref()?;
    let (lead, at) = match pause.state {
        PauseState::UntilReset => ("resets", &pause.next_attempt_at),
        PauseState::NoReset => ("next try", &pause.next_attempt_at),
        PauseState::AwaitingConfirmation => ("confirm by", &pause.deadline),
    };
    let when = ts_key(at).map(|(_, month, day, hour, minute, ..)| {
        format!("{lead} {month:02}-{day:02} {hour:02}:{minute:02} UTC")
    });
    let unnamed = (pause.state == PauseState::NoReset).then(|| "no reset time".to_string());
    let reason = (!pause.reason.is_empty()).then(|| pause.reason.clone());
    let parts: Vec<String> = [when, unnamed, reason].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The words an item's status reads as, on every surface.
pub fn status_name(state: Option<ItemState>, usage_limit: bool) -> Option<String> {
    if usage_limit {
        return Some("usage limit".to_string());
    }
    state.map(|state| state.as_name().replace('_', " "))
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
    /// Waiting out a usage limit ([`usage_limited`]).
    pub usage_limit: bool,
    /// Why the item waits and until when ([`wait_line`]).
    pub wait: Option<String>,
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

/// Whether the lists leave an item out for being archived (issue #5180).
/// One with a live run never leaves: work under way stays in sight.
pub(crate) fn shelved(state: &AppState, view: &ItemView) -> bool {
    let running = view
        .item
        .as_ref()
        .is_some_and(|item| live_run(state, item).is_some());
    view.archived && !state.desk.show_archived && !running
}

/// The Work items list: filtered by stage, agent and search, then sorted.
pub fn rows(state: &AppState) -> Vec<DeskRow> {
    listed(state, &state.filter.query, true)
}

/// A query that names one work item exactly (issue #5177): `12`, `#12`,
/// `repo#12`, `owner/repo#12`, or a GitHub issue or pull request link.
struct Lookup<'a> {
    owner: Option<&'a str>,
    repo: Option<&'a str>,
    number: u64,
    pull: bool,
}

impl<'a> Lookup<'a> {
    /// `None` for free text. `query` is already lowercase.
    fn parse(query: &'a str) -> Option<Self> {
        let query = query.trim();
        let bare = |number, owner, repo| Lookup {
            owner,
            repo,
            number,
            pull: false,
        };
        let digits = query.strip_prefix('#').unwrap_or(query);
        if let Ok(number) = digits.parse() {
            return Some(bare(number, None, None));
        }
        if let Some((slug, number)) = query.split_once('#') {
            // The palette's labels drop the owner: `repo#12`.
            let (owner, repo) = match slug.split_once('/') {
                Some((owner, repo)) => (Some(owner), repo),
                None => (None, slug),
            };
            let full = format!("{}/{repo}#{number}", owner.unwrap_or("o"));
            if ItemRef::parse(&full).is_ok() {
                return Some(bare(number.parse().ok()?, owner, Some(repo)));
            }
        }
        let link = query
            .strip_prefix("https://")
            .or_else(|| query.strip_prefix("http://"))
            .unwrap_or(query);
        let path = link.strip_prefix("github.com/")?;
        let mut parts = path.split(['?', '#']).next()?.split('/');
        let (owner, repo) = (parts.next()?, parts.next()?);
        let pull = match parts.next()? {
            "issues" => false,
            "pull" => true,
            _ => return None,
        };
        Some(Lookup {
            owner: Some(owner),
            repo: Some(repo),
            number: parts.next()?.parse().ok()?,
            pull,
        })
    }

    fn names(&self, view: &ItemView, item: &ItemRef) -> bool {
        let here = self
            .owner
            .is_none_or(|owner| item.owner.eq_ignore_ascii_case(owner))
            && self
                .repo
                .is_none_or(|repo| item.repo.eq_ignore_ascii_case(repo));
        here && (item.issue == self.number || (self.pull && view.pr == Some(self.number)))
    }
}

/// Every work item `query` names, whatever narrows the list: what the
/// command palette jumps to.
pub fn search(state: &AppState, query: &str) -> Vec<DeskRow> {
    listed(state, query, false)
}

fn listed(state: &AppState, query: &str, narrowed: bool) -> Vec<DeskRow> {
    let query = query.to_lowercase();
    // An exact reference never falls back to a text match: a miss is an
    // empty list, not some other item.
    let lookup = Lookup::parse(&query);
    let terms: Vec<String> = query.split_whitespace().map(str::to_string).collect();
    let queue = QueueIndex::new(state);
    let mut found: Vec<(&ItemView, DeskRow)> = Vec::new();
    for view in &state.items {
        let Some(item) = &view.item else { continue };
        let now = state_with(state, &queue, view);
        if narrowed && (shelved(state, view) || !state.desk.stage.matches(now)) {
            continue;
        }
        let agent = agent_of(state, view);
        if let Some(wanted) = state.desk.agent.as_ref().filter(|_| narrowed) {
            if agent.as_deref().unwrap_or(UNASSIGNED) != wanted {
                continue;
            }
        }
        let title = title(state, Some(item));
        let usage_limit = usage_limited(now, view);
        if let Some(lookup) = &lookup {
            if !lookup.names(view, item) {
                continue;
            }
        } else if !terms.is_empty() {
            let text = format!(
                "{title} {item} {} {}",
                agent.as_deref().unwrap_or(""),
                status_name(now, usage_limit).unwrap_or_default()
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
                usage_limit,
                wait: wait_line(now, view),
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
                    activity_tier(row.state, view),
                    stage_rank(stage_of(row.state)),
                    place.get(&row.item).copied().unwrap_or(usize::MAX),
                    std::cmp::Reverse(recent(view)),
                    row.item.clone(),
                )
            });
        }
        SortBy::Recent => found.sort_by_cached_key(|(view, _)| std::cmp::Reverse(recent(view))),
        SortBy::Newest => found.sort_by_cached_key(|(_, row)| std::cmp::Reverse(row.item.issue)),
    }
    found.into_iter().map(|(_, row)| row).collect()
}

/// `next` in the order `shown` holds (issue #5110): a row still listed
/// keeps its place and takes its new words, a gone one leaves, and a new
/// one joins at the end.
pub fn hold_order(shown: &[DeskRow], mut next: Vec<DeskRow>) -> Vec<DeskRow> {
    let place: BTreeMap<&ItemRef, usize> = shown
        .iter()
        .enumerate()
        .map(|(at, row)| (&row.item, at))
        .collect();
    // A stable sort: new rows keep the order they arrived in.
    next.sort_by_key(|row| place.get(&row.item).copied().unwrap_or(usize::MAX));
    next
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
    pub usage_limit: bool,
    pub elapsed: Option<String>,
    /// When each lifecycle stage was reached, from "Queued" on. Empty until
    /// the feed tells it.
    pub reached: Vec<String>,
    pub agent: Option<String>,
    /// The Details rows, in order. `None` paints the frame's dash.
    pub details: Vec<(&'static str, Option<String>)>,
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
    // The frame's rows first; the facts it does not draw follow only when
    // there is something to say.
    let mut details = vec![
        ("Issue", Some(format!("{}#{}", item.repo, item.issue))),
        ("Agent", agent.clone()),
        ("Branch", None),
        ("Worktree", None),
        ("Diff", None),
        ("Stream", None),
        ("Tokens", None),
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
    also("Wait", wait_line(state_now(state, view), view));
    also("Pull request", view.pr.map(|pr| format!("#{pr}")));
    also(
        "Head",
        view.head_sha
            .as_deref()
            .map(|sha| sha.chars().take(10).collect()),
    );
    Some(InspectorView {
        title: title(state, Some(&item)),
        state: state_now(state, view),
        usage_limit: usage_limited(state_now(state, view), view),
        elapsed: live.map(|run| duration(state.now.saturating_sub(run.started))),
        reached: Vec::new(),
        agent,
        details,
        item,
    })
}

/// An agent, its newest item and how many it has.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskAgent {
    pub name: String,
    pub state: Option<ItemState>,
    pub usage_limit: bool,
    pub item: Option<ItemRef>,
    pub count: usize,
}

/// Every agent with items, live ones first, then by name.
pub fn agents(state: &AppState) -> Vec<DeskAgent> {
    type Newest = (bool, Option<(u64, u64, u64, u64, u64, u64, u64)>);
    let queue = QueueIndex::new(state);
    let mut by_name: BTreeMap<String, (DeskAgent, Newest)> = BTreeMap::new();
    for view in state.items.iter().filter(|view| !shelved(state, view)) {
        let name = agent_of(state, view).unwrap_or_else(|| UNASSIGNED.to_string());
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
                    usage_limit: false,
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
            entry.0.usage_limit = usage_limited(entry.0.state, view);
            entry.1 = newest;
        }
    }
    let mut agents: Vec<_> = by_name.into_values().collect();
    agents.sort_by_key(|(_, (live, _))| !live);
    agents.into_iter().map(|(agent, _)| agent).collect()
}

/// One row of the Fleet screen: an agent and what it is on.
#[derive(Debug, Clone, PartialEq)]
pub struct OverviewRow {
    pub agent: DeskAgent,
    /// The title of its newest item.
    pub title: Option<String>,
    /// What there is to know beside the item.
    pub note: Option<String>,
    /// `building 03:12`; `idle` once its item is settled.
    pub status: String,
}

/// The Fleet screen: how much is in each stage, and every agent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Overview {
    pub building: usize,
    pub verifying: usize,
    pub queued: usize,
    /// Merged since midnight, UTC.
    pub merged_today: usize,
    pub parked: usize,
    pub rows: Vec<OverviewRow>,
}

pub fn overview(state: &AppState) -> Overview {
    const DAY: u64 = 86_400;
    let queue = QueueIndex::new(state);
    let mut overview = Overview::default();
    for view in &state.items {
        match state_with(state, &queue, view) {
            Some(ItemState::Building) => overview.building += 1,
            Some(ItemState::Verifying) => overview.verifying += 1,
            Some(ItemState::Queued) => overview.queued += 1,
            Some(ItemState::Parked) => overview.parked += 1,
            Some(ItemState::Merged) => {
                let at = view.last_ts.as_deref().and_then(rfc3339_utc_to_epoch);
                if at.is_some_and(|at| at as u64 / DAY == state.now / DAY) {
                    overview.merged_today += 1;
                }
            }
            _ => {}
        }
    }
    overview.rows = agents(state)
        .into_iter()
        .map(|agent| {
            let item = agent.item.as_ref();
            let last = item.and_then(|item| {
                let view = state.items.iter().find(|v| v.item.as_ref() == Some(item))?;
                Some(relative_time(Some(view.last_ts.as_deref()?), state.now))
            });
            let name = status_name(agent.state, agent.usage_limit);
            let settled = matches!(
                agent.state,
                None | Some(
                    ItemState::Merged
                        | ItemState::Released
                        | ItemState::Live
                        | ItemState::Closed
                        | ItemState::Answered
                        | ItemState::Archived
                )
            );
            let note = match (agent.state, &name) {
                (Some(ItemState::Parked), _) => Some("needs a decision".to_string()),
                (Some(ItemState::Queued), _) => item
                    .and_then(|item| queue_position(state, item))
                    .map(|at| format!("place {at} in the queue")),
                (Some(_), Some(name)) if settled => last.map(|ago| format!("{name} {ago}")),
                _ => None,
            };
            let elapsed = item
                .and_then(|item| live_run(state, item))
                .map(|run| duration(state.now.saturating_sub(run.started)));
            let status = match (settled, name, elapsed) {
                (false, Some(name), Some(elapsed)) => format!("{name} {elapsed}"),
                (false, Some(name), None) => name,
                _ => "idle".to_string(),
            };
            OverviewRow {
                title: item.map(|item| title(state, Some(item))),
                note,
                status,
                agent,
            }
        })
        .collect();
    overview
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{update, Msg};

    /// Issue #5180: an archived item leaves the list, the sidebar and the
    /// agents until asked for; a search still finds it.
    #[test]
    fn an_archived_item_shows_only_when_asked_for() {
        let mut state = AppState::default();
        let mut shelved = view(1, ItemState::Archived, "2026-12-01T00:00:00Z");
        shelved.archived = true;
        shelved.agent = Some("agent".into());
        state.items = vec![shelved];
        let seen = |state: &AppState| {
            let sidebar = crate::projects::projects(state);
            let sessions: usize = sidebar.iter().map(|project| project.sessions.len()).sum();
            (rows(state).len(), agents(state).len(), sessions)
        };
        assert_eq!(seen(&state), (0, 0, 0));
        assert_eq!(search(&state, "#1").len(), 1);
        fold(&mut state, DeskMsg::ToggleArchived);
        assert_eq!(seen(&state), (1, 1, 1));
        fold(&mut state, DeskMsg::ToggleArchived);
        state.desk.daemon = Some(DaemonSnapshot {
            live: vec![LiveRun {
                item: item(1),
                run: 1,
                started: 0,
                agent: None,
            }],
            ..DaemonSnapshot::default()
        });
        assert_eq!(seen(&state), (1, 1, 1), "a live run stays in sight");
    }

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
        let counted = overview(&state);
        assert_eq!(
            (counted.building, counted.verifying, counted.queued),
            (1, 0, 1)
        );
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

    /// Issue #4877: the tier sorts before the stage and the clock, a usage
    /// limit is not a question, and ties always come out the same way.
    #[test]
    fn rows_rank_by_activity_tier_before_stage_and_time() {
        let mut state = desk_state();
        state.desk.daemon = None;
        let ts = "2026-12-24T09:00:00Z";
        let later = "2026-12-24T11:59:00Z";
        state.items = vec![
            view(1, ItemState::Merged, later),
            view(2, ItemState::RolledBack, later),
            view(3, ItemState::Closed, later),
            paused(4),
            view(5, ItemState::Queued, later),
            view(6, ItemState::AwaitingInput, later),
            view(7, ItemState::ReviewPending, ts),
            view(8, ItemState::Building, ts),
            view(10, ItemState::Failed, ts),
            view(9, ItemState::Failed, ts),
        ];
        let ranked = issues_of(&rows(&state));
        assert_eq!(ranked, [8, 7, 6, 4, 5, 9, 10, 2, 1, 3]);
        state.items.reverse();
        assert_eq!(issues_of(&rows(&state)), ranked);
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
        let state = desk_state();
        let found = agents(&state);
        assert_eq!(found[0].name, "qwen4");
        assert_eq!(found[0].item, Some(item(1)));
        assert_eq!((found[1].name.as_str(), found[1].count), (UNASSIGNED, 4));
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

    #[test]
    fn durations_read_like_the_frame() {
        assert_eq!(duration(107), "01:47");
        assert_eq!(duration(3900), "1h05");
    }

    #[test]
    fn the_overview_counts_stages_and_calls_settled_agents_idle() {
        let mut state = AppState {
            now: rfc3339_utc_to_epoch("2026-12-25T12:00:00Z").unwrap_or(0.0) as u64,
            ..AppState::default()
        };
        let by = |agent: &str, view: ItemView| ItemView {
            agent: Some(agent.into()),
            ..view
        };
        state.items = vec![
            by("a", view(1, ItemState::Building, "2026-12-25T11:59:00Z")),
            by("b", view(2, ItemState::Merged, "2026-12-25T10:00:00Z")),
            by("b", view(3, ItemState::Merged, "2026-12-24T10:00:00Z")),
            by("c", view(4, ItemState::Parked, "2026-12-25T09:00:00Z")),
        ];
        let overview = overview(&state);
        assert_eq!(
            (overview.building, overview.merged_today, overview.parked),
            (1, 1, 1)
        );
        let said: Vec<_> = overview
            .rows
            .iter()
            .map(|row| {
                (
                    row.agent.name.as_str(),
                    row.status.as_str(),
                    row.note.is_some(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("a", "building", false),
                ("b", "idle", true),
                ("c", "parked", true)
            ]
        );
    }

    fn paused(issue: u64) -> ItemView {
        ItemView {
            quota_pause: Some(crate::quota_hold::QuotaPause {
                token: "t".into(),
                run: 1,
                state: PauseState::NoReset,
                reason: "usage_limit_reached".into(),
                reset_at: None,
                next_attempt_at: "2026-12-24T13:00:00Z".into(),
                deadline: "2026-12-25T12:00:00Z".into(),
                held: 0,
            }),
            ..view(issue, ItemState::Blocked, "2026-12-24T11:00:00Z")
        }
    }

    /// Issue #5279: a limit pause is not a question for the operator, and
    /// opening the item does not turn it back into one.
    #[test]
    fn a_usage_limit_pause_reads_as_one_before_and_after_opening() {
        let mut state = desk_state();
        state.items = vec![
            paused(6),
            view(7, ItemState::AwaitingInput, "2026-12-24T11:00:00Z"),
        ];
        let words = |state: &AppState| {
            let mut rows: Vec<_> = rows(state)
                .into_iter()
                .map(|row| (row.item.issue, status_name(row.state, row.usage_limit)))
                .collect();
            rows.sort();
            rows
        };
        let expected = vec![
            (6, Some("usage limit".to_string())),
            (7, Some("awaiting input".to_string())),
        ];
        assert_eq!(words(&state), expected);
        state.selected = Some(item(6));
        assert_eq!(words(&state), expected);
        assert!(inspector(&state).is_some_and(|view| view.usage_limit));
        let found = search(&state, "usage limit");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].item, item(6));
    }

    /// Issue #4861: the row and the Inspector say when a paused item moves
    /// and why, from the folded pause; other items say nothing.
    #[test]
    fn a_waiting_item_says_when_it_moves_and_why() {
        let mut state = desk_state();
        state.items = vec![
            paused(6),
            view(7, ItemState::AwaitingInput, "2026-12-24T11:00:00Z"),
        ];
        state.selected = Some(item(6));
        let waits: Vec<_> = rows(&state)
            .into_iter()
            .filter_map(|row| Some((row.item.issue, row.wait?)))
            .collect();
        let said = "next try 12-24 13:00 UTC · no reset time · usage_limit_reached";
        assert_eq!(waits, [(6, said.to_string())]);
        assert!(inspector(&state)
            .is_some_and(|view| view.details.contains(&("Wait", Some(said.to_string())))));

        let mut held = paused(6);
        let lines = [PauseState::UntilReset, PauseState::AwaitingConfirmation].map(|kind| {
            if let Some(pause) = held.quota_pause.as_mut() {
                pause.state = kind;
            }
            wait_line(held.state, &held).unwrap_or_default()
        });
        assert_eq!(
            lines,
            [
                "resets 12-24 13:00 UTC · usage_limit_reached",
                "confirm by 12-25 12:00 UTC · usage_limit_reached",
            ]
        );
        // A run that moved again no longer waits, whatever the pause says.
        assert_eq!(wait_line(Some(ItemState::Building), &held), None);
    }

    #[test]
    fn a_pause_that_needs_confirmation_reads_as_awaiting_input() {
        let mut view = paused(6);
        if let Some(pause) = view.quota_pause.as_mut() {
            pause.state = PauseState::AwaitingConfirmation;
        }
        assert!(!usage_limited(view.state, &view));
    }

    #[test]
    fn search_reaches_items_the_list_is_narrowed_away_from() {
        let mut state = desk_state();
        state.items = vec![view(7, ItemState::Failed, "2026-12-24T11:00:00Z")];
        state.desk.agent = Some("nobody".into());
        state.filter.query = "no such words".into();
        assert!(rows(&state).is_empty());
        assert_eq!(search(&state, "failed").len(), 1);
    }

    #[test]
    fn a_number_or_link_names_exactly_that_item() {
        let mut state = desk_state();
        state.items = [1, 12, 112]
            .map(|issue| view(issue, ItemState::Failed, "2026-12-24T11:00:00Z"))
            .into();
        state.items[2].pr = Some(40);
        for query in [
            "12",
            " #12 ",
            "o/r#12",
            "R#12",
            "https://github.com/O/R/issues/12",
            "github.com/o/r/pull/12/files#diff",
        ] {
            assert_eq!(issues_of(&search(&state, query)), [12], "{query}");
        }
        assert_eq!(
            issues_of(&search(&state, "https://github.com/o/r/pull/40?w=1")),
            [112]
        );
        // A miss is empty, never the items whose text holds the digits.
        for query in [
            "2",
            "#40",
            "o/x#12",
            "x#12",
            "r#1120",
            "https://github.com/o/r/issues/40",
        ] {
            assert!(search(&state, query).is_empty(), "{query}");
        }
        // The list's filters still apply to the named item.
        state.filter.query = "#12".into();
        assert_eq!(issues_of(&rows(&state)), [12]);
        state.desk.agent = Some("nobody".into());
        assert!(rows(&state).is_empty());
    }
}
