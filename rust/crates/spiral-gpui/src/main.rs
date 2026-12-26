//! The Spiral GPUI shell: title bar, Fleet / Work items / Inspector, the
//! command palette, and a read-only background ingest of the trace store.

use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, FocusHandle, KeyDownEvent, MouseButton,
    SharedString, Task, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;
use spiral_core::run_diff::Change;
use spiral_core::run_log::{self, LogChunk, RunLog};
use spiral_core::state::fold_batch;
use spiral_exec::github::GhCli;

use spiral_gpui::desk::{self, DeskEffect, DeskFacts, DeskMsg, STOP_CONFIRM_SECONDS};
use spiral_gpui::shell::{
    command_palette, fleet_agents, fleet_counts, fleet_sidebar, inspector, palette_entries,
    pane_panel, title_bar, work_items_panel, DeskAction, DrilldownToggle, PaletteAction,
    PaletteCommand, Pane, PaneScroll, PaneView, TitleBarStatus, WorkItemRow,
};
use std::time::{Duration, SystemTime};

use spiral_core::span::ItemRef;
use spiral_gpui::notify::{self, NotificationPayload, Route};
use spiral_store::trace::spiral_home;

use spiral_gpui::theme::{
    ALPHA_GOLD_FOCUS_RING, BODY_SIZE, BORDER, FONT_MONO, FONT_UI, GOLD400, GROUND, ON_GOLD, TEXT,
};

/// How far one arrow key moves an open pane.
const SCROLL_STEP: f32 = 80.0;

/// How often an open diff, or a live run's, is read again.
const REVIEW_EVERY_SECONDS: u64 = 20;

/// The run log the window follows (issue #3783): the Inspector item's
/// newest log, read a chunk at a time.
#[derive(Default)]
struct Follow {
    item: Option<ItemRef>,
    /// A read is on its way; the next one waits for it.
    reading: bool,
    /// The first read ended: an empty log now means there is none.
    read: bool,
    log: RunLog,
}

/// What the Inspector item changed (issue #3787): its worktree while a run
/// works there, else its pull request, read whole every so often.
#[derive(Default)]
struct Review {
    item: Option<ItemRef>,
    /// A read is on its way; the next one waits for it.
    reading: bool,
    /// When the last read ended, in unix seconds.
    read: Option<u64>,
    /// What was last read; a failed read keeps it.
    change: Option<Change>,
    /// Counts the reads that changed something: a new list to paint.
    revision: u64,
}

struct Shell {
    healthy: Option<bool>,
    last_ingest: Option<String>,
    items: Vec<WorkItemRow>,
    /// What runs and what waits in the issue agent's own folder (issue
    /// #3783), read beside every trace ingest.
    facts: DeskFacts,
    /// Actions on their way: a second click is inert until one lands.
    pending: std::collections::BTreeSet<ItemRef>,
    /// The armed stop: (run, issue issue, click instant unix seconds).
    stop_armed: Option<(u64, u64, u64)>,
    /// The newest outcome of a desk action, said beside the Inspector.
    notice: Option<(bool, String)>,
    /// Drill-down expanded state (issue #1545), keyed by the full item
    /// ref — the list re-orders between ingests, so indices are no key,
    /// and the ref keeps two repos' equal issue numbers apart. A key
    /// with no row falls back to collapsed.
    expanded: std::collections::BTreeSet<ItemRef>,
    /// The row the Work items list highlights (issue #1517): the
    /// notification deep-link target, keyed by ref for the same reason
    /// as `expanded` — the list re-orders between ingests. `None` shows
    /// the first row, the pre-#1517 behaviour.
    selected: Option<ItemRef>,
    /// The payload this process was launched with (issue #1517), held
    /// until the first ingest lands — navigation needs the row list —
    /// then applied.
    pending_payload: Option<NotificationPayload>,
    /// The log the Inspector's item is followed through (issue #3783).
    follow: Follow,
    /// What the Inspector's item changed (issue #3787).
    review: Review,
    /// The pane shown in the Work items list's place, if any.
    open_pane: Option<Pane>,
    /// That pane, ready to paint.
    pane_view: Option<std::rc::Rc<PaneView>>,
    pane_scroll: PaneScroll,
    _ingest_task: Option<Task<()>>,
    fleet_focus: FocusHandle,
    work_focus: FocusHandle,
    inspector_focus: FocusHandle,
    root_focus: FocusHandle,
    focused_once: bool,
    palette_open: bool,
    palette_query: String,
    palette_selected: usize,
}

impl Shell {
    /// The shell the window paints. `payload` is the deep-link the
    /// process was launched with (issue #1517): held until the first
    /// ingest lands, then navigated. The single-instance marker and the
    /// forwarded-payload poll ride the ingest loop (issue #1517): the
    /// loop refreshes the marker and polls for forwarded payloads
    /// beside every read, so a running instance takes navigation from
    /// either launch shape without the shell tracking the handshake.
    fn new(cx: &mut Context<Self>, payload: Option<NotificationPayload>) -> Self {
        // The trace store is read-only here: the engine is the only writer.
        let task = cx.spawn(async move |this, cx| loop {
            let (read, facts, handoff) = cx
                .background_executor()
                .spawn(async { (read_ingest(), desk::read_facts(), poll_handoff()) })
                .await;
            this.update(cx, |this, cx| {
                if let Some(facts) = facts {
                    this.facts = facts;
                }
                // The notification deep-link (issue #1517): the payload
                // this process launched with, or one a fresh process
                // forwarded to the running instance. Resolved and
                // navigated once, then dropped.
                let focus = matches!(handoff, HandoffPoll::Focus);
                let payload = this.pending_payload.take().or(match handoff {
                    HandoffPoll::Payload(payload) => Some(payload),
                    HandoffPoll::None | HandoffPoll::Focus => None,
                });
                if let Some(payload) = payload {
                    this.apply_notification(payload, cx);
                }
                // Issue #3944: a plain second launch asks the running
                // window to come forward rather than opening a second.
                if focus {
                    this.bring_to_front(cx);
                }
                match read {
                    Some((views, last)) => {
                        this.healthy = Some(true);
                        this.last_ingest = last;
                        this.items = views
                            .into_iter()
                            .map(|view| {
                                let expanded = view
                                    .item
                                    .as_ref()
                                    .is_some_and(|item| this.expanded.contains(item));
                                let children = view.children.clone();
                                WorkItemRow {
                                    title: view
                                        .item
                                        .as_ref()
                                        .map(|item| format!("Work item #{}", item.issue))
                                        .unwrap_or_else(|| "Work item".into())
                                        .into(),
                                    view,
                                    elapsed: None,
                                    latest_block: None,
                                    children,
                                    expanded,
                                }
                            })
                            .collect();
                    }
                    None => this.healthy = Some(false),
                }
                // Read on in the followed log, and repaint the pane it feeds.
                this.follow(cx);
                this.read_review(cx);
                this.refresh_pane();
                cx.notify();
            })
            .ok();
            cx.background_executor().timer(Duration::from_secs(2)).await;
        });
        Self {
            healthy: None,
            last_ingest: None,
            items: Vec::new(),
            facts: DeskFacts::default(),
            pending: std::collections::BTreeSet::new(),
            stop_armed: None,
            notice: None,
            expanded: std::collections::BTreeSet::new(),
            selected: None,
            pending_payload: payload,
            follow: Follow::default(),
            review: Review::default(),
            open_pane: None,
            pane_view: None,
            pane_scroll: PaneScroll::default(),
            _ingest_task: Some(task),
            fleet_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            work_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            inspector_focus: cx.focus_handle().tab_stop(true).tab_index(2),
            root_focus: cx.focus_handle(),
            focused_once: false,
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
        }
    }
}

/// The assign/run-next/stop state machine (issue #3783). One target only —
/// the Inspector's row; one action in flight at a time; a second click on
/// an in-flight action is inert.
impl Shell {
    /// The item every desk action acts on: the Inspector's row — the
    /// highlighted row (issue #1517: the notification deep-link target)
    /// when one is set, else the first.
    fn desk_target(&self) -> Option<ItemRef> {
        self.selected
            .as_ref()
            .and_then(|want| {
                self.items
                    .iter()
                    .find(|row| row.view.item.as_ref() == Some(want))
                    .and_then(|row| row.view.item.as_ref().cloned())
            })
            .or_else(|| {
                self.items
                    .first()
                    .and_then(|row| row.view.item.as_ref().cloned())
            })
    }

    fn now_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Navigate to a notification's deep-link (issue #1517): resolve the
    /// payload, request the foreground (raise, with the attention
    /// fallback when the OS blocks it — a failed raise never aborts the
    /// navigation), and land the window on the route. The seam is the
    /// notify module's `handle_click`; the raise is GPUI's app
    /// activation, the attention fallback is the osascript frontmost
    /// request. Navigation happens on every route: fleet lands on the
    /// list (selection cleared, pane closed), an item lands on that row.
    fn apply_notification(&mut self, payload: NotificationPayload, cx: &mut Context<Self>) {
        // The raise seam: GPUI's app activation. It reports success
        // when it could hand the request to the platform; the OS may
        // still refuse a background raise, which is what the attention
        // fallback is for.
        let outcome = notify::handle_click(
            &payload,
            || {
                cx.activate(true);
                true
            },
            || false,
        );
        match outcome.route {
            Route::Fleet => {
                self.selected = None;
                self.open_pane = None;
                self.pane_view = None;
            }
            Route::Item(item) => match ItemRef::parse(&item) {
                Ok(item) => {
                    self.selected = Some(item);
                    self.open_pane = None;
                    self.pane_view = None;
                }
                // An unparseable target still lands on the list, the
                // fallback of last resort (issue #1517).
                Err(_) => {
                    self.selected = None;
                    self.open_pane = None;
                    self.pane_view = None;
                }
            },
            // The live-run view is the item's own timeline with its
            // drill-down open: the row is the target, expanded.
            Route::LiveRun(item) => match ItemRef::parse(&item) {
                Ok(item) => {
                    self.selected = Some(item.clone());
                    self.expanded.insert(item);
                    self.open_pane = None;
                    self.pane_view = None;
                }
                Err(_) => {
                    self.selected = None;
                    self.open_pane = None;
                    self.pane_view = None;
                }
            },
        }
        cx.notify();
    }

    /// Bring this window to the front (issue #3944): a plain second
    /// launch or a Dock click on the running app must land on the
    /// window already up. The app activation raises the process, the
    /// window activation focuses this window under the OS's own focus
    /// policy; a raise the OS blocks is not an error.
    fn bring_to_front(&self, cx: &mut Context<Self>) {
        cx.activate(true);
        let view = cx.entity().entity_id();
        let _ = cx.with_window(view, |window, _| window.activate_window());
    }

    /// Read on in the Inspector item's log, one chunk at a time. A new
    /// selection starts the log over; a read already in flight wins until
    /// it lands (issue #3783).
    fn follow(&mut self, cx: &mut Context<Self>) {
        let target = self.desk_target();
        if target != self.follow.item {
            self.follow = Follow {
                item: target,
                ..Follow::default()
            };
        }
        let Some(item) = self.follow.item.clone().filter(|_| !self.follow.reading) else {
            return;
        };
        self.follow.reading = true;
        let file = self.follow.log.file.clone();
        let next = self.follow.log.next;
        let read_item = item.clone();
        let task = cx.spawn(async move |this, cx| {
            let chunk: Option<LogChunk> = cx
                .background_executor()
                .spawn(async move { desk::read_log(&read_item, &file, next) })
                .await;
            this.update(cx, |this, cx| {
                if this.follow.item.as_ref() == Some(&item) {
                    this.follow.reading = false;
                    this.follow.read = true;
                    if let Some(chunk) = chunk {
                        this.follow.log.apply(chunk);
                    }
                }
                this.refresh_pane();
                cx.notify();
            })
            .ok();
        });
        let _: Task<()> = task;
    }

    /// Read what the Inspector item changed when it is due (issue #3787): a
    /// live run's worktree is on this computer, so the window always knows
    /// it; GitHub is asked only for a diff that is open.
    fn read_review(&mut self, cx: &mut Context<Self>) {
        let target = self.desk_target();
        if target != self.review.item {
            self.review = Review {
                item: target,
                revision: self.review.revision.wrapping_add(1),
                ..Review::default()
            };
        }
        let Some(item) = self.review.item.clone() else {
            return;
        };
        let worktree = self
            .facts
            .live_run(&item)
            .and(self.follow.log.worktree.clone())
            .filter(|_| self.follow.item.as_ref() == Some(&item));
        let wanted = worktree.is_some() || self.open_pane == Some(Pane::Diff);
        let now = self.now_secs();
        let due = self
            .review
            .read
            .is_none_or(|at| now.saturating_sub(at) >= REVIEW_EVERY_SECONDS);
        if !wanted || !due || self.review.reading {
            return;
        }
        let pull = self.pull_for(&item);
        self.review.reading = true;
        let read_item = item.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { desk::read_change(&read_item, worktree.as_deref(), pull) })
                .await;
            this.update(cx, |this, cx| {
                if this.review.item.as_ref() == Some(&item) {
                    this.review.reading = false;
                    this.review.read = Some(this.now_secs());
                    match result {
                        Ok(change) => {
                            if this.review.change != change {
                                this.review.change = change;
                                this.review.revision = this.review.revision.wrapping_add(1);
                            }
                        }
                        Err(text) => {
                            this.notice = Some((false, format!("The change of {item}: {text}")));
                        }
                    }
                }
                this.refresh_pane();
                cx.notify();
            })
            .ok();
        });
        let _: Task<()> = task;
    }

    /// Open the Inspector item's pull request on GitHub, or its issue.
    fn open_on_github(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.desk_target() else {
            return;
        };
        let (kind, number) = match self.pull_for(&item) {
            Some(pull) => ("pull", pull),
            None => ("issues", item.issue),
        };
        let repo = format!("{}/{}", item.owner, item.repo);
        cx.open_url(&format!("https://github.com/{repo}/{kind}/{number}"));
    }

    /// The item's pull request: as just read, else as the trace has it.
    fn pull_for(&self, item: &ItemRef) -> Option<u64> {
        self.review
            .change
            .as_ref()
            .filter(|_| self.review.item.as_ref() == Some(item))
            .and_then(|change| change.pull.as_ref())
            .map(|pull| pull.number)
            .or_else(|| {
                self.items
                    .iter()
                    .find(|row| row.view.item.as_ref() == Some(item))
                    .and_then(|row| row.view.pr)
            })
    }

    /// Show or leave a pane over the Work items list.
    fn toggle_pane(&mut self, pane: Pane, cx: &mut Context<Self>) {
        self.open_pane = if self.open_pane == Some(pane) || self.desk_target().is_none() {
            None
        } else {
            Some(pane)
        };
        self.follow(cx);
        self.read_review(cx);
        self.refresh_pane();
        cx.notify();
    }

    fn close_pane(&mut self, cx: &mut Context<Self>) {
        self.open_pane = None;
        self.refresh_pane();
        cx.notify();
    }

    /// Rebuild the painted pane from the followed log or the read change.
    /// The Inspector item is the one the pane is over, so the key tracks
    /// them together.
    fn refresh_pane(&mut self) {
        let Some(pane) = self.open_pane else {
            self.pane_view = None;
            return;
        };
        let Some(row) = self.items.first() else {
            self.pane_view = None;
            return;
        };
        let Some(item) = row.view.item.as_ref() else {
            self.pane_view = None;
            return;
        };
        let view = match pane {
            Pane::Diff => {
                let change = self
                    .review
                    .change
                    .as_ref()
                    .filter(|_| self.review.item.as_ref() == Some(item));
                let read = self.review.read.is_some() && self.review.item.as_ref() == Some(item);
                PaneView {
                    pane,
                    title: row.title.to_string(),
                    subtitle: change.map(Change::summary).unwrap_or_default(),
                    cards: change
                        .map(|change| change.cards.clone())
                        .unwrap_or_default(),
                    key: format!("{item} diff {}", self.review.revision),
                    dropped: 0,
                    empty: match (read, change) {
                        (false, _) => "Reading the change…",
                        (true, Some(_)) => "Nothing changed yet",
                        (true, None) => "No worktree or pull request for this item",
                    },
                }
            }
            Pane::Conversation => {
                let live = self.facts.live_run(item).map(|_| "building".to_string());
                let known = self.follow.item.as_ref() == Some(item);
                let subtitle = match (&live, self.follow.log.cut || self.follow.log.dropped > 0) {
                    (Some(words), false) => words.clone(),
                    (Some(words), true) => format!("{words} · newest blocks"),
                    (None, false) => "last run".into(),
                    (None, true) => "last run · newest blocks".into(),
                };
                let cards = if known {
                    run_log::cards(&self.follow.log, live.as_deref())
                } else {
                    Vec::new()
                };
                let empty = if known && self.follow.read {
                    "No run log for this item"
                } else {
                    "Reading the run log…"
                };
                PaneView {
                    pane,
                    title: row.title.to_string(),
                    subtitle,
                    cards,
                    key: format!("{item} {}", self.follow.log.file),
                    dropped: self.follow.log.dropped,
                    empty,
                }
            }
        };
        self.pane_scroll.sync(&view);
        self.pane_view = Some(std::rc::Rc::new(view));
    }

    fn assign(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.desk_target() else {
            return;
        };
        if self.pending.contains(&item) {
            return;
        }
        if let Some(why) = desk::refusal_for(&item, &self.facts) {
            self.notice = Some((false, format!("{item} {why}")));
            cx.notify();
            return;
        }
        if self.facts.queue_position(&item).is_some_and(|at| at > 1) {
            self.pending.insert(item.clone());
            self.run_desk(DeskEffect::RunNext(item), cx);
        } else {
            self.pending.insert(item.clone());
            self.run_desk(DeskEffect::Assign(item), cx);
        }
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.desk_target() else {
            return;
        };
        if self.pending.contains(&item) {
            return;
        }
        let Some(run) = self.facts.live_run(&item) else {
            self.stop_armed = None;
            self.notice = Some((false, format!("{item} has no run to stop")));
            cx.notify();
            return;
        };
        let now = self.now_secs();
        let armed = matches!(self.stop_armed, Some((a_run, a_issue, a_at))
            if a_run == run && a_issue == item.issue
                && now.saturating_sub(a_at) <= STOP_CONFIRM_SECONDS);
        if armed {
            self.stop_armed = None;
            self.pending.insert(item.clone());
            self.run_desk(DeskEffect::Stop { item, run }, cx);
        } else {
            self.stop_armed = Some((run, item.issue, now));
            self.notice = Some((true, "Click stop again to end the run".to_string()));
        }
        cx.notify();
    }

    fn run_desk(&mut self, effect: DeskEffect, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            let msg = cx
                .background_executor()
                .spawn(async move { desk::run(&GhCli::default(), effect) })
                .await;
            let DeskMsg::ActionFinished { item, result } = msg;
            this.update(cx, |this, cx| {
                this.pending.remove(&item);
                match result {
                    Ok(text) => this.notice = Some((true, text)),
                    Err(text) => this.notice = Some((false, text)),
                }
                cx.notify();
            })
            .ok();
        });
        let _: Task<()> = task;
    }
}

/// Whether ANY ingested item waits anywhere in the issue agent's queue.
/// (The palette gates its command list on these; the buttons use the
/// per-row facts.)
impl Shell {
    fn queue_any(&self) -> bool {
        !self.facts.queue.is_empty()
    }

    fn live_any(&self) -> bool {
        !self.facts.live.is_empty()
    }
}

fn palette_actions(
    query: &str,
    has_inspector: bool,
    queued: bool,
    live: bool,
) -> Vec<PaletteAction> {
    let needle = query.to_lowercase();
    palette_entries(has_inspector, queued, live)
        .into_iter()
        .filter(|(label, _, _)| label.to_lowercase().contains(&needle))
        .map(|(_, _, action)| action)
        .collect()
}

/// One read-only snapshot of the trace store, folded into item views.
/// The reader creates nothing; a missing store is offline, not an empty
/// healthy stream. The newest span timestamp is the last ingest time.
/// The running instance's per-tick handoff poll (issue #1517): refresh
/// the single-instance marker so the staleness deadline never fires
/// under a live app, then take a forwarded payload, or a plain second
/// launch's raise request (issue #3944), if one waits. Runs on the
/// background executor beside every ingest tick — both are cheap file
/// reads and writes.
fn poll_handoff() -> HandoffPoll {
    let paths = notify::HandoffPaths::new(&spiral_home());
    // The marker is only refreshed when this process claimed it —
    // `startup_handoff` in `main` is the only claimant, and a
    // forwarded launch exits before the window opens.
    if notify::instance_alive(&paths) {
        let _ = notify::heartbeat(&paths);
    }
    if let Some(payload) = notify::take_payload(&paths) {
        return HandoffPoll::Payload(payload);
    }
    if notify::take_focus(&paths) {
        return HandoffPoll::Focus;
    }
    HandoffPoll::None
}

/// What one handoff poll found: a payload to navigate to, a raise
/// request from a plain second launch (issue #3944), or nothing.
enum HandoffPoll {
    None,
    Payload(NotificationPayload),
    Focus,
}

fn read_ingest_from(
    home: std::path::PathBuf,
) -> Option<(Vec<spiral_core::state::ItemView>, Option<String>)> {
    if !home.join("traces").is_dir() {
        return None;
    }
    let reader = spiral_store::trace::TraceStoreReader::open(home);
    let batch = reader.read_all_items().ok()?;
    let (spans, _) = batch.into_spans();
    let views: Vec<_> = fold_batch(&spans).into_values().collect();
    let last = views
        .iter()
        .filter_map(|view| view.last_ts.clone())
        .max_by_key(|ts| spiral_core::span::ts_key(ts));
    Some((views, last))
}

fn read_ingest() -> Option<(Vec<spiral_core::state::ItemView>, Option<String>)> {
    read_ingest_from(spiral_home())
}

/// Age in seconds of an RFC 3339 UTC timestamp, including fractional
/// seconds and numeric offsets.
fn ingest_age_secs(ts: &str, now: SystemTime) -> Option<u64> {
    let stamp = spiral_core::scorecard::rfc3339_utc_to_epoch(ts)?;
    let now = now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() as f64;
    Some((now - stamp).max(0.0) as u64)
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            window.focus(&self.root_focus, cx);
            self.focused_once = true;
        }
        let agents = fleet_agents(&self.items);
        let (building, verifying, queued) = fleet_counts(&self.items);
        // The highlighted row (issue #1517): the notification
        // deep-link target when one is set, else the first — the
        // pre-#1517 behaviour.
        let active = self
            .selected
            .as_ref()
            .and_then(|want| {
                self.items
                    .iter()
                    .position(|row| row.view.item.as_ref() == Some(want))
            })
            .unwrap_or(0);
        // Desk actions (issue #3783): the header button, the palette and
        // the Inspector's stop all land on the same `cx.listener` handlers.
        let desk_target = self.desk_target();
        let assign_label = desk::assign_label(desk_target.as_ref(), &self.facts, &self.pending);
        let on_assign = (!self
            .pending
            .iter()
            .any(|item| Some(item) == desk_target.as_ref()))
        .then(|| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.assign(cx));
            std::rc::Rc::new(listener) as DeskAction
        });
        let stop = desk_target
            .as_ref()
            .map(|item| {
                self.facts
                    .live_run(item)
                    .filter(|_| !self.pending.contains(item))
            })
            .unwrap_or(None)
            .map(|run| {
                let now = self.now_secs();
                let armed = matches!(self.stop_armed, Some((a_run, a_issue, a_at))
                    if a_run == run
                        && desk_target.as_ref().is_some_and(|t| t.issue == a_issue)
                        && now.saturating_sub(a_at) <= STOP_CONFIRM_SECONDS);
                let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.stop(cx));
                let label: SharedString = if armed {
                    "Click again to stop".into()
                } else {
                    "Stop run".into()
                };
                (label, std::rc::Rc::new(listener) as DeskAction)
            });
        // The conversation pane (issue #3783): the Inspector opens the
        // followed run log in the Work items list's place.
        let close_pane = self.pane_view.as_ref().map(|_| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.close_pane(cx));
            std::rc::Rc::new(listener) as DeskAction
        });
        let conversation = desk_target.is_some().then(|| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.toggle_pane(Pane::Conversation, cx)
            });
            let label: SharedString = if self.open_pane == Some(Pane::Conversation) {
                "Close conversation".into()
            } else {
                "Open conversation".into()
            };
            (label, std::rc::Rc::new(listener) as DeskAction)
        });
        // The diff pane (issue #3787): the Inspector opens what the item
        // changed in the Work items list's place; "Open on GitHub" opens the
        // pull request it was read from, or the issue.
        let diff = desk_target.as_ref().map(|_| {
            let listener =
                cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.toggle_pane(Pane::Diff, cx));
            let label: SharedString = if self.open_pane == Some(Pane::Diff) {
                "Close diff".into()
            } else {
                "View diff".into()
            };
            (label, std::rc::Rc::new(listener) as DeskAction)
        });
        let open_on_github = desk_target.as_ref().map(|_| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.open_on_github(cx));
            std::rc::Rc::new(listener) as DeskAction
        });
        let change = self
            .review
            .change
            .as_ref()
            .filter(|_| self.review.item == desk_target);
        let log_block: Option<spiral_core::run_log::Card> = self
            .items
            .first()
            .and_then(|row| row.view.item.as_ref())
            .filter(|item| self.follow.item.as_ref() == Some(*item))
            .and_then(|item| {
                let live = self.facts.live_run(item).map(|_| "building");
                run_log::latest(&self.follow.log, live)
            });
        let _ = queued; // the fleet chips stay trace-derived; the desk facts gate actions.
        let fleet_focused = self.fleet_focus.is_focused(window);
        let work_focused = self.work_focus.is_focused(window);
        let inspector_focused = self.inspector_focus.is_focused(window);
        // Drill-down toggle for the work items zone (issue #1545): keyed
        // by the full item ref so re-ordered ingests keep the expanded
        // rows and two repos' equal issue numbers stay apart.
        // `cx.listener` downgrades the entity and re-acquires it inside the
        // click, so the closure is a plain `Fn` that can be shared across
        // every row (the same pattern the focus handlers above use).
        let toggle: Option<DrilldownToggle> = {
            let on_click = cx.listener(|this, index: &usize, _, cx| {
                if let Some(item) = this
                    .items
                    .get(*index)
                    .and_then(|row| row.view.item.as_ref().cloned())
                {
                    if !this.expanded.insert(item.clone()) {
                        this.expanded.remove(&item);
                    }
                    cx.notify();
                }
            });
            Some(std::rc::Rc::new(move |index: usize, window, cx| {
                on_click(&index, window, cx)
            }))
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .track_focus(&self.root_focus)
            .child(title_bar(self.healthy.map(|healthy| {
                TitleBarStatus::Stream {
                    healthy,
                    last_ingest: self
                        .last_ingest
                        .as_deref()
                        .and_then(|ts| ingest_age_secs(ts, SystemTime::now())),
                }
            })))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(
                        div()
                            .relative()
                            .h_full()
                            .track_focus(&self.fleet_focus)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.focus(&this.fleet_focus, cx)
                                }),
                            )
                            .child(fleet_sidebar(
                                &agents,
                                0,
                                building,
                                verifying,
                                queued,
                                self.healthy,
                                self.last_ingest
                                    .as_deref()
                                    .and_then(|ts| ingest_age_secs(ts, SystemTime::now())),
                            ))
                            .when(fleet_focused, |zone| zone.child(focus_ring())),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .track_focus(&self.work_focus)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.focus(&this.work_focus, cx)
                                }),
                            )
                            .child(match &self.pane_view {
                                Some(view) => pane_panel(
                                    view.clone(),
                                    &self.pane_scroll,
                                    close_pane,
                                    open_on_github,
                                )
                                .into_any_element(),
                                None => work_items_panel(
                                    &self.items,
                                    active,
                                    toggle,
                                    assign_label,
                                    on_assign,
                                )
                                .into_any_element(),
                            })
                            .when(work_focused, |zone| zone.child(focus_ring())),
                    )
                    .when_some(
                        self.notice.as_ref().map(|(ok, text)| (*ok, text.clone())),
                        |body, (ok, text)| {
                            body.child(
                                div()
                                    .border_b_1()
                                    .border_color(rgb(BORDER))
                                    .py(px(8.0))
                                    .px(px(18.0))
                                    .font_family(FONT_UI)
                                    .text_size(px(BODY_SIZE))
                                    .text_color(rgb(if ok { TEXT } else { GOLD400 }))
                                    .child(text),
                            )
                        },
                    )
                    .when_some(self.items.first(), |body, row| {
                        body.child(
                            div()
                                .relative()
                                .h_full()
                                .track_focus(&self.inspector_focus)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        window.focus(&this.inspector_focus, cx)
                                    }),
                                )
                                .child(inspector(
                                    row,
                                    stop.as_ref()
                                        .map(|(label, on_stop)| (label.clone(), on_stop.clone())),
                                    conversation
                                        .as_ref()
                                        .map(|(label, on_open)| (label.clone(), on_open.clone())),
                                    diff.as_ref()
                                        .map(|(label, on_open)| (label.clone(), on_open.clone())),
                                    change,
                                    log_block.as_ref(),
                                ))
                                .when(inspector_focused, |zone| zone.child(focus_ring())),
                        )
                    }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if this.palette_open {
                    match key {
                        "escape" => this.palette_open = false,
                        "up" => this.palette_selected = this.palette_selected.saturating_sub(1),
                        "down" => {
                            this.palette_selected = (this.palette_selected + 1).min(
                                palette_actions(
                                    &this.palette_query,
                                    !this.items.is_empty(),
                                    this.queue_any(),
                                    this.live_any(),
                                )
                                .len()
                                .saturating_sub(1),
                            )
                        }
                        "enter" => {
                            let action = palette_actions(
                                &this.palette_query,
                                !this.items.is_empty(),
                                this.queue_any(),
                                this.live_any(),
                            )
                            .get(this.palette_selected)
                            .copied();
                            match action {
                                Some(PaletteAction::Fleet) => {
                                    window.focus(&this.fleet_focus, cx);
                                    this.palette_open = false;
                                }
                                Some(PaletteAction::Work) => {
                                    window.focus(&this.work_focus, cx);
                                    this.palette_open = false;
                                }
                                Some(PaletteAction::Inspector) => {
                                    window.focus(&this.inspector_focus, cx);
                                    this.palette_open = false;
                                }
                                Some(PaletteAction::Close) => this.palette_open = false,
                                Some(PaletteAction::Assign) | Some(PaletteAction::RunNext) => {
                                    this.palette_open = false;
                                    this.assign(cx);
                                }
                                Some(PaletteAction::StopRun) => {
                                    this.palette_open = false;
                                    this.stop(cx);
                                }
                                None => {}
                            }
                        }
                        "backspace" => {
                            this.palette_query.pop();
                            this.palette_selected = 0;
                        }
                        "p" if event.keystroke.modifiers.platform
                            && !event.keystroke.modifiers.shift
                            && !event.keystroke.modifiers.alt
                            && !event.keystroke.modifiers.control =>
                        {
                            this.palette_open = false
                        }
                        _ => {
                            if event.keystroke.modifiers.platform {
                                return;
                            }
                            if let Some(text) = &event.keystroke.key_char {
                                if key != "space" {
                                    this.palette_query.push_str(text);
                                } else {
                                    this.palette_query.push(' ');
                                }
                                this.palette_selected = 0;
                            }
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                // An open pane owns the arrows and escape (issue #3783).
                if this.open_pane.is_some() {
                    match key {
                        "escape" => {
                            this.close_pane(cx);
                            cx.stop_propagation();
                            return;
                        }
                        "up" => {
                            this.pane_scroll.scroll_by(-SCROLL_STEP);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        "down" => {
                            this.pane_scroll.scroll_by(SCROLL_STEP);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        _ => {}
                    }
                }
                if !event.keystroke.modifiers.platform {
                    return;
                }
                if key == "p"
                    && !event.keystroke.modifiers.shift
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.control
                {
                    this.palette_open = true;
                    this.palette_query.clear();
                    this.palette_selected = 0;
                    window.focus(&this.root_focus, cx);
                    cx.stop_propagation();
                    return;
                }
                let handle = match key {
                    "1" => &this.fleet_focus,
                    "2" => &this.work_focus,
                    // No Inspector node exists while no item is selected.
                    "3" if !this.items.is_empty() => &this.inspector_focus,
                    _ => return,
                };
                window.focus(handle, cx);
                cx.stop_propagation();
            }))
            .when(self.palette_open, |root| {
                let commands: Vec<PaletteCommand> =
                    palette_entries(!self.items.is_empty(), self.queue_any(), self.live_any())
                        .into_iter()
                        .map(|(label, shortcut, _)| PaletteCommand {
                            label: label.into(),
                            shortcut: shortcut.into(),
                        })
                        .collect();
                root.child(command_palette(
                    &self.palette_query,
                    self.palette_selected,
                    &commands,
                ))
            })
    }
}

fn focus_ring() -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .border_3()
        .border_color(rgb(GOLD400).opacity(ALPHA_GOLD_FOCUS_RING))
}

/// The deep-link argument the notification channel launches the binary
/// with (issue #1517): `spiral-gpui --notify <payload-json>`. A fresh
/// process the OS launched from a notification click carries the
/// payload here; the single-instance handshake decides whether it
/// forwards to the running instance or starts up with it.
const NOTIFY_ARG: &str = "--notify";

/// Open the shell window (issue #1517, #3945): the launch path and the
/// macOS reopen path (a Dock or Finder click on the running app) both
/// come here, so a window that was closed comes back with the same
/// bounds and the same shell.
fn open_main_window(cx: &mut App, payload: Option<NotificationPayload>) {
    let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        },
        move |_: &mut Window, cx: &mut App| cx.new(|cx| Shell::new(cx, payload.clone())),
    )
    .detach_and_log_err(cx);
    cx.activate(true);
}

/// Raise the window that is already up (issue #3944, #3945): a second
/// launch or a Dock click must land on it, not leave the app running
/// with nothing in front.
fn raise_main_window(cx: &mut App) {
    cx.activate(true);
    if let Some(window) = cx.active_window() {
        let _ = window.update(cx, |_, window, _| window.activate_window());
    }
}

fn main() {
    spiral_store::crash::install(
        "spiral-gpui",
        option_env!("SPIRAL_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        spiral_home(),
    );
    // The single-instance handshake (issue #1517, #3944): a fresh
    // launch checks whether an instance is up — when one is, its
    // payload is forwarded, or with no payload the running window is
    // asked to come forward, and this process exits without a window;
    // when none is (the marker is missing, stale, or names a process
    // that is gone), this process claims the marker and runs with the
    // payload as its deep-link. The handshake is best-effort: an error
    // here means no instance is up (or the marker is unreadable), and
    // a window beats nothing.
    let paths = notify::HandoffPaths::new(&spiral_home());
    let payload = std::env::args()
        .skip(1)
        .position(|arg| arg == NOTIFY_ARG)
        .and_then(|flag| std::env::args().nth(flag + 1))
        .and_then(|text| NotificationPayload::from_json(&text));
    // The claimant marker (issue #1517) is what makes the handshake
    // single-instance: `startup_handoff` writes it, the ingest loop
    // refreshes it every tick (`poll_handoff`), and a fresh process
    // reads it before it opens a window. The shell does not need the
    // paths — the poller rebuilds them from the spiral home — so the
    // result here is only the decision.
    match notify::startup_handoff(&paths, payload.as_ref()) {
        Ok(notify::Handoff::Forwarded | notify::Handoff::FocusRequested) => return,
        Ok(notify::Handoff::Started) => {}
        // A failed claim still runs: better a window than nothing, and
        // the payload is still navigated from `pending_payload`.
        Err(_) => {}
    }
    // Read the working tree before the window opens: the bar shows this
    // repository's real counts, and the UI thread never runs git.
    // Issue #3945: closing the last window quits the app (the GPUI
    // last-window convention), so the process never lingers with no
    // window and no way back.
    let app = application().with_quit_mode(gpui::QuitMode::LastWindowClosed);
    // Issue #3945: a Dock or Finder launch of the running app reopens
    // the window — or raises it when one is already up. (Closing the
    // last window quits, so this mostly covers an app that is up but
    // has nothing in front.)
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            open_main_window(cx, None);
        } else {
            raise_main_window(cx);
        }
    });
    app.run(move |cx: &mut App| {
        spiral_gpui::fonts::load(cx);
        gpui_component::init(cx);
        {
            let t = gpui_component::Theme::global_mut(cx);
            t.font_family = FONT_UI.into();
            t.mono_font_family = FONT_MONO.into();
            t.font_size = px(BODY_SIZE);
            t.colors.background = rgb(GROUND).into();
            t.colors.foreground = rgb(TEXT).into();
            t.colors.border = rgb(BORDER).into();
            t.colors.accent = rgb(GOLD400).into();
            t.colors.accent_foreground = rgb(ON_GOLD).into();
        }
        // Issue #3944: a clean quit releases the instance marker, so
        // the next launch starts at once instead of waiting out the
        // 30-second staleness deadline. A crash skips this, and the
        // marker's pid check covers that case.
        let quit_paths = paths.clone();
        cx.on_app_quit(move |_| {
            notify::release_instance(&quit_paths);
            async {}
        })
        .detach();
        open_main_window(cx, payload);
    });
}

#[cfg(test)]
mod tests {
    use super::read_ingest_from;
    use spiral_core::span::{span_id, ItemRef, Span, Stage};
    use spiral_store::trace::TraceStore;

    #[test]
    fn ingest_reads_the_store_and_folds_an_item() {
        let dir = std::env::temp_dir().join(format!("spiral-ingest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TraceStore::open(&dir);
        assert!(store.is_ok(), "store opens: {store:?}");
        let Ok(store) = store else { return };
        let item = ItemRef::parse("masoudghanbarii/spiral#1");
        assert!(item.is_ok(), "item parses: {item:?}");
        let Ok(item) = item else { return };
        let span = Span::new(
            span_id("test", "ingest"),
            "2026-12-23T00:00:00Z".to_string(),
            Some(item),
            Some(1),
            Stage::Run,
            "run_started".to_string(),
            "spiral".to_string(),
            "1e2f3a4b5c6d".to_string(),
            Default::default(),
        );
        assert!(store.append(&span).is_ok(), "span appends");
        let read = read_ingest_from(dir.clone());
        assert!(read.is_some(), "ingest reads");
        let Some((views, _)) = read else { return };
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].item.as_ref().map(|item| item.issue), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_store_is_offline_not_empty_healthy() {
        let dir =
            std::env::temp_dir().join(format!("spiral-ingest-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_ingest_from(dir).is_none());
    }

    #[test]
    fn ingest_age_reads_rfc3339_utc() {
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(20);
        assert_eq!(
            super::ingest_age_secs("1970-01-01T00:00:10Z", now),
            Some(10)
        );
        assert_eq!(super::ingest_age_secs("not a timestamp", now), None);
    }
}
