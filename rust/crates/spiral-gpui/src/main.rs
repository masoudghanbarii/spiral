//! The Spiral GPUI shell: title bar, Fleet / Work items / Inspector, the
//! command palette, and a read-only background ingest of the trace store.
//!
//! The window paints [`spiral_core::desk`]'s view models and turns input
//! into messages: which rows show, their order and what is selected are the
//! core's to decide.

#[cfg(test)]
mod sessions_tests;
#[cfg(test)]
mod shell_gap_tests;
mod shell_history;
mod shell_library;
mod shell_search;
#[cfg(test)]
mod shell_tests;
#[cfg(test)]
mod window_gap_tests;

use gpui::{
    div, prelude::*, rgb, size, App, Bounds, Context, FocusHandle, KeyDownEvent, ListOffset,
    ListState, MouseButton, NavigationDirection, SharedString, Task, Window, WindowHandle,
};
use gpui_platform::application;
use spiral_core::agent_conversation::{AgentConversation, Ask};
use spiral_core::app::{update, AppState, Msg};
use spiral_core::branch_status::BranchStatus;
use spiral_core::desk::{self as core_desk, DeskRow, InspectorView};
use spiral_core::factory_line::outputs;
use spiral_core::factory_line::{
    canvas::{self, Place},
    draft::{Draft, TEMPLATES},
    writing, Problem,
};
use spiral_core::harness::Program;
use spiral_core::projects::{self, NoStart, OwnKind, OwnSession};
use spiral_core::run_diff::Change;
use spiral_core::run_log::{self, RunLog};
use spiral_core::settings_tabs::SettingsTab;
use spiral_core::shortcuts::{context, Id};
use spiral_core::state::fold_batch;
use spiral_core::terminal_blocks::TerminalBlocks;
use spiral_exec::connect::vault::Keychain;
use spiral_exec::github::{GhCli, GitHub};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use spiral_gpui::agent::{self, Heard, Reply};
use spiral_gpui::caret::{Blink, Typing};
use spiral_gpui::desk::{self, DeskEffect, DeskFacts, DeskMsg, STOP_CONFIRM_SECONDS};
use spiral_gpui::drafts;
use spiral_gpui::factory_file;
use spiral_gpui::fields;
use spiral_gpui::folder_store::Removal;
use spiral_gpui::folders;
use spiral_gpui::kit::loader;
use spiral_gpui::layout::{self, Panel, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};
use spiral_gpui::menus::{native, Command, MenuCommand};
use spiral_gpui::rename::{self, Renaming, Target};
use spiral_gpui::screens::dashboard::Tab;
use spiral_gpui::screens::factory::{self, factory};
use spiral_gpui::screens::factory_yaml::{self, factory_yaml};
use spiral_gpui::screens::fleet::fleet;
use spiral_gpui::screens::new_agent_conversation::{self as conversation, new_agent_conversation};
use spiral_gpui::screens::session_controls::{self, Changes, Picker, Row};
use spiral_gpui::screens::templates;
use spiral_gpui::screens::terminal::{self, terminal};
use spiral_gpui::session::{self, Act, Kept, Menu};
use spiral_gpui::settings_window::{self, SettingsWindow};
use spiral_gpui::shell::{
    age_words, beside, command_palette, inspector, items_list, keep_place, logo_menu,
    matching_commands, not_built, palette_entries, palette_items, pane_panel, title_bar_with,
    toast, window_options, work_items_panel, working_tree, Blank, DeskAction, Field,
    InspectorActions, OnAction, OnPick, PaletteAction, Pane, PaneScroll, PaneView, Rename,
    SearchText, ShellAction, Spot, TitleBarStatus, WorkItems, WorkingTree,
};
use spiral_gpui::shelve;
use spiral_gpui::shortcuts as keys_in_force;
use spiral_gpui::sidebar::{self, projects_sidebar};
use std::time::{Duration, SystemTime};

use spiral_core::span::ItemRef;
use spiral_exec::line::overview::overview;
use spiral_exec::line::overview::version_count;
use spiral_exec::line::proposals;
use spiral_exec::line::shown::{proof, shown, Shown};
use spiral_gpui::notify::{self, NotificationPayload, Route};
use spiral_gpui::screens::factory_improve::{Asked, Facts, Traced};
use spiral_store::line_templates;
use spiral_store::trace::spiral_home;

use spiral_gpui::look::px;
use spiral_gpui::look::{self, Look};
use spiral_gpui::prefs::{self, Choice, Switch};
use spiral_gpui::syntax::{self, Mark};
use spiral_gpui::tabs::TabOrder;
use spiral_gpui::theme::{
    ALPHA_GOLD_FOCUS_RING, BODY_SIZE, BORDER, FONT_MONO, FONT_UI, GOLD400, GROUND, ON_GOLD,
    SPACE_S7, TEXT,
};

mod viewing;

/// How far one arrow key moves an open pane.
const SCROLL_STEP: f32 = 80.0;

/// How often the agent's reply is taken in.
const LISTEN_EVERY: Duration = Duration::from_millis(100);

mod dashboard_acts;
mod factory_acts;
mod fleet_keys;

/// How often the factory file is read again while its canvas shows.
const FACTORY_EVERY: Duration = Duration::from_secs(2);

/// How long the work list rests after a scroll before it reorders.
const SCROLL_SETTLE: Duration = Duration::from_millis(500);
/// How long it keeps its order once the window is back in front.
const RESUME_HOLD: Duration = Duration::from_secs(2);

/// The filter, stage, agent, sort and archived choice behind the rows.
type ListedAs = (
    spiral_core::app::Filter,
    core_desk::StageFilter,
    Option<String>,
    core_desk::SortBy,
    bool,
);

/// How often the conversation's folder is read again.
const TREE_EVERY: Duration = Duration::from_secs(10);

const CHANGELOG_URL: &str = "https://github.com/masoudghanbarii/spiral/releases";
const DOCUMENTATION_URL: &str = "https://github.com/masoudghanbarii/spiral#readme";
const REPORT_ISSUE_URL: &str = "https://github.com/masoudghanbarii/spiral/issues/new";

/// How often an open diff, or a live run's, is read again.
const REVIEW_EVERY_SECONDS: u64 = 20;
/// The same while the diff follows a worktree's latest file (issue #5306):
/// only git is asked, on this computer.
const FOLLOW_EVERY_SECONDS: u64 = 2;

/// How long a desk notice is said in its own row (issue #3949); it goes
/// away once its time has passed.
const NOTICE_SECONDS: u64 = 15;

/// The agent, the level and the folder the thinking chip speaks of.
/// Opens a page in the system's browser.
type Opener = fn(&str) -> Result<(), String>;

type Thought = (Option<String>, &'static str, Option<std::path::PathBuf>);

/// The commands ↑ walks back through, before the oldest one is left.
const HISTORY_LINES: usize = 100;

/// How far one ⌥ arrow moves the picked card, on the canvas's own scale.
const NUDGE: i64 = 20;

/// The run log the window follows (issue #3783): the Inspector item's
/// newest log, read a chunk at a time.
#[derive(Default)]
struct Follow {
    item: Option<ItemRef>,
    /// A read is on its way; the next one waits for it.
    reading: bool,
    /// The first read ended: an empty log now means there is none.
    read: bool,
    /// The last read failed.
    failed: bool,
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
    /// When a read last answered, in unix seconds (issue #5264).
    confirmed: Option<u64>,
    /// The last read failed, so what is shown is older than it looks.
    failed: bool,
    /// The live branch of the run's worktree as the last read found it
    /// (issue #4687); `None` when no worktree was asked about.
    branch: Option<Result<BranchStatus, String>>,
    /// Counts the reads that changed something: a new list to paint.
    revision: u64,
    /// The diff opens at the file written last (issue #5306).
    following: bool,
}

/// How long ago the shown change was confirmed (issue #5264).
fn checked_words(age: u64) -> String {
    match age {
        0..=59 => "checked just now".into(),
        _ => format!("checked {} ago", age_words(age)),
    }
}

/// Follow goes on only while reads come from a live worktree that has a
/// latest file (issue #5306): anything else would ask GitHub at its pace.
fn keeps_following(live: bool, read: &Result<Option<Change>, String>) -> bool {
    live && matches!(read, Ok(Some(change)) if change.latest.is_some())
}

/// Which screen fills the window below the title bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    NewConversation,
    Terminal,
    /// Every agent at a glance.
    Overview,
    /// The work items and their Inspector.
    Fleet,
    /// The factory line of the project the window is in.
    Factory,
    /// The same line as its file, to write in.
    FactoryFile,
    /// The lines a project can start from.
    Templates,
    /// A list of agents or skills.
    Library,
    /// What the project's runs have recorded.
    Dashboard,
}

impl Screen {
    fn is_factory(self) -> bool {
        matches!(self, Screen::Factory | Screen::FactoryFile)
    }
}

/// Scroll the file's panel to the picked card, and the editor so far that the
/// caret shows.
fn reveal(line: &Factory) {
    if let Some(at) = line.draft.picked_line() {
        let top = px(-(at as f32) * factory::FILE_LINE);
        line.file.set_offset(gpui::point(px(0.0), top));
    }
    let text = line.draft.text();
    let (row, column) = writing::place_of(text, line.draft.caret.at);
    // The place is in bytes; the page is as wide as its letters.
    let before = &text[line.draft.caret.at - column..line.draft.caret.at];
    let column = before.chars().count();
    let seen = line.page.bounds().size;
    let mut offset = line.page.offset();
    let top = row as f32 * factory_yaml::ROW;
    offset.y = shows(offset.y, top, top + factory_yaml::ROW * 2.5, seen.height);
    let left = column as f32 * factory_yaml::LETTER;
    offset.x = shows(offset.x, (left - 40.0).max(0.0), left + 100.0, seen.width);
    line.page
        .set_offset(gpui::point(offset.x.min(px(0.0)), offset.y.min(px(0.0))));
}

/// The nearest scroll offset at which `from` to `to` can be seen.
fn shows(offset: gpui::Pixels, from: f32, to: f32, seen: gpui::Pixels) -> gpui::Pixels {
    if seen <= px(0.0) {
        return offset;
    }
    offset.min(seen - px(to)).max(px(-from))
}

/// What the keyboard types into: one of the fields, or the factory file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Types {
    Field(Field),
    FactoryFile,
}

/// A project's factory line as the window has it, changes and all.
struct Factory {
    dir: std::path::PathBuf,
    draft: Draft,
    /// The file's panel is folded to its head.
    folded: bool,
    flow: gpui::ScrollHandle,
    /// Where the canvas drew each card.
    drawn: factory::Spots,
    /// The port whose wire is in hand, and the card the keys point it at.
    aim: Option<spiral_core::factory_line::canvas::Place>,
    /// The card and the port under the pointer.
    hovered: [Option<factory::Pointed>; 2],
    pan: factory::Pan,
    zoom: factory::Zoom,
    file: gpui::ScrollHandle,
    /// Where the editor is scrolled to.
    page: gpui::ScrollHandle,
    /// The file as the last commit has it.
    committed: Option<String>,
    /// How many commits changed the file, and how many proposals wait.
    /// Versions of the file, and proposals that wait; `None` if they did
    /// not read.
    tally: (usize, Option<usize>),
    /// What the Improve layer says of the line.
    facts: Facts,
    /// How its newest run and its triggers stand, and what its steps may
    /// touch.
    shown: Shown,
    scopes: bool,
    /// The overview, while it stands over the canvas.
    over: Option<factory_acts::Over>,
}

fn worded(all: &BTreeMap<String, String>) -> BTreeMap<String, SharedString> {
    let all = all.iter();
    all.map(|(step, words)| (step.clone(), words.clone().into()))
        .collect()
}

/// Ask where a run's proof goes, and write it there: for a person to read
/// when the name ends in `.md`, else as JSON.
fn save_proof(run: String, dir: &std::path::Path, cx: &mut Context<Shell>) {
    let short: String = run.chars().take(8).collect();
    let asked = cx.prompt_for_new_path(dir, Some(&format!("proof-{short}.json")));
    cx.spawn(async move |this, cx| {
        let Some(path) = asked.await.ok().and_then(Result::ok).flatten() else {
            return;
        };
        let write = move || {
            let proof = proof(&spiral_home(), &run)?;
            let text = match path.extension().is_some_and(|kind| kind == "md") {
                true => proof.markdown(),
                false => proof.json(),
            };
            std::fs::write(&path, text).map_err(|error| error.to_string())?;
            Ok::<_, String>(path)
        };
        let wrote = cx.background_executor().spawn(async move { write() }).await;
        let _ = this.update(cx, |this, cx| {
            this.toast = Some(match wrote {
                Ok(path) => (
                    format!("Proof saved: {}", path.display()),
                    "Its steps, who proved what, and each action at a service. Keys are taken out.",
                ),
                Err(why) => (why, "No proof was saved."),
            });
            cx.notify();
        });
    })
    .detach();
}

/// A project's own sessions while the window is in another project.
#[derive(Default)]
struct Away {
    talk: AgentConversation,
    talk_id: u64,
    blocks: TerminalBlocks,
    folder_tree: Option<WorkingTree>,
    /// What was typed there and not sent.
    prompt: String,
    command_line: String,
    history: Vec<String>,
}

/// A conversation left for a new one; its agent goes on working.
struct Parked {
    project: String,
    id: u64,
    talk: AgentConversation,
}

/// What would end the app and, with it, the runs the window holds.
#[derive(Clone, Copy)]
enum Closing {
    Quit,
    Window,
}

/// A card's open settings.
struct Inspecting {
    project: String,
    place: spiral_core::factory_line::canvas::Place,
    /// The field the keys are on.
    at: usize,
    /// What was typed or chosen, by field: how it stood, and how it is now.
    typed: BTreeMap<&'static str, (String, String)>,
    error: Option<String>,
}

/// What the palette lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PaletteMode {
    #[default]
    Commands,
    /// The sessions to go to.
    Navigation,
    /// The commands the Terminal has run.
    History,
    /// Its line is the current tab's new name.
    Rename,
    /// Sessions, agents, files and work items.
    Search,
    /// The project's files alone.
    Files,
    /// Its line is a line number of the factory file.
    GoToLine,
}

/// The tab the window's Terminal goes by among the conversations' numbers.
const TERMINAL_TAB: u64 = u64::MAX;
/// A list of sessions or commands in the palette stops here.
const PALETTE_ROWS: usize = 10;
/// The most output lines of one block that go into a prompt.
const ATTACHED_LINES: usize = 40;

struct Shell {
    /// The question before closing is up.
    asking_to_close: bool,
    screen: Screen,
    palette_mode: PaletteMode,
    /// The tabs a Close asked to discard once, and when.
    close_armed: Option<(Vec<u64>, bool, u64)>,
    /// The conversation or the Terminal, whichever showed last.
    session: Screen,
    /// What the last click has to say.
    toast: Option<(String, &'static str)>,
    /// Hands an address to the system's browser and says whether it took it.
    /// `None` leaves that to the platform, which says nothing back.
    browser: Option<Opener>,
    /// The Projects sidebar shows where there is room for it: the person's
    /// own choice, which the window's width never writes (issue #4673).
    left_panel: bool,
    /// The panel opened over the content, one the window has no room to stand
    /// beside it.
    overlay: Option<Panel>,
    /// The logo's menu is open.
    logo_menu: bool,
    /// The agent row of the Fleet screen the arrows stand on.
    fleet_at: Option<usize>,
    /// Where the person's shell looks for commands, once it has said.
    on_path: Option<Vec<PathBuf>>,
    /// The shell `on_path` is of; none until the window has started.
    path_shell: Option<std::ffi::OsString>,
    /// Posts a notification on the desktop.
    post_notice: fn(&str),
    /// The bells the Terminal's commands have rung.
    bells: usize,
    /// What of the sessions goes to disk.
    keeper: shell_history::Keeper,
    /// The project's Dashboard, its filter and what it read.
    dashboard: dashboard_acts::Shown,
    /// The list of agents or skills last opened.
    library: shell_library::Shown,
    /// What the open search looks through.
    found: shell_search::Found,
    /// The person's own home folder, for the skills they keep there.
    user_home: Option<std::path::PathBuf>,
    /// How many agents each project can ask.
    agent_counts: BTreeMap<String, usize>,
    /// The sessions of the projects the window is not in.
    away: BTreeMap<String, Away>,
    /// The factory lines opened so far, by project; what is not saved stays.
    factories: BTreeMap<String, Factory>,
    /// Where Spiral keeps its own, and the person's templates there.
    home: std::path::PathBuf,
    templates: Vec<(String, String)>,
    /// Why the person's own templates are not listed.
    templates_error: Option<String>,
    /// The canvas's YAML panel, as wide as the person made it.
    panel_width: f32,
    /// The canvas shows the Improve layer.
    improving: bool,
    /// Reads the shown line's file again and again.
    _factory_task: Option<Task<()>>,
    /// The projects whose folders were last looked for.
    known: Vec<String>,
    /// The screen last drawn, and the ones back and forward go to.
    seen: Screen,
    behind: Vec<Screen>,
    ahead: Vec<Screen>,
    /// Backspace went back and may still be held.
    backed: bool,
    /// Every work item read; the window shows those of the added projects.
    every_item: Vec<spiral_core::state::ItemView>,
    blocks: TerminalBlocks,
    /// The Terminal's command under way.
    command: Option<Reply>,
    command_line: String,
    /// The commands the Terminal has run, with [`Self::history_at`] where
    /// ↑ and ↓ stand among them (issue #3955).
    history: Vec<String>,
    history_at: Option<usize>,
    blocks_view: Option<std::rc::Rc<PaneView>>,
    blocks_scroll: PaneScroll,
    /// The Terminal's folder, once a command has moved it.
    folder_tree: Option<WorkingTree>,
    _command_task: Option<Task<()>>,
    /// Reads the folder the last command left the Terminal in.
    _folder_task: Option<Task<()>>,
    /// The New agent conversation's prompt, kept while another screen shows.
    prompt: String,
    /// The unsent prompts as saved (issue #5086). `None` saves none: the
    /// saved file does not read, or the shell is not the app's.
    drafts: Option<drafts::Drafts>,
    /// The folder a new conversation works in.
    tree: Option<WorkingTree>,
    /// What the New agent conversation screen has to say.
    conversation_notice: Option<(&'static str, &'static str)>,
    talk: AgentConversation,
    /// The agents at work, by the number of their conversation.
    replies: HashMap<u64, Reply>,
    /// The conversations that are not their project's current one.
    parked: Vec<Parked>,
    talk_view: Option<std::rc::Rc<PaneView>>,
    talk_scroll: PaneScroll,
    /// The current conversation's number: its scroll position and its reply.
    talk_id: u64,
    /// The last number given to a conversation.
    talks: u64,
    _reply_tasks: HashMap<u64, Task<()>>,
    _tree_task: Option<Task<()>>,
    healthy: Option<bool>,
    /// There is a trace store and it did not read. No store at all is a
    /// fresh install, which is empty and not broken.
    unreadable: bool,
    /// The thinking chip's words, and what they were worked out for.
    thought: Option<(Thought, SharedString)>,
    last_ingest: Option<String>,
    /// The core's state: the ingested items, the filters, the searches, the
    /// open drill-downs and the one selection. The Inspector, every desk
    /// action and the panes all read that selection.
    state: AppState,
    /// [`core_desk::rows`] of the current state.
    rows: std::rc::Rc<Vec<DeskRow>>,
    /// The first list to arrive picks its first row, once; so does a
    /// notification, which picks its own.
    picked_first: bool,
    /// The chip's picker that is open.
    picker: Option<Picker>,
    /// The folder the branch picker lists, and so the one it switches.
    picker_dir: Option<std::path::PathBuf>,
    /// A branch switch is under way.
    switching: bool,
    /// The person wants the changes panel.
    changes_open: bool,
    /// The folder it reads, and what was read there.
    changes: Option<(std::path::PathBuf, Changes)>,
    changes_scroll: PaneScroll,
    /// Counts the reads that changed something: a new list to paint.
    changes_revision: u64,
    /// The name being edited in place, if any.
    renaming: Option<Renaming>,
    settings: Option<Inspecting>,
    /// The space bar is down on the canvas: a drag moves the view.
    hand: bool,
    /// The text field the keyboard types into.
    field: Option<Field>,
    /// Where each field's caret stands and what its keys can undo
    /// (issue #3947), kept per field.
    edits: std::collections::HashMap<Field, fields::Edit>,
    list_scroll: ListState,
    /// The list's order stands while either runs (issue #5110).
    scroll_hold: Option<gpui::Task<()>>,
    resume_hold: Option<gpui::Task<()>>,
    /// What narrowed and sorted `rows`: a new answer is never held back.
    listed_as: ListedAs,
    /// What runs and what waits in the issue agent's own folder (issue
    /// #3783), read beside every trace ingest.
    facts: DeskFacts,
    /// Actions on their way: a second click is inert until one lands.
    pending: std::collections::BTreeSet<ItemRef>,
    /// The armed stop: (run, issue issue, click instant unix seconds).
    stop_armed: Option<(u64, u64, u64)>,
    /// A project whose Remove was chosen once, and when.
    remove_armed: Option<(String, u64)>,
    /// The newest outcome of a desk action, said beside the Inspector
    /// (issue #3949): `(ok, text, the unix seconds it stops after)` - it
    /// goes away in its own row once its time has passed.
    notice: Option<(bool, String, u64)>,
    /// The GitHub client the desk effects talk to and the issue agent's
    /// folder they act on, when something handed them fakes (issue #3943):
    /// `None` is the production pair — the `gh` client and the folder the
    /// machine names. Tests set both, so the window's own actions can be
    /// waited on in CI without `gh` or the real folder.
    desk_gh: Option<fn() -> Box<dyn GitHub + Send>>,
    desk_dir: Option<std::path::PathBuf>,
    /// The payload this process was launched with (issue #1517), held
    /// until the first ingest lands - navigation needs the row list -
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
    palette_scroll: gpui::ScrollHandle,
    /// The selection and words the list last scrolled to; the wheel moves it
    /// freely until one of them changes.
    palette_followed: Option<(usize, String)>,
    blink: Blink<Types>,
    /// Where the person moved sessions in the sidebar.
    tab_order: TabOrder,
    /// The Terminal's search, while its line is open.
    find: Option<viewing::Finding>,
    /// The look the lists were last measured with.
    drawn_look: Look,
    /// How many times this window has been painted.
    paints: u64,
    /// The feed's words as of the last read.
    stream_said: Option<String>,
    /// The Fleet screen, the Inspector and the sidebar as of the last read.
    drawn: Option<Drawn>,
}

/// What the Fleet screen, the Inspector and the sidebar say at one time.
type Drawn = (
    core_desk::Overview,
    Option<InspectorView>,
    Vec<projects::Project>,
);

impl Shell {
    /// Keep the caret blinking in the field the keyboard types into.
    fn follow_caret(&mut self, window: &Window, cx: &mut Context<Self>) {
        let typing = self
            .edit_target()
            .map(|field| {
                let edit = self.edits.get(&field);
                let edit = edit.map(|edit| (edit.caret, edit.anchor));
                Typing::new(Types::Field(field), self.field_text(field), edit)
            })
            .or_else(|| {
                let line = self.shown_factory()?;
                let writes = self.screen == Screen::FactoryFile && !self.palette_open;
                let caret = line.draft.caret;
                let caret = Some((caret.at, caret.anchor));
                writes.then(|| Typing::new(Types::FactoryFile, line.draft.text(), caret))
            });
        self.blink
            .follow(typing, |this: &mut Self| &mut this.blink, window, cx);
    }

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
            let (read, names, facts, handoff) = cx
                .background_executor()
                .spawn(async {
                    let names = rename::read_aliases(&spiral_home());
                    (read_ingest(), names, desk::read_facts(), poll_handoff())
                })
                .await;
            this.update(cx, |this, cx| this.tick(read, names, facts, handoff, cx))
                .ok();
            cx.background_executor().timer(Duration::from_secs(2)).await;
        });
        // Without a window to say so, nothing goes on working.
        cx.on_app_quit(|this, _| {
            this.keep_drafts();
            this.flush_history();
            this.replies.clear();
            this.command = None;
            async {}
        })
        .detach();
        let mut shell = Self {
            pending_payload: payload,
            _ingest_task: Some(task),
            ..Self::idle(cx)
        };
        shell.restore_drafts();
        shell.follow_folders(cx);
        // A file that does not read is said once, by the line below.
        let _ = spiral_gpui::agent_prefs::load(&shell.home);
        if let Some(why) = look::load(&shell.home) {
            shell.toast = Some((why, "It is left as it is."));
        }
        shell.post_notice = desktop_notice;
        shell.start_as_chosen(cx);
        shell
    }

    /// Take in what the 2 second read found. An unrelated update (issue
    /// #5234) does not repaint a quiet list.
    fn tick(
        &mut self,
        read: Option<(Vec<spiral_core::state::ItemView>, Option<String>)>,
        names: Option<BTreeMap<String, String>>,
        facts: Option<desk::DeskFacts>,
        handoff: HandoffPoll,
        cx: &mut Context<Self>,
    ) {
        loader::follow_reduce_motion(cx);
        let mut changed = false;
        // Stale things go quiet (issue #3949): a notice is said
        // while it is true, the armed stop while it still waits.
        if self.expire(self.now_secs()) {
            cx.notify();
        }
        if let Some(facts) = facts {
            changed |= self.facts != facts;
            self.state.desk.daemon = Some(facts.snapshot());
            self.facts = facts;
        }
        // The notification deep-link (issue #1517): the payload
        // this process launched with, or one a fresh process
        // forwarded to the running instance. Resolved and
        // navigated once, then dropped.
        let focus = matches!(handoff, HandoffPoll::Focus);
        let payload = self.pending_payload.take().or(match handoff {
            HandoffPoll::Payload(payload) => Some(payload),
            HandoffPoll::None | HandoffPoll::Focus => None,
        });
        changed |= payload.is_some() || focus;
        if let Some(payload) = payload {
            self.apply_notification(payload, cx);
        }
        // Issue #3944: a plain second launch asks the running
        // window to come forward rather than opening a second.
        if focus {
            self.bring_to_front(cx);
        }
        // A table that does not read keeps the names in hand.
        if let Some(names) = names {
            changed |= self.state.aliases != names;
            self.state.aliases = names;
        }
        let health = (self.healthy, self.unreadable);
        match read {
            Some((views, last)) => {
                // A store that reads is not thereby a live feed
                // (issue #3951): healthy is the freshness of the
                // newest ingested span, not the fact of the read.
                let age = last
                    .as_deref()
                    .and_then(|ts| ingest_age_secs(ts, SystemTime::now()));
                self.healthy = Some(feed_is_fresh(age));
                self.unreadable = false;
                self.last_ingest = last;
                changed |= self.every_item != views;
                self.state.items = views;
                let known = projects::known(&self.state);
                self.every_item = std::mem::take(&mut self.state.items);
                self.show_items();
                if self.known != known {
                    self.known = known;
                    self.follow_folders(cx);
                }
            }
            None => {
                self.healthy = Some(false);
                self.unreadable = spiral_home().join("traces").exists();
            }
        }
        // The words the Inspector says of the feed move with the clock.
        let age = self
            .last_ingest
            .as_deref()
            .and_then(|ts| ingest_age_secs(ts, SystemTime::now()));
        let stream = stream_words(self.healthy, age);
        changed |= health != (self.healthy, self.unreadable) || stream != self.stream_said;
        self.stream_said = stream;
        let (rows, picked) = (self.rows.clone(), self.picked_first);
        self.settle(cx);
        changed |= !std::rc::Rc::ptr_eq(&rows, &self.rows) || picked != self.picked_first;
        // Ages and states that move with the clock, outside the rows.
        self.state.desk.own = self.own_sessions();
        let drawn = Some((
            core_desk::overview(&self.state),
            core_desk::inspector(&self.state),
            projects::projects(&self.state),
        ));
        changed |= drawn != self.drawn;
        self.drawn = drawn;
        if changed || !self.quiet() {
            cx.notify();
        }
    }

    /// Nothing on screen moves by itself: the list, with no run going and
    /// nothing open over it. Anywhere else every read repaints.
    fn quiet(&self) -> bool {
        self.screen == Screen::Fleet
            && self.open_pane.is_none()
            && !self.palette_open
            && self.settings.is_none()
            && self.renaming.is_none()
            && self.facts.live.is_empty()
            && !self.own_sessions().iter().any(|own| own.busy)
    }

    /// What the chosen settings ask of a window that has just opened.
    fn start_as_chosen(&mut self, cx: &mut Context<Self>) {
        cx.set_quit_mode(settings_window::quit_mode());
        let version = option_env!("SPIRAL_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
        if prefs::updated(&self.home, version) && prefs::on(Switch::Changelog) {
            let title = format!("Spiral was updated to {version}");
            self.toast = Some((title, "Help > View Latest Changelog says what is new."));
        }
        self.start_mode();
        self.find_path(cx);
    }

    /// Ask the chosen shell where it looks for commands, once for each shell.
    fn find_path(&mut self, cx: &mut Context<Self>) {
        let shell = agent::shell();
        if self.path_shell.as_ref() == Some(&shell) {
            return;
        }
        self.path_shell = Some(shell.clone());
        // Unknown until it answers: no command is underlined by the old one.
        self.on_path = None;
        cx.spawn(async move |this, cx| {
            let asked = shell.clone();
            let dirs = cx
                .background_executor()
                .spawn(async move { agent::path_of(&asked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.path_shell.as_ref() == Some(&shell) {
                    this.on_path = dirs;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Show the Terminal where new sessions are chosen to begin in it.
    fn start_mode(&mut self) {
        if prefs::picked(Choice::Mode) == "terminal" {
            (self.screen, self.session) = (Screen::Terminal, Screen::Terminal);
            self.field = self.own_field();
        }
    }

    /// The colors of the command line, and the underline under a command
    /// that is nowhere to be found.
    fn command_marks(&self) -> Vec<(std::ops::Range<usize>, Mark)> {
        let dir = self.terminal_folder();
        let known = |word: &str| match (word.contains('/'), &dir, &self.on_path) {
            (true, Some(dir), _) => dir.join(word).exists(),
            (false, _, Some(path)) => path.iter().any(|at| at.join(word).is_file()),
            _ => true,
        };
<<<<<<< HEAD
        let issue = view
            .item
            .as_ref()
            .map(|i| format!("{}/{}#{}", i.owner, i.repo, i.issue))
            .unwrap_or_else(|| "—".into());
        let (glyph, label) = match view.state {
            Some(ItemState::Queued) => ("○", "queued"),
            Some(ItemState::Building) => ("●", "building"),
            Some(ItemState::Verifying) => ("●", "verifying"),
            Some(ItemState::ReviewPending) => ("○", "review pending"),
            Some(ItemState::AwaitingApproval) => ("○", "awaiting approval"),
            Some(ItemState::Merged) => ("✓", "merged"),
            Some(ItemState::Released) => ("✓", "released"),
            Some(ItemState::Parked) => ("⚡", "parked"),
            Some(ItemState::Failed) => ("⚡", "failed"),
            _ => ("○", "seen"),
=======
        let underline = prefs::on(Switch::Underline);
        let known = underline.then_some(&known as &dyn Fn(&str) -> bool);
        syntax::marks(&self.command_line, prefs::on(Switch::Highlight), known)
    }

    /// An agent's reply or a command has ended: say so where asked.
    /// `seen` is whether the session it ended in is on screen.
    fn finished(&mut self, title: &str, in_app: bool, seen: bool, cx: &mut Context<Self>) {
        if in_app && !seen && prefs::on(Switch::AgentNotices) {
            self.toast = Some((title.into(), "Its session has what it said."));
        }
        if cx.active_window().is_none() && prefs::on(Switch::DesktopNotices) {
            (self.post_notice)(title);
        }
    }

    /// Ring for a command's output that asks for the bell.
    fn ring(&mut self, lines: &[String], cx: &mut Context<Self>) {
        if !prefs::on(Switch::Bell) || !lines.iter().any(|line| line.contains('\x07')) {
            return;
        }
        self.bells += 1;
        if let Some(window) = cx.windows().first() {
            let _ = window.update(cx, |_, window, _| window.play_system_bell());
        }
    }

    /// Read the projects' folders and the working tree of the one the window
    /// is in, now and every so often from here on.
    fn follow_folders(&mut self, cx: &mut Context<Self>) {
        self._tree_task = Some(cx.spawn(async move |this, cx| loop {
            let Ok((dir, known, home)) = this.update(cx, |this, _| {
                (this.work_dir(), this.known.clone(), this.home.clone())
            }) else {
                return;
            };
            let dir_read = dir.clone();
            let (tree, folders, counts) = cx
                .background_executor()
                .spawn(async move {
                    let folders = folders::added(&home).map(|added| folders::read(&added, &known));
                    let mut counts = BTreeMap::new();
                    for (key, folder) in folders.iter().flat_map(|folders| &folders.found) {
                        let dir = std::path::Path::new(&folder.path);
                        if let Ok(all) = spiral_gpui::library::agents(&home, key, dir) {
                            counts.insert(key.clone(), all.len());
                        }
                    }
                    (dir.and_then(|dir| working_tree(&dir)), folders, counts)
                })
                .await;
            let updated = this.update(cx, |this, cx| {
                let folders = match folders {
                    Ok(folders) => folders,
                    Err(why) => {
                        this.toast = Some((
                            why,
                            "It is left as it is. Earlier lists are in projects-backups.",
                        ));
                        cx.notify();
                        return false;
                    }
                };
                let mut changed = this.tree != tree
                    || this.state.desk.folders != folders.found
                    || this.agent_counts != counts;
                this.agent_counts = counts;
                changed |= this.take(folders);
                this.refresh_blocks(cx);
                this.refresh_talk(cx);
                this.tree = tree;
                if this._folder_task.is_none() && this.blocks.folder().is_some() {
                    this.read_terminal_folder(cx);
                }
                if changed {
                    this.show_items();
                    cx.notify();
                }
                this.read_changes(cx);
                // The first read of the folders says which tree to read.
                this.work_dir() != dir_read
            });
            let Ok(moved) = updated else {
                return;
            };
            if !moved {
                cx.background_executor().timer(TREE_EVERY).await;
            }
        }));
    }

    /// Take in the folders just read, and move what is kept under a key that
    /// changed. Says whether a saved prompt came back.
    fn take(&mut self, folders: folders::Folders) -> bool {
        // The first read after a start goes back to where the window was.
        let first = !self.state.desk.folders_read;
        let nowhere = self.state.desk.place.is_none();
        if first && nowhere {
            match Kept::read(&self.home) {
                Ok(kept) => {
                    self.state.desk.place = kept
                        .project
                        .filter(|project| folders.found.contains_key(project));
                }
                Err(why) => self.toast = Some((why, "It is left as it is.")),
            }
        }
        let renamed = projects::take_folders(&mut self.state.desk, folders.found, folders.home);
        projects::rekey(&mut self.factories, &renamed);
        projects::rekey(&mut self.away, &renamed);
        if let Some(drafts) = &mut self.drafts {
            projects::rekey(drafts, &renamed);
        }
        self.tab_order.rekey(&renamed);
        for parked in &mut self.parked {
            if let Some((_, new)) = renamed.iter().find(|(old, _)| *old == parked.project) {
                parked.project = new.clone();
            }
        }
        // A Terminal used before there was a project ran elsewhere; it does
        // not become the project's. One still running keeps the window out
        // of any project until it ends.
        if nowhere && self.state.desk.place.is_some() {
            if self.blocks.running() {
                self.state.desk.place = None;
            } else {
                self.blocks = Default::default();
                self.folder_tree = None;
            }
        }
        if first {
            self.read_history();
        }
        self.place_history();
        if first && self.talk.is_empty() && prefs::on(Switch::Restore) {
            self.restore_agent();
        }
        (first || (nowhere && self.state.desk.place.is_some())) && self.restore_prompt()
    }

    /// Read the prompts saved before the last quit (issue #5086). The one of
    /// the project the window opens in shows once the folders are read.
    fn restore_drafts(&mut self) {
        match drafts::read(&self.home) {
            Ok(drafts) => self.drafts = Some(drafts),
            Err(why) => {
                self.toast = Some((why, "Prompts are not saved until that file is put right."));
            }
        }
    }

    /// The window has just found which project it is in, if any: put its
    /// saved words in the prompt, ahead of any typed before that was known.
    /// Words typed with no project go with the window into the first one.
    fn restore_prompt(&mut self) -> bool {
        let Some(drafts) = &mut self.drafts else {
            return false;
>>>>>>> origin/master
        };
        let place = self.state.desk.place.clone();
        if place.is_some() && drafts.get("") == Some(&self.prompt) {
            drafts.remove("");
        }
        let kept = match place {
            Some(place) => drafts.get(&place).cloned().or_else(|| drafts.remove("")),
            None => drafts.get("").cloned(),
        };
        let Some(mut words) = kept else {
            return false;
        };
        if !self.prompt.is_empty() && self.prompt != words {
            words = format!("{words}\n{}", self.prompt);
        }
        self.edits
            .insert(Field::Prompt, fields::Edit::at_end(&words));
        self.prompt = words;
        true
    }

    /// A removed project's unsent prompt goes with it.
    fn drop_draft(&mut self, project: &str) {
        let Some(drafts) = &mut self.drafts else {
            return;
        };
        if drafts.remove(project).is_none() {
            return;
        }
        if let Err(why) = drafts::write(&self.home, drafts) {
            self.toast = Some((why, "Its prompt is still in that file."));
        }
    }

    /// Save every project's unsent prompt, when one changed. A sent or
    /// erased prompt leaves the file.
    fn keep_drafts(&mut self) {
        let Some(kept) = &self.drafts else {
            return;
        };
        let mut drafts = kept.clone();
        let mut put = |project: &str, words: &str| {
            if words.is_empty() {
                drafts.remove(project);
            } else {
                drafts.insert(project.to_string(), words.to_string());
            }
        };
        for (project, away) in &self.away {
            put(project, &away.prompt);
        }
        // Before the folders are read, nobody knows whose the prompt is.
        match &self.state.desk.place {
            Some(place) => put(place, &self.prompt),
            None if self.state.desk.folders_read => put("", &self.prompt),
            None => {}
        }
        if drafts == *kept {
            return;
        }
        if let Err(why) = drafts::write(&self.home, &drafts) {
            self.toast = Some((why, "The prompt is kept only while the window is open."));
        }
        self.drafts = Some(drafts);
    }

    fn added(&self, item: &spiral_core::span::ItemRef) -> bool {
        let repo = format!("{}/{}", item.owner, item.repo);
        self.state
            .desk
            .folders
            .keys()
            .any(|key| key.eq_ignore_ascii_case(&repo))
    }

    /// Show the work items of the added projects.
    fn show_items(&mut self) {
        self.state.items = projects::only_added(&self.every_item, &self.state.desk.folders);
        // Nothing acts on a work item of a project that is gone. Before the
        // folders are read, nobody knows what is.
        let gone = self.state.desk.folders_read
            && self
                .state
                .selected
                .as_ref()
                .is_some_and(|item| !self.added(item));
        if gone {
            self.state.selected = None;
        }
    }

    /// Take a project off the list. Nothing on disk is deleted.
    fn remove_project(&mut self, key: &str, cx: &mut Context<Self>) {
        let own = self.own_sessions();
        if own.iter().any(|one| one.project == key && one.busy) {
            self.refuse(key, NoStart::Busy);
            return;
        }
        let Some(folder) = self.state.desk.folders.get(key) else {
            return;
        };
        // Its conversations and Terminal live only in the window: a second
        // click says to lose them.
        let now = self.now_secs();
        let armed = matches!(&self.remove_armed, Some((armed, at))
            if armed == key && now.saturating_sub(*at) <= STOP_CONFIRM_SECONDS);
        if !armed && own.iter().any(|one| one.project == key) {
            self.remove_armed = Some((key.to_string(), now));
            self.toast = Some((
                format!("{key} has open sessions"),
                "Choose Remove again to discard them.",
            ));
            return cx.notify();
        }
        self.remove_armed = None;
        let folder = std::path::PathBuf::from(&folder.path);
        if let Err(why) = folders::remove(&self.home, &folder, Removal::Person) {
            self.toast = Some((why, "The project was not removed."));
            return;
        }
        self.away.remove(key);
        self.parked.retain(|one| one.project != key);
        self.drop_draft(key);
        let desk = &mut self.state.desk;
        desk.folders.remove(key);
        desk.open_projects.remove(key);
        if desk.home.as_deref() == Some(key) {
            desk.home = None;
        }
        let next = desk.folders.keys().next().cloned();
        if desk.place.as_deref() == Some(key) {
            desk.place = None;
            self.talks += 1;
            let fresh = Away {
                talk_id: self.talks,
                ..Away::default()
            };
            (self.talk, self.talk_id) = (fresh.talk, fresh.talk_id);
            (self.blocks, self.folder_tree) = (fresh.blocks, None);
            (self.prompt, self.command_line) = (String::new(), String::new());
            self.history.clear();
            self.history_at = None;
            self.edits.remove(&Field::Prompt);
            self.edits.remove(&Field::Command);
            self.tree = None;
            self._folder_task = None;
            // Into another project the way a click goes, so that what was
            // left there comes back.
            if let Some(next) = next {
                self.enter(&next, false, cx);
            }
        }
        self.show_items();
        self.follow_folders(cx);
        self.keep_history(cx);
        cx.notify();
    }

    /// Pick a folder and keep it as a project.
    fn add_project(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await.ok().and_then(Result::ok).flatten();
            let Some(folder) = chosen.and_then(|all| all.into_iter().next()) else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.add_folder(&folder, cx));
        })
        .detach();
    }

    /// Keep the picked folder, or say why not.
    fn add_folder(&mut self, folder: &std::path::Path, cx: &mut Context<Self>) {
        match folders::add(&self.home, folder, &self.known) {
            // Read again at once.
            Ok(()) => self.follow_folders(cx),
            Err(why) => self.toast = Some((why, "The project was not added.")),
        }
        cx.notify();
    }

    /// The folder new sessions work in. `None` when the project the window is
    /// in has none any more.
    fn work_dir(&self) -> Option<std::path::PathBuf> {
        projects::work_folder(&self.state.desk, None).map(Into::into)
    }

    /// Say why no session can start in a project.
    fn refuse(&mut self, project: &str, why: NoStart) {
        let name = project.rsplit('/').next().unwrap_or(project);
        self.toast = Some(match why {
            NoStart::Looking => (
                "Still looking for your projects".into(),
                "Try again in a moment.",
            ),
            NoStart::NoFolder => (
                format!("No folder for {name} on this Mac"),
                "Add its folder with + in the sidebar.",
            ),
            NoStart::Busy => (
                "A session is still at work".into(),
                "Stop it, or wait for it, before you go to another project.",
            ),
        });
    }

    /// Bring the window into a project: its conversation and Terminal come
    /// back with what was typed there, and those of the project it leaves are
    /// kept. `start` when a session is to start there, which takes a folder.
    /// `false`, with the reason said, when it cannot.
    fn enter(&mut self, key: &str, start: bool, cx: &mut Context<Self>) -> bool {
        self.state.desk.own = self.own_sessions();
        let desk = &self.state.desk;
        let may = if start {
            projects::may_start(desk, key)
        } else {
            projects::may_enter(desk, key)
        };
        // A command run before there was any project has no place to be
        // kept in; it ends before the window goes into one.
        let loose = desk.place.is_none() && self.blocks.running();
        let may = if loose { Err(NoStart::Busy) } else { may };
        if let Err(why) = may {
            self.refuse(key, why);
            return false;
        }
        if desk.place.as_deref() == Some(key) {
            return true;
        }
        let back = self.away.remove(key).unwrap_or_else(|| {
            self.talks += 1;
            let saved = self.drafts.as_ref().and_then(|drafts| drafts.get(key));
            Away {
                talk_id: self.talks,
                prompt: saved.cloned().unwrap_or_default(),
                ..Away::default()
            }
        });
        let left = Away {
            talk: std::mem::replace(&mut self.talk, back.talk),
            talk_id: std::mem::replace(&mut self.talk_id, back.talk_id),
            blocks: std::mem::replace(&mut self.blocks, back.blocks),
            folder_tree: std::mem::replace(&mut self.folder_tree, back.folder_tree),
            prompt: std::mem::replace(&mut self.prompt, back.prompt),
            command_line: std::mem::replace(&mut self.command_line, back.command_line),
            history: std::mem::replace(&mut self.history, back.history),
        };
        if let Some(place) = self.state.desk.place.replace(key.to_string()) {
            self.away.insert(place, left);
        }
        self.history_at = None;
        // The carets of the lines that just changed.
        self.edits.remove(&Field::Prompt);
        self.edits.remove(&Field::Command);
        self.tree = None;
        self.follow_folders(cx);
        // What was still being read is about the other project.
        self._folder_task = None;
        if self.blocks.folder().is_some() {
            self.read_terminal_folder(cx);
        }
        if self.talk.is_empty() && self.talk.agent().is_none() {
            self.restore_agent();
        }
        if self.talk.is_empty() && self.blocks.is_empty() {
            self.start_mode();
        }
        self.keep(|kept| kept.project = Some(key.to_string()));
        self.refresh_talk(cx);
        self.refresh_blocks(cx);
        true
    }

    /// The conversations and Terminals with something in them.
    fn own_sessions(&self) -> Vec<OwnSession> {
        let mut own = Vec::new();
        let mut add = |project: &str, id, kind, name: &str, busy, active| {
            own.push(OwnSession {
                project: project.to_string(),
                id,
                kind,
                name: name.to_string(),
                busy,
                active,
            })
        };
        let place = self.state.desk.place.as_ref();
        let current = place.map(|place| (place, self.talk_id, &self.talk, &self.blocks, true));
        let away = self
            .away
            .iter()
            .map(|(place, away)| (place, away.talk_id, &away.talk, &away.blocks, false));
        for (place, id, talk, blocks, here) in current.into_iter().chain(away) {
            if let Some(title) = talk.title() {
                let active = here && self.screen == Screen::NewConversation;
                let busy = talk.replying();
                add(place, id, OwnKind::Conversation, title, busy, active);
            }
            if !blocks.is_empty() {
                let active = here && self.screen == Screen::Terminal;
                let busy = blocks.running();
                let name = blocks.name().unwrap_or("Terminal");
                add(place, TERMINAL_TAB, OwnKind::Terminal, name, busy, active);
            }
        }
        for one in &self.parked {
            if let Some(title) = one.talk.title() {
                let busy = one.talk.replying();
                let kind = OwnKind::Conversation;
                add(&one.project, one.id, kind, title, busy, false);
            }
        }
        // Oldest first, whichever is current; the Terminal comes last.
        own.sort_by_key(|session| session.id);
        self.tab_order.apply(&mut own);
        own
    }

    /// Show or hide the Projects sidebar. Where it stands beside the content
    /// this is the person's choice; where it does not, it opens over the
    /// content for now and the choice stays as it was.
    fn toggle_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if Panel::Projects.docks(layout::mode(width_of(window))) {
            self.left_panel = !self.left_panel;
        } else {
            self.toggle_overlay(Panel::Projects);
        }
        self.reflow(window, cx);
        cx.notify();
    }

    /// Stand the projects sidebar up and put the keys in its search.
    fn show_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if Panel::Projects.docks(layout::mode(width_of(window))) {
            self.left_panel = true;
        } else {
            self.overlay = Some(Panel::Projects);
        }
        self.reflow(window, cx);
        self.palette_open = false;
        self.field = Some(Field::Projects);
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// Ask for a line number, over the factory file only.
    fn ask_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.screen != Screen::FactoryFile || self.factory().is_none() {
            self.toast = Some((
                "No file to go through".into(),
                "Open a factory's YAML file first.",
            ));
            return cx.notify();
        }
        self.open_palette(window, cx);
        self.palette_mode = PaletteMode::GoToLine;
    }

    /// The one row of Go to Line: none while the number names no line.
    fn line_rows(&self) -> Vec<(SharedString, SharedString, PaletteAction)> {
        let Some(factory) = self.shown_factory() else {
            return Vec::new();
        };
        let lines = factory.draft.text().split('\n').count();
        match self.palette_query.parse::<usize>() {
            Ok(line) if (1..=lines).contains(&line) => vec![(
                format!("Go to line {}", self.palette_query).into(),
                format!("of {lines}").into(),
                PaletteAction::Line(line),
            )],
            _ => Vec::new(),
        }
    }

    /// Put the caret at the start of a line of the file, and show it.
    fn go_to_line(&mut self, number: usize, cx: &mut Context<Self>) {
        let Some(line) = self.factory() else {
            return;
        };
        let at = line
            .draft
            .text()
            .split_inclusive('\n')
            .take(number.saturating_sub(1))
            .map(str::len)
            .sum();
        line.draft.point(at, false);
        reveal(line);
        cx.notify();
    }

    fn toggle_overlay(&mut self, panel: Panel) {
        self.overlay = (self.overlay != Some(panel)).then_some(panel);
    }

    /// Open a panel over the content where it does not stand beside it.
    fn reveal(&mut self, panel: Panel, window: &Window) {
        if !panel.docks(layout::mode(width_of(window))) {
            self.overlay = Some(panel);
        }
    }

    /// Whether the screen has this panel at all.
    fn has_panel(&self, panel: Panel) -> bool {
        match panel {
            Panel::Projects => true,
            Panel::Inspector => self.has_inspector(),
            Panel::Blocks => self.screen == Screen::Factory,
            Panel::Facts => self.screen == Screen::FactoryFile,
            Panel::Changes => self.changes_open && self.on_session(),
            Panel::SettingsNav => false,
        }
    }

    /// The panel stands beside the content in a window this wide.
    fn docked(&self, panel: Panel, width: f32) -> bool {
        self.has_panel(panel)
            && panel.docks(layout::mode(width))
            && (panel != Panel::Projects || self.left_panel)
    }

    fn panel_shows(&self, panel: Panel, width: f32) -> bool {
        self.docked(panel, width) || self.overlay == Some(panel)
    }

    /// Bring what is open in line with the window's width and screen, at every
    /// paint and so at every resize: an overlay whose panel now stands beside
    /// the content, or whose screen is gone, closes, and the keys leave a panel
    /// that no longer shows.
    fn reflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = width_of(window);
        let mode = layout::mode(width);
        self.overlay = self
            .overlay
            .filter(|panel| !panel.docks(mode) && self.has_panel(*panel));
        if !self.panel_shows(Panel::Projects, width) {
            if self.field == Some(Field::Projects) {
                self.field = self.own_field();
            }
            if self.fleet_focus.is_focused(window) {
                window.focus(&self.root_focus, cx);
            }
        }
        if !self.on_session() {
            self.close_picker();
        }
        if !self.panel_shows(Panel::Inspector, width) && self.inspector_focus.is_focused(window) {
            window.focus(&self.root_focus, cx);
        }
        // A step's editor lives under its picked card. However the pick
        // moved (a block added, a template, the file read again), the
        // keys leave a name that no longer shows.
        if let Some(Renaming {
            target: Target::Step(place, id),
            ..
        }) = &self.renaming
        {
            let shown = self.screen == Screen::Factory
                && self.state.desk.place.as_ref() == Some(place)
                && self.factories.get(place).is_some_and(
                    |line| matches!(&line.draft.picked, Some(Place::Step(picked)) if picked == id),
                );
            if !shown {
                self.end_rename();
            }
        }
    }

    /// An open panel over the content, against its side of it. A press beside
    /// it closes it; the blocks have no backdrop, so one can be dragged from
    /// them to the canvas.
    fn overlay_layer(
        &self,
        panel: Panel,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let held = div()
            .absolute()
            .top_0()
            .bottom_0()
            .flex()
            .flex_row()
            .occlude()
            .debug_selector(|| "overlay-panel".into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(content);
        let held = match panel {
            Panel::Projects | Panel::Blocks => held.left_0(),
            Panel::Inspector | Panel::Facts | Panel::Changes | Panel::SettingsNav => held.right_0(),
        };
        if panel == Panel::Blocks {
            return held;
        }
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right_0()
            .occlude()
            .bg(rgb(GROUND).opacity(0.55))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.overlay = None;
                    cx.notify();
                }),
            )
            .child(held)
    }

    /// The shell before its first ingest, reading nothing.
    fn idle(cx: &mut Context<Self>) -> Self {
        let list_scroll = items_list(0);
        let this = cx.entity().downgrade();
        list_scroll.set_scroll_handler(move |_, _, cx| {
            // A closed shell has no order to hold.
            let _ = this.update(cx, |shell, cx| shell.hold_for_scroll(cx));
        });
        Self {
            paints: 0,
            stream_said: None,
            drawn: None,
            asking_to_close: false,
            screen: Screen::NewConversation,
            session: Screen::NewConversation,
            toast: None,
            browser: (!cfg!(test)).then_some(system_browser as Opener),
            left_panel: true,
            overlay: None,
            logo_menu: false,
            fleet_at: None,
            on_path: None,
            path_shell: None,
            post_notice: |_| {},
            bells: 0,
            keeper: Default::default(),
            library: Default::default(),
            dashboard: Default::default(),
            found: Default::default(),
            user_home: (!cfg!(test))
                .then(|| std::env::var_os("HOME").map(Into::into))
                .flatten(),
            agent_counts: BTreeMap::new(),
            away: BTreeMap::new(),
            factories: BTreeMap::new(),
            _factory_task: None,
            home: own_home(),
            templates: Vec::new(),
            templates_error: None,
            panel_width: spiral_gpui::factory_panel::DRAWN,
            improving: false,
            known: Vec::new(),
            seen: Screen::NewConversation,
            behind: Vec::new(),
            ahead: Vec::new(),
            backed: false,
            every_item: Vec::new(),
            blocks: TerminalBlocks::default(),
            command: None,
            command_line: String::new(),
            history: Vec::new(),
            history_at: None,
            blocks_view: None,
            blocks_scroll: PaneScroll::default(),
            folder_tree: None,
            _command_task: None,
            _folder_task: None,
            prompt: String::new(),
            drafts: None,
            tree: None,
            conversation_notice: None,
            talk: AgentConversation::default(),
            replies: HashMap::new(),
            parked: Vec::new(),
            talk_view: None,
            talk_scroll: PaneScroll::default(),
            talk_id: 0,
            talks: 0,
            _reply_tasks: HashMap::new(),
            _tree_task: None,
            healthy: None,
            unreadable: false,
            thought: None,
            last_ingest: None,
            state: AppState::default(),
            rows: std::rc::Rc::default(),
            picked_first: false,
            renaming: None,
            settings: None,
            hand: false,
            field: Some(Field::Prompt),
            edits: std::collections::HashMap::new(),
            picker: None,
            picker_dir: None,
            switching: false,
            changes_open: false,
            changes: None,
            changes_scroll: PaneScroll::default(),
            changes_revision: 0,
            list_scroll,
            scroll_hold: None,
            resume_hold: None,
            listed_as: ListedAs::default(),
            facts: DeskFacts::default(),
            pending: std::collections::BTreeSet::new(),
            stop_armed: None,
            remove_armed: None,
            notice: None,
            desk_gh: None,
            desk_dir: None,
            pending_payload: None,
            follow: Follow::default(),
            review: Review::default(),
            open_pane: None,
            pane_view: None,
            pane_scroll: PaneScroll::default(),
            _ingest_task: None,
            fleet_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            work_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            inspector_focus: cx.focus_handle().tab_stop(true).tab_index(2),
            root_focus: cx.focus_handle(),
            focused_once: false,
            palette_open: false,
            palette_query: String::new(),
            palette_mode: PaletteMode::default(),
            close_armed: None,
            palette_selected: 0,
            palette_scroll: Default::default(),
            palette_followed: None,
            blink: Blink::default(),
            tab_order: Default::default(),
            find: None,
            drawn_look: look::current(),
        }
    }
}

/// Input to the core's state, and the state back to what is painted.
impl Shell {
    /// Fold one message. The effects are requests to the egui app's worker;
    /// this shell has none and reads the trace on its own ingest tick.
    fn fold(&mut self, msg: Msg) {
        drop(update(&mut self.state, msg));
    }

    fn send(&mut self, msg: Msg, cx: &mut Context<Self>) {
        self.fold(msg);
        self.refresh(cx);
    }

    /// Rebuild the rows, then move the followed log, the read change and the
    /// pane along with the selection.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.settle(cx);
        cx.notify();
    }

    /// Bring the rows, the followed log and the pane up to date. The caller
    /// says whether that is to be painted.
    fn settle(&mut self, cx: &mut Context<Self>) {
        self.state.now = self.now_secs();
        let mut rows = core_desk::rows(&self.state);
        let asked = (
            self.state.filter.clone(),
            self.state.desk.stage,
            self.state.desk.agent.clone(),
            self.state.desk.sort,
            self.state.desk.show_archived,
        );
        if asked == self.listed_as && (self.scroll_hold.is_some() || self.resume_hold.is_some()) {
            rows = core_desk::hold_order(&self.rows, rows);
        }
        self.listed_as = asked;
        if rows != *self.rows {
            keep_place(&self.list_scroll, rows.len());
            self.rows = std::rc::Rc::new(rows);
        }
        if !self.picked_first {
            if let Some(first) = self.rows.first().map(|row| row.item.clone()) {
                self.picked_first = true;
                self.fold(Msg::Select(first));
            }
        }
        // Another row's name is not this editor's to change.
        let target = self.desk_target();
        if matches!(&self.renaming, Some(Renaming { target: Target::Item(item), .. }) if Some(item) != target.as_ref())
        {
            self.end_rename();
        }
        self.follow(cx);
        self.read_review(cx);
        self.refresh_pane();
    }

    fn act(&mut self, action: ShellAction, window: &mut Window, cx: &mut Context<Self>) {
        // The pointer crossing a card or a port is no click: what the last
        // one had to say stands.
        if !matches!(action, ShellAction::Factory(factory::Act::Hover(..))) {
            self.toast = None;
        }
        let menu_was_open = std::mem::take(&mut self.logo_menu);
        if !matches!(action, ShellAction::PickRow(_)) {
            self.close_picker();
        }
        cx.notify();
        match action {
            ShellAction::Session(act) => self.session_act(act, window, cx),
            // Only the Settings window draws these.
            ShellAction::Prefs(_) | ShellAction::Listed(_) | ShellAction::Key(_) => {}
            ShellAction::PickRow(at) => self.pick_row(at, window, cx),
            ShellAction::Find(act) => self.act_on_find(act, cx),
            ShellAction::JumpToBottom(card) => self.jump_to_bottom(card, cx),
            ShellAction::PickBlock(at) => {
                self.blocks.pick(at);
                self.refresh_blocks(cx);
            }
            // The Settings window's own.
            ShellAction::Look(_) => {}
            ShellAction::TogglePanel(panel) => self.toggle_overlay(panel),
            ShellAction::ToggleArchived => {
                self.send(Msg::Desk(core_desk::DeskMsg::ToggleArchived), cx)
            }
            ShellAction::StartRename => self.start_rename(window, cx),
            ShellAction::CommitRename => self.commit_rename(cx),
            ShellAction::CancelRename => self.end_rename(),
            ShellAction::ToggleLogoMenu => self.logo_menu = !menu_was_open,
            ShellAction::Menu(command) => self.run_menu(command, window, cx),
            ShellAction::ToggleProject(key) => {
                self.send(Msg::Desk(core_desk::DeskMsg::ToggleProject(key)), cx)
            }
            ShellAction::OpenSession(project, id) => {
                if self.enter(&project, false, cx) {
                    self.open_session(id, cx);
                    self.show(Screen::NewConversation, window, cx);
                }
            }
            ShellAction::OpenOwn(project, command) => {
                if self.enter(&project, false, cx) {
                    self.run_menu(command, window, cx);
                }
            }
            ShellAction::NewSession(project) => {
                if self.enter(&project, true, cx) {
                    self.show(Screen::NewConversation, window, cx);
                    if !self.talk.is_empty() {
                        self.new_conversation(window, cx);
                    }
                }
            }
            ShellAction::OpenItem(item) => {
                self.show(Screen::Fleet, window, cx);
                self.close_pane(cx);
                // What narrows the list must not hide the item it opens.
                if !self.rows.iter().any(|row| row.item == item) {
                    self.state.desk.agent = None;
                    self.state.desk.stage = Default::default();
                    self.narrow(Msg::SetQuery(String::new()), cx);
                }
                self.send(Msg::Select(item), cx);
            }
            ShellAction::OpenFleet => self.show(Screen::Overview, window, cx),
            ShellAction::OpenFactory(project) => {
                if self.enter(&project, true, cx) {
                    self.open_factory(window, cx);
                }
            }
            ShellAction::OpenTemplates => self.open_templates(window, cx),
            ShellAction::Search => self.open_search(window, cx),
            ShellAction::FilterItems(words) => {
                self.show(Screen::Fleet, window, cx);
                self.close_pane(cx);
                self.narrow(Msg::SetQuery(words), cx);
            }
            ShellAction::OpenLibrary(kind) => self.open_library(kind, window, cx),
            ShellAction::Library(act) => self.library_act(act, window, cx),
            ShellAction::ProjectTab(tab) => self.open_tab(tab, window, cx),
            ShellAction::Dashboard(act) => self.dashboard_act(act, cx),
            ShellAction::RefreshDashboard => self.read_dashboard(false, cx),
            ShellAction::UseTemplate(own, name) => self.use_template(own, &name, window, cx),
            ShellAction::KeepTemplate => self.keep_template(window, cx),
            ShellAction::Factory(act) => self.act_on_factory(act, cx),
            ShellAction::OpenAgent(name) => {
                self.show(Screen::Fleet, window, cx);
                if self.state.desk.agent.as_ref() != Some(&name) {
                    self.narrow(Msg::Desk(core_desk::DeskMsg::ToggleAgent(name)), cx);
                }
            }
            ShellAction::Copy(words) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(words.to_string()))
            }
            ShellAction::AddProject => self.add_project(cx),
            ShellAction::RemoveProject(key) => self.remove_project(&key, cx),
            ShellAction::NotBuilt(what) => {
                self.toast = Some(not_built(&what));
            }
            ShellAction::StopCommand => self.stop_command(cx),
            ShellAction::Edit(field) => self.keyed(field, window, cx),
            ShellAction::Click(field, spot) => {
                self.keyed(field, window, cx);
                self.spot_on(field, &spot, cx);
            }
            ShellAction::ToggleAgent(name) if self.screen == Screen::Overview => {
                self.act(ShellAction::OpenAgent(name), window, cx)
            }
            ShellAction::ToggleAgent(name) => {
                self.close_pane(cx);
                self.narrow(Msg::Desk(core_desk::DeskMsg::ToggleAgent(name)), cx);
            }
            ShellAction::CycleStage => self.narrow(Msg::Desk(core_desk::DeskMsg::CycleStage), cx),
            ShellAction::CycleSort => self.narrow(Msg::Desk(core_desk::DeskMsg::CycleSort), cx),
            ShellAction::Select(item) => self.send(Msg::Select(item), cx),
            ShellAction::ToggleExpanded(item) => {
                // The expander takes its press alone, so the zone under it
                // does not see it; its click brings the zone the keys.
                self.field = None;
                window.focus(&self.work_focus, cx);
                self.send(Msg::Desk(core_desk::DeskMsg::ToggleExpanded(item)), cx)
            }
            ShellAction::LeaveConversation => self.show(Screen::Terminal, window, cx),
            ShellAction::OpenSettings
            | ShellAction::SearchSettings
            | ShellAction::Connectors(_) => open_settings(None, cx),
            ShellAction::MiddlePaste => {
                self.field = Some(Field::Command);
                window.focus(&self.root_focus, cx);
                self.edit_command(Command::Paste, cx);
            }
            ShellAction::OpenChangelog => self.browse(CHANGELOG_URL.into(), cx),
            ShellAction::StopReply => self.stop_reply(cx),
            ShellAction::CloseNotice => self.conversation_notice = None,
            // The Settings window's own.
            ShellAction::Shortcuts(_) | ShellAction::TypeFriend | ShellAction::InviteFriend => {}
            // Over the content, closing only puts the panel away: the item
            // stays selected, so it can be opened again.
            ShellAction::CloseInspector if self.overlay == Some(Panel::Inspector) => {
                self.overlay = None;
            }
            ShellAction::CloseInspector => {
                // A pane shows the selected item; without one it has nothing.
                self.open_pane = None;
                self.send(Msg::ClearSelection, cx);
            }
        }
    }

    /// Show the factory line of the project the window is in.
    fn open_factory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(place), Some(dir)) = (self.state.desk.place.clone(), self.work_dir()) else {
            return;
        };
        let disk = match factory_file::read(&dir) {
            Ok(disk) => disk,
            Err(error) => {
                self.toast = Some((
                    format!("The factory file cannot be read: {error}"),
                    "Put the file right, then open Factory again.",
                ));
                cx.notify();
                return;
            }
        };
        match self.factories.get_mut(&place) {
            // The project's folder can have moved since.
            Some(kept) => {
                kept.dir = dir;
                kept.over = None;
                kept.draft.found(disk);
            }
            None => {
                let new = Factory {
                    dir,
                    draft: Draft::open(disk),
                    folded: false,
                    flow: Default::default(),
                    drawn: Default::default(),
                    aim: None,
                    hovered: Default::default(),
                    pan: Default::default(),
                    zoom: Default::default(),
                    file: Default::default(),
                    page: Default::default(),
                    committed: None,
                    tally: (0, Some(0)),
                    facts: Default::default(),
                    shown: Shown::default(),
                    scopes: false,
                    over: None,
                };
                self.factories.insert(place, new);
            }
        }
        self.load_factory_extras();
        self.show(Screen::Factory, window, cx);
        // An agent or an editor may change the file; the canvas follows it.
        self._factory_task = Some(cx.spawn(async move |this, cx| loop {
            let dir = this.update(cx, |this, _| {
                let shown = this.screen.is_factory();
                let line = this.factory().filter(|_| shown);
                line.map(|line| {
                    let disk = line.draft.disk().map(str::to_string);
                    (line.dir.clone(), disk, line.draft.line().clone())
                })
                .map(|read| (read, this.home.clone(), this.improving))
            });
            let Ok(Some(((dir, before, own), home, improving))) = dir else {
                return;
            };
            let from = dir.clone();
            let read = cx
                .background_executor()
                .spawn(async move {
                    let shown = shown(&spiral_home(), &from, &own);
                    let committed = factory_file::committed(&from);
                    let waiting = proposals::listing(&home, &from);
                    let asked = waiting.as_ref().map_err(Clone::clone).map(|all| Asked {
                        proposed: all.open.len() + all.past.len(),
                        open: all.open.len(),
                        blocked: all
                            .open
                            .iter()
                            .filter(|one| !one.blocked.is_empty())
                            .count(),
                    });
                    // The runs are read only while the layer shows them.
                    let traced = improving.then(|| {
                        overview(&home, &from, own.name()).map(|read| Traced {
                            runs: read.runs,
                            failed: read.ended - read.done,
                            unreadable: read.unreadable,
                        })
                    });
                    let facts = Facts {
                        traced,
                        asked: Some(asked),
                    };
                    let tally = (version_count(&from), waiting.ok().map(|all| all.open.len()));
                    (factory_file::read(&from), committed, shown, tally, facts)
                })
                .await;
            let taken = this.update(cx, |this, cx| {
                let line = this.factory().filter(|line| line.dir == dir);
                let Some(line) = line else {
                    return;
                };
                let (disk, committed, shown, tally, facts) = read;
                let mut news =
                    line.committed != committed || line.shown != shown || line.tally != tally;
                news |= line.facts != facts;
                line.facts = facts;
                line.tally = tally;
                line.committed = committed;
                line.shown = shown;
                // A read that a save overtook tells the time before it.
                let current = line.draft.disk() == before.as_deref();
                if let (Ok(disk), true) = (disk, current) {
                    news |= line.draft.found(disk);
                }
                if news {
                    cx.notify();
                }
            });
            if taken.is_err() {
                return;
            }
            cx.background_executor().timer(FACTORY_EVERY).await;
        }));
    }

    fn open_templates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.templates = match line_templates::all(&self.home) {
            Ok(all) => all,
            Err(error) => {
                let why = format!("Your own templates cannot be read: {error}");
                self.toast = Some((why, "The shared ones are here."));
                Vec::new()
            }
        };
        self.show(Screen::Templates, window, cx);
    }

    fn use_template(&mut self, own: bool, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let shared = TEMPLATES.iter().find(|(id, _)| *id == name);
        let text = match own {
            false => shared.map(|(_, text)| text.to_string()),
            true => {
                let mut all = self.templates.iter();
                all.find(|(id, _)| id == name).map(|(_, text)| text.clone())
            }
        };
        self.open_factory(window, cx);
        let shown = self.screen == Screen::Factory;
        let quiet = self.toast.is_none();
        match (text, self.factory().filter(|_| shown)) {
            (Some(text), Some(line)) => {
                line.draft.change(text);
                // From its start, so that the line is seen to land.
                line.draft.picked = None;
                line.flow.set_offset(gpui::point(px(0.0), px(0.0)));
                self.toast = Some((
                    "The template is on the canvas".into(),
                    "Nothing is saved yet. Undo brings the line back that was here.",
                ));
            }
            (_, None) if quiet => {
                self.toast = Some((
                    "Open a project first".into(),
                    "A template becomes the line of the project the window is in.",
                ));
            }
            _ => {}
        }
        cx.notify();
    }

    /// Keep the line of the project the window is in, as it shows.
    fn keep_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_factory().is_none() {
            // It was not opened yet: read it, and come back.
            self.open_factory(window, cx);
        }
        let kept = self.shown_factory().map(|line| line.draft.to_keep());
        let toast = match kept {
            None => (
                "Open a project first".into(),
                "Its line is what a template is made from.",
            ),
            Some(Err(problem)) => (problem.message, "A line that cannot run is no template."),
            Some(Ok((name, text))) => match line_templates::keep(&self.home, &name, &text) {
                Ok(_) => (
                    format!("Kept as “{name}”"),
                    "It stands here as your own, for every project.",
                ),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (
                    format!("You have a template “{name}” already"),
                    "Change the line's `name` in its file, then keep it.",
                ),
                Err(error) => (format!("It was not kept: {error}"), "Nothing was written."),
            },
        };
        self.open_templates(window, cx);
        self.toast = Some(toast);
    }

    /// What the gallery shows.
    fn templates_view(&self) -> templates::View {
        let shared = TEMPLATES.iter().map(|(id, text)| (false, *id, *text));
        let own = self.templates.iter();
        let own = own.map(|(id, text)| (true, id.as_str(), text.as_str()));
        let place = self.state.desk.place.as_deref();
        templates::View {
            project: place
                .map(|place| place.rsplit('/').next().unwrap_or(place).to_string().into()),
            all: shared
                .chain(own)
                .map(|(own, id, text)| templates::Template::of(own, id, text))
                .collect(),
        }
    }

    /// The factory line of the project the window is in, once opened.
    fn factory(&mut self) -> Option<&mut Factory> {
        self.factories.get_mut(self.state.desk.place.as_ref()?)
    }

    fn shown_factory(&self) -> Option<&Factory> {
        self.factories.get(self.state.desk.place.as_ref()?)
    }

    fn act_on_factory(&mut self, act: factory::Act, cx: &mut Context<Self>) {
        use factory::{Act, Dragged};
        let Some(line) = self.factory() else {
            return;
        };
        let before = line.draft.picked.clone();
        let done = match act {
            Act::Inspect(place) => {
                self.inspect(place, cx);
                return;
            }
            Act::Field(at, spot) => {
                self.focus_setting(at, cx);
                if let Some(spot) = spot {
                    self.spot_on(Field::Setting, &spot, cx);
                }
                return;
            }
            Act::Choose(at, word) => {
                self.choose(at, word, cx);
                return;
            }
            Act::Apply => {
                self.apply_settings(cx);
                return;
            }
            Act::CloseSettings => {
                self.close_settings();
                cx.notify();
                return;
            }
            Act::ZoomIn => {
                zoom_to(line, line.zoom.closer());
                cx.notify();
                return;
            }
            Act::ZoomOut => {
                zoom_to(line, line.zoom.farther());
                cx.notify();
                return;
            }
            Act::ZoomReset => {
                zoom_to(line, Default::default());
                cx.notify();
                return;
            }
            Act::Drop(Dragged::Wire(from, out, _), on, _) => match on {
                Some(to) => {
                    line.draft.armed = None;
                    line.draft.wire(&from, &out, &to)
                }
                // Let go beside every card, the wire stays as it was.
                None => Ok(()),
            },
            Act::Arm(from, out) => {
                line.draft.picked = Some(from.clone());
                line.draft.armed = Some((from, out));
                line.aim = None;
                self.field = None;
                cx.notify();
                return;
            }
            // A wire in hand is let go by its own buttons and esc.
            Act::Unpick => {
                let loose = line.draft.armed.is_none() && line.draft.picked.is_some();
                // Open settings are the picked card's, and keep it.
                if loose && self.settings.is_none() {
                    if let Some(line) = self.factory() {
                        line.draft.picked = None;
                    }
                    if self.field == Some(Field::Rename) {
                        self.field = None;
                    }
                    cx.notify();
                }
                return;
            }
            Act::Hover(what, over) => {
                // Card and port are told apart, and each only lets go of
                // itself: the one left may be told after the one reached.
                let slot = &mut line.hovered[usize::from(what.1.is_some())];
                if over {
                    *slot = Some(what);
                } else if slot.as_ref() == Some(&what) {
                    *slot = None;
                }
                cx.notify();
                return;
            }
            Act::Disarm => {
                line.draft.armed = None;
                cx.notify();
                return;
            }
            Act::Unwire => match line.draft.armed.take() {
                Some((from, out)) => line.draft.unwire(&from, &out),
                None => Ok(()),
            },
            Act::Drop(dragged, on, at) => {
                let shown = canvas::canvas(line.draft.line());
                let free = shown.cards.iter().any(|card| card.at.is_some());
                // Every card as it is drawn now, so that only the one in
                // hand moves.
                let drawn = line.drawn.borrow().clone();
                let held: Vec<(Place, (i64, i64))> = shown
                    .cards
                    .iter()
                    .filter_map(|card| Some((card.place.clone(), *drawn.get(&card.place.key())?)))
                    .collect();
                match dragged {
                    // Taken above.
                    Dragged::Wire(..) => Ok(()),
                    // Onto a card, a block goes before it; anywhere else it
                    // stands where it was let go.
                    Dragged::New(new, _) if free || on.is_none() => {
                        line.draft.add_at(new, on.as_ref(), &held, at)
                    }
                    Dragged::New(new, _) => line.draft.add(new, on.as_ref()),
                    // While the cards stand in the file's order, one dropped on
                    // another changes that order. Otherwise it moves.
                    // A click with a shaky hand is no move.
                    Dragged::Card(card, _, _)
                        if drawn.get(&card.key()).is_some_and(|was| {
                            (was.0 - at.0).abs() < 8 && (was.1 - at.1).abs() < 8
                        }) =>
                    {
                        line.draft.pick(card);
                        Ok(())
                    }
                    Dragged::Card(card, _, _) => match (&card, &on) {
                        (Place::Step(id), Some(other)) if !free && *other != card => {
                            line.draft.carry(id, Some(other))
                        }
                        _ => {
                            let mut cards = held;
                            cards.push((card, at));
                            line.draft.put_cards(&cards)
                        }
                    },
                }
            }
            Act::Append(new) => line.draft.add(new, None),
            // With a wire in hand, the card clicked is where it goes.
            Act::Pick(place) if line.draft.armed.is_some() => match line.draft.armed.take() {
                Some((from, out)) if from != place => line.draft.wire(&from, &out, &place),
                _ => Ok(()),
            },
            Act::Pick(place) => {
                line.draft.pick(place.clone());
                reveal(line);
                self.field = None;
                // Another card's settings are not this one's.
                if self
                    .settings
                    .as_ref()
                    .is_some_and(|open| open.place != place)
                {
                    self.settings = None;
                }
                cx.notify();
                return;
            }
            Act::ShowFile => {
                reveal(line);
                line.draft.armed = None;
                self.settings = None;
                self.screen = Screen::FactoryFile;
                self.field = None;
                cx.notify();
                return;
            }
            Act::ShowCanvas => {
                line.draft.armed = None;
                self.screen = Screen::Factory;
                self.field = None;
                cx.notify();
                return;
            }
            Act::Point(at, stretch) => {
                line.draft.point(at, stretch);
                self.field = None;
                cx.notify();
                return;
            }
            Act::Take(at, whole) => {
                line.draft.take(at, whole);
                self.field = None;
                cx.notify();
                return;
            }
            Act::Scopes => {
                line.scopes = !line.scopes;
                cx.notify();
                return;
            }
            Act::SaveProof => {
                if let Some(run) = line.shown.run.clone() {
                    save_proof(run, &line.dir, cx);
                }
                return;
            }
            Act::FoldPanel => {
                line.folded = !line.folded;
                Ok(())
            }
            Act::FollowTemplate => {
                line.draft.follow();
                Ok(())
            }
            Act::OwnLine => {
                if !line.draft.go_own() {
                    self.toast = Some((
                        "This project follows its shared template".into(),
                        "The first change you make turns it into the project's own line.",
                    ));
                }
                cx.notify();
                return;
            }
            Act::Save => {
                self.save_factory(cx);
                return;
            }
            act @ (Act::Trigger(_)
            | Act::Improve(_)
            | Act::Output(_)
            | Act::PanelWidth(_)
            | Act::ResetPanel
            | Act::Overview
            | Act::CloseOverview
            | Act::RefreshOverview
            | Act::Restore(_)
            | Act::Decide(..)
            | Act::ApplyProposal(_)
            | Act::ShowProposal(_)) => {
                self.act_on_factory_more(act, cx);
                return;
            }
        };
        if line.draft.picked != before {
            if let Some(place) = line.draft.picked.clone() {
                line.draft.pick(place);
            }
            reveal(line);
        }
        self.say_problem(done, "The line is as it was.");
        cx.notify();
    }

    /// The settings of the fields the open card has, as the line says them.
    fn setting_fields(&self) -> Vec<spiral_core::factory_line::draft::Setting> {
        let Some(open) = &self.settings else {
            return Vec::new();
        };
        let line = self.factories.get(&open.project);
        line.zip(open.place.step())
            .and_then(|(line, id)| outputs::settings(&line.draft, id))
            .map_or_else(Vec::new, |(_, settings)| settings)
    }

    fn inspect(&mut self, place: canvas::Place, cx: &mut Context<Self>) {
        let Some(project) = self.state.desk.place.clone() else {
            return;
        };
        // What a step makes is set on the step.
        let place = match place {
            canvas::Place::Made(id) => canvas::Place::Step(id),
            place => place,
        };
        let Some(line) = self.factory() else {
            return;
        };
        line.draft.pick(place.clone());
        let same = |open: &Inspecting| open.project == project && open.place == place;
        if !self.settings.as_ref().is_some_and(same) {
            self.end_rename();
            self.settings = Some(Inspecting {
                project,
                place,
                at: 0,
                typed: BTreeMap::new(),
                error: None,
            });
        }
        self.field = None;
        self.focus_setting(0, cx);
    }

    /// Put the keys on a field of the open settings.
    fn focus_setting(&mut self, at: usize, cx: &mut Context<Self>) {
        let fields = self.setting_fields();
        if at >= fields.len() && at - fields.len() < self.output_actions().len() {
            return self.focus_output(at, cx);
        }
        let (Some(open), Some(field)) = (&mut self.settings, fields.get(at)) else {
            cx.notify();
            return;
        };
        open.at = at;
        let typed = open.typed.entry(field.name);
        let (_, now) = typed.or_insert_with(|| (field.value.clone(), field.value.clone()));
        let edit = fields::Edit::at_end(now);
        self.edits.insert(Field::Setting, edit);
        self.field = Some(Field::Setting);
        cx.notify();
    }

    fn choose(&mut self, at: usize, word: &str, cx: &mut Context<Self>) {
        self.focus_setting(at, cx);
        self.set_setting(word.to_string());
    }

    /// The text of the field the keys are on.
    fn setting_text(&self) -> &str {
        let Some(open) = &self.settings else {
            return "";
        };
        let line = self.factories.get(&open.project);
        let block = line
            .zip(open.place.step())
            .and_then(|(line, id)| line.draft.line().step(id))
            .and_then(|step| spiral_core::factory_line::blocks::block(&step.block));
        let settings = block.map(|_| self.setting_fields());
        let name = settings.and_then(|all| all.get(open.at).map(|field| field.name));
        let typed = name.and_then(|name| open.typed.get(name));
        typed.map_or("", |(_, now)| now)
    }

    fn set_setting(&mut self, text: String) {
        let fields = self.setting_fields();
        let Some(open) = &mut self.settings else {
            return;
        };
        let Some(field) = fields.get(open.at) else {
            return;
        };
        let typed = open.typed.entry(field.name);
        let typed = typed.or_insert_with(|| (field.value.clone(), field.value.clone()));
        typed.1 = text;
        open.error = None;
    }

    /// Put what was typed in the line. False when it was refused.
    fn apply_settings(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(open) = &self.settings else {
            return true;
        };
        let changed = open.typed.iter().filter(|(_, (was, now))| was != now);
        let values: Vec<(String, String)> = changed
            .map(|(name, (_, now))| (name.to_string(), now.clone()))
            .collect();
        let id = open.place.step().map(str::to_string);
        let line = self.factories.get_mut(&open.project);
        let (Some(line), Some(id)) = (line, id) else {
            return true;
        };
        // A switch's new case is no field of the file.
        let (cases, values): (Vec<_>, Vec<_>) = values
            .into_iter()
            .partition(|(name, _)| name == outputs::NEW_CASE);
        let done = match values.is_empty() {
            true => Ok(()),
            false => line.draft.set_fields(&id, &values),
        };
        let done = done.and_then(|()| {
            let named = cases.iter().filter(|(_, name)| !name.trim().is_empty());
            let mut named = named.map(|(_, name)| name);
            named.try_for_each(|name| outputs::add_case(&mut line.draft, &id, name))
        });
        let applied = done.is_ok();
        if let Some(open) = &mut self.settings {
            match done {
                Ok(()) => {
                    open.typed.clear();
                    open.error = None;
                }
                Err(problem) => open.error = Some(problem.message),
            }
        }
        if applied && self.field == Some(Field::Setting) {
            let at = self.settings.as_ref().map_or(0, |open| open.at);
            self.focus_setting(at, cx);
        }
        cx.notify();
        applied
    }

    fn close_settings(&mut self) {
        self.settings = None;
        if self.field == Some(Field::Setting) {
            self.field = None;
        }
    }

    /// One key while a field of the open settings has the keys.
    fn setting_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        // Settings no longer on screen take no key.
        let here =
            self.settings.as_ref().map(|open| &open.project) == self.state.desk.place.as_ref();
        if !here || self.screen != Screen::Factory {
            self.close_settings();
            return false;
        }
        let fields = self.setting_fields();
        let at = self.settings.as_ref().map_or(0, |open| open.at);
        let words = fields.get(at).and_then(|field| field.words);
        if let Some(taken) = self.output_key(&keys.key, fields.len(), cx) {
            return taken;
        }
        let buttons = self.output_actions().len();
        match keys.key.as_str() {
            "escape" => self.close_settings(),
            "enter" => {
                self.apply_settings(cx);
            }
            "tab" if !fields.is_empty() => {
                let all = fields.len() + buttons;
                let step = match keys.modifiers.shift {
                    true => all - 1,
                    false => 1,
                };
                self.focus_setting((at + step) % all, cx);
            }
            _ if keys.modifiers.platform && words.is_none() => {
                return self.type_text(Field::Setting, event, cx)
            }
            _ if keys.modifiers.platform => return false,
            key => match words {
                Some(words) if !words.is_empty() => {
                    let now = self.setting_text();
                    let chosen = words.iter().position(|word| *word == now);
                    let next = match key {
                        "left" => chosen.map_or(0, |one| (one + words.len() - 1) % words.len()),
                        "right" | "space" => chosen.map_or(0, |one| (one + 1) % words.len()),
                        _ => return true,
                    };
                    self.set_setting(words[next].to_string());
                }
                _ if fields.get(at).is_some() => return self.type_text(Field::Setting, event, cx),
                _ => return false,
            },
        }
        cx.notify();
        true
    }

    /// The list is being scrolled: its order stands until it has rested.
    fn hold_for_scroll(&mut self, cx: &mut Context<Self>) {
        self.scroll_hold = Some(Self::after(SCROLL_SETTLE, cx, |shell| {
            shell.scroll_hold = None;
        }));
    }

    /// Back in front: rows do not move under a pointer that just arrived.
    fn window_activated(&mut self, active: bool, cx: &mut Context<Self>) {
        self.release_hand(cx);
        if active {
            self.resume_hold = Some(Self::after(RESUME_HOLD, cx, |shell| {
                shell.resume_hold = None;
            }));
        }
    }

    /// Lift a hold once `wait` is over, and list in the order due.
    fn after(
        wait: Duration,
        cx: &mut Context<Self>,
        lift: impl FnOnce(&mut Self) + 'static,
    ) -> gpui::Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            // A window closed meanwhile has nothing left to reorder.
            let _ = this.update(cx, |shell, cx| {
                lift(shell);
                shell.refresh(cx);
            });
        })
    }

    fn release_hand(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.hand) {
            cx.notify();
        }
    }

    /// The open settings as the canvas draws them.
    fn settings_view(&self, project: &str) -> Option<factory::Settings> {
        let open = self.settings.as_ref()?;
        if open.project != project {
            return None;
        }
        let line = self.factories.get(project)?;
        let found = open.place.step().and_then(|id| {
            let (block, settings) = outputs::settings(&line.draft, id)?;
            Some((id, block, settings))
        });
        let Some((id, block, settings)) = found else {
            let (title, why) = match &open.place {
                canvas::Place::Trigger => ("Trigger", "The trigger is set in the file."),
                canvas::Place::Done => ("Done", "What counts as done is set in the file."),
                _ => (
                    "Step",
                    "This step is not in the line any more, or its block is unknown.",
                ),
            };
            return Some(factory::Settings {
                title: title.into(),
                about: "".into(),
                none: Some(why.into()),
                fields: Vec::new(),
                error: None,
                changed: false,
                outputs: Vec::new(),
                actions: Vec::new(),
            });
        };
        let fields = settings.iter().enumerate().map(|(at, field)| {
            let typed = open.typed.get(field.name);
            let typed = typed.filter(|(was, now)| was != now);
            let text = typed.map_or(&field.value, |(_, now)| now).clone();
            let active = self.field == Some(Field::Setting) && open.at == at;
            let line = match active {
                true => self.search_text(Field::Setting),
                false => SearchText {
                    text,
                    ..Default::default()
                },
            };
            factory::SettingField {
                name: field.name,
                required: field.required,
                words: field.words,
                line,
            }
        });
        Some(factory::Settings {
            title: format!("{} · {id}", block.title).into(),
            about: block.about.into(),
            none: None,
            fields: fields.collect(),
            error: open.error.clone().map(Into::into),
            changed: open.typed.values().any(|(was, now)| was != now),
            outputs: factory_acts::listed(line.draft.line(), id),
            actions: self.action_views(),
        })
    }

    fn say_problem(&mut self, done: Result<(), Problem>, body: &'static str) {
        if let Err(problem) = done {
            self.toast = Some((problem.message, body));
        }
    }

    fn save_factory(&mut self, cx: &mut Context<Self>) {
        if self.switching {
            return self.say_switching(cx);
        }
        // What is typed goes in first; refused, nothing is written.
        if !self.apply_settings(cx) {
            return cx.notify();
        }
        let Some(line) = self.factory() else {
            return;
        };
        let written = factory_file::read(&line.dir)
            .map_err(|error| Problem::new(None, format!("The file cannot be read: {error}")))
            .and_then(|disk| {
                let text = line.draft.to_write(disk)?;
                factory_file::write(&line.dir, text).map_err(|error| {
                    Problem::new(None, format!("The file cannot be written: {error}"))
                })
            });
        match written {
            Ok(()) => {
                line.draft.written();
                self.toast = Some((
                    "Blueprint saved".into(),
                    "It is spiral.factory.yaml in the project's folder. Commit it to share it.",
                ));
            }
            Err(_) => self.say_problem(written, "Nothing was saved."),
        }
        cx.notify();
    }

    /// The canvas's own keys. True when the key was one.
    fn factory_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let keys = &event.keystroke;
        let command = keys.modifiers.platform;
        if self.field.is_some() {
            return false;
        }
        let over = self.shown_factory().is_some_and(|line| line.over.is_some());
        if over && self.screen == Screen::Factory {
            return self.overview_key(event, window, cx);
        }
        let writes = self.screen == Screen::FactoryFile;
        if writes && self.write_key(event, cx) {
            return true;
        }
        let plain = !writes && !command && !keys.modifiers.control && !keys.modifiers.alt;
        if plain && self.factory_more_key(&keys.key, window, cx) {
            return true;
        }
        if !writes && keys.key == "escape" && self.settings.is_some() {
            self.close_settings();
            cx.notify();
            return true;
        }
        let back = self.session;
        let settings_open = self.settings.is_some();
        let Some(line) = self.factory() else {
            return false;
        };
        if !writes && !command && wire_key(line, &keys.key) {
            let done = match keys.key.as_str() {
                "enter" => match (line.draft.armed.take(), line.aim.take()) {
                    (Some((from, out)), Some(to)) => line.draft.wire(&from, &out, &to),
                    (armed, _) => {
                        line.draft.armed = armed;
                        Ok(())
                    }
                },
                "backspace" | "delete" => match line.draft.armed.take() {
                    Some((from, out)) => line.draft.unwire(&from, &out),
                    None => Ok(()),
                },
                _ => Ok(()),
            };
            self.say_problem(done, "The line is as it was.");
            cx.notify();
            return true;
        }
        match keys.key.as_str() {
            "=" | "+" if command && !writes => zoom_to(line, line.zoom.closer()),
            "-" if command && !writes => zoom_to(line, line.zoom.farther()),
            "0" if command && !writes => zoom_to(line, Default::default()),
            "space" if !command && !writes => self.hand = true,
            // Tab walks the cards, so that one can be picked by keys.
            "tab" if !command && !writes && line.draft.armed.is_none() && !settings_open => {
                pick_next(line, keys.modifiers.shift)
            }
            "left" | "right" | "up" | "down"
                if keys.modifiers.alt && !command && !writes && line.draft.picked.is_some() =>
            {
                let moved = nudge(line, &keys.key);
                self.say_problem(moved, "The card is where it was.");
            }
            "left" | "right" | "up" | "down" if !command && !writes => pan_by(line, &keys.key),
            "i" if !command && !writes => match line.draft.picked.clone() {
                Some(place) => self.inspect(place, cx),
                None => {
                    self.toast = Some((
                        "No card is picked".into(),
                        "Click a card, then press I for its settings.",
                    ))
                }
            },
            "z" if command && keys.modifiers.shift => {
                line.draft.redo();
            }
            "z" if command => {
                line.draft.undo();
            }
            "escape" if writes => self.screen = Screen::Factory,
            "enter" if !command && matches!(line.draft.picked, Some(Place::Step(_))) => {
                self.start_rename(window, cx)
            }
            "escape" => {
                if line.draft.picked.take().is_none() {
                    self.show(back, window, cx);
                }
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    /// One key in the factory file. `false` leaves it to the window.
    fn write_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        use writing::{Key, Move};
        let Some(line) = self.factory() else {
            return false;
        };
        let keys = &event.keystroke;
        let (alt, command) = (keys.modifiers.alt, keys.modifiers.platform);
        let page = (line.page.bounds().size.height / px(factory_yaml::ROW)) as usize;
        let page = page.saturating_sub(2).max(1);
        let to = match keys.key.as_str() {
            "left" | "backspace" if command => Some(Move::LineStart),
            "left" | "backspace" if alt => Some(Move::WordLeft),
            "left" | "backspace" => Some(Move::Left),
            "right" if command => Some(Move::LineEnd),
            "right" | "delete" if alt => Some(Move::WordRight),
            "right" | "delete" => Some(Move::Right),
            "up" if command => Some(Move::Start),
            "up" => Some(Move::Up(1)),
            "down" if command => Some(Move::End),
            "down" => Some(Move::Down(1)),
            "pageup" => Some(Move::Up(page)),
            "pagedown" => Some(Move::Down(page)),
            "home" => Some(Move::LineStart),
            "end" => Some(Move::LineEnd),
            _ => None,
        };
        let key = match (keys.key.as_str(), to) {
            ("backspace" | "delete", Some(to)) => Key::Erase(to),
            (_, Some(to)) => {
                line.draft.go(to, keys.modifiers.shift);
                reveal(line);
                cx.notify();
                return true;
            }
            _ if command || keys.modifiers.control => return false,
            ("enter", _) => Key::Enter,
            ("tab", _) if keys.modifiers.shift => Key::Outdent,
            ("tab", _) => Key::Indent,
            ("escape", _) => return false,
            _ => match &keys.key_char {
                Some(typed) => Key::Type(typed.clone()),
                None => return false,
            },
        };
        line.draft.press(key);
        reveal(line);
        cx.notify();
        true
    }

    /// The Edit menu over the factory's screens.
    fn edit_factory(&mut self, command: Command, cx: &mut Context<Self>) {
        let writes = self.screen == Screen::FactoryFile;
        let Some(line) = self.factory() else {
            return;
        };
        let erase = writing::Key::Erase(writing::Move::Left);
        match command {
            Command::Undo => {
                line.draft.undo();
            }
            Command::Redo => {
                line.draft.redo();
            }
            Command::SelectAll if writes => line.draft.select_all(),
            Command::Copy | Command::Cut if writes && !line.draft.selected().is_empty() => {
                let words = line.draft.selected().to_string();
                if command == Command::Cut {
                    line.draft.press(erase);
                }
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(words));
            }
            Command::Paste if writes => {
                let words = cx.read_from_clipboard().and_then(|item| item.text());
                if let Some(words) = words {
                    line.draft.press(writing::Key::Type(words));
                }
            }
            // The canvas holds cards, not words.
            Command::Copy | Command::Cut | Command::Paste | Command::SelectAll if !writes => {
                return self.say_no_field(cx);
            }
            _ => return,
        }
        if command != Command::SelectAll {
            reveal(line);
        }
        cx.notify();
    }

    /// A wire in hand stays on the screen it was taken up on.
    fn drop_wires(&mut self) {
        for line in self.factories.values_mut() {
            line.draft.armed = None;
        }
    }

    fn show(&mut self, screen: Screen, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = screen;
        self.drop_wires();
        if screen != Screen::Terminal {
            self.close_find(cx);
        }
        self.read_changes(cx);
        if matches!(screen, Screen::NewConversation | Screen::Terminal) {
            self.session = screen;
        }
        self.renaming = None;
        self.settings = None;
        self.hand = false;
        self.field = self.own_field();
        self.conversation_notice = None;
        self.overlay = None;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// The file as the draft has it, with where it is scrolled to.
    fn file_view(&self, width: f32) -> Option<(factory_yaml::View, gpui::ScrollHandle)> {
        let place = self.state.desk.place.as_ref()?;
        let line = self.shown_factory()?;
        let draft = &line.draft;
        let name = place.rsplit('/').next().unwrap_or(place);
        let problems = draft.problems().iter().map(|problem| {
            let at = problem.line.and_then(|at| at.checked_sub(1));
            (at, problem.message.clone().into())
        });
        let picked = draft.picked.as_ref().and_then(canvas::Place::step);
        let committed = line.committed.as_deref();
        let view = factory_yaml::View {
            facts: self
                .docked(Panel::Facts, width)
                .then(|| Panel::Facts.width(width)),
            project: name.to_string().into(),
            text: draft.text().to_string().into(),
            caret: draft.caret,
            caret_dark: self.blink.dark() || self.field.is_some() || self.palette_open,
            line: draft.line().clone(),
            shared: draft.shared(),
            picked: draft.picked.clone(),
            picked_lines: picked.and_then(|id| draft.step_lines(id)),
            problems: problems.collect(),
            branch: self.tree.as_ref().and_then(|tree| tree.branch.clone()),
            changed: committed.map(|old| writing::changed(old, draft.text())),
            unsaved: draft.unsaved(),
            live_lines: line
                .shown
                .live
                .keys()
                .filter_map(|id| draft.step_lines(id))
                .collect(),
            live: worded(&line.shown.live),
            held: worded(&line.shown.held),
            past: worded(&line.shown.past),
            unread: line.shown.unread,
            ran: line.shown.run.is_some(),
            scopes: factory_yaml::scopes_of(&line.shown.scopes),
            scopes_shown: line.scopes,
        };
        Some((view, line.page.clone()))
    }

    /// The canvas as the draft has it, with where it is scrolled to.
    fn factory_view(
        &self,
        window: &Window,
    ) -> Option<(factory::View, gpui::ScrollHandle, gpui::ScrollHandle)> {
        let width = width_of(window);
        let beside = |panel: Panel| {
            if self.docked(panel, width) {
                panel.width(width)
            } else {
                0.0
            }
        };
        let columns = factory::columns(width - beside(Panel::Projects) - beside(Panel::Blocks));
        let palette = self
            .docked(Panel::Blocks, width)
            .then(|| Panel::Blocks.width(width));
        let place = self.state.desk.place.clone()?;
        let line = self.factories.get(&place)?;
        let draft = &line.draft;
        let problem = draft.problems().first().map(|problem| match problem.line {
            Some(at) => format!("Line {at}: {}", problem.message).into(),
            None => SharedString::from(problem.message.clone()),
        });
        let view = factory::View {
            drawn: line.drawn.clone(),
            pan: line.pan.clone(),
            zoom: line.zoom,
            hand: self.hand && self.field.is_none(),
            settings: self.settings_view(&place),
            project: place
                .rsplit('/')
                .next()
                .unwrap_or(&place)
                .to_string()
                .into(),
            canvas: canvas::canvas(draft.line()),
            columns,
            palette,
            shared: draft.shared(),
            origin: draft.origin().into(),
            unsaved: draft.unsaved(),
            picked: draft.picked.clone(),
            hovered: line.hovered.clone(),
            on_card: Default::default(),
            lifted: Default::default(),
            armed: draft.armed.clone(),
            aim: line.aim.clone(),
            rename: {
                let step = draft.picked.as_ref().and_then(Place::step);
                let target = step.map(|id| Target::Step(place.clone(), id.to_string()));
                self.rename_shown(target.as_ref(), self.search_text(Field::Rename))
            },
            text: draft.text().to_string().into(),
            problem,
            problems: draft.problems().len(),
            folded: line.folded,
            live: worded(&line.shown.live),
            held: worded(&line.shown.held),
            start: draft.is_empty().then(|| self.start_view()),
            panel_width: Some(self.panel_width),
            heard: line
                .shown
                .triggers
                .iter()
                .map(|one| (one.works, one.words.clone().into()))
                .collect(),
            proven: line.shown.proven.clone(),
            unread: line.shown.unread,
            tally: line.tally,
            improve: self.improving.then(|| line.facts.clone()),
        };
        Some((view, line.flow.clone(), line.file.clone()))
    }

    /// The field the keyboard types into when nothing else asked for it.
    /// Remember the screen that was left, whatever moved the window.
    fn note_screen(&mut self) {
        if self.screen != self.seen {
            self.behind
                .push(std::mem::replace(&mut self.seen, self.screen));
            self.ahead.clear();
        }
    }

    /// Go to the screen before this one, or with `back` off, undo that. A
    /// screen that cannot open any more is passed over.
    fn go(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.note_screen();
        loop {
            let from = match back {
                true => &mut self.behind,
                false => &mut self.ahead,
            };
            let Some(screen) = from.pop() else {
                return;
            };
            let left = self.screen;
            // The factory is read from the project's folder as it is now, and
            // followed from there on.
            if screen.is_factory() {
                if self.state.desk.place.is_none() || self.work_dir().is_none() {
                    continue;
                }
                self.open_factory(window, cx);
                if self.screen != Screen::Factory {
                    continue;
                }
            }
            if screen != self.screen {
                self.show(screen, window, cx);
            }
            if screen == left {
                continue;
            }
            match back {
                true => self.ahead.push(left),
                false => self.behind.push(left),
            }
            self.seen = screen;
            return;
        }
    }

    fn own_field(&self) -> Option<Field> {
        match self.screen {
            Screen::NewConversation => Some(Field::Prompt),
            Screen::Terminal => Some(Field::Command),
            _ => None,
        }
    }

    /// The runs that end with the app: agents replying here and the
    /// Terminal's command. The factory's runs are the engine's and go on.
    fn live_runs(&self) -> usize {
        let talks = std::iter::once(&self.talk)
            .chain(self.parked.iter().map(|one| &one.talk))
            .chain(self.away.values().map(|one| &one.talk))
            .filter(|talk| talk.replying())
            .count();
        talks + usize::from(self.command.is_some())
    }

    /// Whether to close now. With runs under way the person is asked first,
    /// and their answer closes or does not.
    fn may_close(&mut self, how: Closing, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.flush_history();
        let runs = self.live_runs();
        if runs == 0 || !prefs::on(Switch::WarnQuit) {
            return true;
        }
        if self.asking_to_close {
            return false;
        }
        self.asking_to_close = true;
        let detail = match runs {
            1 => "1 run is under way in this window. Quitting stops it.".to_string(),
            runs => format!("{runs} runs are under way in this window. Quitting stops them."),
        };
        // The question may come from the Settings window's keys.
        window.activate_window();
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            "Quit Spiral?",
            Some(&detail),
            // Escape stays, and Return does not quit.
            &[
                gpui::PromptButton::cancel("Stay"),
                gpui::PromptButton::new("Quit"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            // A question that goes away unanswered means stay.
            let quit = matches!(answer.await, Ok(1));
            let _ = this.update_in(cx, |this, window, cx| {
                this.asking_to_close = false;
                match how {
                    Closing::Quit if quit => cx.quit(),
                    Closing::Window if quit => window.remove_window(),
                    _ => {}
                }
            });
        })
        .detach();
        false
    }

    /// Ask the same before the window's own close button closes it.
    fn guard_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shell = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| shell.may_close(Closing::Window, window, cx))
                .unwrap_or(true)
        });
    }

    fn run_menu(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        self.logo_menu = false;
        match command {
            Command::Settings(tab) => open_settings(Some(tab), cx),
            Command::Changelog => self.browse(CHANGELOG_URL.into(), cx),
            Command::Documentation => self.browse(DOCUMENTATION_URL.into(), cx),
            Command::ReportIssue => self.browse(REPORT_ISSUE_URL.into(), cx),
            Command::SettingsFile => {
                self.toast = open_settings_file(cx).map(|(title, body)| (title.into(), body));
            }
            Command::Hide => cx.hide(),
            Command::HideOthers => cx.hide_other_apps(),
            Command::ShowAll => cx.unhide_other_apps(),
            Command::Quit => {
                if self.may_close(Closing::Quit, window, cx) {
                    cx.quit();
                }
            }
            Command::CloseWindow => {
                if self.may_close(Closing::Window, window, cx) {
                    window.remove_window();
                }
            }
            Command::Undo
            | Command::Redo
            | Command::Cut
            | Command::Copy
            | Command::Paste
            | Command::SelectAll
                if self.screen.is_factory() && self.field.is_none() && !self.palette_open =>
            {
                self.edit_factory(command, cx)
            }
            Command::Paste
            | Command::Undo
            | Command::Redo
            | Command::Cut
            | Command::Copy
            | Command::SelectAll => self.edit_command(command, cx),
            Command::ClearField => match self.field {
                Some(field) => self.set_field(field, String::new(), cx),
                None => self.say_no_field(cx),
            },
            Command::FocusTerminal => self.show(Screen::Terminal, window, cx),
            Command::Find => self.act(ShellAction::Edit(Field::Items), window, cx),
            Command::TogglePanel => self.toggle_panel(window, cx),
            Command::Palette => self.open_palette(window, cx),
            Command::NewConversation => self.new_conversation(window, cx),
            Command::Conversation => self.show(Screen::NewConversation, window, cx),
            // A project has two sessions of its own.
            Command::NextTab | Command::PreviousTab => {
                let to = match self.screen {
                    Screen::NewConversation => Screen::Terminal,
                    Screen::Terminal => Screen::NewConversation,
                    _ => self.session,
                };
                self.show(to, window, cx);
            }
            Command::ClearBlocks => {
                if self.blocks.is_empty() {
                    self.toast = Some((
                        "No block to clear".into(),
                        "Run a command in the Terminal first.",
                    ));
                }
                self.blocks.clear();
                self.refresh_blocks(cx);
            }
            // ⌘C over a selected block, while the command line has its own
            // selection: the selection is what was meant.
            Command::CopyBlock if self.field_selects() => self.edit_command(Command::Copy, cx),
            Command::CopyBlock | Command::CopyCommand | Command::CopyOutput => {
                // The selected blocks, else the newest.
                let mut blocks = self.blocks.picked_text();
                if blocks.is_empty() {
                    blocks.extend(self.blocks.latest());
                }
                let text = (!blocks.is_empty()).then(|| {
                    let each = blocks.into_iter().map(|(line, output)| match command {
                        Command::CopyCommand => line.to_string(),
                        Command::CopyOutput => output,
                        _ => format!("{line}\n{output}"),
                    });
                    each.collect::<Vec<_>>().join("\n")
                });
                match text {
                    Some(text) => cx.write_to_clipboard(gpui::ClipboardItem::new_string(text)),
                    None => {
                        self.toast = Some((
                            "No block to copy".into(),
                            "Run a command in the Terminal first.",
                        ))
                    }
                }
            }
            Command::FindInTerminal
            | Command::FindInBlock
            | Command::BookmarkBlock
            | Command::PreviousBookmark
            | Command::NextBookmark
            | Command::JumpToBottom
            | Command::CompactMode
            | Command::ZoomIn
            | Command::ZoomOut
            | Command::ZoomReset
            | Command::MoveTabUp
            | Command::MoveTabDown => self.view_command(command, window, cx),
            Command::FilesPalette => self.toggle_files(window, cx),
            Command::ProjectExplorer => self.show_projects(window, cx),
            Command::GoToLine => self.ask_line(window, cx),
            Command::Minimize => window.minimize_window(),
            Command::Zoom => window.zoom_window(),
            Command::FullScreen => window.toggle_fullscreen(),
            Command::Front => cx.activate(true),
            Command::PreviousBlock
            | Command::NextBlock
            | Command::AllBlocks
            | Command::BlockTop
            | Command::BlockBottom
            | Command::AttachBlocks => self.block_command(command, window, cx),
            Command::RenameTab => self.rename_tab(window, cx),
            Command::CloseTab | Command::CloseOtherTabs | Command::CloseTabsBelow => {
                self.close_tabs(command, window, cx)
            }
            Command::Navigation => {
                self.state.desk.own = self.own_sessions();
                if self.navigation_rows().is_empty() {
                    self.toast = Some((
                        "No session to go to".into(),
                        "Ask the agent or run a command first.",
                    ));
                } else {
                    self.open_palette(window, cx);
                    self.palette_mode = PaletteMode::Navigation;
                }
                cx.notify();
            }
            Command::History => {
                if self.history.is_empty() {
                    self.toast = Some((
                        "No command yet".into(),
                        "Run a command in the Terminal first.",
                    ));
                } else {
                    self.open_palette(window, cx);
                    self.palette_mode = PaletteMode::History;
                }
                cx.notify();
            }
        }
    }

    /// Select, scroll to and hand on the Terminal's blocks.
    fn block_command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        // What an earlier line said no longer holds.
        self.toast = None;
        if self.blocks.is_empty() {
            self.toast = Some((
                "No block to select".into(),
                "Run a command in the Terminal first.",
            ));
            return cx.notify();
        }
        let selects = matches!(
            command,
            Command::PreviousBlock | Command::NextBlock | Command::AllBlocks
        );
        if !selects && self.blocks.picked().is_none() {
            self.toast = Some((
                "No block is selected".into(),
                "Select one with ⌘↑ or from the Blocks menu.",
            ));
            return cx.notify();
        }
        if command == Command::AttachBlocks {
            return self.attach_blocks(window, cx);
        }
        if self.screen != Screen::Terminal {
            self.show(Screen::Terminal, window, cx);
        }
        match command {
            Command::PreviousBlock => {
                self.blocks.pick_step(true);
            }
            Command::NextBlock => {
                self.blocks.pick_step(false);
            }
            Command::AllBlocks => {
                self.blocks.pick_all();
            }
            _ => {}
        }
        self.refresh_blocks(cx);
        let Some(picked) = self.blocks.picked() else {
            return;
        };
        match command {
            Command::BlockTop => self.blocks_scroll.scroll_to_edge(*picked.start(), false),
            Command::BlockBottom => self.blocks_scroll.scroll_to_edge(*picked.end(), true),
            Command::NextBlock => self.blocks_scroll.reveal(*picked.end()),
            _ => self.blocks_scroll.reveal(*picked.start()),
        }
    }

    /// Put the selected blocks on the prompt, after what is typed there.
    fn attach_blocks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut prompt = self.prompt.trim_end().to_string();
        for (command, output) in self.blocks.picked_text() {
            let lines: Vec<&str> = output.lines().collect();
            let left = lines.len().saturating_sub(ATTACHED_LINES);
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str("$ ");
            prompt.push_str(command);
            if left > 0 {
                prompt.push_str(&format!("\n… {left} earlier lines"));
            }
            for line in &lines[left..] {
                prompt.push('\n');
                prompt.push_str(line);
            }
        }
        self.edits.remove(&Field::Prompt);
        self.prompt = prompt;
        self.show(Screen::NewConversation, window, cx);
    }

    /// The tab the person is on, when it has something in it: the
    /// conversation or the Terminal, whichever showed last.
    fn current_tab(&self) -> Option<u64> {
        match self.session {
            Screen::Terminal => (!self.blocks.is_empty()).then_some(TERMINAL_TAB),
            _ => (!self.talk.is_empty()).then_some(self.talk_id),
        }
    }

    fn rename_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.current_tab().is_none() {
            self.toast = Some((
                "No tab to rename".into(),
                "Ask the agent or run a command first.",
            ));
            return cx.notify();
        }
        let name = match self.session {
            Screen::Terminal => self.blocks.name().unwrap_or("Terminal"),
            _ => self.talk.title().unwrap_or_default(),
        }
        .to_string();
        self.show(self.session, window, cx);
        self.open_palette(window, cx);
        self.palette_mode = PaletteMode::Rename;
        let mut edit = fields::Edit::at_end(&name);
        edit.anchor = 0;
        self.edits.insert(Field::Palette, edit);
        self.palette_query = name;
    }

    /// Discard tabs of the project the window is in. What they hold lives
    /// only in the window, so the same choice has to be made twice.
    fn close_tabs(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.current_tab();
        let place = self.state.desk.place.clone();
        let mut tabs: Vec<u64> = self
            .own_sessions()
            .into_iter()
            .filter(|one| Some(&one.project) == place.as_ref())
            .map(|one| one.id)
            .collect();
        // With no project yet the current tab is listed nowhere.
        if place.is_none() {
            tabs.extend(current);
        }
        let closing: Vec<u64> = match (command, current) {
            (Command::CloseTab, Some(current)) => vec![current],
            (Command::CloseOtherTabs, _) => {
                tabs.into_iter().filter(|id| Some(*id) != current).collect()
            }
            // Below as the sidebar lists them.
            (Command::CloseTabsBelow, Some(current)) => tabs
                .into_iter()
                .skip_while(|id| *id != current)
                .skip(1)
                .collect(),
            _ => Vec::new(),
        };
        if closing.is_empty() {
            self.toast = Some(("No tab to close".into(), "There is none that line names."));
            return cx.notify();
        }
        let now = self.now_secs();
        // A run started since the question makes it a new question.
        let busy = closing.iter().any(|id| self.tab_busy(*id));
        let armed = matches!(&self.close_armed, Some((ids, was, at))
            if *ids == closing && *was == busy && now.saturating_sub(*at) <= STOP_CONFIRM_SECONDS);
        if !armed {
            let words = match closing.len() {
                1 => "Close 1 tab?".to_string(),
                many => format!("Close {many} tabs?"),
            };
            self.close_armed = Some((closing, busy, now));
            let body = match busy {
                true => "Choose it again to stop what runs and discard what they hold.",
                false => "Choose it again to discard what they hold.",
            };
            self.toast = Some((words, body));
            return cx.notify();
        }
        self.close_armed = None;
        self.toast = None;
        for id in closing {
            self.close_tab(id, cx);
        }
        if matches!(self.screen, Screen::NewConversation | Screen::Terminal) {
            self.show(self.session, window, cx);
        }
    }

    /// Whether a command or an agent is at work in this tab.
    fn tab_busy(&self, id: u64) -> bool {
        match id {
            TERMINAL_TAB => self.blocks.running(),
            id if id == self.talk_id => self.talk.replying(),
            id => self
                .parked
                .iter()
                .any(|one| one.id == id && one.talk.replying()),
        }
    }

    fn close_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        self.keep_history(cx);
        if id == TERMINAL_TAB {
            self.find = None;
            // Dropping the command stops it.
            self.command = None;
            self._command_task = None;
            self._folder_task = None;
            self.blocks = TerminalBlocks::default();
            self.folder_tree = None;
            self.command_line.clear();
            self.history.clear();
            self.history_at = None;
            self.edits.remove(&Field::Command);
            self.session = Screen::NewConversation;
            return self.refresh_blocks(cx);
        }
        // Dropping the reply stops the agent.
        self.replies.remove(&id);
        self._reply_tasks.remove(&id);
        if id != self.talk_id {
            self.parked.retain(|one| one.id != id);
            return;
        }
        // The newest conversation left behind takes its place.
        let place = self.state.desk.place.as_deref();
        let next = self
            .parked
            .iter()
            .enumerate()
            .filter(|(_, one)| Some(one.project.as_str()) == place)
            .max_by_key(|(_, one)| one.id)
            .map(|(at, _)| at);
        match next {
            Some(at) => {
                let next = self.parked.remove(at);
                (self.talk, self.talk_id) = (next.talk, next.id);
            }
            None => {
                self.talk = self.talk.another();
                self.talks += 1;
                self.talk_id = self.talks;
            }
        }
        self.conversation_notice = None;
        self.refresh_talk(cx);
    }

    /// The sessions of every project, as the Navigation Palette lists them.
    fn navigation_rows(&self) -> Vec<(SharedString, SharedString, PaletteAction)> {
        let mut rows = Vec::new();
        for project in projects::projects(&self.state) {
            for one in &project.own {
                let action = PaletteAction::Tab {
                    project: one.project.clone(),
                    id: one.id,
                    terminal: one.kind == OwnKind::Terminal,
                };
                let label = format!("{} · {}", one.name, project.name);
                rows.push((label.into(), "".into(), action));
            }
            for one in &project.sessions {
                let label = format!(
                    "{} #{} · {}",
                    spiral_core::projects::agent_name(&one.agent),
                    one.item.issue,
                    project.name
                );
                let action = PaletteAction::Goto(one.item.clone());
                rows.push((label.into(), "".into(), action));
            }
        }
        rows
    }

    /// The palette's rows: what is painted, and what the keys walk.
    fn palette_rows(&self, cx: &App) -> Vec<(SharedString, SharedString, PaletteAction)> {
        let needle = self.palette_query.to_lowercase();
        match self.palette_mode {
            PaletteMode::Commands => {}
            PaletteMode::Navigation => {
                return self
                    .navigation_rows()
                    .into_iter()
                    .filter(|(label, _, _)| label.to_lowercase().contains(&needle))
                    .take(PALETTE_ROWS)
                    .collect()
            }
            PaletteMode::History => {
                return self
                    .history
                    .iter()
                    .rev()
                    .filter(|line| line.to_lowercase().contains(&needle))
                    .take(PALETTE_ROWS)
                    .map(|line| {
                        let action = PaletteAction::Recall(line.clone());
                        (line.clone().into(), "".into(), action)
                    })
                    .collect()
            }
            PaletteMode::Rename => {
                let label = format!("Rename to {}", self.palette_query);
                return vec![(label.into(), "⏎".into(), PaletteAction::Rename)];
            }
            PaletteMode::Search => return self.search_rows(),
            PaletteMode::Files => return self.file_rows(),
            PaletteMode::GoToLine => return self.line_rows(),
        }
        let mut rows: Vec<(SharedString, SharedString, PaletteAction)> =
            palette_entries(self.has_inspector(), self.queue_any(), self.live_any())
                .into_iter()
                .map(|(label, shortcut, action)| {
                    // The keys as they are bound now.
                    let id = match action {
                        PaletteAction::NewConversation => Some(Id::NewConversation),
                        PaletteAction::Settings => Some(Id::Settings),
                        PaletteAction::Search => Some(Id::SearchItems),
                        PaletteAction::Back => Some(Id::Back),
                        PaletteAction::Forward => Some(Id::Forward),
                        _ => None,
                    };
                    let shortcut = match id {
                        Some(id) => keys_in_force::keymap(cx).chord(id).printed().into(),
                        None => shortcut.into(),
                    };
                    (label.into(), shortcut, action)
                })
                .collect();
        // Listed once asked for, to keep the palette short.
        if !needle.is_empty() {
            let lines = [
                ("Select all blocks", Command::AllBlocks),
                ("Rename the current tab", Command::RenameTab),
                ("Close the current tab", Command::CloseTab),
                ("Close other tabs", Command::CloseOtherTabs),
                ("Close tabs below", Command::CloseTabsBelow),
                ("Show command history", Command::History),
                ("Find in Terminal", Command::FindInTerminal),
                ("Find within selected block", Command::FindInBlock),
                ("Bookmark selected block", Command::BookmarkBlock),
                ("Previous bookmark", Command::PreviousBookmark),
                ("Next bookmark", Command::NextBookmark),
                ("Jump to bottom of block", Command::JumpToBottom),
                ("Compact mode", Command::CompactMode),
                ("Zoom in", Command::ZoomIn),
                ("Zoom out", Command::ZoomOut),
                ("Reset zoom", Command::ZoomReset),
                ("Move tab up", Command::MoveTabUp),
                ("Move tab down", Command::MoveTabDown),
                ("Files of this project", Command::FilesPalette),
                ("Show the project explorer", Command::ProjectExplorer),
                ("Go to line in the factory file", Command::GoToLine),
                ("About Spiral", Command::Settings(SettingsTab::About)),
                ("Invite people", Command::Settings(SettingsTab::Referrals)),
                ("Privacy policy", Command::Settings(SettingsTab::Privacy)),
                ("AI rules", Command::Settings(SettingsTab::Knowledge)),
                ("MCP servers", Command::Settings(SettingsTab::McpServers)),
                ("Spiral documentation", Command::Documentation),
                ("Report an issue", Command::ReportIssue),
                ("Show all apps", Command::ShowAll),
                ("Zoom the window", Command::Zoom),
                ("Enter full screen", Command::FullScreen),
                ("Bring all windows to the front", Command::Front),
            ];
            rows.extend(
                lines.map(|(label, command)| {
                    (label.into(), "".into(), PaletteAction::Menu(command))
                }),
            );
            rows.extend(self.page_entries());
        }
        rows.extend(
            self.session_entries()
                .into_iter()
                .map(|(label, keys, action)| (label.into(), keys.into(), action)),
        );
        rows.extend(palette_items(&self.state, &self.palette_query));
        // The query is in the words, so the row is not filtered away.
        let query = self.palette_query.trim();
        if self.unreadable && !query.is_empty() {
            let said =
                format!("Items for “{query}” may be missing: the trace store cannot be read");
            rows.push((said.into(), "".into(), PaletteAction::Overview));
        }
        matching_commands(&self.palette_query, &rows)
            .into_iter()
            .cloned()
            .collect()
    }

    /// The sidebar's pages, by the keyboard.
    fn page_entries(&self) -> Vec<(SharedString, SharedString, PaletteAction)> {
        use spiral_gpui::library::Kind;
        let mut pages = vec![
            (
                "Search sessions, agents and files".to_string(),
                ShellAction::Search,
            ),
            (
                "Open shared agents".into(),
                ShellAction::OpenLibrary(Kind::SharedAgents),
            ),
            (
                "Open shared skills".into(),
                ShellAction::OpenLibrary(Kind::SharedSkills),
            ),
            ("Open Factory templates".into(), ShellAction::OpenTemplates),
        ];
        if let Some(place) = &self.state.desk.place {
            pages.push((
                "Open project dashboard".into(),
                ShellAction::ProjectTab(Tab::Dashboard),
            ));
            pages.push((
                "Open project agents".into(),
                ShellAction::OpenLibrary(Kind::Agents(place.clone())),
            ));
            pages.push((
                "Open project skills".into(),
                ShellAction::OpenLibrary(Kind::Skills(place.clone())),
            ));
        }
        if self.screen == Screen::Factory {
            pages.push((
                "Open factory overview".into(),
                ShellAction::Factory(factory::Act::Overview),
            ));
        }
        pages.extend(self.factory_entries());
        if self.screen == Screen::Templates {
            for one in self.templates_view().all {
                let use_it = ShellAction::UseTemplate(one.own, one.id);
                pages.push((format!("Use template: {}", one.title), use_it));
            }
            pages.push((
                "Save this line as a template".into(),
                ShellAction::KeepTemplate,
            ));
        }
        pages
            .into_iter()
            .map(|(label, act)| (label.into(), "".into(), PaletteAction::Shell(act)))
            .collect()
    }

    /// The factory's pointer-only controls, by the keyboard. Nothing while
    /// no line shows: the canvas offers its templates by number then.
    fn factory_entries(&self) -> Vec<(String, ShellAction)> {
        use factory::Act;
        let Some(line) = self.shown_factory().filter(|line| !line.draft.is_empty()) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        match self.screen {
            Screen::Factory if line.over.is_none() => {
                for shelf in spiral_core::factory_line::canvas::palette() {
                    for (new, name) in shelf.items {
                        entries.push((format!("Add block: {name}"), Act::Append(new)));
                    }
                }
                entries.push(("Follow the shared template".into(), Act::FollowTemplate));
                entries.push(("Give this project its own line".into(), Act::OwnLine));
                entries.push(("Fold or open the file panel".into(), Act::FoldPanel));
                let improve = Act::Improve(!self.improving);
                entries.push(("Show or hide the Improve layer".into(), improve));
            }
            Screen::FactoryFile => {
                entries.push(("Show what each step may touch".into(), Act::Scopes));
                if line.shown.run.is_some() {
                    entries.push(("Save the newest run's proof".into(), Act::SaveProof));
                }
            }
            _ => {}
        }
        entries
            .into_iter()
            .map(|(label, act)| (label, ShellAction::Factory(act)))
            .collect()
    }

    /// The folder the Terminal's next command runs in.
    fn terminal_folder(&self) -> Option<std::path::PathBuf> {
        let work = self.work_dir();
        if work.is_none() && self.state.desk.place.is_some() {
            return None;
        }
        let home = || std::env::var_os("HOME").map(PathBuf::from);
        let chosen = || home().filter(|_| prefs::picked(Choice::Folder) == "home");
        self.blocks
            .folder()
            .map(Into::into)
            .or_else(chosen)
            .or(work)
            .or_else(|| std::env::var_os("HOME").map(Into::into))
    }

    fn terminal_tree(&self) -> Option<&WorkingTree> {
        self.folder_tree.as_ref().or(self.tree.as_ref())
    }

    fn run_command(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.terminal_folder() else {
            let place = self.state.desk.place.clone().unwrap_or_default();
            self.refuse(&place, NoStart::NoFolder);
            cx.notify();
            return;
        };
        self.run_in(&dir, cx);
    }

    /// A run goes into the ↑ history (issue #3955). A repeat of the
    /// newest one is not said twice, and the walk stays where it was.
    fn remember(&mut self, line: &str) {
        if line.is_empty() || self.history.last().map(String::as_str) == Some(line) {
            return;
        }
        self.history.push(line.to_string());
        self.history
            .drain(..self.history.len().saturating_sub(HISTORY_LINES));
        self.history_at = None;
    }

    /// ↑ steps back through the commands (issue #3955). `false` leaves ↑
    /// to the caller, when no command has run yet.
    fn command_back(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let at = match self.history_at {
            Some(at) => at.saturating_sub(1),
            None => self.history.len() - 1,
        };
        self.command_line = self.history[at].clone();
        self.history_at = Some(at);
        true
    }

    /// ↓ walks forward (issue #3955): the command after the one recalled,
    /// then the empty line. `false` leaves ↓ to the output, when nothing
    /// is recalled.
    fn command_forward(&mut self) -> bool {
        let Some(at) = self.history_at else {
            return false;
        };
        self.history_at = (at + 1 < self.history.len()).then_some(at + 1);
        self.command_line = self
            .history_at
            .and_then(|next| self.history.get(next).cloned())
            .unwrap_or_default();
        true
    }

    /// Run the command line in `dir`. One that cannot start keeps its words.
    fn run_in(&mut self, dir: &std::path::Path, cx: &mut Context<Self>) {
        let branch = self
            .terminal_tree()
            .and_then(|tree| Some(tree.branch.as_ref()?.to_string()));
        if self.switching {
            return self.say_switching(cx);
        }
        let line = self.command_line.trim().to_string();
        let Some(turn) = self.blocks.start(&line, branch, now_millis()) else {
            if self.blocks.running() {
                self.toast = Some((
                    "A command is still running".into(),
                    "Run this when it is done, or stop it first.",
                ));
                cx.notify();
            }
            return;
        };
        self.command_line.clear();
        self.remember(&line);
        match agent::run(&line, dir) {
            Ok(command) => {
                self.command = Some(command);
                self.listen_to_command(turn, cx);
            }
            Err(reason) => self.blocks.end(turn, Err(reason), now_millis()),
        }
        self.refresh_blocks(cx);
    }

    /// Take in what the command prints until it ends, then read the folder
    /// it left the Terminal in.
    fn listen_to_command(&mut self, turn: u64, cx: &mut Context<Self>) {
        self._command_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LISTEN_EVERY).await;
                let going = this.update(cx, |this, cx| {
                    let Some(command) = &this.command else {
                        return false;
                    };
                    let (mut lines, mut ended) = (Vec::new(), None);
                    for heard in command.heard.try_iter() {
                        match heard {
                            Heard::Line(line) => lines.push(line),
                            Heard::Ended(result) => ended = Some(result),
                        }
                    }
                    this.ring(&lines, cx);
                    this.blocks.hear(turn, &lines, now_millis());
                    if let Some(result) = ended {
                        this.blocks.end(turn, result, now_millis());
                        this.command = None;
                        this.finished("The command has finished", false, false, cx);
                    }
                    this.refresh_blocks(cx);
                    this.command.is_some()
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| this.read_terminal_folder(cx));
        }));
    }

    /// Read the folder the last command left the Terminal in.
    fn read_terminal_folder(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.terminal_folder() else {
            return;
        };
        self._folder_task = Some(cx.spawn(async move |this, cx| {
            let tree = cx
                .background_executor()
                .spawn(async move { working_tree(&folder) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.folder_tree = tree;
                this.read_changes(cx);
                cx.notify();
            });
        }));
    }

    fn stop_command(&mut self, cx: &mut Context<Self>) {
        // Dropping the command stops it.
        self.command = None;
        self.blocks.stop(now_millis());
        self.refresh_blocks(cx);
    }

    /// Rebuild the Terminal's cards, if they changed.
    fn refresh_blocks(&mut self, cx: &mut Context<Self>) {
        let view = (!self.blocks.is_empty()).then(|| PaneView {
            found: Vec::new(),
            shown: None,
            pane: Pane::Conversation,
            title: String::new(),
            subtitle: String::new(),
            cards: self.blocks.cards(now_millis()),
            key: "terminal".into(),
            dropped: self.blocks.dropped(),
            blank: Blank::default(),
            follow: None,
            picked: self.blocks.picked(),
        });
        let view = view.map(|view| self.marked(view));
        if self.blocks_view.as_deref() != view.as_ref() {
            if let Some(view) = &view {
                self.blocks_scroll.sync(view);
            }
            self.blocks_view = view.map(std::rc::Rc::new);
        }
        cx.notify();
    }

    /// The Terminal's own keys. `false` leaves the key to the command line
    /// and the window's shortcuts.
    fn terminal_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.field == Some(Field::Find) {
            return self.find_key(event, cx);
        }
        if self.field != Some(Field::Command) {
            return false;
        }
        let keys = &event.keystroke;
        let command = keys.modifiers.platform;
        match keys.key.as_str() {
            "up" | "down" if command && keys.modifiers.alt => {
                let to = match keys.key.as_str() {
                    "up" => Command::PreviousBookmark,
                    _ => Command::NextBookmark,
                };
                self.view_command(to, window, cx);
            }
            "escape" if self.find.is_some() => self.close_find(cx),
            "enter" if !command => self.run_command(cx),
            // A selection is let go first; the line is kept.
            "escape" if self.blocks.unpick() => self.refresh_blocks(cx),
            "escape" => {
                self.command_line.clear();
                self.history_at = None;
                cx.notify();
            }
            // ↑ and ↓ walk the commands while one is recalled (issue
            // #3955); with nothing recalled they leave the key to the
            // caller, whose arrows keep the output where it is.
            "up" if !command => {
                if self.command_back() {
                    cx.notify();
                    return true;
                }
                self.blocks_scroll.scroll_by(-SCROLL_STEP);
            }
            "down" if !command => {
                if self.command_forward() {
                    cx.notify();
                    return true;
                }
                self.blocks_scroll.scroll_by(SCROLL_STEP);
            }
            _ if self.command_line.is_empty()
                && !command
                && (keys.key_char.as_deref() == Some("?")
                    || keys.key_char.as_deref() == Some("/")
                        && prefs::on(Switch::SlashCommands)) =>
            {
                self.open_palette(window, cx)
            }
            _ => return false,
        }
        true
    }

    /// Send the prompt to the agent; `fresh` starts a new conversation with
    /// it. A prompt that cannot be sent keeps its words.
    fn send_prompt(&mut self, fresh: bool, cx: &mut Context<Self>) {
        // The config may have changed since the chip was worked out.
        self.thought = None;
        if self.switching {
            return self.say_switching(cx);
        }
        if self.prompt.trim().is_empty() {
            return;
        }
        let daemon = desk::daemon_dir();
        let Some(dir) = self.work_dir() else {
            self.say(
                "No folder to work in",
                "Add a project with + in the sidebar.",
                cx,
            );
            return;
        };
        let program = agent::program(daemon.as_deref());
        self.ask(&program, &dir, fresh, cx);
    }

    fn ask(
        &mut self,
        program: &std::path::Path,
        dir: &std::path::Path,
        fresh: bool,
        cx: &mut Context<Self>,
    ) {
        if fresh && !self.prompt.trim().is_empty() {
            self.start_session();
        }
        // Settings can say that a new prompt stops the reply under way.
        if spiral_gpui::agent_prefs::current().interrupt
            && !self.prompt.trim().is_empty()
            && self.talk.replying()
        {
            self.stop_reply(cx);
        }
        let Some(ask) = self.talk.ask(&self.prompt, false, self.now_secs()) else {
            self.say(
                "The agent is still replying",
                "Send this when it is done, or stop it first.",
                cx,
            );
            return;
        };
        self.prompt.clear();
        self.conversation_notice = None;
        if let Some(name) = self.talk.agent().map(str::to_string) {
            self.ask_chosen(name, dir.to_path_buf(), ask, cx);
            return self.refresh_talk(cx);
        }
        match agent::start(program, dir, &ask) {
            Ok(reply) => {
                self.replies.insert(self.talk_id, reply);
                self.listen(self.talk_id, ask.turn, cx);
            }
            Err(reason) => self.talk.end(ask.turn, Err(reason)),
        }
        self.refresh_talk(cx);
    }

    /// Put the chosen agent on the prompt. The keychain may ask the person
    /// something first, so the window does not wait for it.
    fn ask_chosen(
        &mut self,
        name: String,
        dir: std::path::PathBuf,
        ask: Ask,
        cx: &mut Context<Self>,
    ) {
        let turn = ask.turn;
        let id = self.talk_id;
        let started = cx.background_executor().spawn(async move {
            agent::start_chosen(&spiral_home(), &Keychain, &name, &dir, &ask)
        });
        cx.spawn(async move |this, cx| {
            let started = started.await;
            // Letting the reply go stops an agent nobody waits for any more.
            let _ = this.update(cx, |this, cx| {
                let waiting = |talk: &mut AgentConversation| talk.waits_for(turn);
                if !this.conversation(id).is_some_and(waiting) {
                    return;
                }
                match started {
                    Ok(reply) => {
                        this.replies.insert(id, reply);
                        this.listen(id, turn, cx);
                    }
                    Err(reason) => {
                        if let Some(talk) = this.conversation(id) {
                            talk.end(turn, Err(reason));
                        }
                    }
                }
                this.refresh_talk(cx);
            });
        })
        .detach();
    }

    /// Take in what the agent says until its reply ends.
    fn listen(&mut self, id: u64, turn: u64, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(LISTEN_EVERY).await;
            let going = this.update(cx, |this, cx| {
                let Some(reply) = this.replies.get(&id) else {
                    return false;
                };
                let (mut lines, mut ended) = (Vec::new(), None);
                for heard in reply.heard.try_iter() {
                    match heard {
                        Heard::Line(line) => lines.push(line),
                        Heard::Ended(result) => ended = Some(result),
                    }
                }
                let going = ended.is_none();
                if let Some(talk) = this.conversation(id) {
                    talk.hear(turn, &lines);
                    if let Some(result) = ended {
                        talk.end(turn, result);
                    }
                }
                if !going {
                    let seen = id == this.talk_id && this.screen == Screen::NewConversation;
                    this.finished("The agent has answered", true, seen, cx);
                    this.replies.remove(&id);
                    // The sidebar says when any conversation is done.
                    cx.notify();
                }
                this.refresh_talk(cx);
                going
            });
            if !matches!(going, Ok(true)) {
                return;
            }
        });
        self._reply_tasks.insert(id, task);
    }

    /// The conversation with this number, wherever it is kept.
    fn conversation(&mut self, id: u64) -> Option<&mut AgentConversation> {
        if id == self.talk_id {
            return Some(&mut self.talk);
        }
        let parked = self.parked.iter_mut().find(|one| one.id == id);
        if let Some(parked) = parked {
            return Some(&mut parked.talk);
        }
        let away = self.away.values_mut().find(|one| one.talk_id == id);
        away.map(|one| &mut one.talk)
    }

    /// Keep the current conversation for later.
    fn park(&mut self, talk: AgentConversation, id: u64) {
        let Some(project) = self.state.desk.place.clone() else {
            return;
        };
        if !talk.is_empty() {
            self.parked.push(Parked { project, id, talk });
        }
    }

    /// A blank conversation in this project; the current one stays.
    fn start_session(&mut self) {
        if self.talk.is_empty() {
            return;
        }
        // With no project yet there is nowhere to keep it: one at rest is
        // cleared, one at work stays in sight.
        if self.state.desk.place.is_none() {
            self.talk.clear();
            return;
        }
        let next = self.talk.another();
        self.talks += 1;
        let id = std::mem::replace(&mut self.talk_id, self.talks);
        let talk = std::mem::replace(&mut self.talk, next);
        self.park(talk, id);
    }

    /// Make a parked conversation of this project the current one.
    fn open_session(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(at) = self.parked.iter().position(|one| one.id == id) else {
            return;
        };
        let next = self.parked.remove(at);
        let left = std::mem::replace(&mut self.talk_id, next.id);
        let talk = std::mem::replace(&mut self.talk, next.talk);
        self.park(talk, left);
        self.conversation_notice = None;
        self.refresh_talk(cx);
        cx.notify();
    }

    fn stop_reply(&mut self, cx: &mut Context<Self>) {
        // Dropping the reply stops the agent.
        self.replies.remove(&self.talk_id);
        self.talk.stop();
        self.refresh_talk(cx);
    }

    /// Rebuild the conversation's cards, if they changed.
    fn refresh_talk(&mut self, cx: &mut Context<Self>) {
        let view = self.talk.title().map(|title| PaneView {
            found: Vec::new(),
            shown: None,
            pane: Pane::Conversation,
            title: title.to_string(),
            subtitle: String::new(),
            cards: self.talk.cards(self.now_secs()),
            key: self.talk_id.to_string(),
            dropped: self.talk.dropped(),
            blank: Blank::default(),
            follow: None,
            picked: None,
        });
        if self.talk_view.as_deref() != view.as_ref() {
            if let Some(view) = &view {
                self.talk_scroll.sync(view);
            }
            self.talk_view = view.map(std::rc::Rc::new);
            cx.notify();
        }
        self.keep_history(cx);
    }

    fn new_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // From another screen, come back to the conversation first.
        if self.screen != Screen::NewConversation {
            self.show(Screen::NewConversation, window, cx);
        } else {
            self.start_session();
            self.conversation_notice = None;
            self.refresh_talk(cx);
            cx.notify();
        }
    }

    fn say(&mut self, title: &'static str, body: &'static str, cx: &mut Context<Self>) {
        self.conversation_notice = Some((title, body));
        cx.notify();
    }

    /// The New agent conversation screen's own keys. `false` leaves the key
    /// to the prompt and the window's shortcuts.
    fn conversation_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let keys = &event.keystroke;
        let command = keys.modifiers.platform;
        match keys.key.as_str() {
            "escape" => self.show(Screen::Terminal, window, cx),
            "enter" if (command && keys.modifiers.shift) || self.prompt.starts_with('&') => self
                .say(
                    "Cloud agents aren't available",
                    "Nothing was sent. Your prompt is still here.",
                    cx,
                ),
            "enter" if !command => self.send_prompt(false, cx),
            "up" if !command => self.talk_scroll.scroll_by(-SCROLL_STEP),
            "down" if !command => self.talk_scroll.scroll_by(SCROLL_STEP),
            _ if self.prompt.is_empty()
                && !command
                && matches!(keys.key_char.as_deref(), Some("/" | "?")) =>
            {
                self.open_palette(window, cx)
            }
            _ => return false,
        }
        true
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.palette_mode = PaletteMode::Commands;
        self.field = None;
        self.palette_query.clear();
        // Every open starts the palette's own line over; its edits and
        // ⌘Z never reach back into the last session's line.
        self.edits.remove(&Field::Palette);
        self.palette_selected = 0;
        self.palette_followed = None;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// Close the palette; the prompt takes the keyboard back.
    fn close_palette(&mut self) {
        self.palette_open = false;
        self.palette_mode = PaletteMode::Commands;
        self.field = self.own_field();
    }

    /// What a palette pick does, a row's click as much as ⏎ (issue
    /// #3950). Most picks show a screen; the ones on the Inspector's
    /// item share the desk actions.
    fn palette_pick(&mut self, action: PaletteAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            PaletteAction::OpenItem { item, .. } => {
                self.close_palette();
                self.act(ShellAction::OpenItem(item), window, cx);
            }
            PaletteAction::RemoveProject => {
                self.close_palette();
                match self.state.desk.place.clone() {
                    Some(place) => self.remove_project(&place, cx),
                    None => {
                        self.toast = Some((
                            "No project to remove".into(),
                            "Add one with + in the sidebar.",
                        ))
                    }
                }
            }
            PaletteAction::AddProject => {
                self.close_palette();
                self.add_project(cx);
            }
            PaletteAction::Back => {
                self.close_palette();
                self.go(true, window, cx);
            }
            PaletteAction::Forward => {
                self.close_palette();
                self.go(false, window, cx);
            }
            PaletteAction::Fleet => {
                self.show(Screen::Fleet, window, cx);
                self.reveal(Panel::Projects, window);
                window.focus(&self.fleet_focus, cx);
                self.close_palette();
            }
            PaletteAction::Work => {
                self.show(Screen::Fleet, window, cx);
                window.focus(&self.work_focus, cx);
                self.close_palette();
            }
            PaletteAction::Inspector => {
                self.show(Screen::Fleet, window, cx);
                self.reveal(Panel::Inspector, window);
                window.focus(&self.inspector_focus, cx);
                self.close_palette();
            }
            PaletteAction::NewConversation => {
                self.close_palette();
                self.show(Screen::NewConversation, window, cx);
            }
            PaletteAction::Terminal => {
                self.close_palette();
                self.show(Screen::Terminal, window, cx);
            }
            PaletteAction::Overview => {
                self.close_palette();
                self.show(Screen::Overview, window, cx);
            }
            PaletteAction::Settings => {
                self.close_palette();
                open_settings(None, cx);
            }
            PaletteAction::Search => {
                self.close_palette();
                self.act(ShellAction::Edit(Field::Items), window, cx);
            }
            PaletteAction::Close => self.close_palette(),
            PaletteAction::Menu(command) => {
                self.close_palette();
                self.run_menu(command, window, cx);
            }
            PaletteAction::Tab {
                project,
                id,
                terminal,
            } => {
                self.close_palette();
                let to = if terminal {
                    ShellAction::OpenOwn(project, Command::FocusTerminal)
                } else {
                    ShellAction::OpenSession(project, id)
                };
                self.act(to, window, cx);
            }
            PaletteAction::Goto(item) => {
                self.close_palette();
                self.act(ShellAction::OpenItem(item), window, cx);
            }
            PaletteAction::Line(number) => {
                self.close_palette();
                self.go_to_line(number, cx);
            }
            PaletteAction::Recall(line) => {
                self.close_palette();
                self.show(Screen::Terminal, window, cx);
                self.edits.remove(&Field::Command);
                self.command_line = line;
                self.history_at = None;
            }
            PaletteAction::Rename => {
                let name = self.palette_query.trim().to_string();
                // An empty name keeps the line open.
                if name.is_empty() {
                    return;
                }
                if self.session == Screen::Terminal {
                    self.blocks.rename(&name);
                    self.refresh_blocks(cx);
                } else {
                    self.talk.rename(&name);
                    self.refresh_talk(cx);
                }
                self.close_palette();
                cx.notify();
            }
            PaletteAction::Session(act) => {
                self.close_palette();
                self.session_act(act, window, cx);
            }
            PaletteAction::Shell(action) => {
                self.close_palette();
                self.act(action, window, cx);
            }
            PaletteAction::Assign | PaletteAction::RunNext => {
                self.close_palette();
                self.assign(cx);
            }
            PaletteAction::StopRun => {
                self.close_palette();
                self.stop(cx);
            }
        }
    }

    /// The palette acts on the Inspector's item only where it shows.
    fn has_inspector(&self) -> bool {
        self.screen == Screen::Fleet && self.state.selected.is_some()
    }

    /// Send a message that changes which rows show, and show them from the top.
    fn narrow(&mut self, msg: Msg, cx: &mut Context<Self>) {
        self.send(msg, cx);
        self.list_scroll.scroll_to(ListOffset::default());
    }

    fn field_text(&self, field: Field) -> &str {
        match field {
            Field::Items => &self.state.filter.query,
            Field::Projects => &self.state.desk.project_query,
            Field::Prompt => &self.prompt,
            Field::Command => &self.command_line,
            Field::Palette => &self.palette_query,
            Field::Rename => self.renaming.as_ref().map_or("", |name| &name.text),
            Field::Setting => self.setting_text(),
            Field::Find => self.find_words(),
        }
    }

    fn set_field(&mut self, field: Field, text: String, cx: &mut Context<Self>) {
        let msg = match field {
            Field::Items => Msg::SetQuery(text),
            Field::Projects => {
                self.send(Msg::Desk(core_desk::DeskMsg::SetProjectQuery(text)), cx);
                return;
            }
            Field::Palette => {
                self.palette_query = text;
                cx.notify();
                return;
            }
            Field::Find => {
                self.set_find_words(text, cx);
                return;
            }
            Field::Setting => {
                self.set_setting(text);
                cx.notify();
                return;
            }
            Field::Rename => {
                if let Some(name) = &mut self.renaming {
                    name.text = text;
                    name.error = None;
                }
                cx.notify();
                return;
            }
            Field::Prompt | Field::Command => {
                match field {
                    Field::Prompt => self.prompt = text,
                    _ => self.command_line = text,
                }
                self.keep_history(cx);
                cx.notify();
                return;
            }
        };
        self.narrow(msg, cx);
    }

    /// A field's line as painted: its words and where the caret stands.
    fn search_text(&self, field: Field) -> SearchText {
        let text = self.field_text(field).to_string();
        let length = text.chars().count();
        let edit = self.edits.get(&field);
        SearchText {
            caret: edit.map_or(0, |edit| edit.caret.min(length)),
            anchor: edit.map_or(0, |edit| edit.anchor.min(length)),
            text,
            active: self.field == Some(field),
            caret_dark: self.blink.dark(),
            marks: match field {
                Field::Command => self.command_marks(),
                _ => Vec::new(),
            },
        }
    }

    /// What the title of `target` offers.
    fn rename_shown(&self, target: Option<&Target>, line: SearchText) -> Rename {
        match (&self.renaming, target) {
            (Some(name), Some(target)) if name.target == *target => Rename::Editing {
                line,
                error: name.error.clone().map(Into::into),
            },
            (_, Some(_)) => Rename::Offered,
            (_, None) => Rename::Off,
        }
    }

    /// Open the name of the Inspector's item, or the picked step's id, all
    /// of it selected.
    fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = match self.screen {
            Screen::Fleet => self.desk_target().map(Target::Item),
            Screen::Factory => self.state.desk.place.clone().and_then(|place| {
                let line = self.factories.get(&place)?;
                let id = line.draft.picked.as_ref().and_then(Place::step)?;
                Some(Target::Step(place.clone(), id.to_string()))
            }),
            _ => None,
        };
        let Some(target) = target else {
            return;
        };
        let text = match &target {
            Target::Item(item) => core_desk::title(&self.state, Some(item)),
            Target::Step(_, id) => id.clone(),
        };
        let mut edit = fields::Edit::at_end(&text);
        edit.anchor = 0;
        self.edits.insert(Field::Rename, edit);
        self.renaming = Some(Renaming::new(target, text));
        self.field = Some(Field::Rename);
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    fn end_rename(&mut self) {
        self.renaming = None;
        if self.field == Some(Field::Rename) {
            self.field = None;
        }
    }

    /// Keep the typed name. A refusal is said under the field, which stays
    /// open with the words in it.
    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.renaming.clone() else {
            return;
        };
        let typed = name.text.trim();
        if typed == name.was {
            self.end_rename();
            cx.notify();
            return;
        }
        let done = match &name.target {
            Target::Item(item) => rename::save_alias(&self.home, item, typed).map(|alias| {
                let key = item.to_string();
                match alias {
                    Some(alias) => self.state.aliases.insert(key, alias),
                    None => self.state.aliases.remove(&key),
                };
            }),
            Target::Step(place, id) => match self.factories.get_mut(place) {
                Some(line) => line.draft.rename(id, typed).map_err(|why| why.message),
                None => Err("This line is not open any more.".into()),
            },
        };
        match done {
            Ok(()) => {
                self.end_rename();
                self.refresh(cx);
            }
            Err(why) => {
                if let Some(name) = &mut self.renaming {
                    name.error = Some(why);
                }
            }
        }
        cx.notify();
    }

    /// Make `field` the one the keyboard types into: the keys' own answer
    /// on the field, as much as a click's (issue #6874).
    fn keyed(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        if field == Field::Items {
            // The search is over the list, so the list must show.
            self.drop_wires();
            self.screen = Screen::Fleet;
            self.overlay = None;
            self.close_pane(cx);
        }
        self.field = Some(field);
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// What a click's answer on `field` leaves the line standing as: the
    /// caret on the spot the click landed on, the double's word under it,
    /// the triple the whole line (issue #6874).
    fn spot_on(&mut self, field: Field, spot: &Spot, cx: &mut Context<Self>) {
        let text = self.field_text(field).to_string();
        let edit = self.edit_of(field);
        match spot.clicks {
            2 => {
                edit.select_word(&text, spot.at);
            }
            3.. => {
                edit.select_all(&text);
            }
            _ => {
                edit.place(&text, spot.at);
            }
        }
        cx.notify();
    }

    /// The edit standing for a field: where its caret is, kept inside
    /// whatever text it now holds (issue #3947). The caret starts at the
    /// end, where typing lands.
    fn edit_of(&mut self, field: Field) -> &mut fields::Edit {
        if !self.edits.contains_key(&field) {
            let edit = fields::Edit::at_end(self.field_text(field));
            self.edits.insert(field, edit);
        }
        let length = self.field_text(field).chars().count();
        let edit = self.edits.get_mut(&field).expect("the field's edit stands");
        edit.clamp_to(length);
        edit
    }

    /// The field the Edit menu's commands (⌘Z, ⌘A and their like) act
    /// on: the palette's line while the palette is open, else the field
    /// the keyboard types into.
    fn edit_target(&self) -> Option<Field> {
        if self.palette_open {
            Some(Field::Palette)
        } else {
            self.field
        }
    }

    /// One Edit-menu command on the field they act on: the palette's line
    /// while it is open, else the keyed field. A command with nothing to do
    /// changes nothing.
    /// Whether the field being typed in has words selected.
    fn field_selects(&mut self) -> bool {
        let Some(field) = self.edit_target() else {
            return false;
        };
        let edit = self.edit_of(field);
        edit.caret != edit.anchor
    }

    fn edit_command(&mut self, command: Command, cx: &mut Context<Self>) {
        let Some(field) = self.edit_target() else {
            return self.say_no_field(cx);
        };
        let mut text = self.field_text(field).to_string();
        if self.edit_of(field).run(command, &mut text, cx) {
            self.set_field(field, text, cx);
        }
    }

    /// An Edit line with nothing to type into says so.
    fn say_no_field(&mut self, cx: &mut Context<Self>) {
        self.toast = Some(("Nothing to edit".into(), "Click into a field first."));
        cx.notify();
    }

    /// What the keys type into once a field is done with. The Projects search
    /// stands beside every screen, so it gives them back to the screen's own.
    fn field_after(&self, field: Field) -> Option<Field> {
        (field == Field::Projects)
            .then(|| self.own_field())
            .flatten()
    }

    /// Run what the person's bindings give this press (issue #4692).
    /// `false` leaves the press to the screen and its fields.
    fn shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let place = match self.screen {
            Screen::NewConversation => context::CONVERSATION,
            Screen::Terminal => context::TERMINAL,
            Screen::Factory | Screen::FactoryFile => context::FACTORY,
            Screen::Fleet => context::WORK,
            Screen::Overview | Screen::Templates | Screen::Library | Screen::Dashboard => {
                context::OTHER
            }
        };
        let chord = keys_in_force::chord(&event.keystroke);
        let Some(id) = keys_in_force::keymap(cx).action_for(&chord, place) else {
            return false;
        };
        // A screen's own shortcuts wait while another field is typed in.
        let prompting = matches!(self.field, None | Some(Field::Prompt));
        let commanding = matches!(self.field, None | Some(Field::Command));
        match id {
            Id::Back => self.go(true, window, cx),
            Id::Forward => self.go(false, window, cx),
            Id::Palette => self.open_palette(window, cx),
            Id::Settings => open_settings(None, cx),
            Id::SearchItems => self.act(ShellAction::Edit(Field::Items), window, cx),
            Id::ToggleSidebar => self.toggle_panel(window, cx),
            Id::NewConversation => self.new_conversation(window, cx),
            Id::SwitchSession => self.run_menu(Command::NextTab, window, cx),
            Id::ClearTerminal if commanding => self.run_menu(Command::ClearBlocks, window, cx),
            Id::InterruptCommand if commanding => self.stop_command(cx),
            Id::StopSession if self.screen == Screen::Terminal && commanding => {
                self.stop_command(cx)
            }
            Id::StopSession if self.screen == Screen::NewConversation && prompting => {
                self.stop_reply(cx)
            }
            Id::AskFromTerminal if commanding => self.ask_from_terminal(window, cx),
            Id::ThinkingUp if prompting => self.step_thinking(true, cx),
            Id::ThinkingDown if prompting => self.step_thinking(false, cx),
            Id::SwitchAgent if prompting => self.open_picker(Menu::Agent, window, cx),
            // `&` and ⇧ ask for a cloud agent; the screen says there is none.
            Id::SendFresh if prompting && !self.prompt.starts_with('&') => {
                self.send_prompt(true, cx)
            }
            Id::ConversationDetails if prompting => {
                self.show(Screen::Fleet, window, cx);
                if self.open_pane != Some(Pane::Conversation) {
                    self.toggle_pane(Pane::Conversation, cx);
                }
            }
            // The canvas and the file are two faces of one line.
            Id::ToggleYaml if self.field.is_none() => {
                let act = match self.screen {
                    Screen::FactoryFile => factory::Act::ShowCanvas,
                    _ => factory::Act::ShowFile,
                };
                self.act_on_factory(act, cx);
            }
            Id::DeleteBlock if self.screen == Screen::Factory && self.field.is_none() => {
                // With a wire in hand the key is the wire's, not the card's.
                let Some(line) = self.factory().filter(|line| line.draft.armed.is_none()) else {
                    return false;
                };
                let done = line.draft.remove().map(|_| ());
                self.say_problem(done, "The line is as it was.");
                cx.notify();
            }
            Id::SaveLine if self.field.is_none() => self.save_factory(cx),
            // What is typed goes in first; refused, nothing is written.
            Id::SaveLine if self.field == Some(Field::Setting) => {
                if self.apply_settings(cx) {
                    self.save_factory(cx);
                }
            }
            Id::OpenDashboard => self.show(Screen::Overview, window, cx),
            Id::GoToConversation => self.show(Screen::NewConversation, window, cx),
            Id::GoToTerminal => self.show(Screen::Terminal, window, cx),
            Id::GoToFactory => self.open_factory(window, cx),
            _ => return false,
        }
        true
    }

    /// Ask the agent what stands on the command line. A command line with
    /// nothing on it must keep the draft (issue #3948): the conversation
    /// opens on it, and nothing is sent.
    fn ask_from_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let line = std::mem::take(&mut self.command_line);
        let taking = !line.trim().is_empty();
        if taking {
            self.prompt = line;
        } else {
            self.command_line = line;
        }
        self.show(Screen::NewConversation, window, cx);
        if taking {
            self.send_prompt(false, cx);
        }
    }

    /// The level the chip says, and whether it can reach the agent: with no
    /// model to hang it on, OpenCode is sent none. Drawing asks, and the
    /// answer reads files and may start `git`, so it is kept until the
    /// agent, the level or the folder changes, or a prompt is sent.
    fn thinking(&mut self) -> Option<SharedString> {
        let level = self.talk.effort()?.as_str();
        if self.talk.program() != Program::OpenCode {
            return Some(level.into());
        }
        let dir = self.work_dir();
        let key = (self.talk.agent().map(str::to_string), level, dir);
        if let Some((_, said)) = self.thought.as_ref().filter(|kept| kept.0 == key) {
            return Some(said.clone());
        }
        let heard = key
            .2
            .as_ref()
            .is_some_and(|dir| agent::can_think(&spiral_home(), key.0.as_deref(), dir));
        let said: SharedString = if heard {
            level.into()
        } else {
            format!("{level} · not applied, no model set").into()
        };
        self.thought = Some((key, said.clone()));
        Some(said)
    }

    /// Ask the conversation's agent for more or less thought.
    fn step_thinking(&mut self, up: bool, cx: &mut Context<Self>) {
        // With no model to hang a level on, OpenCode would not hear it.
        let able = self
            .work_dir()
            .is_some_and(|dir| agent::can_think(&spiral_home(), self.talk.agent(), &dir));
        if !able && self.talk.program() == Program::OpenCode {
            return self.say(
                "No thinking level here",
                "Set `model` in OpenCode's config to choose how hard it thinks.",
                cx,
            );
        }
        if !self.talk.step_effort(up) {
            return self.say(
                "No thinking level here",
                "This agent has no levels to choose from.",
                cx,
            );
        }
        self.conversation_notice = None;
        cx.notify();
    }

    /// One key while a text field is open, as the field means it
    /// (issue #3947). `false` leaves the key to the window's shortcuts.
    fn type_key(&mut self, field: Field, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        if field == Field::Rename {
            match keys.key.as_str() {
                "escape" | "tab" => self.end_rename(),
                "enter" => self.commit_rename(cx),
                _ => return self.type_text(field, event, cx),
            }
            cx.notify();
            return true;
        }
        match keys.key.as_str() {
            "escape" => {
                self.field = self.field_after(field);
                self.set_field(field, String::new(), cx);
                return true;
            }
            "enter" => {
                self.field = self.field_after(field);
                cx.notify();
                return true;
            }
            "tab" => {
                self.field = None;
                cx.notify();
                return false;
            }
            _ => {}
        }
        self.type_text(field, event, cx)
    }

    /// The keys a keyed field answers while it types (issue #3947): the
    /// caret's ← and →, ⌥ a word, ⌘ the line's ends, ⇧ stretching the
    /// selection, ⌫ and ⌦ taking the selection or one character, ⌘⌫
    /// clearing, and any typed character landing at the caret over the
    /// selection. The window's ⌘ shortcuts (⌘F, ⌘N and their like) keep
    /// their keys; the Edit menu's commands (⌘Z, ⌘A) ride their bound
    /// actions. `false` leaves the key where it was.
    fn type_text(&mut self, field: Field, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        if let Some(step) = fields::Step::of(
            keys.key.as_str(),
            keys.modifiers.alt,
            keys.modifiers.platform,
        ) {
            let text = self.field_text(field).to_string();
            let edit = self.edit_of(field);
            edit.move_by(step, keys.modifiers.shift, &text);
            cx.notify();
            return true;
        }
        let mut typed = self.field_text(field).to_string();
        if self.edit_of(field).take(&mut typed, keys) {
            // What is typed is the caller's own line again; ↓ gives the
            // output back (issue #3955).
            if field == Field::Command {
                self.history_at = None;
            }
            self.set_field(field, typed, cx);
            return true;
        }
        false
    }

    /// Move the selection by `step` rows and keep it in view.
    fn step(&mut self, step: isize, cx: &mut Context<Self>) {
        let at = self
            .rows
            .iter()
            .position(|row| Some(&row.item) == self.state.selected.as_ref());
        let to = at.map_or(0, |at| at.saturating_add_signed(step));
        let to = to.min(self.rows.len().saturating_sub(1));
        if let Some(row) = self.rows.get(to) {
            let item = row.item.clone();
            self.list_scroll.scroll_to_reveal_item(to);
            self.send(Msg::Select(item), cx);
        }
    }
}

/// The assign/run-next/stop state machine (issue #3783). One target only -
/// the Inspector's item; one action in flight at a time; a second click on
/// an in-flight action is inert.
impl Shell {
    /// The item every desk action acts on: the one the Inspector shows, and
    /// none while it is closed.
    fn desk_target(&self) -> Option<ItemRef> {
        self.state.selected.clone()
    }

    fn now_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Say what a desk action came to, in its own row (issue #3949), for
    /// [`NOTICE_SECONDS`]. A stop's "again" is true only while the second
    /// click still counts.
    fn say_desk(&mut self, ok: bool, text: String, cx: &mut Context<Self>) {
        self.notice = Some((ok, text, self.now_secs() + NOTICE_SECONDS));
        cx.notify();
    }

    /// Whether the notice and the armed stop have had their time, and so
    /// go quiet (issue #3949).
    fn expire(&mut self, now: u64) -> bool {
        let armed = matches!(self.stop_armed, Some((_, _, at))
            if now.saturating_sub(at) > STOP_CONFIRM_SECONDS);
        if armed {
            self.stop_armed = None;
        }
        let said = match &self.notice {
            Some((_, _, until)) => now >= *until,
            None => false,
        };
        if said {
            self.notice = None;
        }
        armed || said
    }

    /// Navigate to a notification's deep-link (issue #1517): resolve the
    /// payload, request the foreground (raise, with the attention
    /// fallback when the OS blocks it - a failed raise never aborts the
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
                // The window too: the app alone leaves it minimized.
                self.bring_to_front(cx);
                true
            },
            || false,
        );
        // The live-run view is the item's own timeline with its drill-down
        // open. An unparseable target still lands on the list, the fallback
        // of last resort (issue #1517).
        let (target, expand) = match outcome.route {
            Route::Fleet => (None, false),
            Route::Item(item) => (ItemRef::parse(&item).ok(), false),
            Route::LiveRun(item) => (ItemRef::parse(&item).ok(), true),
        };
        self.drop_wires();
        self.screen = Screen::Fleet;
        self.field = None;
        self.picked_first = true;
        self.open_pane = None;
        self.pane_view = None;
        self.overlay = None;
        match target {
            Some(item) => {
                if expand {
                    self.state.desk.expanded.insert(item.clone());
                }
                self.fold(Msg::Select(item));
            }
            None => self.fold(Msg::ClearSelection),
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
            let chunk = cx
                .background_executor()
                .spawn(async move { desk::read_log(&read_item, &file, next) })
                .await;
            this.update(cx, |this, cx| {
                let mut news = false;
                if this.follow.item.as_ref() == Some(&item) {
                    let log = &this.follow.log;
                    let had = (this.follow.read, this.follow.failed);
                    let was = (log.next, log.file.clone());
                    this.follow.reading = false;
                    this.follow.read = true;
                    this.follow.failed = chunk.is_err();
                    if let Ok(Some(chunk)) = chunk {
                        this.follow.log.apply(chunk);
                    }
                    let log = &this.follow.log;
                    news = had != (true, this.follow.failed) || was != (log.next, log.file.clone());
                }
                this.refresh_pane();
                if news || !this.quiet() {
                    cx.notify();
                }
            })
            .ok();
        });
        // Detached, not dropped (issue #3943): the callback is what resets
        // `reading` and paints the chunk; a dropped task is cancelled at
        // once and "Reading the run log…" never left.
        task.detach();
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
        // No run's worktree any more, so no live branch of one either.
        if worktree.is_none() && self.review.branch.take().is_some() {
            cx.notify();
        }
        let wanted = worktree.is_some() || self.open_pane == Some(Pane::Diff);
        let now = self.now_secs();
        // Without a worktree the read asks GitHub: never at the fast pace.
        let every = match &self.review.change {
            Some(change) if worktree.is_some() && self.followed(change).is_some() => {
                FOLLOW_EVERY_SECONDS
            }
            _ => REVIEW_EVERY_SECONDS,
        };
        let due = self
            .review
            .read
            .is_none_or(|at| now.saturating_sub(at) >= every);
        if !wanted || !due || self.review.reading {
            return;
        }
        let pull = self.pull_for(&item);
        let frozen = self.review.change.as_ref().and_then(|c| c.frozen.clone());
        self.review.reading = true;
        let live = worktree.is_some();
        let read_item = item.clone();
        let task = cx.spawn(async move |this, cx| {
            let reading = cx
                .background_executor()
                .spawn(
                    async move { desk::read_change(&read_item, worktree.as_deref(), pull, frozen) },
                )
                .await;
            this.update(cx, |this, cx| {
                if this.review.item.as_ref() == Some(&item) {
                    this.review.reading = false;
                    this.review.read = Some(this.now_secs());
                    // A failed read keeps the old cards, never the old branch.
                    this.review.branch = reading.branch;
                    this.review.following &= keeps_following(live, &reading.change);
                    this.review.failed = reading.change.is_err();
                    match reading.change {
                        Ok(change) => {
                            this.review.confirmed = this.review.read;
                            if this.review.change != change {
                                this.review.change = change;
                                this.review.revision = this.review.revision.wrapping_add(1);
                            }
                        }
                        Err(text) => {
                            this.say_desk(false, format!("The change of {item}: {text}"), cx);
                        }
                    }
                }
                this.refresh_pane();
                cx.notify();
            })
            .ok();
        });
        // Detached, not dropped (issue #3943): the callback is what resets
        // `reading` and sets the change; a dropped task is cancelled at
        // once and "Reading the change…" never left.
        task.detach();
    }

    /// Read the change again now, not at the next due time (issue #5264).
    fn retry_review(&mut self, cx: &mut Context<Self>) {
        self.review.read = None;
        self.read_review(cx);
        self.refresh_pane();
        cx.notify();
    }

    /// The card the diff follows: none unless asked to (issue #5306).
    fn followed(&self, change: &Change) -> Option<usize> {
        change
            .latest
            .filter(|_| self.review.following && self.screen == Screen::Fleet)
            .filter(|_| self.open_pane == Some(Pane::Diff))
    }

    fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        self.review.following = !self.review.following;
        // Turning it on starts the list over, at the followed file; turning
        // it off leaves the reader where they are.
        if self.review.following {
            self.review.revision = self.review.revision.wrapping_add(1);
        }
        self.refresh_pane();
        self.read_review(cx);
        cx.notify();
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
        self.browse(format!("https://github.com/{repo}/{kind}/{number}"), cx);
    }

    /// Open a page, and say so when the system will not (#4959).
    fn browse(&mut self, page: String, cx: &mut Context<Self>) {
        let Some(open) = self.browser else {
            cx.open_url(&page);
            return;
        };
        cx.spawn(async move |this, cx| {
            let asked = page.clone();
            let opened = cx
                .background_executor()
                .spawn(async move { open(&asked) })
                .await;
            if let Err(why) = opened {
                eprintln!("spiral-gpui: {why}");
                let _ = this.update(cx, |this, cx| {
                    let said = format!("The browser did not open {page}");
                    this.toast = Some((said, "Open that address by hand."));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The Settings window did not open: say it where the person is.
    fn no_settings(&mut self, why: String, cx: &mut Context<Self>) {
        eprintln!("spiral-gpui: no Settings window: {why}");
        let said = "The Settings window did not open".to_string();
        self.toast = Some((said, "Choose Settings again."));
        cx.notify();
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
                self.state
                    .items
                    .iter()
                    .find(|view| view.item.as_ref() == Some(item))
                    .and_then(|view| view.pr)
            })
    }

    /// Show or leave a pane over the Work items list.
    fn toggle_pane(&mut self, pane: Pane, cx: &mut Context<Self>) {
        // The pane shows in the list's place, so nothing may lie over it.
        self.overlay = None;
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
        let Some(InspectorView { item, title, .. }) = core_desk::inspector(&self.state) else {
            self.pane_view = None;
            return;
        };
        let item = &item;
        let view = match pane {
            Pane::Diff => {
                let change = self
                    .review
                    .change
                    .as_ref()
                    .filter(|_| self.review.item.as_ref() == Some(item));
                let ours = self.review.item.as_ref() == Some(item);
                let read = self.review.read.is_some() && ours;
                let checked = self
                    .review
                    .confirmed
                    .filter(|_| ours)
                    .map(|at| checked_words(self.now_secs().saturating_sub(at)));
                let failed = self.review.failed && ours;
                let follow = change.and_then(|change| self.followed(change));
                PaneView {
                    found: Vec::new(),
                    shown: None,
                    pane,
                    title: title.clone(),
                    subtitle: change
                        .map(Change::summary)
                        .into_iter()
                        .chain(failed.then(|| "refresh failed".into()))
                        .chain(
                            change
                                .filter(|change| change.frozen_unread())
                                .map(|_| "frozen paths not read".into()),
                        )
                        .chain(checked)
                        .collect::<Vec<_>>()
                        .join(" · "),
                    cards: change
                        .map(|change| change.cards.clone())
                        .unwrap_or_default(),
                    key: format!("{item} diff\n{}", self.review.revision),
                    dropped: 0,
                    follow,
                    picked: None,
                    blank: match (read, change) {
                        (false, _) => Blank::Reading("Reading the change…"),
                        (true, Some(_)) => Blank::Said("Nothing changed yet"),
                        (true, None) if failed => Blank::Said("The change could not be read"),
                        (true, None) => Blank::Said("No worktree or pull request for this item"),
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
                let failed = known && self.follow.failed;
                // What is shown from an earlier read stays, and says its age.
                let subtitle = match failed && !cards.is_empty() {
                    true => format!("{subtitle} · refresh failed"),
                    false => subtitle,
                };
                let blank = if failed {
                    Blank::Said("The run log could not be read")
                } else if known && self.follow.read {
                    Blank::Said("No run log for this item")
                } else {
                    Blank::Reading("Reading the run log…")
                };
                PaneView {
                    found: Vec::new(),
                    shown: None,
                    pane,
                    title: title.clone(),
                    subtitle,
                    cards,
                    key: format!("{item} {}", self.follow.log.file),
                    dropped: self.follow.log.dropped,
                    blank,
                    follow: None,
                    picked: None,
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
            self.say_desk(false, format!("{item} {why}"), cx);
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
            self.say_desk(false, format!("{item} has no run to stop"), cx);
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
            // Its words are true only while the second click counts.
            self.notice = Some((
                true,
                "Click stop again to end the run".to_string(),
                now + STOP_CONFIRM_SECONDS,
            ));
        }
        cx.notify();
    }

    /// Archive the Inspector's item, or restore it (issue #5180). The item
    /// stays selected, so what was just archived can be restored from there.
    fn toggle_archived(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.desk_target() else {
            return;
        };
        let Some(was) = self.archived(&item) else {
            return;
        };
        match shelve::set_archived(&self.home, &item, !was) {
            Ok(view) => {
                for known in self.every_item.iter_mut().chain(&mut self.state.items) {
                    if known.item.as_ref() == Some(&item) {
                        *known = view.clone();
                    }
                }
                let done = if was { "restored" } else { "archived" };
                self.say_desk(true, format!("{item} {done}"), cx);
            }
            Err(why) => self.say_desk(false, why, cx),
        }
        self.refresh(cx);
    }

    /// Whether the item is archived; `None` for one the feed does not know.
    fn archived(&self, item: &ItemRef) -> Option<bool> {
        let mut items = self.state.items.iter();
        items
            .find(|view| view.item.as_ref() == Some(item))
            .map(|view| view.archived)
    }

    fn run_desk(&mut self, effect: DeskEffect, cx: &mut Context<Self>) {
        self.run_effect(
            self.desk_gh.unwrap_or(|| Box::new(GhCli::default())),
            self.desk_dir.clone(),
            effect,
            cx,
        );
    }

    /// Send one desk effect to the background executor — `gh`, built *there*
    /// so a fake (issue #3943) never crosses a thread boundary — and say the
    /// outcome in its notice once it lands. The task is **detached** (issue
    /// #3943): a dropped task this executor cancels at once, which used to
    /// end the action before its result could clear `pending` and say what
    /// happened, so every desk click froze its own button for good.
    fn run_effect(
        &mut self,
        gh: impl FnOnce() -> Box<dyn GitHub + Send> + Send + 'static,
        dir: Option<std::path::PathBuf>,
        effect: DeskEffect,
        cx: &mut Context<Self>,
    ) {
        let task = cx.spawn(async move |this, cx| {
            let msg = cx
                .background_executor()
                .spawn(async move { desk::run(gh().as_ref(), dir.as_deref(), effect) })
                .await;
            let DeskMsg::ActionFinished { item, result } = msg;
            this.update(cx, |this, cx| {
                this.pending.remove(&item);
                match result {
                    Ok(text) => this.say_desk(true, text, cx),
                    Err(text) => this.say_desk(false, text, cx),
                }
                cx.notify();
            })
            .ok();
        });
        task.detach();
    }
}

/// Whether ANY ingested item waits anywhere in the issue agent's queue.
/// (The palette gates its command list on these; the buttons use the
/// per-row facts.)
impl Shell {
    /// The stream's health, where there is a stream to speak of: a fresh
    /// install has none, which is not one gone offline.
    fn stream(&self) -> Option<bool> {
        let any = self.unreadable || self.last_ingest.is_some();
        self.healthy.filter(|healthy| *healthy || any)
    }

    /// The header's way to the archived items (issue #5180).
    fn archived_chip(&self) -> Option<SharedString> {
        let items = self.state.items.iter();
        // One with a live run is listed anyway.
        let count = items
            .filter(|view| view.archived)
            .filter_map(|view| view.item.as_ref())
            .filter(|item| core_desk::live_run(&self.state, item).is_none())
            .count();
        (count > 0).then(|| match self.state.desk.show_archived {
            true => "Hide archived".into(),
            false => format!("Show archived ({count})").into(),
        })
    }

    /// What stands in place of the work items while none show.
    fn blank(&self) -> Blank {
        match (self.state.items.is_empty(), self.healthy) {
            (false, _) => Blank::Said("No work items match"),
            (true, None) => Blank::Reading("Reading the trace store…"),
            (true, Some(_)) if self.unreadable => Blank::Said("The trace store cannot be read"),
            (true, Some(_)) => Blank::Said("No work items yet"),
        }
    }

    /// What ↑, ↓ and ⏎ walk: the rows the palette paints, in its order.
    fn palette_keyed(&self, cx: &App) -> Vec<PaletteAction> {
        let rows = self.palette_rows(cx);
        rows.into_iter().map(|(_, _, action)| action).collect()
    }

    /// The selected row as painted: rows that left since the last key
    /// keep the highlight on the last one.
    fn palette_at(&self, cx: &App) -> usize {
        self.palette_selected
            .min(self.palette_keyed(cx).len().saturating_sub(1))
    }

    fn queue_any(&self) -> bool {
        self.facts.queue.iter().any(|item| self.added(item))
    }

    fn live_any(&self) -> bool {
        self.facts.live.iter().any(|run| self.added(&run.item))
    }
}

/// One read-only snapshot of the trace store, folded into item views.
/// The reader creates nothing; a missing store is offline, not an empty
/// healthy stream. The newest span timestamp is the last ingest time.
/// The running instance's per-tick handoff poll (issue #1517): refresh
/// the single-instance marker so the staleness deadline never fires
/// under a live app, then take a forwarded payload, or a plain second
/// launch's raise request (issue #3944), if one waits. Runs on the
/// background executor beside every ingest tick - both are cheap file
/// reads and writes.
fn poll_handoff() -> HandoffPoll {
    poll_handoff_in(&spiral_home())
}

fn poll_handoff_in(home: &std::path::Path) -> HandoffPoll {
    let paths = notify::HandoffPaths::new(home);
    // The marker is only refreshed when this process claimed it -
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

/// Healthy means the newest span arrived within the feed's stale window
/// ([`core_desk::FEED_STALE_SECONDS`]): reading an old store is not a
/// live feed (issue #3951). A store that reads and holds nothing yet is
/// still one - nothing can be stale there, and the row list says so.
fn feed_is_fresh(age: Option<u64>) -> bool {
    match age {
        Some(age) => age <= core_desk::FEED_STALE_SECONDS,
        None => true,
    }
}

/// The Inspector's Stream row: `healthy · 2s ago`.
fn stream_words(healthy: Option<bool>, age: Option<u64>) -> Option<String> {
    let words = if healthy? { "healthy" } else { "offline" };
    Some(match age {
        Some(age) => format!("{words} · {} ago", age_words(age)),
        None => words.to_string(),
    })
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|now| now.as_millis() as u64)
        .unwrap_or(0)
}

/// The session screen's chips, their pickers and the changes panel.
impl Shell {
    fn on_session(&self) -> bool {
        matches!(self.screen, Screen::NewConversation | Screen::Terminal)
    }

    /// The folder the screen's chips speak of.
    fn session_dir(&self) -> Option<std::path::PathBuf> {
        match self.screen {
            Screen::Terminal => self.terminal_folder(),
            _ => self.work_dir(),
        }
    }

    fn session_act(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            Act::Open(menu) => self.open_picker(menu, window, cx),
            Act::Close => self.close_picker(),
            Act::ToggleChanges if self.changes_shown(window) => self.close_changes(),
            Act::ToggleChanges => {
                if !self.on_session() {
                    self.show(Screen::NewConversation, window, cx);
                }
                self.changes_open = true;
                self.reveal(Panel::Changes, window);
                self.read_changes(cx);
            }
            Act::CloseChanges => self.close_changes(),
            Act::RetryChanges => {
                // Forgotten first, so the panel says it is reading.
                self.changes = None;
                self.read_changes(cx);
            }
            Act::PickFolder(project) => {
                if self.enter(&project, true, cx) {
                    self.read_changes(cx);
                }
            }
            Act::AddFolder => self.add_project(cx),
            Act::PickBranch(branch) => self.switch_branch(branch, cx),
            Act::PickAgent(name) => self.pick_agent(name, cx),
            Act::PickThinking(level) => self.pick_thinking(&level, cx),
            Act::DismissNotice => self.conversation_notice = None,
            Act::FoldProject => {
                if let Some(place) = self.state.desk.place.clone() {
                    self.send(Msg::Desk(core_desk::DeskMsg::ToggleProject(place)), cx);
                }
            }
        }
        cx.notify();
    }

    fn open_picker(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        if !self.on_session() {
            self.show(Screen::NewConversation, window, cx);
        }
        let picker = match menu {
            Menu::Folder => self.folder_picker(),
            Menu::Branch => self.branch_picker(),
            Menu::Agent => self.agent_picker(),
            Menu::Thinking => self.thinking_picker(),
        };
        self.picker = Some(picker);
        self.field = None;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// Close the picker; the screen's own field takes the keys back.
    fn close_picker(&mut self) {
        if self.picker.take().is_some() {
            self.field = self.own_field();
        }
    }

    fn folder_picker(&mut self) -> Picker {
        self.state.desk.own = self.own_sessions();
        let desk = &self.state.desk;
        let mut rows: Vec<Row> = desk
            .folders
            .iter()
            .map(|(key, folder)| {
                let act = if folder.missing {
                    Err("The folder is not there any more.".into())
                } else if projects::may_enter(desk, key).is_err() {
                    Err("A session is still at work. Stop it first.".into())
                } else {
                    Ok(Act::PickFolder(key.clone()))
                };
                Row {
                    label: key.clone().into(),
                    note: folder.path.clone().into(),
                    current: desk.place.as_ref() == Some(key),
                    act,
                }
            })
            .collect();
        let said = rows
            .is_empty()
            .then(|| "No projects yet. Add a folder to work in.".into());
        let selected = rows.iter().position(|row| row.current).unwrap_or(0);
        rows.push(Row {
            label: "Add a folder…".into(),
            note: SharedString::default(),
            current: false,
            act: Ok(Act::AddFolder),
        });
        Picker {
            menu: Menu::Folder,
            rows,
            selected,
            said,
        }
    }

    /// A session or a command of this folder is still writing in it.
    fn busy_here(&self) -> bool {
        let place = self.state.desk.place.as_ref();
        self.blocks.running()
            || self
                .own_sessions()
                .iter()
                .any(|one| one.busy && Some(&one.project) == place)
    }

    fn branch_picker(&mut self) -> Picker {
        let mut picker = Picker {
            menu: Menu::Branch,
            rows: Vec::new(),
            selected: 0,
            said: None,
        };
        self.picker_dir = self.session_dir();
        let Some(dir) = self.picker_dir.clone() else {
            picker.said = Some("There is no folder to read.".into());
            return picker;
        };
        let branches = match session::branches(&dir) {
            Ok(branches) => branches,
            Err(why) => {
                picker.said = Some(format!("Git cannot read this folder: {why}").into());
                return picker;
            }
        };
        let refusal: Option<SharedString> = if self.busy_here() {
            Some("A session is still at work here. Stop it before you switch.".into())
        } else {
            session::dirty(&dir).unwrap_or_else(Some).map(Into::into)
        };
        picker.rows = branches
            .into_iter()
            .map(|branch| {
                let note = branch
                    .elsewhere
                    .as_ref()
                    .map(|path| format!("checked out in {path}"));
                let act = match (&refusal, &note) {
                    _ if branch.current => Ok(Act::Close),
                    (_, Some(note)) => Err(note.clone().into()),
                    (Some(why), None) => Err(why.clone()),
                    (None, None) => Ok(Act::PickBranch(branch.name.clone())),
                };
                Row {
                    label: branch.name.into(),
                    note: note.map(Into::into).unwrap_or_default(),
                    current: branch.current,
                    act,
                }
            })
            .collect();
        picker.selected = picker.rows.iter().position(|row| row.current).unwrap_or(0);
        picker.said = refusal.or_else(|| {
            picker
                .rows
                .is_empty()
                .then(|| "No branches yet: nothing is committed.".into())
        });
        picker
    }

    fn agent_picker(&mut self) -> Picker {
        let read = self.work_dir().map(|dir| agent::choices(&self.home, &dir));
        let (names, mut said) = agents_to_offer(read);
        let replying: Option<SharedString> = self
            .talk
            .replying()
            .then(|| "The agent is still replying. Stop it, or wait.".into());
        said = replying.clone().or(said);
        let chosen = self.talk.agent();
        let rows: Vec<Row> = std::iter::once(None)
            .chain(names.into_iter().map(Some))
            .map(|name| Row {
                label: name.clone().map_or("Spiral Agent".into(), Into::into),
                note: SharedString::default(),
                current: chosen == name.as_deref(),
                act: match &replying {
                    Some(why) => Err(why.clone()),
                    None => Ok(Act::PickAgent(name)),
                },
            })
            .collect();
        Picker {
            menu: Menu::Agent,
            selected: rows.iter().position(|row| row.current).unwrap_or(0),
            rows,
            said,
        }
    }

    /// The levels the conversation's agent takes, or why there are none.
    fn thinking_picker(&mut self) -> Picker {
        let able = self
            .work_dir()
            .is_some_and(|dir| agent::can_think(&spiral_home(), self.talk.agent(), &dir));
        let levels = self.talk.program().efforts();
        let why = if !able && self.talk.program() == Program::OpenCode {
            Some("Set `model` in OpenCode's config to choose how hard it thinks.")
        } else if levels.is_empty() {
            Some("This agent has no levels to choose from.")
        } else {
            None
        };
        let chosen = self.talk.effort();
        let rows: Vec<Row> = levels
            .iter()
            .filter(|_| why.is_none())
            .map(|level| Row {
                label: level.as_str().into(),
                note: SharedString::default(),
                current: chosen == Some(*level),
                act: Ok(Act::PickThinking(level.as_str().into())),
            })
            .collect();
        Picker {
            menu: Menu::Thinking,
            selected: rows.iter().position(|row| row.current).unwrap_or(0),
            rows,
            said: why.map(Into::into),
        }
    }

    /// Step the conversation's level until it is the one picked.
    fn pick_thinking(&mut self, level: &str, cx: &mut Context<Self>) {
        let levels = self.talk.program().efforts();
        let at = |word: &str| levels.iter().position(|one| one.as_str() == word);
        let Some(wanted) = at(level) else {
            return;
        };
        for _ in 0..=levels.len() {
            let now = self.talk.effort().and_then(|now| at(now.as_str()));
            if now == Some(wanted) {
                break;
            }
            // With none asked yet, a step up starts at high and one down at low.
            let up = match now {
                Some(now) => now < wanted,
                None => at("high").is_some_and(|high| wanted >= high),
            };
            self.step_thinking(up, cx);
        }
    }

    fn pick_row(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let row = self.picker.as_ref().and_then(|picker| picker.rows.get(at));
        match row.map(|row| row.act.clone()) {
            Some(Ok(act)) => {
                self.close_picker();
                self.session_act(act, window, cx);
            }
            // The picker stays, so another can be picked.
            Some(Err(why)) => self.toast = Some((why.to_string(), "Nothing was changed.")),
            None => {}
        }
        cx.notify();
    }

    fn picker_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        match key {
            "escape" => self.close_picker(),
            "up" => picker.selected = picker.selected.saturating_sub(1),
            "down" => {
                picker.selected = (picker.selected + 1).min(picker.rows.len().saturating_sub(1))
            }
            "enter" => {
                let at = picker.selected;
                self.pick_row(at, window, cx);
            }
            _ => {}
        }
        cx.notify();
    }

    fn say_switching(&mut self, cx: &mut Context<Self>) {
        self.toast = Some((
            "A branch switch is under way".into(),
            "Try again when it is done.",
        ));
        cx.notify();
    }

    /// Switch the folder the branch picker listed.
    fn switch_branch(&mut self, branch: String, cx: &mut Context<Self>) {
        if self.switching {
            return self.say_switching(cx);
        }
        let Some(dir) = self.picker_dir.clone() else {
            return;
        };
        if self.busy_here() {
            self.toast = Some((
                "A session is still at work here".into(),
                "The branch is as it was.",
            ));
            return;
        }
        self.switching = true;
        cx.spawn(async move |this, cx| {
            let name = branch.clone();
            let switched = cx
                .background_executor()
                .spawn(async move { session::switch(&dir, &name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.switching = false;
                this.toast = Some(match switched {
                    Ok(()) => (format!("Now on {branch}"), "The folder was switched."),
                    Err(why) => (why, "The branch is as it was."),
                });
                this.follow_folders(cx);
                if this.blocks.folder().is_some() {
                    this.read_terminal_folder(cx);
                }
                this.read_changes(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn keep(&mut self, change: impl FnOnce(&mut Kept)) {
        if let Err(why) = Kept::change(&self.home, change) {
            self.toast = Some((why, "The choice was not kept."));
        }
    }

    fn pick_agent(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        let chosen = match &name {
            None => None,
            Some(name) => {
                let found = self
                    .work_dir()
                    .and_then(|dir| agent::choices(&self.home, &dir).ok())
                    .and_then(|all| all.into_iter().find(|one| &one.0 == name));
                if found.is_none() {
                    self.toast = Some((
                        format!("{name} is not on this Mac any more"),
                        "The agent stays as it was.",
                    ));
                    return;
                }
                found
            }
        };
        if !self.talk.choose(chosen) {
            return self.say(
                "The agent is still replying",
                "Choose another when it is done, or stop it first.",
                cx,
            );
        }
        if let Some(place) = self.state.desk.place.clone() {
            self.keep(|kept| {
                match name {
                    Some(name) => kept.agents.insert(place, name),
                    None => kept.agents.remove(&place),
                };
            });
        }
        self.refresh_talk(cx);
    }

    /// Give a new conversation the agent last chosen in its project.
    fn restore_agent(&mut self) {
        let (Some(place), Some(dir)) = (self.state.desk.place.clone(), self.work_dir()) else {
            return;
        };
        let kept = match Kept::read(&self.home) {
            Ok(mut kept) => kept.agents.remove(&place),
            Err(why) => {
                self.toast = Some((why, "It is left as it is."));
                return;
            }
        };
        let Some(name) = kept else {
            return;
        };
        let found = agent::choices(&self.home, &dir)
            .ok()
            .and_then(|all| all.into_iter().find(|one| one.0 == name));
        match found {
            Some(found) => {
                self.talk.choose(Some(found));
            }
            None => {
                self.toast = Some((
                    format!("{name} is not on this Mac any more"),
                    "The Spiral Agent answers.",
                ))
            }
        }
    }

    fn changes_shown(&self, window: &Window) -> bool {
        self.changes_open && self.panel_shows(Panel::Changes, width_of(window))
    }

    fn close_changes(&mut self) {
        self.changes_open = false;
        if self.overlay == Some(Panel::Changes) {
            self.overlay = None;
        }
    }

    /// Read the changes of the screen's folder, while the panel is wanted.
    fn read_changes(&mut self, cx: &mut Context<Self>) {
        if !self.changes_open || !self.on_session() {
            return;
        }
        let Some(dir) = self.session_dir() else {
            let why = "There is no folder to read.";
            self.changes = Some((Default::default(), Changes::Failed(why.into())));
            return cx.notify();
        };
        if self.changes.as_ref().is_none_or(|(of, _)| *of != dir) {
            self.changes = Some((dir.clone(), Changes::Reading));
            cx.notify();
        }
        cx.spawn(async move |this, cx| {
            let folder = dir.clone();
            let read = cx
                .background_executor()
                .spawn(async move { spiral_gpui::change::local_change(&folder) })
                .await;
            let _ = this.update(cx, |this, cx| this.take_changes(dir, read, cx));
        })
        .detach();
    }

    fn take_changes(
        &mut self,
        dir: std::path::PathBuf,
        read: Result<(Change, usize), String>,
        cx: &mut Context<Self>,
    ) {
        // The panel has moved to another folder since.
        if self.changes.as_ref().is_none_or(|(of, _)| *of != dir) {
            return;
        }
        let now = match read {
            Err(why) => Changes::Failed(format!("Git cannot read this folder: {why}").into()),
            Ok((change, hidden)) => {
                let summary = change.summary();
                if let Some((_, Changes::Read { view, hidden: had })) = &self.changes {
                    if view.cards == change.cards && *had == hidden {
                        return;
                    }
                }
                self.changes_revision += 1;
                let view = std::rc::Rc::new(PaneView {
                    found: Vec::new(),
                    shown: None,
                    pane: Pane::Diff,
                    title: String::new(),
                    subtitle: summary,
                    cards: change.cards,
                    key: format!("changes {}\n{}", dir.display(), self.changes_revision),
                    dropped: 0,
                    blank: Blank::default(),
                    follow: None,
                    picked: None,
                });
                self.changes_scroll.sync(&view);
                Changes::Read { view, hidden }
            }
        };
        self.changes = Some((dir, now));
        cx.notify();
    }

    /// The palette's rows for the chips, while a session screen shows.
    fn session_entries(&self) -> Vec<(&'static str, &'static str, PaletteAction)> {
        if !self.on_session() {
            return Vec::new();
        }
        let act = |act| PaletteAction::Session(act);
        let changes = if self.changes_open {
            "Hide changes"
        } else {
            "Show changes"
        };
        let mut entries = vec![
            ("Choose folder", "", act(Act::Open(Menu::Folder))),
            ("Choose branch", "", act(Act::Open(Menu::Branch))),
            (changes, "", act(Act::ToggleChanges)),
        ];
        if self.screen == Screen::NewConversation {
            entries.push(("Choose coding agent", "", act(Act::Open(Menu::Agent))));
            entries.push(("Choose thinking level", "", act(Act::Open(Menu::Thinking))));
        }
        if self.screen == Screen::NewConversation && self.conversation_notice.is_some() {
            entries.push(("Dismiss the notice", "", act(Act::DismissNotice)));
        }
        if self.state.desk.place.is_some() {
            entries.push(("Fold or unfold this project", "", act(Act::FoldProject)));
        }
        entries
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.paints += 1;
        // Whatever changed the prompt, what shows is what is saved.
        self.keep_drafts();
        self.note_screen();
        // Settings may have named another shell.
        if self.path_shell.is_some() {
            self.find_path(cx);
        }
        if !self.focused_once {
            window.focus(&self.root_focus, cx);
            self.focused_once = true;
        }
        self.reflow(window, cx);
        self.follow_caret(window, cx);
        self.follow_look(window, cx);
        let width = width_of(window);
        let weak = cx.weak_entity();
        let on: OnAction = std::rc::Rc::new(move |action, window, cx| {
            // The window may close between the click and its handling.
            let _ = weak.update(cx, |this, cx| this.act(action, window, cx));
        });
        // A field's line: what it holds, and where its caret stands -
        // kept inside the text, which may have changed from elsewhere.
        self.state.desk.own = self.own_sessions();
        let mut shown_projects = projects::projects(&self.state);
        for project in &mut shown_projects {
            if let Some(count) = self.agent_counts.get(&project.key) {
                project.agents = *count;
            }
        }
        let thinking = self.thinking();
        let search = |field| self.search_text(field);
        let conversation = conversation::View {
            tree: self.tree.clone(),
            prompt: search(Field::Prompt),
            back: "terminal".into(),
            updates: None,
            top_up: None,
            talk: self.talk_view.clone(),
            agent: self.talk.agent().map(|name| name.to_string().into()),
            replying: self.talk.replying(),
            thinking,
            hints: keys_in_force::Hints::of(&keys_in_force::keymap(cx)),
            notice: self
                .conversation_notice
                .map(|(title, body)| (title.into(), body.into())),
        };
        let ingest_age = self
            .last_ingest
            .as_deref()
            .and_then(|ts| ingest_age_secs(ts, SystemTime::now()));
        let detail = core_desk::inspector(&self.state).map(|mut detail| {
            for (name, value) in &mut detail.details {
                if *name == "Stream" {
                    *value = stream_words(self.stream(), ingest_age);
                }
            }
            detail
        });
        // Desk actions (issue #3783): the header button, the palette and
        // the Inspector's stop all land on the same `cx.listener` handlers.
        let desk_target = self.desk_target();
        let assign_label = desk::assign_label(desk_target.as_ref(), &self.facts, &self.pending);
        let ready = desk_target
            .as_ref()
            .is_some_and(|item| !self.pending.contains(item));
        let assigning = desk_target.is_some() && !ready;
        let on_assign = ready.then(|| {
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
        let archive = desk_target
            .as_ref()
            .and_then(|item| self.archived(item))
            .map(|archived| {
                let listener =
                    cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.toggle_archived(cx));
                let label: SharedString = if archived { "Restore" } else { "Archive" }.into();
                (label, std::rc::Rc::new(listener) as DeskAction)
            });
        // The conversation pane (issue #3783): the Inspector opens the
        // followed run log in the Work items list's place.
        let close_pane = self.pane_view.as_ref().map(|_| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.close_pane(cx));
            std::rc::Rc::new(listener) as DeskAction
        });
        let run_conversation = desk_target.is_some().then(|| {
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
        // Only a worktree has a latest file, so only a live diff offers it.
        let follow_latest = change.and_then(|change| change.latest).map(|_| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.toggle_follow(cx));
            std::rc::Rc::new(listener) as DeskAction
        });
        let retry = (self.review.failed
            && !self.review.reading
            && self.review.item == desk_target
            && self.open_pane == Some(Pane::Diff))
        .then(|| {
            let listener = cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.retry_review(cx));
            std::rc::Rc::new(listener) as DeskAction
        });
        let branch = self
            .review
            .branch
            .as_ref()
            .filter(|_| self.review.item == desk_target);
        let log_block: Option<spiral_core::run_log::Card> = self
            .state
            .selected
            .as_ref()
            .filter(|item| self.follow.item.as_ref() == Some(*item))
            .and_then(|item| {
                let live = self.facts.live_run(item).map(|_| "building");
                run_log::latest(&self.follow.log, live)
            });
        let fleet_focused = self.fleet_focus.is_focused(window);
        let work_focused = self.work_focus.is_focused(window);
        let inspector_focused = self.inspector_focus.is_focused(window);
        let blank = self.blank();
        let line = (self.screen == Screen::Factory)
            .then(|| self.factory_view(window))
            .flatten();
        let sidebar = self.panel_shows(Panel::Projects, width).then(|| {
            div()
                .relative()
                .h_full()
                .debug_selector(|| "projects-panel".into())
                .track_focus(&self.fleet_focus)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        // A prompt beside it goes on taking the keys.
                        this.field = this.own_field();
                        if this.field.is_none() {
                            window.focus(&this.fleet_focus, cx)
                        }
                    }),
                )
                .child(projects_sidebar(
                    &sidebar::View {
                        projects: shown_projects,
                        search: search(Field::Projects),
                        items_show: self.screen == Screen::Fleet,
                    },
                    Panel::Projects.width(width),
                    &on,
                ))
                .when(fleet_focused, |zone| zone.child(focus_ring()))
        });
        let inspector_zone = detail
            .filter(|_| self.panel_shows(Panel::Inspector, width))
            .map(|view| {
                div()
                    .relative()
                    .h_full()
                    .debug_selector(|| "inspector-panel".into())
                    .track_focus(&self.inspector_focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.field = None;
                            window.focus(&this.inspector_focus, cx)
                        }),
                    )
                    .child(
                        inspector(
                            &view,
                            None,
                            log_block.as_ref(),
                            change,
                            branch,
                            InspectorActions {
                                conversation: run_conversation,
                                diff,
                                stop,
                                archive,
                                rename: {
                                    let target = desk_target.clone().map(Target::Item);
                                    self.rename_shown(target.as_ref(), search(Field::Rename))
                                },
                            },
                            &on,
                        )
                        .w(px(Panel::Inspector.width(width))),
                    )
                    .when(inspector_focused, |zone| zone.child(focus_ring()))
            });
        let file = (self.screen == Screen::FactoryFile)
            .then(|| self.file_view(width))
            .flatten();
        let changes_zone = self
            .panel_shows(Panel::Changes, width)
            .then(|| {
                let (_, changes) = self.changes.as_ref()?;
                Some(session_controls::changes_panel(
                    changes,
                    &self.changes_scroll,
                    Panel::Changes.width(width),
                    &on,
                ))
            })
            .flatten();
        let (docked_changes, mut changes_over) = match self.docked(Panel::Changes, width) {
            true => (changes_zone, None),
            false => (None, changes_zone),
        };
        let picker_left = SPACE_S7
            + if self.docked(Panel::Projects, width) {
                Panel::Projects.width(width)
            } else {
                0.0
            };
        let (sidebar, sidebar_over) = match self.docked(Panel::Projects, width) {
            true => (sidebar, None),
            false => (None, sidebar),
        };
        let (docked_inspector, inspector_over) = match self.docked(Panel::Inspector, width) {
            true => (inspector_zone, None),
            false => (None, inspector_zone),
        };
        let over = self.overlay.and_then(|panel| {
            let content = match panel {
                Panel::Projects => sidebar_over?.into_any_element(),
                Panel::Inspector => inspector_over?.into_any_element(),
                Panel::Blocks => {
                    factory::blocks(Panel::Blocks.width(width), &on).into_any_element()
                }
                Panel::Facts => {
                    let (view, _) = file.as_ref()?;
                    factory_yaml::facts(view, Panel::Facts.width(width), &on).into_any_element()
                }
                Panel::Changes => changes_over.take()?.into_any_element(),
                Panel::SettingsNav => return None,
            };
            Some(self.overlay_layer(panel, content, cx))
        });
        // The panels that open over the content, for the bar's buttons.
        let closed: Vec<Panel> = [
            Panel::Projects,
            Panel::Inspector,
            Panel::Blocks,
            Panel::Facts,
            Panel::Changes,
        ]
        .into_iter()
        .filter(|panel| self.has_panel(*panel) && !panel.docks(layout::mode(width)))
        .collect();
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .track_focus(&self.root_focus)
            // While a field types - a search, the prompt, the palette -
            // the Edit menu's keys are the field's (issue #3947). The block
            // keys are the Terminal's, while nothing else is typed in.
            .key_context({
                let typing =
                    self.field.is_some() || self.palette_open || self.screen == Screen::FactoryFile;
                let blocks = self.screen == Screen::Terminal
                    && !self.palette_open
                    && matches!(self.field, None | Some(Field::Command | Field::Find));
                let picked = blocks && self.blocks.picked().is_some();
                match (typing, blocks, picked) {
                    (true, true, true) => "TextField Terminal BlockPicked",
                    (true, true, false) => "TextField Terminal",
                    (true, false, _) => "TextField",
                    (false, true, true) => "Terminal BlockPicked",
                    (false, true, false) => "Terminal",
                    (false, false, _) => "",
                }
            })
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, window, cx| this.go(true, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, window, cx| this.go(false, window, cx)),
            )
            .on_action(cx.listener(|this, action: &MenuCommand, window, cx| {
                this.run_menu(action.0, window, cx)
            }))
            .child(title_bar_with(
                spiral_gpui::shell::Chrome::Native,
                &closed,
                match self.screen {
                    Screen::NewConversation => {
                        self.tree.as_ref().filter(|tree| tree.git).map(|tree| {
                            TitleBarStatus::Diff {
                                added: tree.added,
                                removed: tree.removed,
                            }
                        })
                    }
                    Screen::Terminal
                    | Screen::Overview
                    | Screen::Factory
                    | Screen::Templates
                    | Screen::Library
                    | Screen::Dashboard => None,
                    Screen::FactoryFile => self.tree.as_ref().filter(|tree| tree.git).map(|tree| {
                        TitleBarStatus::Diff {
                            added: tree.added,
                            removed: tree.removed,
                        }
                    }),
                    Screen::Fleet => self
                        .stream()
                        .map(|healthy| TitleBarStatus::Stream { healthy }),
                },
                &search(Field::Items),
                &on,
            ))
            .child(
                beside(
                    sidebar,
                    self.under_tabs(
                        &on,
                        match self.screen {
                            Screen::NewConversation => {
                                new_agent_conversation(&conversation, &self.talk_scroll, &on)
                                    .into_any_element()
                            }
                            Screen::Terminal => terminal(
                                &terminal::View {
                                    hints: keys_in_force::Hints::of(&keys_in_force::keymap(cx)),
                                    tree: self.terminal_tree().cloned(),
                                    prompt: search(Field::Command),
                                    healthy: self.stream(),
                                    blocks: self.blocks_view.clone(),
                                    running: self.blocks.running(),
                                    find: self.find_view(),
                                },
                                &self.blocks_scroll,
                                &on,
                            )
                            .into_any_element(),
                            Screen::Overview => {
                                fleet(&core_desk::overview(&self.state), self.fleet_at, blank, &on)
                                    .into_any_element()
                            }
                            Screen::Factory => match (self.overview_screen(&on), &line) {
                                (Some(over), _) => over,
                                (None, Some((view, flow, file))) => {
                                    factory(view, flow, file, &on).into_any_element()
                                }
                                // The project went away under it.
                                (None, None) => div().into_any_element(),
                            },
                            Screen::Templates => {
                                templates::templates(&self.templates_view(), &on).into_any_element()
                            }
                            Screen::Library => spiral_gpui::screens::library::library(
                                &self.library.view,
                                &self.library.scroll,
                                &on,
                            )
                            .into_any_element(),
                            Screen::FactoryFile => match &file {
                                Some((view, page)) => {
                                    factory_yaml(view, page, &on).into_any_element()
                                }
                                None => div().into_any_element(),
                            },
                            Screen::Fleet => div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_1()
                                        .min_h(px(0.0))
                                        .child(
                                            div()
                                                .relative()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .h_full()
                                                .debug_selector(|| "primary".into())
                                                .track_focus(&self.work_focus)
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.field = None;
                                                        window.focus(&this.work_focus, cx)
                                                    }),
                                                )
                                                .child(match &self.pane_view {
                                                    Some(view) => pane_panel(
                                                        view.clone(),
                                                        &self.pane_scroll,
                                                        close_pane,
                                                        open_on_github,
                                                        follow_latest,
                                                        retry,
                                                    )
                                                    .into_any_element(),
                                                    None => work_items_panel(
                                                        WorkItems {
                                                            hints: keys_in_force::Hints::of(
                                                                &keys_in_force::keymap(cx),
                                                            ),
                                                            rows: self.rows.clone(),
                                                            selected: self.state.selected.as_ref(),
                                                            stage: self.state.desk.stage.label(),
                                                            sort: self.state.desk.sort.label(),
                                                            agent: self.state.desk.agent.as_deref(),
                                                            archived: self.archived_chip(),
                                                            blank,
                                                            assigning,
                                                            scroll: &self.list_scroll,
                                                        },
                                                        assign_label,
                                                        on_assign,
                                                        &on,
                                                    )
                                                    .into_any_element(),
                                                })
                                                .when(work_focused, |zone| {
                                                    zone.child(focus_ring())
                                                }),
                                        )
                                        .children(docked_inspector),
                                )
                                // What a desk action came to, in its own row (issue
                                // #3949): a strip under the list and the Inspector,
                                // never a column between them, and gone once its time
                                // has passed.
                                .when_some(
                                    self.notice
                                        .as_ref()
                                        .map(|(ok, text, _)| (*ok, text.clone())),
                                    |body, (ok, text)| {
                                        body.child(
                                            div()
                                                .border_t_1()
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
                                .into_any_element(),
                            Screen::Dashboard => spiral_gpui::screens::dashboard::dashboard(
                                &self.dashboard.view,
                                &self.dashboard.scroll,
                                &on,
                            )
                            .into_any_element(),
                        },
                    ),
                )
                .children(docked_changes)
                .relative()
                .debug_selector(|| "content".into())
                .children(over),
            )
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                if event.keystroke.key == "space" {
                    this.release_hand(cx);
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                // A Backspace held after it went back must not go on to erase
                // what is typed where it landed.
                if key == "backspace" && event.is_held && this.backed {
                    cx.stop_propagation();
                    return;
                }
                this.backed = false;
                if std::mem::take(&mut this.logo_menu) {
                    cx.notify();
                    if key == "escape" {
                        cx.stop_propagation();
                        return;
                    }
                }
                if this.palette_open {
                    match key {
                        "escape" => {
                            this.close_palette();
                            cx.notify();
                        }
                        "up" => {
                            this.palette_selected = this.palette_at(cx).saturating_sub(1);
                            cx.notify();
                        }
                        "down" => {
                            this.palette_selected = (this.palette_selected + 1)
                                .min(this.palette_keyed(cx).len().saturating_sub(1));
                            cx.notify();
                        }
                        "enter" => {
                            if let Some(action) =
                                this.palette_keyed(cx).get(this.palette_at(cx)).cloned()
                            {
                                this.palette_pick(action, window, cx);
                            }
                        }
                        _ if keys_in_force::keymap(cx).chord(Id::Palette)
                            == keys_in_force::chord(&event.keystroke) =>
                        {
                            this.close_palette()
                        }
                        _ => {
                            // The rest types or moves the caret in the
                            // palette's query line (issue #3947); the
                            // list restarts at the top only when the
                            // words change.
                            let before = this.palette_query.clone();
                            this.type_text(Field::Palette, event, cx);
                            if before != this.palette_query {
                                this.palette_selected = 0;
                            }
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.picker.is_some() {
                    this.picker_key(key, window, cx);
                    cx.stop_propagation();
                    return;
                }
                if this.toast.is_some() {
                    this.toast = None;
                    cx.notify();
                    if key == "escape" {
                        cx.stop_propagation();
                        return;
                    }
                }
                // An open name owns its keys, over an overlay too.
                if this.field == Some(Field::Rename) && this.type_key(Field::Rename, event, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.field == Some(Field::Setting) && this.setting_key(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                if key == "escape" && this.overlay.take().is_some() {
                    this.reflow(window, cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                // Nothing under a dimmed backdrop acts on a key. The panel
                // keys and the palette still do, and the sidebar's search
                // still types.
                if this.overlay.is_some_and(|panel| panel != Panel::Blocks) {
                    let chord = keys_in_force::chord(&event.keystroke);
                    let keymap = keys_in_force::keymap(cx);
                    let own = [Id::Palette, Id::Settings, Id::ToggleSidebar]
                        .into_iter()
                        .any(|id| keymap.chord(id) == chord);
                    let zone = event.keystroke.modifiers.platform && matches!(key, "1" | "2" | "3");
                    if !own && !zone {
                        if this.field == Some(Field::Projects) {
                            this.type_key(Field::Projects, event, cx);
                        }
                        cx.stop_propagation();
                        return;
                    }
                }
                // A search being typed keeps its own escape.
                let typing = this.field.is_some() && this.field != this.own_field();
                if key == "escape" && !typing && this.changes_shown(window) {
                    this.close_changes();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                // ⌃1 to ⌃5 are the project's tabs.
                let held = event.keystroke.modifiers;
                if held.control && !held.platform && !held.alt && !held.shift {
                    let digit = key.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                    let tab = digit.and_then(|at| Tab::ALL.get(at).copied());
                    if let (Some(tab), Some(_)) = (tab, this.tabbed()) {
                        this.open_tab(tab, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                }
                // The person's bindings go first (issue #4692).
                if this.shortcut(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                // With nothing to type into, Backspace goes back.
                // The factory and its file keep the key for their own.
                if key == "backspace"
                    && this.field.is_none()
                    && !this.palette_open
                    && !this.screen.is_factory()
                {
                    this.go(true, window, cx);
                    this.backed = true;
                    cx.stop_propagation();
                    return;
                }
                let taken = match (key, this.screen) {
                    (_, Screen::NewConversation) => {
                        this.field == Some(Field::Prompt)
                            && this.conversation_key(event, window, cx)
                    }
                    (_, Screen::Terminal) => this.terminal_key(event, window, cx),
                    ("escape", Screen::Overview | Screen::Templates) if this.field.is_none() => {
                        this.show(this.session, window, cx);
                        true
                    }
                    (_, Screen::Factory | Screen::FactoryFile) => {
                        this.factory_key(event, window, cx)
                    }
                    (_, Screen::Dashboard) => {
                        this.field.is_none() && this.dashboard_key(event, window, cx)
                    }
                    (_, Screen::Library) => {
                        this.field.is_none() && this.library_key(event, window, cx)
                    }
                    ("enter", Screen::Fleet)
                        if this.field.is_none()
                            && !event.keystroke.modifiers.modified()
                            && this.has_inspector() =>
                    {
                        this.reveal(Panel::Inspector, window);
                        this.start_rename(window, cx);
                        true
                    }
                    (_, Screen::Overview | Screen::Fleet) if this.field.is_none() => {
                        this.fleet_key(event, window, cx)
                    }
                    (_, Screen::Overview | Screen::Templates | Screen::Fleet) => false,
                };
                if taken {
                    cx.stop_propagation();
                    return;
                }
                if let Some(field) = this.field {
                    if this.type_key(field, event, cx) {
                        cx.stop_propagation();
                        return;
                    }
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
                    if this.screen != Screen::Fleet {
                        return;
                    }
                    match key {
                        "escape" => this.show(Screen::Overview, window, cx),
                        "up" => this.step(-1, cx),
                        "down" => this.step(1, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                    return;
                }
                // The zones are the work items' own.
                if this.screen != Screen::Fleet {
                    return;
                }
                let (handle, panel) = match key {
                    "1" => (this.fleet_focus.clone(), Some(Panel::Projects)),
                    "2" => (this.work_focus.clone(), None),
                    // No Inspector node exists while no item is selected.
                    "3" if this.state.selected.is_some() => {
                        (this.inspector_focus.clone(), Some(Panel::Inspector))
                    }
                    _ => return,
                };
                this.overlay = None;
                if let Some(panel) = panel {
                    this.reveal(panel, window);
                }
                window.focus(&handle, cx);
                cx.notify();
                cx.stop_propagation();
            }))
            .when_some(self.picker.as_ref(), |root, picker| {
                root.child(session_controls::picker(picker, picker_left, &on))
            })
            .when_some(self.toast.clone(), |root, (title, body)| {
                root.child(toast(title.into(), body.into(), &on))
            })
            .when(self.logo_menu, |root| root.child(logo_menu(&on)))
            .when(self.palette_open, |root| {
                let entries = self.palette_rows(cx);
                let placeholder = match self.palette_mode {
                    PaletteMode::Commands => "Type a command…",
                    PaletteMode::Navigation => "Go to a session…",
                    PaletteMode::History => "Search the commands run…",
                    PaletteMode::Rename => "Name this tab…",
                    PaletteMode::Search => "Search sessions, agents, files…",
                    PaletteMode::Files => "Find a file…",
                    PaletteMode::GoToLine => "Line number…",
                };
                let none = match self.palette_mode {
                    PaletteMode::Search => "Nothing matches",
                    PaletteMode::Files if !self.found.read => "Reading the files…",
                    PaletteMode::Files => "No file matches",
                    PaletteMode::GoToLine => "Type the number of a line in the file",
                    _ => "No commands",
                };
                let at = self
                    .palette_selected
                    .min(self.palette_keyed(cx).len().saturating_sub(1));
                let follow = Some((at, self.palette_query.clone()));
                if self.palette_followed != follow {
                    self.palette_scroll.scroll_to_item(at);
                    self.palette_followed = follow;
                }
                let length = self.palette_query.chars().count();
                let edit = self.edits.get(&Field::Palette);
                let weak_pick = cx.weak_entity();
                let pick: OnPick = std::rc::Rc::new(move |action, window, cx| {
                    // The window may close between the click and its run.
                    let _ = weak_pick.update(cx, |this, cx| this.palette_pick(action, window, cx));
                });
                root.child(command_palette(
                    &SearchText {
                        text: self.palette_query.clone(),
                        active: true,
                        caret: edit.map_or(0, |edit| edit.caret.min(length)),
                        anchor: edit.map_or(0, |edit| edit.anchor.min(length)),
                        caret_dark: self.blink.dark(),
                        marks: Vec::new(),
                    },
                    &on,
                    (self.palette_selected, &self.palette_scroll),
                    &entries,
                    placeholder,
                    none,
                    &pick,
                ))
            })
    }
}

/// Where Spiral keeps its own. A test's window gets a folder of its own, so
/// that no test writes in the person's.
fn own_home() -> std::path::PathBuf {
    if !cfg!(test) {
        return spiral_home();
    }
    static WINDOWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let at = WINDOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("spiral-window-{}-{at}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    home
}

fn width_of(window: &Window) -> f32 {
    f32::from(window.viewport_size().width) / spiral_gpui::look::scale()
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

/// The app's windows: the main one, and Settings beside it.
#[derive(Default)]
struct Windows {
    main: Option<WindowHandle<Shell>>,
    settings: Option<WindowHandle<SettingsWindow>>,
    /// A window takes a moment to open; these say which is on its way, and
    /// with which tab.
    main_opening: bool,
    settings_opening: Option<SettingsTab>,
}

impl gpui::Global for Windows {}

/// Open the main window (issue #1517, #3945): the launch path and the
/// macOS reopen path (a Dock or Finder click on the running app) both
/// come here, so a window that was closed comes back with the same
/// bounds and the same shell.
fn open_main_window(cx: &mut App, payload: Option<NotificationPayload>) {
    if std::mem::replace(&mut cx.default_global::<Windows>().main_opening, true) {
        return;
    }
    let bounds = Bounds::centered(None, size(gpui::px(1440.0), gpui::px(900.0)), cx);
    let options = gpui::WindowOptions {
        window_min_size: Some(size(
            gpui::px(MIN_WINDOW_WIDTH),
            gpui::px(MIN_WINDOW_HEIGHT),
        )),
        ..window_options("Spiral", bounds)
    };
    let opening = cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            // A space bar let go in another window is not heard here.
            cx.observe_window_activation(window, |shell: &mut Shell, window, cx| {
                shell.window_activated(window.is_window_active(), cx)
            })
            .detach();
            let mut shell = Shell::new(cx, payload);
            shell.guard_close(window, cx);
            shell
        })
    });
    cx.spawn(async move |cx| {
        let opened = opening.await;
        cx.update(|cx| {
            let windows = cx.default_global::<Windows>();
            windows.main_opening = false;
            match opened {
                Ok(window) => windows.main = Some(window),
                Err(error) => eprintln!("spiral-gpui: no window: {error:#}"),
            }
        });
    })
    .detach();
    cx.activate(true);
}

/// Raise the main window (issue #3944, #3945): a second launch or a Dock
/// click must land on it, not leave the app running with nothing in front.
fn raise_main_window(cx: &mut App) {
    cx.activate(true);
    if let Some(window) = cx.default_global::<Windows>().main {
        let _ = window.update(cx, |_, window, _| window.activate_window());
    }
}

/// Bring the Settings window forward, or open it. `None` keeps the tab it
/// shows. It waits until the window that asks is done with its own work.
fn open_settings(tab: Option<SettingsTab>, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(window) = cx.default_global::<Windows>().settings {
            let raised = window.update(cx, |settings, window, cx| {
                if let Some(tab) = tab {
                    settings.show(tab, cx);
                }
                window.activate_window();
            });
            if raised.is_ok() {
                return;
            }
        }
        let windows = cx.default_global::<Windows>();
        if let Some(opening) = &mut windows.settings_opening {
            *opening = tab.unwrap_or(*opening);
            return;
        }
        windows.settings_opening = Some(tab.unwrap_or_default());
        let asked = |cx: &mut App| {
            let windows = cx.default_global::<Windows>();
            windows.settings_opening.unwrap_or_default()
        };
        let outside = settings_window::Outside {
            edit: std::rc::Rc::new(settings_window::edit_file),
            pick: std::rc::Rc::new(settings_window::pick_folder),
            forward: std::rc::Rc::new(run_in_main),
            folder: std::rc::Rc::new(|cx| {
                let main = cx.default_global::<Windows>().main?;
                main.update(cx, |shell, _, _| shell.work_dir()).ok()?
            }),
            connector: spiral_exec::connect::Connector::system(spiral_home()),
        };
        let opening = settings_window::open(asked, outside, cx);
        cx.spawn(async move |cx| {
            let opened = opening.await;
            cx.update(|cx| {
                let windows = cx.default_global::<Windows>();
                let tab = windows.settings_opening.take();
                match opened {
                    Ok(window) => {
                        windows.settings = Some(window);
                        let _ = window.update(cx, |settings, _, cx| {
                            // Asked for while the window was on its way.
                            if let Some(tab) = tab.filter(|tab| *tab != settings.tab()) {
                                settings.show(tab, cx);
                            }
                        });
                    }
                    Err(error) => {
                        let why = format!("{error:#}");
                        match cx.default_global::<Windows>().main {
                            Some(main) => {
                                let _ = main.update(cx, |shell, _, cx| shell.no_settings(why, cx));
                            }
                            None => eprintln!("spiral-gpui: no Settings window: {why}"),
                        }
                    }
                }
            });
        })
        .detach();
    });
}

/// The agents besides the Spiral Agent that the picker lists, and what it
/// says when there are none. `read` is `None` with no folder to work in.
fn agents_to_offer(
    read: Option<Result<Vec<(String, Program)>, String>>,
) -> (Vec<String>, Option<SharedString>) {
    let said = |words: &'static str| (Vec::new(), Some(words.into()));
    match read {
        None => said("Add a folder to choose a coding agent."),
        Some(Ok(all)) if all.is_empty() => said("No other coding agent is on this Mac."),
        Some(Ok(all)) => (all.into_iter().map(|one| one.0).collect(), None),
        Some(Err(why)) => (Vec::new(), Some(why.into())),
    }
}

/// Run a command the Settings window got but does not own.
fn run_in_main(command: Command, cx: &mut App) {
    // What the file has to say belongs in the window that was asked.
    if command == Command::SettingsFile {
        if let (Some((title, body)), Some(window)) = (
            open_settings_file(cx),
            cx.default_global::<Windows>().settings,
        ) {
            let _ = window.update(cx, |settings, _, cx| settings.say(title, body, cx));
        }
        return;
    }
    if command == Command::Quit {
        return quit(cx);
    }
    // These concern the whole app or a page on the web, not the main window.
    let stays = matches!(
        command,
        Command::Hide
            | Command::HideOthers
            | Command::ShowAll
            | Command::Front
            | Command::Changelog
            | Command::Documentation
            | Command::ReportIssue
    );
    if let Some(window) = cx.default_global::<Windows>().main {
        let _ = window.update(cx, |shell, window, cx| {
            if !stays {
                window.activate_window();
            }
            shell.run_menu(command, window, cx);
        });
    }
}

/// Post a notification through macOS, the words passed as an argument so
/// that none of them is read as script.
fn desktop_notice(words: &str) {
    let script = [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title \"Spiral\"",
        "-e",
        "end run",
    ];
    let mut command = std::process::Command::new("/usr/bin/osascript");
    if let Ok(mut child) = command.args(script).arg(words).spawn() {
        std::thread::spawn(move || child.wait());
    }
}

/// Settings goes with the main window: alone, it would keep the app running
/// with no way back to its work.
fn close_settings_with_main(home: PathBuf, cx: &mut App) {
    cx.on_window_closed(move |cx, closed| {
        let windows = cx.default_global::<Windows>();
        let main = windows.main.map(|window| window.window_id());
        if main != Some(closed) {
            return;
        }
        windows.main = None;
        if let Some(settings) = windows.settings.take() {
            let _ = settings.update(cx, |_, window, _| window.remove_window());
        }
        // An app that stays goes on answering second launches and clicks.
        if !prefs::on(Switch::QuitOnClose) {
            listen_without_window(home.clone(), open_main_window, cx);
        }
    })
    .detach();
}

/// With no window, keep the instance marker fresh, so a second launch hands
/// over to this app and starts no other, and open the window again for what
/// is asked of it. It ends when there is a window.
fn listen_without_window(
    home: PathBuf,
    open: fn(&mut App, Option<NotificationPayload>),
    cx: &mut App,
) {
    cx.spawn(async move |cx| loop {
        cx.background_executor().timer(Duration::from_secs(2)).await;
        let back = cx.update(|cx| {
            let windows = cx.default_global::<Windows>();
            windows.main.is_some() || windows.main_opening
        });
        if back {
            return;
        }
        let from = home.clone();
        let asked = cx
            .background_executor()
            .spawn(async move { poll_handoff_in(&from) })
            .await;
        let payload = match asked {
            HandoffPoll::None => continue,
            HandoffPoll::Focus => None,
            HandoffPoll::Payload(payload) => Some(payload),
        };
        cx.update(|cx| open(cx, payload));
        return;
    })
    .detach();
}

/// Quit as the main window would, asking where it asks; with none, at once.
fn quit(cx: &mut App) {
    cx.defer(|cx| {
        let main = cx.default_global::<Windows>().main;
        let asked = main.is_some_and(|main| {
            main.update(cx, |shell, window, cx| {
                shell.run_menu(Command::Quit, window, cx);
            })
            .is_ok()
        });
        if !asked {
            cx.quit();
        }
    });
}

/// ⌘Q with no window in front, or none at all, still ends the app.
fn answer_quit(cx: &mut App) {
    cx.on_action(|action: &MenuCommand, cx| {
        if action.0 == Command::Quit {
            quit(cx);
        }
    });
}

/// Open the settings file, or say why not.
/// Hand a page to the system's browser, and wait for its answer.
fn system_browser(page: &str) -> Result<(), String> {
    let program = match cfg!(target_os = "macos") {
        true => "open",
        false => "xdg-open",
    };
    let status = std::process::Command::new(program).arg(page).status();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{program} {page}: {status}")),
        Err(error) => Err(format!("{program} {page}: {error}")),
    }
}

fn open_settings_file(cx: &mut App) -> Option<(&'static str, &'static str)> {
    open_settings_file_in(&spiral_home(), cx)
}

fn open_settings_file_in(
    home: &std::path::Path,
    cx: &mut App,
) -> Option<(&'static str, &'static str)> {
    let explained = prefs::explain(home);
    let file = home.join("settings.json");
    // A file that does not read is opened too: that is where to put it right.
    if file.is_file() {
        cx.open_with_system(&file);
        return None;
    }
    let why = explained.err().unwrap_or_default();
    eprintln!("spiral-gpui: {why}");
    Some((
        "The settings file could not be made",
        "Spiral keeps it in its home folder, as settings.json.",
    ))
}

fn main() {
    // Before anything is written under the state root (issue #5254).
    if let Err(why) = spiral_store::state_root::check_env() {
        eprintln!("spiral-gpui: {why}");
        std::process::exit(1);
    }
    spiral_store::crash::install(
        "spiral-gpui",
        option_env!("SPIRAL_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        spiral_home(),
    );
    // The single-instance handshake (issue #1517, #3944): a fresh
    // launch checks whether an instance is up - when one is, its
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
    // paths - the poller rebuilds them from the spiral home - so the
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
    // the window - or raises it when one is already up. (Closing the
    // last window quits, so this mostly covers an app that is up but
    // has nothing in front.)
    app.on_reopen(|cx| {
        if cx.default_global::<Windows>().main.is_none() {
            open_main_window(cx, None);
        } else {
            raise_main_window(cx);
        }
    });
    app.run(move |cx: &mut App| {
        // The system menu bar and the keys that answer it (issue #3946):
        // one menu of commands, bound once, and the same `MenuCommand` a
        // keystroke and the bar's line both carry.
        native::bind(cx);
        // Settings says so when the file does not read.
        let _ = keys_in_force::load(&spiral_home(), cx);
        cx.set_menus(native::bar());

        spiral_gpui::fonts::load(cx);
        loader::follow_reduce_motion(cx);
        gpui_component::init(cx);
        // Typing hides the mouse, as it does all over the Mac; a shortcut
        // must not (issue #3991).
        cx.set_cursor_hide_mode(gpui::CursorHideMode::OnTyping);
        {
            let t = gpui_component::Theme::global_mut(cx);
            t.font_family = FONT_UI.into();
            t.mono_font_family = FONT_MONO.into();
            t.font_size = gpui::px(BODY_SIZE);
            t.colors.background = rgb(GROUND).into();
            t.colors.foreground = rgb(TEXT).into();
            t.colors.border = rgb(BORDER).into();
            t.colors.accent = rgb(GOLD400).into();
            t.colors.accent_foreground = rgb(ON_GOLD).into();
        }
        close_settings_with_main(spiral_home(), cx);
        answer_quit(cx);
        open_main_window(cx, payload);
    });
}

/// Draw the canvas at another size, what is in the middle of it staying there.
fn zoom_to(line: &mut Factory, zoom: factory::Zoom) {
    let ratio = zoom.scale() / line.zoom.scale();
    let (seen, offset) = (line.flow.bounds().size, line.flow.offset());
    let kept =
        |half: f32, at: gpui::Pixels| gpui::px((half - (half - f32::from(at)) * ratio).min(0.0));
    line.flow.set_offset(gpui::point(
        kept(f32::from(seen.width) / 2.0, offset.x),
        kept(f32::from(seen.height) / 2.0, offset.y),
    ));
    line.zoom = zoom;
}

/// How far an arrow key moves the view.
const PAN_STEP: f32 = 80.0;

fn pan_by(line: &mut Factory, key: &str) {
    let (x, y) = match key {
        "left" => (PAN_STEP, 0.0),
        "right" => (-PAN_STEP, 0.0),
        "up" => (0.0, PAN_STEP),
        _ => (0.0, -PAN_STEP),
    };
    let to = line.flow.offset() + gpui::point(px(x), px(y));
    line.flow
        .set_offset(gpui::point(to.x.min(px(0.0)), to.y.min(px(0.0))));
}

/// ⌥ and an arrow move the picked card one step, as a drag does: every
/// other card is held where it is drawn.
fn nudge(line: &mut Factory, key: &str) -> Result<(), spiral_core::factory_line::Problem> {
    use spiral_core::factory_line::canvas;
    let Some(picked) = line.draft.picked.clone() else {
        return Ok(());
    };
    let shown = canvas::canvas(line.draft.line());
    let drawn = line.drawn.borrow().clone();
    let mut held: Vec<(Place, (i64, i64))> = shown
        .cards
        .iter()
        .filter_map(|card| Some((card.place.clone(), *drawn.get(&card.place.key())?)))
        .collect();
    let Some(at) = held.iter().position(|(place, _)| *place == picked) else {
        return Ok(());
    };
    let (place, (x, y)) = held.remove(at);
    let to = match key {
        "left" => (x - NUDGE, y),
        "right" => (x + NUDGE, y),
        "up" => (x, y - NUDGE),
        _ => (x, y + NUDGE),
    };
    // Last, so that it stays the picked one.
    held.push((place, to));
    line.draft.put_cards(&held)?;
    reveal(line);
    Ok(())
}

/// Pick the card after the picked one, or before it.
fn pick_next(line: &mut Factory, back: bool) {
    let shown = spiral_core::factory_line::canvas::canvas(line.draft.line());
    let count = shown.cards.len();
    if count == 0 {
        return;
    }
    let at = shown
        .cards
        .iter()
        .position(|card| Some(&card.place) == line.draft.picked.as_ref());
    let to = match (at, back) {
        (None, false) => 0,
        (None, true) => count - 1,
        (Some(at), false) => (at + 1) % count,
        (Some(at), true) => (at + count - 1) % count,
    };
    if let Some(card) = shown.cards.get(to) {
        line.draft.pick(card.place.clone());
        reveal(line);
    }
}

/// The canvas's keys for wiring. `w` takes the picked card's next port in
/// hand; with one in hand the arrows choose a card and escape lets go. True
/// when the key was one; `enter` and `backspace` are then the caller's.
fn wire_key(line: &mut Factory, key: &str) -> bool {
    use spiral_core::factory_line::canvas;
    let shown = canvas::canvas(line.draft.line());
    if key == "w" {
        let Some(card) = shown
            .cards
            .iter()
            .find(|card| Some(&card.place) == line.draft.picked.as_ref())
        else {
            return false;
        };
        let next = line
            .draft
            .armed
            .as_ref()
            .and_then(|(_, out)| card.ports.iter().position(|one| one == out))
            .map_or(0, |at| at + 1);
        line.draft.armed = card
            .ports
            .get(next % card.ports.len().max(1))
            .map(|out| (card.place.clone(), out.clone()));
        line.aim = None;
        return true;
    }
    if line.draft.armed.is_none() {
        return false;
    }
    let count = shown.cards.len();
    let aimed = shown
        .cards
        .iter()
        .position(|card| Some(&card.place) == line.aim.as_ref().or(line.draft.picked.as_ref()));
    let step = match key {
        "right" | "down" => 1,
        "left" | "up" => count.saturating_sub(1),
        "escape" => {
            line.draft.armed = None;
            return true;
        }
        "enter" | "backspace" | "delete" => return true,
        _ => return false,
    };
    let at = (aimed.unwrap_or(0) + step) % count.max(1);
    line.aim = shown.cards.get(at).map(|card| card.place.clone());
    true
}

#[cfg(test)]
mod tests {
    use super::{
        core_desk, desk, factory, factory_file, read_ingest_from, rename, Act, Blank, Changes,
        Draft, Factory, Field, HandoffPoll, Menu, Msg, Pane, Place, Screen, Shell,
    };
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use spiral_core::serde_json::json;
    use spiral_core::span::{span_id, ItemRef, Span, Stage};
    use spiral_core::state::{ItemState, ItemView};
    use spiral_gpui::layout::{Panel, COMPACT_BELOW, NARROW_BELOW, PRIMARY_MIN};
    use spiral_gpui::look;
    use spiral_gpui::prefs::{self, Choice, Switch};
    use spiral_gpui::syntax::Mark;
    use spiral_store::trace::TraceStore;

    /// A read that changes nothing shown does not repaint the list (issue
    /// #5234); one that does, does.
    #[gpui::test]
    fn an_unrelated_read_does_not_repaint_a_quiet_list(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let tick = |cx: &mut VisualTestContext, facts: Option<desk::DeskFacts>| {
            shell.update(cx, |shell, cx| {
                let read = Some((
                    shell.every_item.clone(),
                    Some("2020-01-01T00:00:00Z".into()),
                ));
                shell.tick(read, None, facts, HandoffPoll::None, cx);
            });
            cx.run_until_parked();
            shell.read_with(cx, |shell, _| (shell.paints, shell.rows.clone()))
        };
        keep_items(&shell, cx);
        // The first reads say the feed's health and read the run log: news.
        tick(cx, None);
        tick(cx, None);
        let (painted, rows) = tick(cx, None);
        let (again, same) = tick(cx, None);
        assert_eq!(again, painted);
        assert!(std::rc::Rc::ptr_eq(&rows, &same));
        let facts = desk::DeskFacts {
            queue: vec![item(2)],
            ..Default::default()
        };
        let (queued, _) = tick(cx, Some(facts));
        assert!(queued > again);
    }

    /// Hold the test's items as a read does, under their project. Known
    /// already, so no read of the folders on disk replaces it.
    fn keep_items(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) {
        shell.update(cx, |shell, cx| {
            let folders = &mut shell.state.desk.folders;
            folders.insert("no-such-owner/r".into(), Default::default());
            shell.known = super::projects::known(&shell.state);
            shell.every_item = shell.state.items.clone();
            shell.refresh(cx);
        });
    }

    /// An age the Inspector says moves with the clock, so it repaints.
    #[gpui::test]
    fn a_quiet_list_repaints_when_an_age_moves(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.as_secs() as i64);
        let tick = |cx: &mut VisualTestContext| {
            shell.update(cx, |shell, cx| {
                let read = Some((
                    shell.every_item.clone(),
                    Some("2020-01-01T00:00:00Z".into()),
                ));
                shell.tick(read, None, None, HandoffPoll::None, cx);
            });
            cx.run_until_parked();
            shell.read_with(cx, |shell, _| shell.paints)
        };
        shell.update(cx, |shell, _| {
            for view in &mut shell.state.items {
                view.last_ts = Some(spiral_core::intake::iso(now - 30));
            }
        });
        keep_items(&shell, cx);
        tick(cx);
        tick(cx);
        let painted = tick(cx);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(tick(cx) > painted);
        shell.read_with(cx, |shell, _| assert_eq!(shell.rows.len(), 3));
    }

    /// A window over three items of a repository no issue agent knows. The
    /// rows sort by stage: #2 building, #3 queued, #1 merged.
    fn window(cx: &mut TestAppContext) -> (gpui::Entity<Shell>, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update(cx, |shell, cx| {
            shell.screen = Screen::Fleet;
            shell.field = None;
            let states = [ItemState::Merged, ItemState::Building, ItemState::Queued];
            shell.state.items = (1..)
                .zip(states)
                .map(|(issue, state)| ItemView {
                    item: Some(item(issue)),
                    state: Some(state),
                    agent: Some(format!("agent-{issue}")),
                    ..Default::default()
                })
                .collect();
            shell.refresh(cx);
        });
        cx.run_until_parked();
        (shell, cx)
    }

    fn item(issue: u64) -> ItemRef {
        ItemRef {
            owner: "no-such-owner".into(),
            repo: "r".into(),
            issue,
        }
    }

    fn shown(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Vec<u64> {
        shell.read_with(cx, |shell, _| {
            shell.rows.iter().map(|row| row.item.issue).collect()
        })
    }

    /// The one item that every action, the Inspector and the panes read.
    fn target(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Option<u64> {
        shell.read_with(cx, |shell, _| shell.desk_target().map(|item| item.issue))
    }

    fn screen(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Screen {
        shell.read_with(cx, |shell, _| shell.screen)
    }

    #[gpui::test]
    fn the_window_opens_on_a_new_conversation_and_keeps_its_prompt(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.run_until_parked();
        assert_eq!(screen(&shell, cx), Screen::NewConversation);
        cx.simulate_keystrokes("f i x");
        cx.simulate_keystrokes("cmd-shift-enter");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.prompt, "fix");
            assert!(shell.conversation_notice.is_some(), "it says nothing ran");
        });
        cx.simulate_keystrokes("escape");
        assert_eq!(screen(&shell, cx), Screen::Terminal);
        cx.simulate_keystrokes("cmd-n");
        assert_eq!(screen(&shell, cx), Screen::NewConversation);
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.prompt, "fix");
            assert_eq!(shell.field, Some(Field::Prompt));
        });
    }

    #[gpui::test]
    fn an_empty_command_line_keeps_the_unsent_prompt(cx: &mut TestAppContext) {
        // Issue #3948: a draft in the agent prompt, the Terminal's
        // command line empty, one ⌘↵ - the draft must be where the
        // conversation opens, and nothing may be sent.
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.run_until_parked();
        cx.simulate_input("read the factory notes and summarize");
        cx.simulate_keystrokes("escape");
        assert_eq!(screen(&shell, cx), Screen::Terminal);
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(screen(&shell, cx), Screen::NewConversation);
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.prompt, "read the factory notes and summarize");
            assert!(
                shell.conversation_notice.is_none(),
                "an empty command line sent nothing"
            );
        });
    }

    #[gpui::test]
    fn a_prompt_gets_the_agents_reply(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        cx.update(gpui_component::init);
        cx.executor().allow_parking();
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let dir = std::env::temp_dir().join(format!("spiral-talk-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let program = dir.join("agent");
        let reply = r#"{"sessionID":"ses_1","part":{"type":"text","text":"four"}}"#;
        assert!(std::fs::write(&program, format!("#!/bin/sh\necho '{reply}'\n")).is_ok());
        assert!(std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).is_ok());
        cx.simulate_keystrokes("2 + 2");
        shell.update(cx, |shell, cx| shell.ask(&program, &dir, false, cx));
        for _ in 0..200 {
            if !shell.read_with(cx, |shell, _| shell.talk.replying()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            cx.executor().advance_clock(super::LISTEN_EVERY);
            cx.run_until_parked();
        }
        shell.read_with(cx, |shell, _| {
            let titles: Vec<_> = shell
                .talk_view
                .iter()
                .flat_map(|view| view.cards.iter().map(|card| card.title.as_str()))
                .collect();
            assert_eq!(titles, ["you", "agent"]);
            assert_eq!(shell.prompt, "");
            assert!(shell.replies.is_empty());
        });
        cx.simulate_keystrokes("cmd-n");
        shell.read_with(cx, |shell, _| {
            assert!(shell.talk.is_empty());
            assert!(shell.talk_view.is_none());
        });
        assert!(std::fs::remove_dir_all(dir).is_ok());
    }

    #[gpui::test]
    fn a_new_session_leaves_the_one_at_work(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        use std::os::unix::fs::PermissionsExt;
        cx.update(gpui_component::init);
        cx.executor().allow_parking();
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let dir = std::env::temp_dir().join(format!("spiral-sessions-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let program = dir.join("agent");
        let reply = r#"{"sessionID":"ses_1","part":{"type":"text","text":"four"}}"#;
        let script = format!("#!/bin/sh\nsleep 1\necho '{reply}'\n");
        assert!(std::fs::write(&program, script).is_ok());
        assert!(std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).is_ok());
        shell.update(cx, |shell, _| {
            shell.state.desk.place = Some("o/a".into());
            let folder = spiral_core::projects::ProjectFolder {
                path: dir.to_string_lossy().into_owned(),
                branch: None,
                skills: 0,
                missing: false,
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
        });
        cx.simulate_input("2 + 2");
        shell.update(cx, |shell, cx| shell.ask(&program, &dir, false, cx));
        let first = shell.read_with(cx, |shell, _| shell.talk_id);
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::NewSession("o/a".into()), window, cx);
            assert!(shell.talk.is_empty(), "a blank session, not the old one");
            assert_ne!(shell.talk_id, first);
            let own = shell.own_sessions();
            assert_eq!(own.len(), 1);
            assert!(own[0].busy, "the one left behind still works");
            assert_eq!(shell.live_runs(), 1, "quitting would stop it");
        });
        for _ in 0..200 {
            if shell.read_with(cx, |shell, _| shell.replies.is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            cx.executor().advance_clock(super::LISTEN_EVERY);
            cx.run_until_parked();
        }
        shell.update_in(cx, |shell, window, cx| {
            assert!(shell.talk.is_empty(), "the reply did not come here");
            shell.act(ShellAction::OpenSession("o/a".into(), first), window, cx);
            assert_eq!(shell.talk.title(), Some("2 + 2"));
            assert!(!shell.talk.replying());
            assert_eq!(shell.own_sessions().len(), 1);
        });
        assert!(std::fs::remove_dir_all(dir).is_ok());
    }

    #[gpui::test]
    fn the_settings_say_what_a_prompt_does_during_a_reply(cx: &mut TestAppContext) {
        use spiral_gpui::agent_prefs;
        use std::os::unix::fs::PermissionsExt;
        cx.update(gpui_component::init);
        cx.executor().allow_parking();
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let dir = std::env::temp_dir().join(format!("spiral-busy-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let program = dir.join("agent");
        assert!(std::fs::write(&program, "#!/bin/sh\nsleep 30\n").is_ok());
        assert!(std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).is_ok());
        let ask = |words: &str, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, cx| {
                shell.prompt = words.into();
                shell.ask(&program, &dir, false, cx);
                shell.prompt.clone()
            })
        };
        assert_eq!(ask("one", cx), "");
        // As drawn, the words wait in the field.
        assert_eq!(ask("two", cx), "two");
        assert!(agent_prefs::change(&dir, |prefs| prefs.interrupt = true).is_ok());
        assert_eq!(ask("two", cx), "");
        shell.update(cx, |shell, cx| {
            assert!(shell.talk.replying(), "the second prompt is at work");
            shell.stop_reply(cx);
        });
        assert!(agent_prefs::change(&dir, |prefs| prefs.interrupt = false).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn hints_tips_and_the_changelog_card_can_be_put_away(cx: &mut TestAppContext) {
        use spiral_gpui::agent_prefs;
        cx.update(gpui_component::init);
        let (_, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.run_until_parked();
        let pieces = ["prompt-hints", "agent-tips", "latest-updates-card"];
        for piece in pieces {
            assert!(cx.debug_bounds(piece).is_some(), "{piece}");
        }
        let home = std::env::temp_dir().join(format!("spiral-quiet-{}", std::process::id()));
        assert!(agent_prefs::change(&home, |prefs| {
            prefs.hints = false;
            prefs.tips = false;
            prefs.changelog = false;
        })
        .is_ok());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        for piece in pieces {
            assert!(cx.debug_bounds(piece).is_none(), "{piece}");
        }
        assert!(agent_prefs::change(&home, |prefs| *prefs = agent_prefs::Prefs::DEFAULT).is_ok());
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn closing_asks_only_while_a_run_is_under_way(cx: &mut TestAppContext) {
        // The factory's own runs go on without the window: no question.
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| shell.guard_close(window, cx));
        assert!(cx.simulate_close());
        assert!(!cx.has_pending_prompt());

        let command = spiral_gpui::agent::run("sleep 30", &std::env::temp_dir());
        assert!(command.is_ok());
        shell.update(cx, |shell, _| shell.command = command.ok());
        assert!(!cx.simulate_close());
        assert!(!cx.simulate_close(), "asked already");
        cx.simulate_prompt_answer("Stay");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "one question, not two");
        shell.read_with(cx, |shell, _| assert!(shell.command.is_some()));

        shell.update_in(cx, |shell, window, cx| {
            shell.run_menu(super::Command::Quit, window, cx)
        });
        assert!(cx.has_pending_prompt(), "Cmd-Q asks too");
        cx.simulate_prompt_answer("Stay");
        cx.run_until_parked();

        shell.update_in(cx, |shell, window, cx| {
            shell.run_menu(super::Command::CloseWindow, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Quit");
        cx.run_until_parked();
        assert!(cx.cx.windows().is_empty());
    }

    #[gpui::test]
    fn the_terminal_runs_a_command_and_stays_in_its_folder(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.executor().allow_parking();
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let dir = std::env::temp_dir().join(format!("spiral-terminal-{}", std::process::id()));
        assert!(std::fs::create_dir_all(dir.join("in")).is_ok());
        cx.simulate_keystrokes("escape");
        cx.simulate_input("cd in; echo four");
        shell.update(cx, |shell, cx| shell.run_in(&dir, cx));
        for _ in 0..200 {
            if !shell.read_with(cx, |shell, _| shell.blocks.running()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            cx.executor().advance_clock(super::LISTEN_EVERY);
            cx.run_until_parked();
        }
        shell.read_with(cx, |shell, _| {
            let Some(view) = &shell.blocks_view else {
                panic!("the command left no block");
            };
            assert_eq!(view.cards[0].lines[0].1, "four");
            assert!(view.cards[0].meta.contains("exit 0"), "{view:?}");
            assert_eq!(shell.command_line, "");
            let folder = shell.terminal_folder();
            assert!(folder.is_some_and(|folder| folder.ends_with("in")));
        });
        cx.simulate_keystrokes("cmd-k");
        shell.read_with(cx, |shell, _| assert!(shell.blocks_view.is_none()));
        assert!(std::fs::remove_dir_all(dir).is_ok());
    }

    #[gpui::test]
    fn the_flow_loader_stands_only_while_the_command_runs(cx: &mut TestAppContext) {
        // Issue #3988.
        use spiral_core::run_log::Tone;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let busy = |shell: &Shell| {
            let card = shell.blocks_view.as_ref().map(|view| view.cards[0].tone);
            (
                shell.own_sessions().iter().any(|session| session.busy),
                card == Some(Tone::Live),
            )
        };
        shell.update(cx, |shell, cx| {
            shell.state.desk.place = Some("spiral".into());
            assert_eq!(busy(shell), (false, false), "nothing runs yet");
            let turn = shell.blocks.start("sleep 9", None, super::now_millis());
            assert!(turn.is_some());
            shell.refresh_blocks(cx);
            assert_eq!(busy(shell), (true, true));
            shell.stop_command(cx);
            assert_eq!(busy(shell), (false, false), "it was stopped");
        });
    }

    #[gpui::test]
    fn an_empty_list_is_not_a_list_being_read(cx: &mut TestAppContext) {
        // Issue #3989: only the first read shows the Draw loader.
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update(cx, |shell, _| {
            shell.healthy = None;
            assert!(shell.blank().reading());
            for healthy in [true, false] {
                shell.healthy = Some(healthy);
                assert!(!shell.blank().reading(), "healthy: {healthy}");
            }
            // A fresh install has no store yet, which is not a broken one.
            shell.healthy = Some(false);
            assert_eq!(shell.stream(), None, "no stream to be offline");
            assert_eq!(shell.blank(), super::Blank::Said("No work items yet"));
            shell.unreadable = true;
            assert_eq!(shell.stream(), Some(false));
            assert_eq!(
                shell.blank(),
                super::Blank::Said("The trace store cannot be read")
            );
        });
    }

    /// Matrix SI3: the button opens the settings file, and says why when
    /// there is no file to open.
    #[gpui::test]
    fn the_settings_file_opens_or_says_why_not(cx: &mut TestAppContext) {
        let home =
            std::env::temp_dir().join(format!("spiral-settings-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert!(std::fs::create_dir_all(&home).is_ok());
        assert_eq!(
            cx.update(|cx| super::open_settings_file_in(&home, cx)),
            None
        );
        assert_eq!(cx.opened_path(), Some(home.join("settings.json")));
        assert!(std::fs::remove_file(home.join("settings.json")).is_ok());
        assert!(std::fs::create_dir(home.join("settings.json")).is_ok());
        let why = cx.update(|cx| super::open_settings_file_in(&home, cx));
        assert_eq!(
            why.map(|said| said.0),
            Some("The settings file could not be made")
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn the_shortcuts_run_as_they_are_bound(cx: &mut TestAppContext) {
        // Issue #4692.
        let (shell, cx) = window(cx);
        cx.simulate_keystrokes("cmd-1");
        assert_eq!(screen(&shell, cx), Screen::Fleet, "⌘1 is a zone here");
        shell.update(cx, |shell, _| shell.screen = Screen::Terminal);
        cx.simulate_keystrokes("cmd-1");
        assert_eq!(screen(&shell, cx), Screen::NewConversation);
        // Shift with an arrow sets how hard the agent thinks.
        shell.update(cx, |shell, _| {
            shell.field = Some(Field::Prompt);
            let claude = ("claude".into(), super::Program::Claude);
            assert!(shell.talk.choose(Some(claude)));
        });
        let level = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                shell.talk.effort().map(|level| level.as_str())
            })
        };
        cx.simulate_keystrokes("shift-up");
        assert_eq!(level(&shell, cx), Some("high"));
        cx.simulate_keystrokes("shift-down");
        assert_eq!(level(&shell, cx), Some("medium"));
        // A rebound key answers, and the old one no longer does.
        let home = std::env::temp_dir().join(format!("spiral-keys-{}", std::process::id()));
        cx.update(|_, cx| {
            let keys = spiral_core::shortcuts::Chord::parse("cmd-shift-2");
            let changed = super::keys_in_force::change(&home, false, cx, |map| {
                map.rebind(super::Id::GoToTerminal, keys.unwrap_or_default())
            });
            assert_eq!(changed, Ok(()));
        });
        cx.simulate_keystrokes("cmd-2");
        assert_eq!(screen(&shell, cx), Screen::NewConversation);
        cx.simulate_keystrokes("cmd-shift-2");
        assert_eq!(screen(&shell, cx), Screen::Terminal);
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn a_level_with_no_model_to_carry_it_says_so(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, cx| {
            assert_eq!(shell.thinking(), None);
            let claude = ("claude".into(), super::Program::Claude);
            assert!(shell.talk.choose(Some(claude)));
            shell.step_thinking(true, cx);
            assert_eq!(shell.thinking().as_deref(), Some("high"));
            // No work folder here, so OpenCode has no model to name.
            shell.state.desk.place = Some("no-such-project".into());
            assert!(shell.talk.choose(None));
            assert_eq!(
                shell.thinking().as_deref(),
                Some("high · not applied, no model set")
            );
        });
    }

    #[gpui::test]
    fn the_chip_is_worked_out_once_until_something_changes(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, cx| {
            shell.state.desk.place = Some("no-such-project".into());
            assert!(shell.talk.step_effort(true));
            assert!(shell.thinking().is_some());
            let kept = |shell: &mut Shell| {
                if let Some(kept) = &mut shell.thought {
                    kept.1 = "kept".into();
                }
                shell.thinking()
            };
            // Drawn again: nothing is read.
            assert_eq!(kept(shell).as_deref(), Some("kept"));
            // A new level, then a sent prompt, has it worked out afresh.
            assert!(shell.talk.step_effort(false));
            assert_ne!(shell.thinking().as_deref(), Some("kept"));
            assert_eq!(kept(shell).as_deref(), Some("kept"));
            // An empty prompt: nothing is started.
            shell.send_prompt(false, cx);
            assert_ne!(shell.thinking().as_deref(), Some("kept"));
        });
    }

    #[test]
    fn the_hints_print_the_keys_in_force() {
        let mut keys = spiral_core::shortcuts::Keymap::default();
        assert_eq!(super::keys_in_force::Hints::of(&keys).stop, "Stop ⌘.");
        let chord = spiral_core::shortcuts::Chord::parse("cmd-shift-k");
        let done = keys.rebind(super::Id::Palette, chord.unwrap_or_default());
        assert_eq!(done, Ok(()));
        let hints = super::keys_in_force::Hints::of(&keys);
        assert_eq!(hints.palette, "⌘⇧K command palette");
    }

    /// The Settings window's tab, if it is open.
    fn settings_tab(cx: &mut VisualTestContext) -> Option<super::SettingsTab> {
        cx.run_until_parked();
        cx.update(|_, cx| {
            let window = cx.default_global::<super::Windows>().settings?;
            window.read_with(cx, |settings, _| settings.tab()).ok()
        })
    }

    /// Issue #4673. The window is resized as it is when a display goes away.
    fn resize(cx: &mut VisualTestContext, width: f32) {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(800.0)));
        cx.run_until_parked();
    }

    fn wide(cx: &mut VisualTestContext, part: &'static str) -> Option<f32> {
        cx.debug_bounds(part).map(|at| f32::from(at.size.width))
    }

    /// Issue #5180: the Inspector archives its item and restores it; an
    /// archived one leaves the lists until the header asks for it.
    #[gpui::test]
    fn an_item_is_archived_hidden_and_restored(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let home = desk_home("archive-item");
        shell.update(cx, |shell, cx| {
            shell.home = home.clone();
            shell.state.selected = Some(item(3));
            shell.refresh(cx);
        });
        cx.run_until_parked();
        let before = shown(&shell, cx);
        assert!(cx.debug_bounds("archived").is_none(), "nothing to show yet");
        click(cx, "desk-archive");
        assert!(!shown(&shell, cx).contains(&3));
        assert_eq!(target(&shell, cx), Some(3), "it can be restored from here");
        click(cx, "archived");
        assert_eq!(shown(&shell, cx).len(), before.len());
        click(cx, "desk-archive");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.archived(&item(3)), Some(false));
        });
        assert!(cx.debug_bounds("archived").is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Issue #5086: what was typed and not sent is there after a restart,
    /// each project's its own.
    #[gpui::test]
    fn an_unsent_prompt_survives_a_restart(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let home = desk_home("drafts");
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let start = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, cx| {
                shell.home = home.clone();
                shell.restore_drafts();
                shell.take(Default::default());
                cx.notify();
            });
            cx.run_until_parked();
        };
        start(&shell, cx);
        cx.simulate_keystrokes("f i x");
        cx.run_until_parked();
        let restarted = cx.update(|_, cx| gpui::AppContext::new(cx, Shell::idle));
        start(&restarted, cx);
        restarted.read_with(cx, |shell, _| {
            assert_eq!(shell.prompt, "fix");
            assert_eq!(shell.search_text(Field::Prompt).caret, 3);
        });
        // A project's words wait under its own name, and leave once erased.
        restarted.update(cx, |shell, _| {
            shell.state.desk.place = Some("o/r".into());
            shell.prompt = "gate".into();
            shell.keep_drafts();
            shell.prompt.clear();
            shell.state.desk.place = Some("o/s".into());
            shell.keep_drafts();
        });
        let kept = spiral_gpui::drafts::read(&home).unwrap_or_default();
        assert_eq!(kept.get("o/r").map(String::as_str), Some("gate"));
        restarted.update(cx, |shell, _| {
            shell.state.desk.place = Some("o/r".into());
            shell.prompt.clear();
            shell.keep_drafts();
        });
        assert!(!spiral_gpui::drafts::read(&home)
            .unwrap_or_default()
            .contains_key("o/r"));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Words typed before the folders are read do not replace the saved
    /// ones, and removing a project takes its draft along.
    #[gpui::test]
    fn early_typing_keeps_the_saved_draft_and_removal_drops_it(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let home = desk_home("drafts-early");
        let saved = spiral_gpui::drafts::Drafts::from([("".into(), "saved".into())]);
        assert!(spiral_gpui::drafts::write(&home, &saved).is_ok());
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update(cx, |shell, cx| {
            shell.home = home.clone();
            shell.restore_drafts();
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("n e w");
        shell.update(cx, |shell, cx| {
            shell.take(Default::default());
            // A later read adds nothing twice.
            shell.take(Default::default());
            assert_eq!(shell.prompt, "saved\nnew");
            cx.notify();
        });
        cx.run_until_parked();
        shell.update(cx, |shell, _| {
            shell.state.desk.place = Some("o/r".into());
            shell.keep_drafts();
            shell.drop_draft("o/r");
        });
        let kept = spiral_gpui::drafts::read(&home).unwrap_or_default();
        assert!(!kept.contains_key("o/r"), "{kept:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn click(cx: &mut VisualTestContext, part: &'static str) {
        let at = cx.debug_bounds(part).map(|at| at.center());
        assert!(at.is_some(), "{part} does not show");
        cx.simulate_click(at.unwrap_or_default(), Modifiers::default());
        cx.run_until_parked();
    }

    const WIDTHS: [f32; 10] = [
        1920.0, 1440.0, 1201.0, 1200.0, 1199.0, 901.0, 900.0, 899.0, 700.0, 640.0,
    ];

    #[gpui::test]
    fn each_breakpoint_collapses_its_panels_and_the_list_keeps_its_width(cx: &mut TestAppContext) {
        let (_shell, cx) = window(cx);
        // Down through every breakpoint and back up.
        for width in WIDTHS.into_iter().chain(WIDTHS.into_iter().rev()) {
            resize(cx, width);
            let projects = wide(cx, "projects-panel");
            let inspector = wide(cx, "inspector-panel");
            assert_eq!(projects.is_some(), width >= COMPACT_BELOW, "{width}");
            assert_eq!(inspector.is_some(), width >= NARROW_BELOW, "{width}");
            assert_eq!(
                cx.debug_bounds("open-projects").is_some(),
                width < COMPACT_BELOW,
                "{width}"
            );
            assert_eq!(
                cx.debug_bounds("open-inspector").is_some(),
                width < NARROW_BELOW,
                "{width}"
            );
            let list = wide(cx, "primary").unwrap_or_default();
            assert!(list >= PRIMARY_MIN, "{width}: the list is {list} wide");
            let beside = projects.unwrap_or(0.0) + inspector.unwrap_or(0.0);
            assert!((list + beside - width).abs() < 1.0, "{width}: {list}");
        }
    }

    #[gpui::test]
    fn a_narrow_window_opens_panels_over_the_list_and_gives_them_back(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        resize(cx, 1440.0);
        resize(cx, 700.0);
        assert_eq!(wide(cx, "primary"), Some(700.0));
        click(cx, "open-projects");
        assert_eq!(wide(cx, "projects-panel"), Some(220.0));
        assert_eq!(wide(cx, "primary"), Some(700.0), "it lies over the list");
        cx.simulate_keystrokes("escape");
        assert_eq!(wide(cx, "projects-panel"), None);
        assert_eq!(screen(&shell, cx), Screen::Fleet, "escape closed it alone");
        click(cx, "open-inspector");
        assert_eq!(wide(cx, "inspector-panel"), Some(280.0));
        // A press beside it closes it.
        cx.simulate_click(
            gpui::point(gpui::px(100.0), gpui::px(400.0)),
            Modifiers::default(),
        );
        assert_eq!(wide(cx, "inspector-panel"), None);
        cx.simulate_keystrokes("cmd-3");
        assert_eq!(wide(cx, "inspector-panel"), Some(280.0));
        cx.simulate_keystrokes("cmd-1");
        assert_eq!(wide(cx, "inspector-panel"), None, "one at a time");
        assert_eq!(wide(cx, "projects-panel"), Some(220.0));
        // What a panel opens shows, not the panel over it.
        shell.update(cx, |shell, cx| shell.toggle_pane(Pane::Diff, cx));
        cx.run_until_parked();
        assert_eq!(wide(cx, "overlay-panel"), None);
        click(cx, "open-projects");
        shell.update_in(cx, |shell, window, cx| {
            shell.act(
                spiral_gpui::shell::ShellAction::OpenItem(item(1)),
                window,
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(wide(cx, "overlay-panel"), None);
        cx.simulate_keystrokes("cmd-1");
        // Wide again: the panels stand as they did, and nothing lies over them.
        resize(cx, 1440.0);
        assert_eq!(wide(cx, "projects-panel"), Some(260.0));
        assert_eq!(wide(cx, "inspector-panel"), Some(340.0));
        assert_eq!(wide(cx, "overlay-panel"), None);
        shell.read_with(cx, |shell, _| assert!(shell.overlay.is_none()));
    }

    #[gpui::test]
    fn a_hidden_sidebar_stays_hidden_and_an_overlay_never_changes_it(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        resize(cx, 1440.0);
        // Shown by choice: opening and closing the overlay leaves it so.
        resize(cx, 800.0);
        cx.simulate_keystrokes("cmd-\\");
        assert!(wide(cx, "projects-panel").is_some());
        cx.simulate_keystrokes("cmd-\\");
        assert_eq!(wide(cx, "projects-panel"), None);
        resize(cx, 1440.0);
        assert!(wide(cx, "projects-panel").is_some());
        // Hidden by choice: the same trip leaves it hidden.
        cx.simulate_keystrokes("cmd-\\");
        assert_eq!(wide(cx, "projects-panel"), None);
        resize(cx, 800.0);
        click(cx, "open-projects");
        assert!(wide(cx, "projects-panel").is_some());
        resize(cx, 1440.0);
        assert_eq!(wide(cx, "projects-panel"), None);
        shell.read_with(cx, |shell, _| assert!(!shell.left_panel));
    }

    #[gpui::test]
    fn closing_the_inspector_over_the_list_keeps_the_selection(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        resize(cx, 700.0);
        let selected = target(&shell, cx);
        click(cx, "open-inspector");
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::CloseInspector, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(wide(cx, "overlay-panel"), None);
        assert_eq!(target(&shell, cx), selected);
        assert!(cx.debug_bounds("open-inspector").is_some());
        resize(cx, 1440.0);
        assert_eq!(wide(cx, "inspector-panel"), Some(340.0));
    }

    #[gpui::test]
    fn no_key_acts_under_a_dimmed_backdrop(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        resize(cx, 700.0);
        let selected = target(&shell, cx);
        click(cx, "open-inspector");
        cx.simulate_keystrokes("down up down");
        assert_eq!(target(&shell, cx), selected);
        cx.simulate_keystrokes("escape down");
        assert_ne!(target(&shell, cx), selected, "closed, the list steps");
        shell.update_in(cx, |shell, window, cx| {
            shell.show(Screen::Terminal, window, cx)
        });
        cx.simulate_input("ls");
        click(cx, "open-projects");
        cx.simulate_keystrokes("enter cmd-enter x");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.screen, Screen::Terminal);
            assert_eq!(shell.command_line, "ls");
            assert!(shell.blocks.is_empty(), "nothing ran");
        });
    }

    #[gpui::test]
    fn the_keys_leave_a_panel_the_window_takes_away(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        resize(cx, 1440.0);
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::Edit(Field::Projects), window, cx)
        });
        resize(cx, 800.0);
        shell.read_with(cx, |shell, _| assert_eq!(shell.field, None));
        cx.simulate_keystrokes("cmd-3");
        resize(cx, 1440.0);
        resize(cx, 800.0);
        // The arrows still step through the list.
        let before = target(&shell, cx);
        cx.simulate_keystrokes("down");
        assert_ne!(target(&shell, cx), before);
    }

    /// Choose the standard template, as a person does on the empty canvas.
    fn choose_standard(shell: &mut Shell) {
        use spiral_core::factory_line::draft::TEMPLATES;
        let line = shell.factory().filter(|line| line.draft.is_empty());
        if let Some(line) = line {
            line.draft.change(TEMPLATES[0].1.into());
            line.draft.point(0, false);
        }
    }

    #[gpui::test]
    fn the_factory_keeps_its_canvas_as_the_window_narrows(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        use spiral_gpui::shell::ShellAction;
        cx.update(gpui_component::init);
        let dir = std::env::temp_dir().join(format!("spiral-reflow-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: dir.to_string_lossy().into_owned(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(ShellAction::OpenFactory("o/a".into()), window, cx);
        });
        for (screen, panel, button) in [
            (Screen::Factory, Panel::Blocks, "open-blocks"),
            (Screen::FactoryFile, Panel::Facts, "open-facts"),
        ] {
            shell.update_in(cx, |shell, window, cx| shell.show(screen, window, cx));
            for width in WIDTHS.into_iter().chain(WIDTHS.into_iter().rev()) {
                resize(cx, width);
                let canvas = wide(cx, "primary").unwrap_or_default();
                assert!(canvas >= PRIMARY_MIN, "{width}: {canvas}");
                assert_eq!(
                    cx.debug_bounds(button).is_some(),
                    width < NARROW_BELOW,
                    "{width}"
                );
                let docked = if width >= NARROW_BELOW {
                    panel.width(width)
                } else {
                    0.0
                };
                let sidebar = wide(cx, "projects-panel").unwrap_or(0.0);
                assert!((canvas + sidebar + docked - width).abs() < 1.0, "{width}");
            }
            resize(cx, 700.0);
            click(cx, button);
            assert_eq!(wide(cx, "overlay-panel"), Some(panel.width(700.0)));
            cx.simulate_keystrokes("escape");
            assert_eq!(wide(cx, "overlay-panel"), None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn settings_opens_one_window_beside_the_main_one(cx: &mut TestAppContext) {
        use super::SettingsTab;
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        cx.simulate_keystrokes("cmd-,");
        assert_eq!(settings_tab(cx), Some(SettingsTab::Account));
        assert_eq!(screen(&shell, cx), Screen::Fleet, "the main window stays");
        assert_eq!(cx.windows().len(), 2);
        let about = spiral_gpui::menus::Command::Settings(SettingsTab::About);
        shell.update_in(cx, |shell, window, cx| shell.run_menu(about, window, cx));
        assert_eq!(settings_tab(cx), Some(SettingsTab::About));
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::OpenSettings, window, cx)
        });
        assert_eq!(
            settings_tab(cx),
            Some(SettingsTab::About),
            "it keeps its tab"
        );
        assert_eq!(cx.windows().len(), 2);
    }

    #[gpui::test]
    fn settings_sends_the_main_windows_commands_there_and_closes_with_it(cx: &mut TestAppContext) {
        use spiral_gpui::menus::Command;
        cx.update(gpui_component::init);
        let home = std::env::temp_dir().join(format!("spiral-closed-{}", std::process::id()));
        cx.update(|cx| super::close_settings_with_main(home, cx));
        let main = cx.add_window(|_, cx| Shell::idle(cx));
        cx.update(|cx| {
            cx.default_global::<super::Windows>().main = Some(main);
            super::open_settings(None, cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2);
        cx.update(|cx| super::run_in_main(Command::FocusTerminal, cx));
        let shown = main.read_with(cx, |shell, _| shell.screen).ok();
        assert_eq!(shown, Some(Screen::Terminal));
        let closed = main.update(cx, |_, window, _| window.remove_window());
        assert!(closed.is_ok());
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn the_system_bars_lines_reach_the_window(cx: &mut TestAppContext) {
        use spiral_core::settings_tabs::SettingsTab;
        use spiral_gpui::menus::{Command, MenuCommand};
        let (shell, cx) = window(cx);
        // What a line of the system bar dispatches, with the window's own focus.
        cx.dispatch_action(MenuCommand(Command::TogglePanel));
        shell.read_with(cx, |shell, _| assert!(!shell.left_panel));
        cx.dispatch_action(MenuCommand(Command::Settings(SettingsTab::Shortcuts)));
        assert_eq!(settings_tab(cx), Some(SettingsTab::Shortcuts));
        cx.dispatch_action(MenuCommand(Command::Documentation));
        assert_eq!(cx.opened_url().as_deref(), Some(super::DOCUMENTATION_URL));
        cx.dispatch_action(MenuCommand(Command::ReportIssue));
        assert_eq!(cx.opened_url().as_deref(), Some(super::REPORT_ISSUE_URL));
    }

    #[gpui::test]
    fn the_palette_runs_the_row_a_click_lands_on_and_leaves_the_backdrop(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        shell.read_with(cx, |shell, _| assert!(shell.palette_open));
        // The palette hangs 96px under the bar, 560px wide, centered on the
        // 1440px window; with the Inspector over #2, its rows run Focus
        // Fleet, Work items, Inspector, Assign, New conversation, Terminal
        // (96 + 44 + 4, then five rows of 36px before its middle).
        cx.simulate_click(
            gpui::point(gpui::px(720.0), gpui::px(342.0)),
            Modifiers::default(),
        );
        assert_eq!(screen(&shell, cx), Screen::Terminal);
        shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
        // A click outside the panel closes the palette (issue #3950).
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        cx.simulate_click(
            gpui::point(gpui::px(100.0), gpui::px(500.0)),
            Modifiers::default(),
        );
        shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
    }

    #[gpui::test]
    fn the_terminal_walks_back_through_its_commands(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.executor().allow_parking();
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let dir = std::env::temp_dir().join(format!("spiral-history-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        cx.simulate_keystrokes("escape");
        for line in ["id", "ls"] {
            cx.simulate_input(line);
            shell.update(cx, |shell, cx| shell.run_in(&dir, cx));
            for _ in 0..200 {
                if !shell.read_with(cx, |shell, _| shell.blocks.running()) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                cx.executor().advance_clock(super::LISTEN_EVERY);
                cx.run_until_parked();
            }
            shell.read_with(cx, |shell, _| {
                assert_eq!(
                    shell.command_line, "",
                    "{line} has run and gone from the line"
                );
            });
        }
        // ↑ recalls the commands, newest first (issue #3955).
        cx.simulate_keystrokes("up up");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.history_at, Some(0));
            assert_eq!(shell.command_line, "id");
        });
        // ↓ walks forward to the line's own emptiness.
        cx.simulate_keystrokes("down down");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.history_at, None);
            assert_eq!(shell.command_line, "");
        });
        // What is typed is its own line again, and ↓ leaves the output be.
        cx.simulate_input("up");
        shell.read_with(cx, |shell, _| assert_eq!(shell.command_line, "up"));
        cx.simulate_keystrokes("down");
        shell.read_with(cx, |shell, _| assert_eq!(shell.command_line, "up"));
        assert!(std::fs::remove_dir_all(dir).is_ok());
    }

    #[gpui::test]
    fn a_notice_and_the_armed_stop_end_after_their_time(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, _| {
            let now = shell.now_secs();
            shell.notice = Some((true, "Click stop again to end the run".into(), now + 2));
            shell.stop_armed = Some((7, 1, now));
            // While the confirm window is open, both stand.
            assert!(!shell.expire(now));
            assert!(shell.stop_armed.is_some());
            assert!(shell.notice.is_some());
            // After their time, both go quiet (issue #3949).
            assert!(shell.expire(now + super::STOP_CONFIRM_SECONDS + 1));
            assert!(shell.notice.is_none());
            assert!(shell.stop_armed.is_none());
        });
    }

    #[gpui::test]
    fn an_agent_on_the_overview_opens_its_items(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::OpenFleet, window, cx);
            assert_eq!(shell.screen, Screen::Overview);
            shell.act(ShellAction::ToggleAgent("agent-3".into()), window, cx);
        });
        assert_eq!(screen(&shell, cx), Screen::Fleet);
        assert_eq!(shown(&shell, cx), vec![3]);
    }

    #[gpui::test]
    fn a_session_opens_its_item_through_any_filter(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::ToggleAgent("agent-3".into()), window, cx);
            shell.act(ShellAction::OpenItem(item(1)), window, cx);
        });
        assert_eq!(target(&shell, cx), Some(1));
        assert_eq!(shown(&shell, cx).len(), 3);
    }

    #[gpui::test]
    fn the_logos_menu_closes_on_escape_a_click_outside_and_a_pick(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        let open = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.logo_menu);
        // The logo stands in the bar's right corner, 16px from the edge.
        let width = cx.update(|window, _| f32::from(window.viewport_size().width));
        let logo = gpui::point(gpui::px(width - 30.0), gpui::px(22.0));
        cx.simulate_click(logo, Modifiers::default());
        assert!(open(cx));
        cx.simulate_keystrokes("escape");
        assert!(!open(cx));
        assert_eq!(
            screen(&shell, cx),
            Screen::Fleet,
            "escape closed the menu alone"
        );
        cx.simulate_click(logo, Modifiers::default());
        cx.simulate_click(
            gpui::point(gpui::px(400.0), gpui::px(500.0)),
            Modifiers::default(),
        );
        assert!(!open(cx));
        cx.simulate_click(logo, Modifiers::default());
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::NotBuilt("Shared agents".into()), window, cx)
        });
        assert!(!open(cx));
    }

    #[gpui::test]
    fn each_project_keeps_its_own_sessions(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| {
            let desk = &mut shell.state.desk;
            for key in ["o/a", "o/b"] {
                let folder = ProjectFolder {
                    path: format!("/no/such/{key}"),
                    ..Default::default()
                };
                desk.folders.insert(key.into(), folder);
            }
            desk.folders_read = true;
            desk.place = Some("o/a".into());
            shell.command_line = "rm -rf build".into();
            let own = |shell: &Shell| {
                let own = shell.own_sessions();
                own.into_iter()
                    .map(|session| (session.project, session.busy))
                    .collect::<Vec<_>>()
            };
            assert!(shell.blocks.start("ls", None, 0).is_some());
            shell.act(ShellAction::NewSession("o/b".into()), window, cx);
            assert_eq!(shell.state.desk.place.as_deref(), Some("o/a"));
            assert!(shell.toast.is_some(), "it says a command still runs");
            shell.stop_command(cx);

            shell.act(ShellAction::NewSession("o/b".into()), window, cx);
            assert_eq!(shell.screen, Screen::NewConversation);
            assert_eq!(shell.work_dir(), Some("/no/such/o/b".into()));
            assert!(shell.blocks.is_empty(), "the other project's stay there");
            assert_eq!(shell.command_line, "", "and so does what was typed");
            assert_eq!(own(shell), [("o/a".to_string(), false)]);

            let back = spiral_gpui::menus::Command::FocusTerminal;
            shell.act(ShellAction::OpenOwn("o/a".into(), back), window, cx);
            assert_eq!(shell.screen, Screen::Terminal);
            assert!(!shell.blocks.is_empty());
            assert_eq!(shell.command_line, "rm -rf build");

            // Its folder goes away: nothing runs in the one around it.
            shell.state.desk.folders.remove("o/a");
            assert_eq!(shell.work_dir(), None);
            assert_eq!(shell.terminal_folder(), None);
            shell.toast = None;
            shell.run_command(cx);
            assert!(!shell.blocks.running());
            assert!(shell.toast.is_some(), "it says there is no folder");
            shell.act(ShellAction::NewSession("o/a".into()), window, cx);
            assert_eq!(shell.screen, Screen::Terminal);
            shell.act(ShellAction::NewSession("o/b".into()), window, cx);
            shell.act(ShellAction::OpenOwn("o/a".into(), back), window, cx);
            assert_eq!(
                shell.screen,
                Screen::Terminal,
                "its Terminal is still there"
            );

            shell.act(ShellAction::NewSession("o/gone".into()), window, cx);
            assert_eq!(shell.state.desk.place.as_deref(), Some("o/a"));
            assert!(shell.toast.is_some(), "it says there is no folder");
        });
    }

    #[gpui::test]
    fn the_projects_search_gives_the_keys_back_to_the_prompt(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::Edit(Field::Projects), window, cx)
        });
        cx.simulate_input("nyx");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.state.desk.project_query, "nyx")
        });
        cx.simulate_keystrokes("escape");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.state.desk.project_query, "");
            assert_eq!(shell.field, Some(Field::Prompt));
        });
    }

    #[gpui::test]
    fn the_palette_offers_no_item_actions_over_a_conversation(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        cx.simulate_keystrokes("cmd-n / escape");
        shell.read_with(cx, |shell, _| {
            assert!(shell.state.selected.is_some(), "an item is still selected");
            assert!(!shell.has_inspector());
            assert!(!shell.palette_open);
            assert_eq!(shell.prompt, "");
            assert_eq!(shell.field, Some(Field::Prompt));
        });
    }

    /// The prompt caret (issue #3947): ← backs into the line, the next
    /// key lands there, ⌘A takes the whole line over and undo walks the
    /// edits back. The Edit keys come bound, as the app binds them.
    #[gpui::test]
    fn the_prompt_edits_where_its_caret_stands(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(spiral_gpui::menus::native::bind);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("d r a");
        cx.simulate_keystrokes("left");
        cx.simulate_input("x");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.prompt, "drxa", "x lands where the caret stands");
            let edit = shell.edits.get(&Field::Prompt).unwrap();
            assert_eq!(edit.caret, 3);
            assert!(!edit.selected());
        });
        cx.simulate_keystrokes("cmd-a");
        shell.read_with(cx, |shell, _| {
            let edit = shell.edits.get(&Field::Prompt).unwrap();
            assert!(edit.selected(), "⌘A selects the line");
        });
        cx.simulate_input("z");
        shell.read_with(cx, |shell, _| assert_eq!(shell.prompt, "z"));
        cx.simulate_keystrokes("cmd-z");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.prompt, "drxa", "undo puts the line back");
        });
    }

    /// ⌃R opens the command search the Terminal and the View menu print
    /// (issue #3946); before it stood bound, the key did nothing.
    #[gpui::test]
    fn command_search_opens_the_palette(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(spiral_gpui::menus::native::bind);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-r");
        shell.read_with(cx, |shell, _| assert!(shell.palette_open));
        cx.simulate_keystrokes("escape");
        shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
    }

    #[gpui::test]
    fn a_click_on_a_row_selects_it(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        assert_eq!(shown(&shell, cx), vec![2, 3, 1]);
        assert_eq!(target(&shell, cx), Some(2), "the first list picks its top");
        let row = shell.read_with(cx, |shell, _| shell.list_scroll.bounds_for_item(2));
        assert!(row.is_some(), "the third row is laid out");
        let Some(row) = row else { return };
        cx.simulate_click(row.center(), Modifiers::default());
        assert_eq!(target(&shell, cx), Some(1));
    }

    #[gpui::test]
    fn the_caret_blinks_and_stands_lit_while_a_person_types(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let dark = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.blink.dark());
        let wait = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(spiral_gpui::caret::BLINK);
            cx.run_until_parked();
        };
        wait(cx);
        assert!(!dark(cx), "no field, no blink");
        shell.update_in(cx, |shell, window, cx| {
            window.activate_window();
            shell.act(super::ShellAction::Edit(Field::Items), window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!dark(cx), "a new field's caret stands lit");
        wait(cx);
        assert!(dark(cx));
        cx.simulate_input("a");
        assert!(!dark(cx), "typing lights it");
        wait(cx);
        wait(cx);
        assert!(!dark(cx), "dark, and lit again");
        cx.update(|_, cx| cx.set_reduce_motion(true));
        shell.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        wait(cx);
        assert!(!dark(cx), "reduced motion holds it still");
        // With blinking turned off the caret stands lit.
        cx.update(|_, cx| cx.set_reduce_motion(false));
        shell.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        wait(cx);
        assert!(dark(cx));
        shell.update(cx, |shell, cx| {
            assert!(look::change(&shell.home, |look| look.blink = false).is_ok());
            cx.notify();
        });
        cx.run_until_parked();
        wait(cx);
        assert!(!dark(cx), "turned off, it stands still");
    }

    #[gpui::test]
    fn a_click_on_the_expander_opens_the_row_and_selects_nothing(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, cx| {
            shell.state.items[2].indeterminate = true;
            shell.refresh(cx);
        });
        cx.run_until_parked();
        let row = shell.read_with(cx, |shell, _| shell.list_scroll.bounds_for_item(1));
        assert!(row.is_some(), "the second row is laid out");
        let Some(row) = row else { return };
        // The 14px expander fills the padding after the 3px edge.
        let expander = gpui::point(row.left() + gpui::px(10.0), row.center().y);
        cx.simulate_click(expander, Modifiers::default());
        let open = shell.read_with(cx, |shell, _| shell.rows[1].expanded);
        assert!(open, "the drill-down opened");
        assert_eq!(target(&shell, cx), Some(2), "the selection stayed");
        let focused = shell.update_in(cx, |shell, window, _| shell.work_focus.is_focused(window));
        assert!(focused, "the list has the keys");
    }

    #[gpui::test]
    fn the_arrow_keys_move_the_selection(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        cx.simulate_keystrokes("down down down");
        assert_eq!(target(&shell, cx), Some(1), "it stops at the last row");
        cx.simulate_keystrokes("up");
        assert_eq!(target(&shell, cx), Some(3));
    }

    #[gpui::test]
    fn a_long_list_follows_the_keys_and_stays_put_on_new_data(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let fill = |shell: &mut Shell, state: ItemState| {
            shell.state.items = (1..=2000)
                .map(|issue| ItemView {
                    item: Some(item(issue)),
                    state: Some(state),
                    ..Default::default()
                })
                .collect();
        };
        shell.update(cx, |shell, cx| {
            fill(shell, ItemState::Building);
            shell.refresh(cx);
        });
        cx.run_until_parked();
        for _ in 0..60 {
            cx.simulate_keystrokes("down");
        }
        let at = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                let index = shell
                    .rows
                    .iter()
                    .position(|row| Some(&row.item) == shell.state.selected.as_ref())?;
                let row = shell.list_scroll.bounds_for_item(index)?;
                let view = shell.list_scroll.viewport_bounds();
                Some((
                    row.top(),
                    row.top() >= view.top() && row.bottom() <= view.bottom(),
                ))
            })
        };
        let before = at(cx);
        assert!(before.is_some_and(|(_, inside)| inside), "{before:?}");
        // Every row changes its words, none its place.
        shell.update(cx, |shell, cx| {
            fill(shell, ItemState::Verifying);
            shell.refresh(cx);
        });
        cx.run_until_parked();
        assert_eq!(at(cx), before);
    }

    /// Issue #5110: a scroll or a return to the window holds the order;
    /// words still change, and a choice of the person's own applies at once.
    #[gpui::test]
    fn the_work_list_keeps_its_order_while_it_is_scrolled(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let list = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                let rows = shell.rows.iter();
                rows.map(|row| row.item.issue).collect::<Vec<_>>()
            })
        };
        let listed = |cx: &mut VisualTestContext, issues: &[(u64, ItemState)]| {
            shell.update(cx, |shell, cx| {
                shell.state.items = issues
                    .iter()
                    .map(|(issue, state)| ItemView {
                        item: Some(item(*issue)),
                        state: Some(*state),
                        ..Default::default()
                    })
                    .collect();
                shell.refresh(cx);
            });
            cx.run_until_parked();
        };
        let wait = |cx: &mut VisualTestContext, time: std::time::Duration| {
            cx.executor().advance_clock(time);
            cx.run_until_parked();
        };
        use ItemState::{Building, Queued};
        listed(cx, &[(1, Building), (2, Queued), (3, Queued)]);
        let before = list(cx);
        assert_eq!(before.first(), Some(&1));
        let scroll = |cx: &mut VisualTestContext| {
            let row = shell.read_with(cx, |shell, _| shell.list_scroll.bounds_for_item(1));
            let Some(row) = row else { return };
            cx.simulate_event(gpui::ScrollEvent {
                position: row.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-1.0))),
                ..Default::default()
            });
        };
        scroll(cx);
        // 3 would now lead, 2 is gone and 4 is new.
        listed(cx, &[(1, Queued), (3, Building), (4, Building)]);
        assert_eq!(list(cx), vec![1, 3, 4]);
        let state = shell.read_with(cx, |shell, _| shell.rows[1].state);
        assert_eq!(state, Some(Building), "the words are live");
        wait(cx, super::SCROLL_SETTLE);
        assert_eq!(list(cx).last(), Some(&1), "rested, it sorts again");

        let held = list(cx);
        shell.update(cx, |shell, cx| shell.window_activated(true, cx));
        listed(cx, &[(1, Building), (3, Queued), (4, Queued)]);
        assert_eq!(list(cx), held, "back in front, nothing moves");
        wait(cx, super::RESUME_HOLD);
        assert_eq!(list(cx).first(), Some(&1));

        shell.update(cx, |shell, cx| {
            shell.window_activated(true, cx);
            shell.state.desk.sort = spiral_core::desk::SortBy::Newest;
            shell.refresh(cx);
        });
        assert_eq!(list(cx), vec![4, 3, 1], "a chosen sort is not held back");
    }

    /// Issue #5279: the palette lists the work items a query names, and ⏎
    /// opens the one under the selection.
    #[gpui::test]
    fn the_palette_opens_a_work_item_it_lists(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        assert_eq!(target(&shell, cx), Some(2));
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        cx.simulate_input("merged");
        // W100: the row says what ⏎ does, and on which item.
        cx.run_until_parked();
        let words = shell.read_with(cx, |shell, cx| {
            let rows = shell.palette_rows(cx);
            rows.first()
                .map(|(label, status, _)| format!("Open {label} ({status})"))
        });
        assert!(words.is_some(), "the item is listed");
        let words = words.unwrap_or_default().leak();
        super::shell_gap_tests::tip(cx, "palette-row-0", words);
        cx.simulate_keystrokes("down enter");
        assert_eq!(target(&shell, cx), Some(1));
        shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
        // A store that cannot be read is said among the rows.
        shell.update(cx, |shell, _| shell.unreadable = true);
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        cx.simulate_input("merged");
        let said = shell.read_with(cx, |shell, cx| {
            let rows = shell.palette_keyed(cx).len();
            let labels = shell.palette_rows(cx);
            let cannot = "the trace store cannot be read";
            (rows, labels.iter().any(|row| row.0.ends_with(cannot)))
        });
        assert!(said.0 > 0 && said.1, "{said:?}");
    }

    #[gpui::test]
    fn the_palette_scrolls_to_the_row_the_keys_are_on(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        // "a" leaves far more rows than the window holds.
        cx.simulate_input("a");
        let rows = shell.read_with(cx, |shell, cx| shell.palette_keyed(cx).len());
        for _ in 1..rows {
            cx.simulate_keystrokes("down");
        }
        cx.run_until_parked();
        let seen = cx.update(|window, _| window.viewport_size().height);
        let last = cx.debug_bounds(Box::leak(
            format!("palette-row-{}", rows - 1).into_boxed_str(),
        ));
        assert!(
            last.is_some_and(|row| row.bottom() <= seen),
            "{rows} rows, {last:?} in {seen:?}"
        );
    }

    /// Rows can leave under an open palette; ↑ and ⏎ then act from the
    /// highlighted last row, not from where the selection was.
    #[gpui::test]
    fn the_palette_keys_follow_the_highlight_when_rows_leave(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        let rows = shell.read_with(cx, |shell, cx| shell.palette_keyed(cx).len());
        shell.update(cx, |shell, _| shell.palette_selected = rows + 5);
        cx.simulate_keystrokes("up");
        shell.read_with(cx, |shell, _| assert_eq!(shell.palette_selected, rows - 2));
        cx.simulate_input("merged");
        shell.update(cx, |shell, _| shell.palette_selected = 5);
        cx.simulate_keystrokes("enter");
        assert_eq!(target(&shell, cx), Some(1));
        shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
    }

    #[gpui::test]
    fn the_search_narrows_the_rows_and_keeps_the_selection(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("merged");
        assert_eq!(shown(&shell, cx), vec![1]);
        assert_eq!(target(&shell, cx), Some(2));
        cx.simulate_keystrokes("escape");
        assert_eq!(shown(&shell, cx).len(), 3);
    }

    /// The search's caret (issue #3947): ⌫ takes the character behind
    /// the caret, not the line's last, and escape still resets the list.
    #[gpui::test]
    fn the_search_edits_its_query_at_the_caret(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("merged");
        cx.simulate_keystrokes("left backspace");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.state.filter.query, "mergd");
            assert!(shell.rows.is_empty(), "nothing answers mer gd");
        });
        cx.simulate_keystrokes("escape");
        assert_eq!(shown(&shell, cx), vec![2, 3, 1]);
    }

    #[gpui::test]
    fn an_agent_and_a_stage_filter_the_rows(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        let mut act = |action: ShellAction| {
            shell.update_in(cx, |shell, window, cx| shell.act(action, window, cx));
            shown(&shell, cx)
        };
        assert_eq!(act(ShellAction::ToggleAgent("agent-3".into())), vec![3]);
        assert_eq!(act(ShellAction::ToggleAgent("agent-3".into())).len(), 3);
        // All stages, not started, queued.
        assert!(act(ShellAction::CycleStage).is_empty());
        assert_eq!(act(ShellAction::CycleStage), vec![3]);
    }

    #[gpui::test]
    fn a_closed_inspector_leaves_nothing_to_act_on(cx: &mut TestAppContext) {
        use spiral_gpui::shell::ShellAction;
        let (shell, cx) = window(cx);
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::CloseInspector, window, cx);
            // The next ingest must not pick a row again.
            shell.refresh(cx);
        });
        assert_eq!(target(&shell, cx), None);
    }

    #[gpui::test]
    fn a_work_item_is_renamed_in_place_and_stays_renamed(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let home = desk_home("rename-item");
        shell.update(cx, |shell, cx| {
            shell.home = home.clone();
            shell.state.selected = Some(item(3));
            shell.refresh(cx);
        });
        cx.run_until_parked();
        // ⏎ opens the name, all of it selected; typing replaces it.
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes("g a t e");
        cx.simulate_keystrokes("enter");
        let named = shell.read_with(cx, |shell, _| {
            assert!(shell.renaming.is_none());
            core_desk::title(&shell.state, Some(&item(3)))
        });
        assert_eq!(named, "gate");
        // What a fresh process reads.
        let read = rename::read_aliases(&home).unwrap_or_default();
        assert_eq!(
            read.values().map(String::as_str).collect::<Vec<_>>(),
            ["gate"]
        );
        // The Inspector's own control opens it, and saving nothing over
        // the name brings the item's title back.
        click(cx, "rename-start");
        cx.simulate_keystrokes("backspace");
        click(cx, "rename-save");
        assert_eq!(rename::read_aliases(&home), Some(Default::default()));
        cx.simulate_keystrokes("enter g a t e enter");
        // Escape leaves it as it was, another row closes the editor.
        cx.simulate_keystrokes("enter x escape");
        assert_eq!(rename::read_aliases(&home), Some(read));
        cx.simulate_keystrokes("enter");
        shell.update(cx, |shell, cx| shell.send(Msg::Select(item(2)), cx));
        shell.read_with(cx, |shell, _| {
            assert!(shell.renaming.is_none() && shell.field.is_none());
        });
        let _ = std::fs::remove_dir_all(&home);
    }

    #[gpui::test]
    fn the_overview_restores_an_earlier_version_without_writing_it(cx: &mut TestAppContext) {
        use spiral_core::factory_line::FILE_NAME;
        use spiral_core::projects::ProjectFolder;
        let (shell, cx) = window(cx);
        let dir = desk_home("factory-overview");
        let line = |name: &str| {
            format!("version: 1\nname: ship\ntrigger: {{type: prompt}}\nsteps:\n  - {{id: {name}, block: agent.coding}}\n")
        };
        let git = |args: &[&str]| {
            let ran = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status();
            assert!(ran.is_ok_and(|status| status.success()), "{args:?}");
        };
        git(&["init", "-q"]);
        for name in ["first", "second"] {
            assert!(std::fs::write(dir.join(FILE_NAME), line(name)).is_ok());
            git(&["add", FILE_NAME]);
            git(&["commit", "-qm", name]);
        }
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: dir.to_string_lossy().into_owned(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
            window.focus(&shell.root_focus, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("o");
        cx.run_until_parked();
        assert!(cx.debug_bounds("factory-overview").is_some());
        assert!(cx.debug_bounds("overview-restore-1").is_some());
        // The second row is the first version.
        cx.simulate_keystrokes("2");
        cx.run_until_parked();
        let (text, unsaved) = shell.update(cx, |shell, _| {
            let found = shell.factory();
            found.map_or_else(Default::default, |found| {
                (found.draft.text().to_string(), found.draft.unsaved())
            })
        });
        assert_eq!((text, unsaved), (line("first"), true));
        assert!(cx.debug_bounds("factory-overview").is_none());
        let kept = std::fs::read_to_string(dir.join(FILE_NAME));
        assert_eq!(
            kept.ok(),
            Some(line("second")),
            "the file is not written over"
        );
        cx.simulate_keystrokes("o");
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert!(cx.debug_bounds("factory-overview").is_none());
        assert_eq!(screen(&shell, cx), Screen::Factory);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_step_is_renamed_and_saved_in_the_blueprint(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        let dir = desk_home("rename-step");
        let text = "version: 1\nname: ship\ntrigger:\n  type: prompt\nsteps:\n  - id: build\n    block: agent.coding\n    output: draft-pr\n  - id: tests\n    block: gate.ci\nlayout:\n  build: [40, 8]\n";
        assert!(factory_file::write(&dir, text).is_ok());
        shell.update_in(cx, |shell, window, cx| {
            shell.state.desk.place = Some("o/r".into());
            shell.factories.insert(
                "o/r".into(),
                Factory {
                    dir: dir.clone(),
                    draft: Draft::open(Some(text.into())),
                    folded: false,
                    flow: Default::default(),
                    drawn: Default::default(),
                    aim: None,
                    hovered: Default::default(),
                    pan: Default::default(),
                    zoom: Default::default(),
                    file: Default::default(),
                    page: Default::default(),
                    committed: None,
                    tally: (0, Some(0)),
                    facts: Default::default(),
                    shown: Default::default(),
                    scopes: false,
                    over: None,
                },
            );
            shell.screen = Screen::Factory;
            shell.act_on_factory(factory::Act::Pick(Place::Step("build".into())), cx);
            window.focus(&shell.root_focus, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        // A block appended meanwhile takes the pick, and with it the editor.
        shell.update(cx, |shell, cx| {
            assert!(shell.renaming.is_some());
            shell.set_field(Field::Rename, "gone".into(), cx);
            let new = spiral_core::factory_line::canvas::New::Block("agent.review");
            shell.act_on_factory(factory::Act::Append(new), cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.renaming.is_none() && shell.field.is_none());
        });
        // ⏎ now opens the new step's own id; the typed words are gone.
        cx.simulate_keystrokes("enter enter");
        shell.update(cx, |shell, cx| {
            let line = shell.factory().map(|line| line.draft.text().to_string());
            assert!(line.is_some_and(|text| !text.contains("gone") && text.contains("id: build")));
            shell.act_on_factory(factory::Act::Pick(Place::Step("build".into())), cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        shell.update(cx, |shell, cx| {
            // A taken id is refused, and the editor keeps the words.
            shell.set_field(Field::Rename, "tests".into(), cx);
            shell.commit_rename(cx);
            assert!(shell
                .renaming
                .as_ref()
                .is_some_and(|name| name.error.is_some()));
            shell.set_field(Field::Rename, "write".into(), cx);
            shell.commit_rename(cx);
            assert!(shell.renaming.is_none());
            shell.save_factory(cx);
            let said = shell.toast.as_ref().map(|toast| toast.0.clone());
            assert_eq!(said.as_deref(), Some("Blueprint saved"));
        });
        let saved = factory_file::read(&dir).ok().flatten().unwrap_or_default();
        assert!(saved.contains("- id: write\n"), "{saved}");
        assert!(saved.contains("write: [40, 8]"), "{saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    #[test]
    fn a_feed_turns_stale_after_the_window_not_after_hours_of_quiet() {
        // Issue #3951: healthy means fresh within the feed's window, not
        // "the store opened". A store hours or days old is not one, and
        // an empty one has nothing to be stale.
        assert!(super::feed_is_fresh(Some(59)));
        assert!(!super::feed_is_fresh(Some(
            super::core_desk::FEED_STALE_SECONDS + 1
        )));
        assert!(!super::feed_is_fresh(Some(9_519)));
        assert!(super::feed_is_fresh(None));
    }

    // The desk actions' waits (issue #3943): the actions used to hand the
    // executor a task and drop it — gpui cancels a dropped task at once, so
    // nothing ever landed: flags stuck and the result never showed. These
    // wait for each action's own result, over a fake GitHub client and the
    // issue agent's folder sandboxed in the test's own temporary folder, so
    // CI runs them without `gh` (labels) or the machine's real folder.

    use spiral_exec::github::{FakeGitHub, GitHub};

    /// The issue agent's own folder, sandboxed: the registry and the queue
    /// the desk facts read are written here, never to the machine's folder.
    fn desk_home(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spiral-desk-3943-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let created = std::fs::create_dir_all(dir.join("state"));
        assert!(
            created.is_ok(),
            "the sandboxed agent folder {dir:?}: {created:?}"
        );
        dir
    }

    /// The run registry entry the facts read: run `pid` on `o/r#<issue>`.
    fn register(dir: &std::path::Path, run: &str, pid: u32, issue: u64) {
        let entry = json!({"repo": "no-such-owner/r", "issue": issue, "pid": pid,
                           "wall_start": 0.0, "log": "/dev/null"});
        let written = std::fs::write(
            dir.join("state/run_registry.json"),
            spiral_core::serde_json::to_vec(&json!({run: entry})).unwrap(),
        );
        assert!(written.is_ok(), "the run registry of {dir:?}: {written:?}");
    }

    /// A process in its own group whose words carry the issue's prefix; the
    /// run the desk's own stop reads alive and ends. It dies only when the
    /// stop ends its group — like desk.rs's own stop test starts it.
    fn desk_victim(item: &str) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 60 & wait", item])
            .process_group(0)
            .spawn()
            .expect("the run's process for the stop test")
    }

    fn the_facts(dir: &std::path::Path) -> desk::DeskFacts {
        super::desk::read_facts_from(dir).expect("the sandboxed desk facts")
    }

    #[gpui::test]
    fn the_second_stop_click_ends_the_run_and_says_so(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let dir = desk_home("stop");
        let mut child = desk_victim("issue-3-1");
        register(&dir, "7", child.id(), 3);
        let item = item(3);
        shell.update(cx, |shell, cx| {
            shell.facts = the_facts(&dir);
            shell.desk_gh = Some(|| Box::new(FakeGitHub::default()) as Box<dyn GitHub + Send>);
            shell.desk_dir = Some(dir.clone());
            shell.state.selected = Some(item.clone());
            shell.stop(cx);
        });
        // The first click arms: its words are said, and nothing is sent.
        shell.read_with(cx, |shell, _| {
            assert!(
                matches!(shell.stop_armed, Some((7, 3, _))),
                "the second click is still expected"
            );
            let (ok, text, _) = shell.notice.as_ref().expect("the stop's words");
            assert!(*ok && text.contains("stop again"), "{text}");
        });
        // The second click sends the stop and waits for its result: the
        // process is gone, the wait is taken off the button, and the run's
        // outcome is said for good.
        shell.update(cx, |shell, cx| shell.stop(cx));
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.pending.is_empty(), "the stop is over");
            let (ok, text, _) = shell.notice.as_ref().expect("the run's outcome");
            assert!(
                *ok && text.contains("Stopped run 7 on no-such-owner/r#3"),
                "{text}"
            );
        });
        let ended = child.wait();
        assert!(ended.is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn run_next_moves_the_item_to_the_front_and_says_so(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        // Two in the queue: the issue is second, so the click on the row is
        // "Run next", and the front of the queue is written once.
        let dir = desk_home("front");
        // A run on the OTHER queued issue, so the issue itself is free:
        // the queue read is what makes its click a run-next.
        register(&dir, "7", 4242, 9);
        let queue = vec![
            json!({"repo": "no-such-owner/r", "num": 9}),
            json!({"repo": "no-such-owner/r", "num": 3}),
        ];
        let written = std::fs::write(
            dir.join("state/queue.json"),
            spiral_core::serde_json::to_vec(&queue).unwrap(),
        );
        assert!(written.is_ok(), "the queue of {dir:?}: {written:?}");
        let item = item(3);
        shell.update(cx, |shell, cx| {
            shell.facts = the_facts(&dir);
            shell.desk_dir = Some(dir.clone());
            shell.state.selected = Some(item.clone());
            shell.assign(cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.pending.is_empty(), "the run-next is over");
            let (ok, text, _) = shell.notice.as_ref().expect("the run-next's outcome");
            assert!(
                *ok && text.contains("no-such-owner/r#3 runs next"),
                "{text}"
            );
        });
        let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(dir.join("state/control"))
            .expect("the control folder")
            .map(|file| file.expect("a control file").path())
            .collect();
        assert_eq!(paths.len(), 1, "one control file");
        let op: spiral_core::serde_json::Value =
            spiral_core::serde_json::from_slice(&std::fs::read(paths.pop().unwrap()).unwrap())
                .unwrap();
        assert_eq!(
            op,
            json!({"op": "front", "repo": "no-such-owner/r", "num": 3}),
            "the item stands at the queue's front"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn assign_puts_the_ready_label_and_says_so(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let item = item(3);
        // No queue and no run the facts know: the click is "+ Assign", and
        // the label is put on the fake GitHub, not the machine's.
        shell.update(cx, |shell, cx| {
            shell.desk_gh = Some(|| Box::new(FakeGitHub::default()) as Box<dyn GitHub + Send>);
            shell.state.selected = Some(item.clone());
            shell.assign(cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.pending.is_empty(), "the assignment is over");
            let (ok, text, _) = shell.notice.as_ref().expect("the assignment's outcome");
            assert!(*ok && text.contains("labelled agent-ready"), "{text}");
        });
    }

    #[gpui::test]
    fn the_conversation_pane_arrives_when_its_read_is_over(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = window(cx);
        // The item the pane is over: no log the machine knows, so the read
        // answers "there is none" — the wait is what must end.
        shell.update(cx, |shell, cx| {
            shell.state.selected = Some(item(3));
            shell.toggle_pane(Pane::Conversation, cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(!shell.follow.reading, "the log read is over");
            assert!(shell.follow.read, "the log's answer arrived");
            let pane = shell.pane_view.as_ref().expect("the pane");
            assert_eq!(
                pane.blank,
                Blank::Said("No run log for this item"),
                "the pane is no longer saying it reads"
            );
        });
    }

    #[gpui::test]
    fn the_diff_pane_arrives_when_its_read_is_over(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = window(cx);
        // A run in the sandbox, whose worktree holds no git repo: the diff's
        // read answers with what happened (nothing to read there), and the
        // wait is what must end.
        let dir = desk_home("diff");
        let worktree = dir.join("worktree");
        let created = std::fs::create_dir_all(&worktree);
        assert!(created.is_ok(), "the empty worktree: {created:?}");
        register(&dir, "7", 4242, 3);
        // pid 4242 need not exist: the diff reads the worktree, not the run.
        shell.update(cx, |shell, cx| {
            shell.facts = the_facts(&dir);
            shell.state.selected = Some(item(3));
            shell.follow.item = Some(item(3));
            shell.follow.log.worktree = Some(worktree.to_string_lossy().into_owned());
            shell.toggle_pane(Pane::Diff, cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(!shell.review.reading, "the diff read is over");
            assert!(shell.review.read.is_some(), "the diff's answer arrived");
            assert!(shell.review.change.is_none(), "nothing changed in it");
            let pane = shell.pane_view.as_ref().expect("the pane");
            assert_eq!(
                pane.blank,
                Blank::Said("No worktree or pull request for this item"),
                "the pane is no longer saying it reads"
            );
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #5264: a failed read says so, keeps when the change was last
    /// confirmed, and is read again on request.
    #[gpui::test]
    fn a_failed_read_says_how_old_the_diff_is_and_can_be_retried(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, cx| {
            shell.state.selected = Some(item(3));
            shell.toggle_pane(Pane::Diff, cx);
        });
        cx.run_until_parked();
        let said = |shell: &Shell| {
            let pane = shell.pane_view.as_ref().expect("the pane");
            (pane.subtitle.clone(), pane.blank)
        };
        shell.update(cx, |shell, _| {
            shell.review.item = shell.desk_target();
            shell.review.read = Some(shell.now_secs());
            shell.review.confirmed = None;
            shell.review.change = None;
            shell.review.failed = true;
            shell.refresh_pane();
            assert_eq!(
                said(shell),
                (
                    "refresh failed".into(),
                    Blank::Said("The change could not be read")
                ),
                "a failure is not an empty result"
            );
            shell.review.change = Some(spiral_core::run_diff::Change::new(None, None, ""));
            shell.review.confirmed = Some(shell.now_secs().saturating_sub(180));
            shell.refresh_pane();
            let (words, _) = said(shell);
            assert!(
                words.ends_with("refresh failed · checked 3m ago"),
                "{words}"
            );
        });
        shell.update(cx, |shell, cx| {
            shell.retry_review(cx);
            assert!(shell.review.reading, "read again before it is due");
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| assert!(!shell.review.reading));
    }

    /// Issue #5252: a clicked notification reveals the window itself, not
    /// only the app.
    #[gpui::test]
    fn a_notification_brings_its_window_to_the_front(cx: &mut TestAppContext) {
        let (shell, cx) = window(cx);
        cx.deactivate_window();
        cx.run_until_parked();
        assert!(!cx.update(|window, _| window.is_window_active()));
        shell.update(cx, |shell, cx| {
            let payload = super::NotificationPayload {
                kind: "run_failed".into(),
                item: item(3).to_string(),
                run: None,
                issue: Some(3),
                factory: "f".into(),
                span_id: "s".into(),
            };
            shell.apply_notification(payload, cx);
        });
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.is_window_active()));
        assert_eq!(target(&shell, cx), Some(3));
    }

    #[gpui::test]
    fn a_followed_diff_opens_at_the_file_written_last(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, cx| {
            shell.screen = Screen::Fleet;
            shell.state.selected = Some(item(3));
            shell.toggle_pane(Pane::Diff, cx);
            let diff =
                "diff --git a/a b/a\n@@ -0,0 +1 @@\n+a\ndiff --git a/b b/b\n@@ -0,0 +1 @@\n+b\n";
            let mut change = spiral_core::run_diff::Change::new(None, None, diff);
            change.latest = Some(1);
            shell.review.item = shell.desk_target();
            shell.review.change = Some(change);
            shell.review.read = Some(shell.now_secs());
            let follow = |shell: &Shell| shell.pane_view.as_ref().and_then(|view| view.follow);
            shell.refresh_pane();
            assert_eq!(follow(shell), None, "following is asked for");
            shell.toggle_follow(cx);
            assert_eq!(follow(shell), Some(1));
            assert_eq!(shell.pane_scroll.top(), 1, "the list opens at that file");
            shell.screen = Screen::Overview;
            shell.refresh_pane();
            assert_eq!(follow(shell), None, "leaving the screen stops it");
            shell.screen = Screen::Fleet;
            shell.refresh_pane();
            shell.toggle_follow(cx);
            assert_eq!(follow(shell), None);
            assert_eq!(shell.pane_scroll.top(), 1, "stopping keeps the place");
            if let Some(change) = &mut shell.review.change {
                change.latest = Some(0);
            }
            shell.toggle_follow(cx);
            assert_eq!(shell.pane_scroll.top(), 0, "starting goes to the file");
        });
    }

    #[gpui::test]
    fn a_fresh_read_of_a_diff_keeps_the_readers_place(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, cx| {
            shell.screen = Screen::Fleet;
            shell.state.selected = Some(item(3));
            shell.toggle_pane(Pane::Diff, cx);
            shell.review.item = shell.desk_target();
            shell.review.read = Some(shell.now_secs());
            let read = |shell: &mut Shell, files: &[&str]| {
                let diff: String = files
                    .iter()
                    .map(|f| format!("diff --git a/{f} b/{f}\n@@ -0,0 +1 @@\n+{f}\n"))
                    .collect();
                shell.review.change = Some(spiral_core::run_diff::Change::new(None, None, &diff));
                shell.review.revision += 1;
                shell.refresh_pane();
            };
            read(shell, &["b", "c", "d"]);
            shell.pane_scroll.scroll_to_line(1, Some(5));
            let place = (shell.pane_scroll.top(), shell.pane_scroll.into_top());
            read(shell, &["b", "c", "d"]);
            assert_eq!(
                (shell.pane_scroll.top(), shell.pane_scroll.into_top()),
                place
            );
            read(shell, &["a", "b", "c", "d"]);
            assert_eq!(shell.pane_scroll.top(), 2, "it stays on the same file");
            read(shell, &["a", "d"]);
            assert_eq!(
                shell.pane_scroll.top(),
                1,
                "its file left: the nearest card"
            );
        });
    }

    #[test]
    fn follow_ends_unless_a_live_worktree_named_a_latest_file() {
        use super::keeps_following;
        let mut change = spiral_core::run_diff::Change::new(None, None, "");
        let without = Ok(Some(change.clone()));
        change.latest = Some(0);
        let with = Ok(Some(change));
        assert!(keeps_following(true, &with));
        assert!(!keeps_following(false, &with), "the run ended");
        assert!(!keeps_following(true, &without), "a pull request's diff");
        assert!(!keeps_following(true, &Ok(None)));
        assert!(!keeps_following(true, &Err("gh failed".into())));
    }

    #[gpui::test]
    fn the_up_arrow_recalls_the_commands_the_terminal_ran(cx: &mut TestAppContext) {
        // Issue #3955: ↑ walks back through what ran, newest first, and
        // presses no command line when nothing has run yet.
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, _| {
            assert!(!shell.command_back(), "no history leaves ↑ to the output");
            shell.remember("id");
            shell.remember("ls");
            assert!(shell.command_back());
            assert_eq!(shell.command_line, "ls");
            assert!(shell.command_back());
            assert_eq!(shell.command_line, "id");
            assert!(shell.command_back(), "the oldest command repeats");
            assert_eq!(shell.command_line, "id");
        });
    }

    #[gpui::test]
    fn the_down_arrow_walks_forward_and_then_to_an_empty_line(cx: &mut TestAppContext) {
        // Issue #3955: ↓ steps to the newer command, then to the empty
        // line; with nothing recalled it stays with the output.
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, _| {
            assert!(!shell.command_forward());
            shell.remember("id");
            shell.remember("ls");
            shell.command_back();
            shell.command_back();
            assert_eq!(shell.command_line, "id");
            assert!(shell.command_forward());
            assert_eq!(shell.command_line, "ls");
            assert!(shell.command_forward(), "past the newest, the line empties");
            assert_eq!(shell.command_line, "");
            assert!(
                !shell.command_forward(),
                "nothing recalled: ↓ is the output's"
            );
        });
    }

    #[gpui::test]
    fn a_repeated_command_is_not_kept_twice_and_the_history_is_capped(cx: &mut TestAppContext) {
        // Issue #3955: the same command twice in a row is one entry, and
        // the list stops at HISTORY_LINES.
        let (shell, cx) = window(cx);
        shell.update(cx, |shell, _| {
            shell.remember("ls");
            shell.remember("ls");
            assert_eq!(shell.history.len(), 1);
            shell.remember("");
            assert_eq!(shell.history.len(), 1, "an empty line is not a command");
            for n in 0..(super::HISTORY_LINES + 5) {
                shell.remember(&format!("echo {n}"));
            }
            assert_eq!(shell.history.len(), super::HISTORY_LINES);
            assert_eq!(shell.history.last().map(String::as_str), Some("echo 104"));
        });
    }

    #[gpui::test]
    fn back_and_forward_walk_the_screens(cx: &mut TestAppContext) {
        use super::{Screen, ShellAction};
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let screen = |cx: &mut VisualTestContext| shell.update(cx, |shell, _| shell.screen);
        let first = screen(cx);
        shell.update_in(cx, |shell, window, cx| {
            shell.act(ShellAction::OpenFleet, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-alt-[");
        assert!(screen(cx) == first, "the back keys go back");
        cx.simulate_keystrokes("cmd-alt-]");
        assert!(screen(cx) == Screen::Overview, "the forward keys undo it");
        cx.simulate_keystrokes("backspace");
        assert!(screen(cx) == first, "Backspace outside a field goes back");
        cx.simulate_keystrokes("backspace");
        assert!(screen(cx) == first, "in the prompt it only erases");
    }

    /// Removing the current project gives back what was left in the next
    /// one, asks first when there is something to lose, and leaves no work
    /// item of it selected.
    #[gpui::test]
    fn removing_a_project_keeps_the_others_as_they_were(cx: &mut TestAppContext) {
        use super::{folders, ShellAction};
        use spiral_core::span::ItemRef;
        cx.update(gpui_component::init);
        let dir = std::env::temp_dir().join(format!("spiral-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in ["a", "b"] {
            assert!(std::fs::create_dir_all(dir.join(name)).is_ok());
            assert_eq!(
                folders::add(&dir.join("home"), &dir.join(name), &[]),
                Ok(())
            );
        }
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update_in(cx, |shell, window, cx| {
            shell.home = dir.join("home");
            let list = folders::added(&shell.home).unwrap_or_default();
            shell.state.desk.folders = folders::read(&list, &[]).found;
            shell.state.desk.folders_read = true;
            shell.state.desk.place = Some("b".into());
            shell.command_line = "left in b".into();
            assert!(shell.enter("a", false, cx));
            shell.command_line = "typed in a".into();
            let turn = shell.blocks.start("ls", None, 1);
            assert!(turn.is_some());
            shell.blocks.end(turn.unwrap_or_default(), Ok(()), 2);
            shell.state.selected = Some(ItemRef {
                owner: "o".into(),
                repo: "a".into(),
                issue: 1,
            });
            shell.act(ShellAction::RemoveProject("a".into()), window, cx);
            assert!(shell.state.desk.folders.contains_key("a"), "asked first");
            shell.act(ShellAction::RemoveProject("a".into()), window, cx);
            assert!(!shell.state.desk.folders.contains_key("a"));
            assert_eq!(shell.state.desk.place.as_deref(), Some("b"));
            assert_eq!(shell.command_line, "left in b");
            assert!(shell.blocks.is_empty(), "a's Terminal is not b's");
            assert_eq!(shell.state.selected, None);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_running_command_keeps_the_window_out_of_the_first_project(cx: &mut TestAppContext) {
        use super::folders::Folders;
        use spiral_core::projects::ProjectFolder;
        use spiral_core::span::ItemRef;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update(cx, |shell, cx| {
            let item = ItemRef {
                owner: "o".into(),
                repo: "a".into(),
                issue: 1,
            };
            shell.state.selected = Some(item.clone());
            shell.show_items();
            assert_eq!(shell.state.selected, Some(item), "not read yet");
            let folder = ProjectFolder {
                path: "/a".into(),
                ..Default::default()
            };
            let found = Folders {
                found: [("o/a".to_string(), folder)].into(),
                home: Some("o/a".into()),
            };
            let turn = shell.blocks.start("sleep 9", None, 1).unwrap_or_default();
            shell.take(found.clone());
            assert_eq!(shell.state.desk.place, None);
            assert!(!shell.enter("o/a", true, cx), "it would be lost");
            assert!(shell.blocks.running());
            shell.blocks.end(turn, Ok(()), 2);
            shell.take(found);
            assert_eq!(shell.state.desk.place.as_deref(), Some("o/a"));
            assert!(shell.blocks.is_empty(), "what ran elsewhere is gone");
        });
    }

    #[gpui::test]
    fn history_passes_over_what_cannot_open_and_a_held_key_stops(cx: &mut TestAppContext) {
        use super::{Screen, ShellAction};
        use gpui::{KeyDownEvent, Keystroke};
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.run_until_parked();
        shell.update_in(cx, |shell, window, cx| {
            // A factory left behind, and no project to open it in.
            shell.act(ShellAction::OpenFleet, window, cx);
            shell.note_screen();
            shell.behind = vec![Screen::Templates, Screen::Factory];
            shell.go(true, window, cx);
            assert!(shell.screen == Screen::Templates, "the factory is passed");
            shell.prompt = "a long prompt".into();
            shell.behind = vec![Screen::NewConversation];
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("backspace");
        let mut held = KeyDownEvent {
            keystroke: Keystroke::parse("backspace").unwrap_or_default(),
            is_held: true,
            prefer_character_input: false,
        };
        cx.simulate_event(held.clone());
        cx.simulate_event(held.clone());
        shell.update(cx, |shell, _| {
            assert!(shell.screen == Screen::NewConversation);
            assert_eq!(shell.prompt, "a long prompt", "held, it erases nothing");
        });
        held.is_held = false;
        cx.simulate_event(held);
        shell.update(cx, |shell, _| assert_eq!(shell.prompt, "a long promp"));
    }

    /// A template goes onto the project's canvas, and the project's line
    /// into the templates. Neither writes over anything.
    #[gpui::test]
    fn a_template_is_used_and_a_line_is_kept(cx: &mut TestAppContext) {
        use super::ShellAction;
        use spiral_core::factory_line::FILE_NAME;
        use spiral_core::projects::ProjectFolder;
        cx.update(gpui_component::init);
        let dir = std::env::temp_dir().join(format!("spiral-templates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(dir.join("work")).is_ok());
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let act = |act: ShellAction, cx: &mut VisualTestContext| {
            shell.update_in(cx, |shell, window, cx| {
                shell.home = dir.join("home");
                let folder = ProjectFolder {
                    path: dir.join("work").to_string_lossy().into_owned(),
                    ..Default::default()
                };
                shell.state.desk.folders.insert("o/a".into(), folder);
                shell.state.desk.folders_read = true;
                shell.act(act, window, cx);
                let name = shell
                    .factory()
                    .map(|line| line.draft.line().name().to_string());
                (name, shell.toast.take().map(|(title, _)| title))
            })
        };
        let said = act(ShellAction::KeepTemplate, cx).1;
        assert_eq!(said.as_deref(), Some("Open a project first"));
        let release = || ShellAction::UseTemplate(false, "shared/release".into());
        let said = act(release(), cx).1;
        assert_eq!(said.as_deref(), Some("Open a project first"));
        act(ShellAction::OpenFactory("o/a".into()), cx);
        act(ShellAction::OpenTemplates, cx);
        assert_eq!(screen(&shell, cx), Screen::Templates);
        let (name, said) = act(release(), cx);
        assert_eq!(name.as_deref(), Some("release"));
        assert_eq!(said.as_deref(), Some("The template is on the canvas"));
        assert_eq!(screen(&shell, cx), Screen::Factory);
        assert!(!dir.join("work").join(FILE_NAME).exists());
        let said = act(ShellAction::KeepTemplate, cx).1;
        assert_eq!(said.as_deref(), Some("Kept as “release”"));
        let said = act(ShellAction::KeepTemplate, cx).1;
        assert_eq!(
            said.as_deref(),
            Some("You have a template “release” already")
        );
        act(ShellAction::UseTemplate(false, "shared/blank".into()), cx);
        let (name, _) = act(ShellAction::UseTemplate(true, "release".into()), cx);
        assert_eq!(name.as_deref(), Some("release"));
        cx.simulate_keystrokes("cmd-z");
        shell.update(cx, |shell, _| {
            let name = shell
                .factory()
                .map(|line| line.draft.line().name().to_string());
            assert_eq!(name.as_deref(), Some("blank"));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A wire taken by its port goes to the card it is dropped or clicked on,
    /// a refused one says why, and the keys do the same.
    #[gpui::test]
    fn a_wire_is_drawn_by_mouse_and_keys(cx: &mut TestAppContext) {
        use spiral_core::factory_line::canvas::Place;
        use spiral_core::projects::ProjectFolder;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: "/no/such/folder".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
            choose_standard(shell);
            let pick = super::factory::Act::Pick(Place::Step("build".into()));
            shell.act_on_factory(pick, cx);
        });
        cx.run_until_parked();
        let text = |cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory().map(|line| line.draft.text().to_string());
                line.unwrap_or_default()
            })
        };
        let first = text(cx);
        // `w` takes the picked card's port in hand, the arrows choose a card.
        cx.simulate_keystrokes("w");
        shell.update(cx, |shell, _| {
            assert!(shell
                .factory()
                .is_some_and(|line| line.draft.armed.is_some()));
        });
        cx.simulate_keystrokes("escape");
        assert_eq!(text(cx), first);
        // With a wire in hand, backspace and delete act on it, never the card.
        let held = |cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory().map(|line| line.draft.line().clone());
                line.is_some_and(|line| line.step("build").is_some())
            })
        };
        for key in ["backspace", "delete"] {
            cx.simulate_keystrokes("w");
            cx.simulate_keystrokes(key);
            assert!(held(cx), "{key} took the card out");
        }
        cx.simulate_keystrokes("escape");
        let first = text(cx);
        // By mouse: the port, then a card.
        let port = cx.debug_bounds("port-build.made-next");
        assert!(port.is_some(), "the card has its port");
        if let Some(port) = port {
            cx.simulate_click(port.center(), Modifiers::default());
        }
        cx.run_until_parked();
        shell.update(cx, |shell, cx| {
            assert!(shell
                .factory()
                .is_some_and(|line| line.draft.armed.is_some()));
            let trigger = super::factory::Act::Pick(Place::Trigger);
            shell.act_on_factory(trigger, cx);
            let said = shell.toast.as_ref().map(|(title, _)| title.clone());
            assert!(said.is_some_and(|said| said.contains("trigger")));
        });
        assert_eq!(text(cx), first);
    }

    /// A window on a small line of its own: one agent, one Slack block.
    fn canvas_on<'a>(
        dir: &std::path::Path,
        cx: &'a mut TestAppContext,
    ) -> (gpui::Entity<Shell>, &'a mut VisualTestContext) {
        use spiral_core::projects::ProjectFolder;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: dir.to_string_lossy().into_owned(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.state.desk.place = Some("o/a".into());
            shell.open_factory(window, cx);
        });
        cx.run_until_parked();
        (shell, cx)
    }

    const SMALL_LINE: &str = "version: 1\nname: ship\ntrigger:\n  type: prompt\nsteps:\n  - id: build\n    block: agent.coding\n  - id: tell\n    block: notify.slack\n    channel: \"#old\"\n    message: Done\n";

    fn middle(cx: &mut VisualTestContext, part: &'static str) -> gpui::Point<gpui::Pixels> {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(part);
        assert!(bounds.is_some(), "{part} is not drawn");
        bounds.map(|bounds| bounds.center()).unwrap_or_default()
    }

    fn clicks(cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>, times: usize) {
        for click_count in 1..=times {
            cx.simulate_event(gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position: at,
                click_count,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position: at,
                click_count,
                ..Default::default()
            });
            cx.run_until_parked();
        }
    }

    fn slack_field(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext, name: &str) -> String {
        shell.update(cx, |shell, _| {
            let line = shell.factory().map(|line| line.draft.line().clone());
            let step = line.as_ref().and_then(|line| line.step("tell"));
            step.and_then(|step| step.text(name))
                .unwrap_or_default()
                .to_string()
        })
    }

    #[gpui::test]
    fn a_slack_block_is_set_by_double_click_and_kept_over_a_restart(cx: &mut TestAppContext) {
        let dir = desk_home("slack-settings");
        assert!(factory_file::write(&dir, SMALL_LINE).is_ok());
        let (shell, window) = canvas_on(&dir, cx);
        let card = middle(window, "card-tell");
        clicks(window, card, 2);
        assert!(window.debug_bounds("factory-settings").is_some());
        // The keys are on the channel; a needed field cannot be emptied.
        window.simulate_keystrokes("cmd-backspace enter");
        let error = shell.read_with(window, |shell, _| {
            shell.settings.as_ref().and_then(|open| open.error.clone())
        });
        assert_eq!(error.as_deref(), Some("`channel` is needed."));
        window.simulate_keystrokes("cmd-s");
        assert_eq!(
            factory_file::read(&dir).ok().flatten().as_deref(),
            Some(SMALL_LINE)
        );
        window.simulate_input("#shipped");
        window.simulate_keystrokes("tab cmd-backspace");
        window.simulate_input("It is out");
        // ⌘S takes what is typed with it.
        window.simulate_keystrokes("cmd-s");
        assert_eq!(slack_field(&shell, window, "channel"), "#shipped");
        let saved = factory_file::read(&dir).ok().flatten().unwrap_or_default();
        assert!(
            saved.contains("#shipped") && saved.contains("It is out"),
            "{saved}"
        );
        window.simulate_keystrokes("escape escape");
        let open = shell.read_with(window, |shell, _| shell.settings.is_some());
        assert!(!open);
        // Another window on the same folder is the app after a restart.
        let (again, window) = canvas_on(&dir, cx);
        assert_eq!(slack_field(&again, window, "channel"), "#shipped");
        assert_eq!(slack_field(&again, window, "message"), "It is out");
        let card = middle(window, "card-tell");
        clicks(window, card, 1);
        window.simulate_keystrokes("i");
        let shown = again.update(window, |shell, _| {
            let view = shell.settings_view("o/a");
            let fields = view.map(|view| view.fields).unwrap_or_default();
            fields
                .into_iter()
                .map(|field| field.line.text)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            shown.get(..2),
            Some(&["#shipped".to_string(), "It is out".into()][..])
        );
        // A card with nothing to set says where it is set.
        let trigger = middle(window, "card-trigger.card");
        clicks(window, trigger, 2);
        let none = again.read_with(window, |shell, _| {
            shell.settings_view("o/a").and_then(|view| view.none)
        });
        assert_eq!(none.as_deref(), Some("The trigger is set in the file."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether a port's name is drawn.
    fn port_named(
        cx: &mut VisualTestContext,
        card: &str,
        out: &str,
    ) -> Option<gpui::Bounds<gpui::Pixels>> {
        cx.run_until_parked();
        cx.debug_bounds(format!("port-label-{card}-{out}").leak())
    }

    /// Ports are named only while they, or their card, are picked or pointed
    /// at (matrix row W73).
    #[gpui::test]
    fn a_port_is_named_only_while_picked_or_pointed_at(cx: &mut TestAppContext) {
        let dir = desk_home("port-names");
        let (shell, cx) = canvas_on(&dir, cx);
        shell.update(cx, |shell, cx| {
            choose_standard(shell);
            // The file's panel out of the way of the drag.
            if let Some(line) = shell.factory() {
                line.folded = true;
            }
            cx.notify();
        });
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        // Any card dragged: the cards stand where they are put from then on.
        let from = middle(cx, "card-build");
        let to = from + gpui::point(gpui::px(20.0), gpui::px(400.0));
        cx.simulate_mouse_down(from, left, none);
        cx.simulate_mouse_move(from + gpui::point(gpui::px(3.0), gpui::px(3.0)), left, none);
        cx.simulate_mouse_move(to, left, none);
        cx.simulate_mouse_up(to, left, none);
        let picked = |cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                shell.factory().and_then(|line| line.draft.picked.clone())
            })
        };
        assert!(picked(cx).is_some(), "the card moved is picked");
        let condition = shell.update(cx, |shell, _| {
            let line = shell.factory()?;
            let canvas = spiral_core::factory_line::canvas::canvas(line.draft.line());
            assert!(canvas.cards.iter().any(|card| card.at.is_some()));
            let card = canvas
                .cards
                .iter()
                .find(|card| card.title == "Changes requested?");
            card.map(|card| card.place.key())
        });
        let condition = condition.unwrap_or_default();
        let card: &'static str = format!("card-{condition}").leak();
        // A press on the empty ground lets the picked card go.
        let top = cx.debug_bounds("card-trigger.card").map(|card| card.origin);
        let ground = top.unwrap_or_default() + gpui::point(gpui::px(20.0), gpui::px(-8.0));
        cx.simulate_mouse_move(ground, None, none);
        cx.simulate_click(ground, none);
        cx.run_until_parked();
        assert_eq!(picked(cx), None);
        for out in ["yes", "no"] {
            assert_eq!(port_named(cx, &condition, out), None, "{out}");
        }
        // Pointed at, the card names them; left, it does not.
        let at = middle(cx, card);
        cx.simulate_mouse_move(at, None, none);
        for out in ["yes", "no"] {
            assert!(port_named(cx, &condition, out).is_some(), "{out}");
        }
        cx.simulate_mouse_move(ground, None, none);
        assert_eq!(port_named(cx, &condition, "yes"), None);
        // One port pointed at names that one.
        let port = middle(cx, format!("port-{condition}-yes").leak());
        let beyond = port + gpui::point(gpui::px(5.0), gpui::px(0.0));
        cx.simulate_mouse_move(beyond, None, none);
        assert!(port_named(cx, &condition, "yes").is_some());
        assert_eq!(port_named(cx, &condition, "no"), None);
        cx.simulate_mouse_move(ground, None, none);
        // Picked, the names stay once the pointer has left.
        let at = middle(cx, card);
        cx.simulate_mouse_move(at, None, none);
        cx.simulate_click(at, none);
        cx.simulate_mouse_move(ground, None, none);
        assert!(picked(cx).is_some());
        assert!(port_named(cx, &condition, "no").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn the_names_of_a_switchs_ports_do_not_cover_each_other(cx: &mut TestAppContext) {
        use spiral_core::factory_line::canvas::Place;
        // Both ways to one card, which the person has moved.
        const LINE: &str = "version: 1\nname: ship\ntrigger:\n  type: prompt\nsteps:\n  - id: size\n    block: flow.switch\n    value: build.size\n    cases: {approved: done}\n    otherwise: done\nlayout:\n  size: [240, 40]\n";
        let dir = desk_home("switch-names");
        assert!(factory_file::write(&dir, LINE).is_ok());
        let (shell, cx) = canvas_on(&dir, cx);
        for zoom in ["cmd-0", "cmd-- cmd--"] {
            cx.simulate_keystrokes(zoom);
            shell.update(cx, |shell, cx| {
                let pick = super::factory::Act::Pick(Place::Step("size".into()));
                shell.act_on_factory(pick, cx);
            });
            let names: Vec<_> = ["approved", "otherwise", "on error"]
                .into_iter()
                .filter_map(|out| port_named(cx, "size", out))
                .collect();
            assert_eq!(names.len(), 3, "{names:?}");
            for name in &names {
                assert!(name.size.height >= gpui::px(12.0), "{zoom}: {names:?}");
            }
            for (at, one) in names.iter().enumerate() {
                for other in &names[at + 1..] {
                    assert!(
                        one.bottom() <= other.top() || other.bottom() <= one.top(),
                        "{zoom}: {names:?}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The names and the rename box lie over the cards and under what covers
    /// the canvas (PR 6405's review).
    #[gpui::test]
    fn what_covers_the_canvas_covers_a_cards_rename_box(cx: &mut TestAppContext) {
        // A card just above the file's panel: its box falls under it.
        const LINE: &str = "version: 1\nname: ship\ntrigger:\n  type: prompt\nsteps:\n  - id: build\n    block: agent.coding\nlayout:\n  build: [500, 400]\n";
        let dir = desk_home("covered-box");
        assert!(factory_file::write(&dir, LINE).is_ok());
        let (shell, cx) = canvas_on(&dir, cx);
        shell.update(cx, |shell, cx| {
            let place = spiral_core::factory_line::canvas::Place::Step("build".into());
            shell.act_on_factory(super::factory::Act::Pick(place), cx);
        });
        let start = middle(cx, "rename-start");
        let panel = cx.debug_bounds("factory-yaml-panel");
        assert!(
            panel.is_some_and(|panel| panel.contains(&start)),
            "{panel:?} {start:?}"
        );
        clicks(cx, start, 1);
        assert!(shell.read_with(cx, |shell, _| shell.renaming.is_none()));
        // With the panel folded away, the box is there to be used.
        shell.update(cx, |shell, cx| {
            if let Some(line) = shell.factory() {
                line.folded = true;
            }
            cx.notify();
        });
        let start = middle(cx, "rename-start");
        clicks(cx, start, 1);
        assert!(shell.read_with(cx, |shell, _| shell.renaming.is_some()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn empty_ground_leaves_open_settings_and_their_card(cx: &mut TestAppContext) {
        let dir = desk_home("ground-settings");
        assert!(factory_file::write(&dir, SMALL_LINE).is_ok());
        let (shell, cx) = canvas_on(&dir, cx);
        let card = middle(cx, "card-tell");
        clicks(cx, card, 2);
        let trigger = cx.debug_bounds("card-trigger.card").map(|card| card.origin);
        let ground = trigger.unwrap_or_default() + gpui::point(gpui::px(20.0), gpui::px(-8.0));
        clicks(cx, ground, 1);
        shell.update(cx, |shell, _| {
            assert!(shell.settings.is_some() && shell.field.is_some());
            assert!(shell
                .factory()
                .is_some_and(|line| line.draft.picked.is_some()));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `deferred` paints after the whole window, over the palette and the
    /// menus, and is cut off by nothing.
    #[test]
    fn the_canvas_defers_no_painting() {
        assert!(!include_str!("screens/factory.rs").contains("deferred("));
    }

    #[gpui::test]
    fn the_canvas_zooms_and_a_card_still_lands_where_it_is_let_go(cx: &mut TestAppContext) {
        let dir = desk_home("canvas-zoom");
        assert!(factory_file::write(&dir, SMALL_LINE).is_ok());
        let (shell, cx) = canvas_on(&dir, cx);
        let width = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.debug_bounds("card-build")
                .map(|card| f32::from(card.size.width))
        };
        assert_eq!(width(cx), Some(205.0));
        cx.simulate_keystrokes("cmd-=");
        assert_eq!(width(cx), Some(256.0));
        cx.simulate_keystrokes("cmd-- cmd--");
        assert_eq!(width(cx), Some(184.5));
        cx.simulate_keystrokes("cmd-0");
        assert_eq!(width(cx), Some(205.0));
        // The buttons do the same, and stop at the largest.
        for _ in 0..12 {
            let larger = middle(cx, "factory-zoom-in");
            clicks(cx, larger, 1);
        }
        assert_eq!(width(cx), Some(410.0));
        for _ in 0..3 {
            let smaller = middle(cx, "factory-zoom-out");
            clicks(cx, smaller, 1);
        }
        assert_eq!(width(cx), Some(256.0));
        // Held where its title is and let go 100 right, 200 down.
        let from = middle(cx, "card-build");
        let to = from + gpui::point(gpui::px(100.0), gpui::px(200.0));
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_down(from, left, none);
        cx.simulate_mouse_move(from + gpui::point(gpui::px(3.0), gpui::px(3.0)), left, none);
        cx.simulate_mouse_move(to, left, none);
        cx.simulate_mouse_up(to, left, none);
        let now = middle(cx, "card-build");
        let off = now - to;
        assert!(
            f32::from(off.x).abs() < 5.0 && f32::from(off.y).abs() < 5.0,
            "{off:?}"
        );
        let at = shell.update(cx, |shell, _| {
            let line = shell.factory()?;
            let canvas = spiral_core::factory_line::canvas::canvas(line.draft.line());
            let card = canvas
                .cards
                .iter()
                .find(|card| card.title.contains("oding"));
            card.and_then(|card| card.at)
        });
        assert!(at.is_some(), "the place is in the line");
        cx.simulate_keystrokes("cmd-0");
        assert_eq!(width(cx), Some(205.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_card_lands_where_it_is_let_go_with_the_app_zoomed(cx: &mut TestAppContext) {
        let dir = desk_home("app-zoom");
        assert!(factory_file::write(&dir, SMALL_LINE).is_ok());
        let home = dir.join("spiral-home");
        assert_eq!(
            spiral_gpui::look::change(&home, |look| look.zoom = 125),
            Ok(())
        );
        let (_, cx) = canvas_on(&dir, cx);
        let from = middle(cx, "card-build");
        let to = from + gpui::point(gpui::px(100.0), gpui::px(150.0));
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_down(from, left, none);
        cx.simulate_mouse_move(from + gpui::point(gpui::px(3.0), gpui::px(3.0)), left, none);
        cx.simulate_mouse_move(to, left, none);
        cx.simulate_mouse_up(to, left, none);
        let off = middle(cx, "card-build") - to;
        assert!(
            f32::from(off.x).abs() < 7.0 && f32::from(off.y).abs() < 7.0,
            "{off:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn space_and_a_drag_move_the_view_and_no_card(cx: &mut TestAppContext) {
        let dir = desk_home("canvas-pan");
        assert!(factory_file::write(&dir, SMALL_LINE).is_ok());
        let (shell, cx) = canvas_on(&dir, cx);
        cx.simulate_keystrokes("cmd-= cmd-= cmd-= cmd-= cmd-=");
        let offset = |cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let at = shell.factory().map(|line| line.flow.offset());
                at.map(|at| (f32::from(at.x), f32::from(at.y)))
                    .unwrap_or_default()
            })
        };
        let start = offset(cx);
        cx.simulate_keystrokes("space");
        let from = middle(cx, "factory-hand");
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        let to = from - gpui::point(gpui::px(120.0), gpui::px(0.0));
        cx.simulate_mouse_down(from, left, none);
        cx.simulate_mouse_move(from, left, none);
        cx.simulate_mouse_move(to, left, none);
        cx.simulate_mouse_up(to, left, none);
        cx.run_until_parked();
        let dragged = offset(cx);
        assert_eq!(dragged.0, start.0 - 120.0, "{start:?} {dragged:?}");
        let space = gpui::Keystroke::parse("space").unwrap_or_default();
        cx.simulate_event(gpui::KeyUpEvent { keystroke: space });
        cx.run_until_parked();
        assert!(!shell.read_with(cx, |shell, _| shell.hand));
        assert!(cx.debug_bounds("factory-hand").is_none());
        // The arrows are the keys' way.
        cx.simulate_keystrokes("left");
        assert_eq!(offset(cx).0, (dragged.0 + 80.0).min(0.0));
        let unsaved = shell.update(cx, |shell, _| {
            shell.factory().map(|line| line.draft.unsaved())
        });
        assert_eq!(unsaved, Some(false), "moving the view changes no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real drag from the palette onto the canvas, then the keys, then the
    /// file: what the canvas shows is what the project's folder gets.
    #[gpui::test]
    fn a_block_dragged_onto_the_canvas_is_in_the_saved_file(cx: &mut TestAppContext) {
        use spiral_core::factory_line::{canvas::Place, FILE_NAME};
        use spiral_core::projects::ProjectFolder;
        cx.update(gpui_component::init);
        let dir = std::env::temp_dir().join(format!("spiral-canvas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        // The window looks for the projects' folders itself, and knows
        // nothing of this one, so it is put back every time.
        let open = |cx: &mut VisualTestContext| {
            shell.update_in(cx, |shell, window, cx| {
                let folder = ProjectFolder {
                    path: dir.to_string_lossy().into_owned(),
                    ..Default::default()
                };
                shell.state.desk.folders.insert("o/a".into(), folder);
                shell.state.desk.folders_read = true;
                shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
                choose_standard(shell);
            });
            cx.run_until_parked();
        };
        open(cx);
        assert_eq!(screen(&shell, cx), Screen::Factory);
        let steps = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory().map(|line| line.draft.line().clone());
                let steps = line.map(|line| line.steps).unwrap_or_default();
                steps.into_iter().map(|step| step.id).collect::<Vec<_>>()
            })
        };
        let first = steps(&shell, cx);
        assert_eq!(first.first().map(String::as_str), Some("build"));
        // A block of the palette onto "Review agent". Which one stands there
        // is the test's font's to say.
        let at = |x: f32, y: f32| gpui::point(gpui::px(x), gpui::px(y));
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_down(at(340.0, 618.0), left, none);
        for to in [at(400.0, 500.0), at(1310.0, 230.0), at(1312.0, 232.0)] {
            cx.simulate_mouse_move(to, left, none);
        }
        cx.simulate_mouse_up(at(1312.0, 232.0), left, none);
        cx.run_until_parked();
        let dropped = steps(&shell, cx);
        assert_eq!(dropped.len(), first.len() + 1);
        assert_eq!([&dropped[0], &dropped[2]], ["build", "review-draft"]);
        let new = dropped[1].as_str();
        // The new card is the picked one, so one key takes it out again.
        cx.simulate_keystrokes("backspace");
        assert_eq!(steps(&shell, cx), first);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(steps(&shell, cx), dropped);
        // Another screen for a while loses nothing.
        cx.simulate_keystrokes("cmd-2");
        open(cx);
        assert_eq!(steps(&shell, cx), dropped);
        assert!(!dir.join(FILE_NAME).exists(), "nothing is written unasked");
        cx.simulate_keystrokes("cmd-s");
        let said = shell.read_with(cx, |shell, _| shell.toast.clone());
        let said = said.map(|(title, _)| title);
        assert_eq!(said.as_deref(), Some("Blueprint saved"));
        let saved = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap_or_default();
        let read = spiral_core::factory_line::parse(&saved);
        assert!(read.is_ok_and(|line| line.step(new).is_some()));
        // Someone changes the file: the canvas follows it.
        shell.update(cx, |shell, cx| {
            let pick = super::factory::Act::Pick(Place::Step(new.into()));
            shell.act_on_factory(pick, cx);
        });
        let edited = saved.replace("id: release", "id: publish");
        assert!(std::fs::write(dir.join(FILE_NAME), edited).is_ok());
        cx.executor().advance_clock(super::FACTORY_EVERY * 2);
        cx.run_until_parked();
        assert!(steps(&shell, cx).contains(&"publish".to_string()));
        shell.update(cx, |shell, _| {
            let picked = shell.factory().and_then(|line| line.draft.picked.clone());
            assert_eq!(picked, Some(Place::Step(new.into())));
        });
        // Escape closes what was said, lets go of the card, then of the
        // screen.
        cx.simulate_keystrokes("escape");
        cx.simulate_keystrokes("escape");
        assert_eq!(screen(&shell, cx), Screen::Factory);
        cx.simulate_keystrokes("escape");
        assert_eq!(screen(&shell, cx), Screen::Terminal);
        // Away, the file changes; coming back reads it and follows it again.
        cx.simulate_keystrokes("cmd-2");
        cx.executor().advance_clock(super::FACTORY_EVERY * 2);
        cx.run_until_parked();
        let away = saved.replace("id: release", "id: ship-it");
        assert!(std::fs::write(dir.join(FILE_NAME), away).is_ok());
        let back = |place: &str, cx: &mut VisualTestContext| {
            shell.update_in(cx, |shell, window, cx| {
                let folder = ProjectFolder {
                    path: dir.to_string_lossy().into_owned(),
                    ..Default::default()
                };
                shell.state.desk.folders.insert(place.into(), folder);
                shell.state.desk.folders_read = true;
                shell.note_screen();
                shell.state.desk.place = Some(place.into());
                shell.behind = vec![Screen::Factory];
                shell.go(true, window, cx);
                assert!(shell.factory().is_some(), "{place} has its line");
            });
            cx.run_until_parked();
        };
        back("o/a", cx);
        assert_eq!(screen(&shell, cx), Screen::Factory);
        assert!(steps(&shell, cx).contains(&"ship-it".to_string()));
        // In another project, going back opens that project's line.
        cx.simulate_keystrokes("cmd-2");
        back("o/b", cx);
        assert_eq!(screen(&shell, cx), Screen::Factory);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A card dragged to an empty place stays there, in the file, and
    /// under the mouse as its picture showed.
    #[gpui::test]
    fn a_card_goes_where_it_is_let_go(cx: &mut TestAppContext) {
        use spiral_core::factory_line::{canvas, canvas::Place};
        use spiral_core::projects::ProjectFolder;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: "/no/such/folder".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
            choose_standard(shell);
        });
        cx.run_until_parked();
        let origin = shell.update(cx, |shell, _| {
            shell
                .factory()
                .map(|line| line.flow.bounds().origin)
                .unwrap_or_default()
        });
        let at = |x: f32, y: f32| origin + gpui::point(gpui::px(x), gpui::px(y));
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        // The second card in the file's order, centred in its row, held
        // where the drag began.
        cx.simulate_mouse_down(at(24.0 + 233.0 + 100.0, 60.0), left, none);
        for to in [at(361.0, 64.0), at(498.0, 298.0), at(500.0, 300.0)] {
            cx.simulate_mouse_move(to, left, none);
        }
        cx.simulate_mouse_up(at(500.0, 300.0), left, none);
        cx.run_until_parked();
        let spot = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory()?;
                let shown = canvas::canvas(line.draft.line());
                let moved: Vec<_> = shown
                    .cards
                    .iter()
                    .filter_map(|card| Some((card.place.clone(), card.at?)))
                    .collect();
                Some((moved, line.draft.text().to_string()))
            })
        };
        let (moved, text) = spot(&shell, cx).unwrap_or_default();
        let build = (Place::Step("build".into()), (372, 244));
        assert!(moved.contains(&build), "{moved:?}: {text}");
        assert!(moved.len() > 1, "the others are held: {text}");
        assert!(text.contains("layout:"), "{text}");
        // One key takes the move back.
        cx.simulate_keystrokes("cmd-z");
        assert!(spot(&shell, cx).is_some_and(|(moved, _)| moved.is_empty()));
    }

    /// Moving one card moves no other, whatever the window's size, and a
    /// shaky click moves none at all.
    #[gpui::test]
    fn the_other_cards_stay_where_they_are(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1800.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: "/no/such/folder".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
            choose_standard(shell);
        });
        cx.run_until_parked();
        let seen = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory()?;
                let drawn = line.drawn.borrow().clone();
                Some((
                    line.flow.bounds().origin,
                    drawn,
                    line.draft.text().to_string(),
                ))
            })
        };
        let (origin, before, text) = seen(&shell, cx).unwrap_or_default();
        let held = before.get("build").copied().unwrap_or_default();
        let at = |x: i64, y: i64| {
            origin + gpui::point(gpui::px(24.0 + x as f32), gpui::px(20.0 + y as f32))
        };
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        let drag = |from: (i64, i64), by: (i64, i64), cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(at(from.0, from.1), left, none);
            cx.simulate_mouse_move(at(from.0 + 3, from.1), left, none);
            let to = at(from.0 + by.0, from.1 + by.1);
            cx.simulate_mouse_move(to, left, none);
            cx.simulate_mouse_up(to, left, none);
            cx.run_until_parked();
        };
        let on_build = (held.0 + 100, held.1 + 30);
        drag(on_build, (5, 2), cx);
        assert_eq!(seen(&shell, cx).map(|seen| seen.2), Some(text), "no move");
        // To an empty place beside the last row.
        drag(on_build, (467, 264), cx);
        cx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(900.0)));
        cx.run_until_parked();
        let (_, after, text) = seen(&shell, cx).unwrap_or_default();
        for (card, was) in &before {
            if card != "build" {
                assert_eq!(after.get(card), Some(was), "{card} stayed: {text}");
            }
        }
        assert_eq!(
            after.get("build"),
            Some(&(held.0 + 464, held.1 + 264)),
            "{text}"
        );
        // The middle button pans the canvas, and lets go when released.
        let offset = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory();
                line.map(|line| line.flow.offset()).unwrap_or_default()
            })
        };
        let middle = Some(gpui::MouseButton::Middle);
        let was = offset(&shell, cx);
        cx.simulate_mouse_move(at(600, 200), middle, none);
        cx.simulate_mouse_move(at(600, 140), middle, none);
        cx.run_until_parked();
        assert_eq!(offset(&shell, cx).y, was.y - gpui::px(60.0));
        cx.simulate_mouse_move(at(600, 140), None, none);
        cx.simulate_mouse_move(at(600, 100), None, none);
        assert_eq!(offset(&shell, cx).y, was.y - gpui::px(60.0), "let go");
        cx.simulate_mouse_move(at(600, 100), middle, none);
        cx.simulate_mouse_move(at(600, 160), middle, none);
        cx.run_until_parked();
        assert_eq!(offset(&shell, cx).y, was.y, "and back");
        // A block added without a place stands below, and moves no other.
        shell.update(cx, |shell, cx| {
            let new = spiral_core::factory_line::canvas::New::Block("agent.review");
            shell.act_on_factory(super::factory::Act::Append(new), cx);
        });
        cx.run_until_parked();
        let (_, grown, _) = seen(&shell, cx).unwrap_or_default();
        for (card, was) in &after {
            assert_eq!(grown.get(card), Some(was), "{card} stayed");
        }
    }

    /// Matrix MI47: ⌃G asks for a line of the file and puts the caret there.
    #[gpui::test]
    fn go_to_line_puts_the_caret_on_the_line(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.bind_keys(spiral_gpui::menus::keys());
        });
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: "/no/such/folder".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
            choose_standard(shell);
            shell.act_on_factory(super::factory::Act::ShowFile, cx);
        });
        cx.run_until_parked();
        let caret = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory().map(|line| &line.draft);
                let at = line.map(|draft| super::writing::place_of(draft.text(), draft.caret.at));
                at.unwrap_or_default()
            })
        };
        cx.simulate_keystrokes("ctrl-g");
        cx.simulate_input("9999");
        shell.update(cx, |shell, cx| assert!(shell.palette_rows(cx).is_empty()));
        cx.simulate_keystrokes("escape ctrl-g");
        cx.simulate_input("3");
        cx.simulate_keystrokes("enter");
        assert_eq!(caret(&shell, cx), (2, 0));
        shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
    }

    /// The file's editor: the keys, the mouse, the Edit menu and the canvas
    /// all work on the one draft.
    #[gpui::test]
    fn what_is_typed_in_the_file_is_on_the_canvas(cx: &mut TestAppContext) {
        use spiral_core::factory_line::canvas::Place;
        use spiral_core::projects::ProjectFolder;
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.bind_keys(spiral_gpui::menus::keys());
        });
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: "/no/such/folder".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.act(super::ShellAction::OpenFactory("o/a".into()), window, cx);
            choose_standard(shell);
            shell.act_on_factory(super::factory::Act::ShowFile, cx);
        });
        cx.run_until_parked();
        let text = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.update(cx, |shell, _| {
                let line = shell.factory();
                line.map(|line| line.draft.text().to_string())
                    .unwrap_or_default()
            })
        };
        let start = text(&shell, cx);
        assert!(start.contains("  - id: merge\n"));
        // A step written by hand, at the end of the steps.
        shell.update(cx, |shell, cx| {
            let at = start.find("done:").unwrap_or_default();
            shell.act_on_factory(super::factory::Act::Point(at, false), cx);
        });
        cx.simulate_keystrokes("enter up");
        cx.simulate_input("  - id: soak");
        cx.simulate_keystrokes("enter tab");
        cx.simulate_input("block: flow.wait");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("for: 10m");
        let written = text(&shell, cx);
        assert!(written.contains("  - id: soak\n    block: flow.wait\n    for: 10m\n"));
        shell.update(cx, |shell, _| {
            let line = shell.factory().map(|line| &line.draft);
            assert!(line.is_some_and(|draft| draft.line().step("soak").is_some()));
        });
        // Select all, copy, erase, paste: the same file.
        cx.simulate_keystrokes("cmd-a cmd-c backspace");
        assert_eq!(text(&shell, cx), "");
        cx.simulate_keystrokes("cmd-v");
        assert_eq!(text(&shell, cx), written);
        cx.simulate_keystrokes("cmd-z cmd-z");
        assert_eq!(text(&shell, cx), written);
        // The mouse: a click in "version: 1", then a drag over one line.
        // The project's tabs stand over the file.
        let tabs = cx
            .debug_bounds("project-tabs")
            .map(|bounds| bounds.size.height);
        let tabs = tabs.unwrap_or_default();
        let at = |x: f32, y: f32| gpui::point(gpui::px(x), gpui::px(y) + tabs);
        let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes("cmd-up");
        cx.simulate_mouse_down(at(343.0, 212.0), left, none);
        cx.simulate_mouse_move(at(380.0, 230.0), left, none);
        cx.simulate_mouse_move(at(343.0, 230.0), left, none);
        cx.simulate_mouse_up(at(343.0, 230.0), left, none);
        shell.update(cx, |shell, _| {
            let line = shell
                .factory()
                .map(|line| line.draft.selected().to_string());
            assert_eq!(line.as_deref(), Some("version: 1\n"));
        });
        // Escape goes back to the canvas, with the step the caret was in.
        shell.update(cx, |shell, cx| {
            let at = written.find("for: 10m").unwrap_or_default();
            shell.act_on_factory(super::factory::Act::Point(at, false), cx);
        });
        cx.simulate_keystrokes("escape");
        assert_eq!(screen(&shell, cx), Screen::Factory);
        shell.update(cx, |shell, _| {
            let picked = shell.factory().and_then(|line| line.draft.picked.clone());
            assert_eq!(picked, Some(Place::Step("soak".into())));
        });
    }

    #[test]
    fn the_editor_scrolls_only_as_far_as_the_caret_needs() {
        let px = gpui::px;
        let at = |offset: f32, from: f32| super::shows(px(offset), from, from + 40.0, px(700.0));
        assert_eq!(at(0.0, 420.0), px(0.0), "in sight already");
        assert_eq!(at(-300.0, 420.0), px(-300.0), "in sight already");
        assert_eq!(at(0.0, 700.0), px(-40.0), "below");
        assert_eq!(at(-300.0, 120.0), px(-120.0), "above");
    }

    /// A Terminal with `count` finished commands, each with `rows` lines.
    fn ran(shell: &mut Shell, count: usize, rows: usize) {
        for n in 1..=count {
            let turn = shell.blocks.start(&format!("cmd{n}"), None, 0);
            assert!(turn.is_some());
            let turn = turn.unwrap_or_default();
            let lines: Vec<String> = (1..=rows).map(|row| format!("out{n}-{row}")).collect();
            shell.blocks.hear(turn, &lines, 0);
            shell.blocks.end(turn, Ok(()), 0);
            shell.remember(&format!("cmd{n}"));
        }
    }

    fn picked(
        shell: &gpui::Entity<Shell>,
        cx: &mut VisualTestContext,
    ) -> Option<std::ops::RangeInclusive<usize>> {
        shell.read_with(cx, |shell, _| {
            shell
                .blocks_view
                .as_ref()
                .and_then(|view| view.picked.clone())
        })
    }

    fn menu(cx: &mut VisualTestContext, command: spiral_gpui::menus::Command) {
        cx.dispatch_action(spiral_gpui::menus::MenuCommand(command));
        cx.run_until_parked();
    }

    fn clipboard(cx: &mut VisualTestContext) -> Option<String> {
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    /// Matrix MI2 and MI7 to MI11.
    #[gpui::test]
    fn blocks_are_selected_scrolled_to_copied_and_attached(cx: &mut TestAppContext) {
        use spiral_gpui::menus::Command;
        cx.update(gpui_component::init);
        cx.update(spiral_gpui::menus::native::bind);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        menu(cx, Command::PreviousBlock);
        shell.read_with(cx, |shell, _| {
            assert!(shell.toast.is_some(), "no block yet")
        });
        shell.update_in(cx, |shell, window, cx| {
            ran(shell, 3, 60);
            shell.show(Screen::Terminal, window, cx);
            shell.refresh_blocks(cx);
        });
        cx.run_until_parked();
        menu(cx, Command::BlockTop);
        shell.read_with(cx, |shell, _| {
            assert!(shell.toast.is_some(), "none selected")
        });
        cx.simulate_keystrokes("cmd-up");
        assert_eq!(picked(&shell, cx), Some(2..=2));
        cx.simulate_keystrokes("cmd-up");
        assert_eq!(picked(&shell, cx), Some(1..=1));
        cx.simulate_keystrokes("cmd-down");
        assert_eq!(picked(&shell, cx), Some(2..=2));
        cx.simulate_keystrokes("cmd-up");

        let top =
            |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.blocks_scroll.top());
        cx.simulate_keystrokes("shift-cmd-up");
        cx.run_until_parked();
        assert_eq!(top(cx), 1, "its first line leads the list");
        let into = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| shell.blocks_scroll.into_top())
        };
        assert_eq!(into(cx), 0.0);
        cx.simulate_keystrokes("shift-cmd-down");
        cx.run_until_parked();
        // Sixty lines are taller than the window, so its foot is still in it.
        assert_eq!(top(cx), 1);
        assert!(into(cx) > 0.0, "scrolled down to its last line");

        menu(cx, Command::CopyCommand);
        assert_eq!(clipboard(cx).as_deref(), Some("cmd2"), "the selected one");
        menu(cx, Command::AllBlocks);
        assert_eq!(picked(&shell, cx), Some(0..=2));
        menu(cx, Command::CopyCommand);
        assert_eq!(clipboard(cx).as_deref(), Some("cmd1\ncmd2\ncmd3"));
        cx.simulate_keystrokes("escape");
        assert_eq!(picked(&shell, cx), None);
        menu(cx, Command::CopyCommand);
        assert_eq!(clipboard(cx).as_deref(), Some("cmd3"), "else the newest");

        shell.update(cx, |shell, _| shell.prompt = "why?".into());
        cx.simulate_keystrokes("cmd-up ctrl-shift-space");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.screen, Screen::NewConversation);
            assert!(shell
                .prompt
                .starts_with("why?\n\n$ cmd3\n… 20 earlier lines\nout3-21\n"));
            assert!(shell.prompt.ends_with("out3-60"));
        });
    }

    /// Matrix MI87: the commands run, newest first, back onto the line.
    #[gpui::test]
    fn the_history_puts_a_command_back_on_the_line(cx: &mut TestAppContext) {
        use spiral_gpui::menus::Command;
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        menu(cx, Command::History);
        shell.read_with(cx, |shell, _| {
            assert!(!shell.palette_open && shell.toast.is_some(), "nothing ran");
        });
        shell.update(cx, |shell, _| ran(shell, 3, 1));
        menu(cx, Command::History);
        cx.simulate_keystrokes("down enter");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.screen, Screen::Terminal);
            assert_eq!(shell.command_line, "cmd2");
            assert!(!shell.palette_open && !shell.blocks.running());
        });
    }

    /// Matrix MI64, MI76 to MI78 and MI81.
    #[gpui::test]
    fn tabs_are_renamed_navigated_and_closed(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        use spiral_gpui::menus::Command;
        cx.update(gpui_component::init);
        cx.update(spiral_gpui::menus::native::bind);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        menu(cx, Command::RenameTab);
        shell.read_with(cx, |shell, _| {
            assert!(!shell.palette_open && shell.toast.is_some(), "nothing yet");
        });
        let names = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                let own = shell.own_sessions();
                own.into_iter().map(|one| one.name).collect::<Vec<_>>()
            })
        };
        shell.update(cx, |shell, cx| {
            let folder = ProjectFolder {
                path: "/no/such/a".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.state.desk.place = Some("o/a".into());
            for words in ["one", "two"] {
                shell.start_session();
                assert!(shell.talk.ask(words, false, 0).is_some());
                shell.talk.stop();
            }
            ran(shell, 1, 1);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(names(cx), ["one", "two", "Terminal"]);

        // The name typed replaces the one selected in the line.
        menu(cx, Command::RenameTab);
        cx.simulate_input("review");
        cx.simulate_keystrokes("enter");
        assert_eq!(names(cx), ["one", "review", "Terminal"]);

        cx.simulate_keystrokes("shift-cmd-p");
        cx.simulate_input("one");
        cx.simulate_keystrokes("enter");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.screen, Screen::NewConversation);
            assert_eq!(shell.talk.title(), Some("one"));
        });

        // Below "one" stand "review" and the Terminal; it takes two choices.
        menu(cx, Command::CloseTabsBelow);
        assert_eq!(names(cx).len(), 3);
        menu(cx, Command::CloseTabsBelow);
        assert_eq!(names(cx), ["one"]);

        shell.update(cx, |shell, cx| {
            shell.start_session();
            assert!(shell.talk.ask("three", false, 0).is_some());
            shell.talk.stop();
            cx.notify();
        });
        menu(cx, Command::CloseOtherTabs);
        menu(cx, Command::CloseOtherTabs);
        assert_eq!(names(cx), ["three"]);

        // Also from the palette, once its words are typed.
        cx.simulate_keystrokes("cmd-p");
        cx.simulate_input("close the current");
        cx.simulate_keystrokes("enter");
        menu(cx, Command::CloseTab);
        assert!(names(cx).is_empty());
        shell.read_with(cx, |shell, _| {
            assert!(shell.talk.is_empty() && shell.talk_view.is_none());
        });
        menu(cx, Command::CloseTab);
        shell.read_with(cx, |shell, _| assert!(shell.toast.is_some()));
    }

    /// A git repository with two branches, `work` checked out.
    fn repository(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spiral-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let steps: [&[&str]; 3] = [
            &["init", "-q", "-b", "work"],
            &["commit", "-qm", "base", "--allow-empty"],
            &["branch", "other"],
        ];
        for step in steps {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(step)
                .status();
            assert!(done.is_ok_and(|status| status.success()), "{step:?}");
        }
        dir
    }

    fn current_branch(dir: &std::path::Path) -> Option<String> {
        let all = spiral_gpui::session::branches(dir).ok()?;
        all.into_iter().find(|one| one.current).map(|one| one.name)
    }

    /// A window on the conversation of `dir`, as `o/a` where it is a
    /// repository, with a second project `o/b` and one agent of the
    /// person's own.
    fn session_window<'a>(
        cx: &'a mut TestAppContext,
        dir: &std::path::Path,
    ) -> (gpui::Entity<Shell>, &'a mut VisualTestContext) {
        use spiral_gpui::folders;
        cx.update(gpui_component::init);
        cx.executor().allow_parking();
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let second = repository(&format!(
            "{}-b",
            dir.file_name().unwrap_or_default().to_string_lossy()
        ));
        shell.update(cx, |shell, cx| {
            assert!(std::fs::create_dir_all(&shell.home).is_ok());
            let agents = "[agents.helper]\nprogram = \"custom\"\ncommand = [\"/bin/cat\"]\n";
            assert!(std::fs::write(shell.home.join("agents.toml"), agents).is_ok());
            for (key, path) in [("o/a", dir), ("o/b", second.as_path())] {
                if path.join(".git").exists() {
                    let url = format!("https://github.com/{key}.git");
                    let done = std::process::Command::new("git")
                        .arg("-C")
                        .arg(path)
                        .args(["remote", "add", "origin", &url])
                        .status();
                    assert!(done.is_ok_and(|status| status.success()));
                }
                assert_eq!(folders::add(&shell.home, path, &[]), Ok(()));
            }
            let added = folders::added(&shell.home).unwrap_or_default();
            shell.take(folders::read(&added, &[]));
            shell.tree = spiral_gpui::shell::working_tree(dir);
            cx.notify();
        });
        resize(cx, 1440.0);
        (shell, cx)
    }

    fn open(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext, menu: Menu) {
        shell.update_in(cx, |shell, window, cx| {
            shell.session_act(Act::Open(menu), window, cx)
        });
        cx.run_until_parked();
    }

    /// Let git, run off the window's thread, finish.
    fn settle(cx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
        for _ in 0..200 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(done(cx), "it did not finish");
    }

    #[gpui::test]
    fn the_branch_picker_switches_a_clean_folder_and_refuses_a_dirty_one(cx: &mut TestAppContext) {
        let dir = repository("branch");
        let (shell, cx) = session_window(cx, &dir);
        assert!(std::fs::write(dir.join("new.txt"), "one\n").is_ok());
        click(cx, "tipped-branch-chip");
        shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_some(), "the chip opens it");
            let Some(picker) = shell.picker.as_ref() else {
                return;
            };
            assert_eq!(picker.rows.len(), 2);
            let said = picker.said.as_deref().unwrap_or_default();
            assert!(said.contains("1 uncommitted file"), "{said}");
            assert!(picker.rows[0].act.is_err());
        });
        cx.simulate_keystrokes("up enter");
        shell.read_with(cx, |shell, _| {
            assert!(shell.toast.is_some(), "it says why");
            assert!(shell.picker.is_some() && !shell.switching);
        });
        assert_eq!(current_branch(&dir).as_deref(), Some("work"));
        cx.simulate_keystrokes("escape");
        shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_none());
            assert_eq!(shell.field, Some(Field::Prompt), "the keys go back");
        });
        assert_eq!(screen(&shell, cx), Screen::NewConversation);

        assert!(std::fs::remove_file(dir.join("new.txt")).is_ok());
        open(&shell, cx, Menu::Branch);
        assert_eq!(current_branch(&dir).as_deref(), Some("work"), "not yet");
        cx.simulate_keystrokes("up enter");
        settle(cx, |cx| !shell.read_with(cx, |shell, _| shell.switching));
        assert_eq!(current_branch(&dir).as_deref(), Some("other"));
        // A command still running here: the branch stays.
        shell.update(cx, |shell, _| {
            assert!(shell.blocks.start("sleep 9", None, 1).is_some());
        });
        open(&shell, cx, Menu::Branch);
        shell.read_with(cx, |shell, _| {
            let picker = shell.picker.as_ref();
            let said = picker.and_then(|picker| picker.said.as_deref());
            assert!(said.is_some_and(|said| said.contains("still at work")));
            // `work`, the branch not checked out, is refused.
            assert!(picker.is_some_and(|picker| picker.rows[1].act.is_err()));
        });
        cx.simulate_keystrokes("down enter");
        assert_eq!(current_branch(&dir).as_deref(), Some("other"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_branch_picker_says_why_it_has_nothing_to_list(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("spiral-ui-nogit-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let (shell, cx) = session_window(cx, &dir);
        open(&shell, cx, Menu::Branch);
        shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_some(), "it opens");
            let Some(picker) = shell.picker.as_ref() else {
                return;
            };
            assert!(picker.rows.is_empty());
            let said = picker.said.as_deref().unwrap_or_default();
            assert!(said.starts_with("Git cannot read this folder"), "{said}");
            assert_eq!(shell.tree.as_ref().map(|tree| tree.git), Some(false));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_folder_picked_and_the_agent_picked_come_back_after_a_restart(cx: &mut TestAppContext) {
        use spiral_gpui::folders::Folders;
        let dir = repository("restart");
        let (shell, cx) = session_window(cx, &dir);
        // ⇧⌘M opens the list; it changes nothing by itself.
        cx.simulate_keystrokes("cmd-shift-m");
        shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_some(), "it opens");
            let Some(picker) = shell.picker.as_ref() else {
                return;
            };
            assert_eq!(picker.menu, Menu::Agent);
            assert_eq!(picker.rows[0].label.as_ref(), "Spiral Agent");
            assert_eq!(shell.talk.agent(), None);
        });
        let at = shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_some(), "open");
            let Some(picker) = shell.picker.as_ref() else {
                return Default::default();
            };
            let rows = &picker.rows;
            rows.iter().position(|row| row.label.as_ref() == "helper")
        });
        assert!(at.is_some(), "the person's own agent is listed");
        for _ in 0..at.unwrap_or_default() {
            cx.simulate_keystrokes("down");
        }
        cx.simulate_keystrokes("enter");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.talk.agent(), Some("helper"));
        });

        click(cx, "tipped-folder-chip");
        shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_some(), "it opens");
            let Some(picker) = shell.picker.as_ref() else {
                return;
            };
            let rows = &picker.rows;
            let labels: Vec<_> = rows.iter().map(|row| row.label.as_ref()).collect();
            assert_eq!(labels, ["o/a", "o/b", "Add a folder…"]);
        });
        cx.simulate_keystrokes("down enter");
        let (home, folders) = shell.read_with(cx, |shell, _| {
            assert_eq!(shell.state.desk.place.as_deref(), Some("o/b"));
            (shell.home.clone(), shell.state.desk.folders.clone())
        });
        let restart = |cx: &mut VisualTestContext, project: &str| {
            let (again, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
            again.update(cx, |shell, _| {
                shell.home = home.clone();
                shell.take(Folders {
                    found: folders.clone(),
                    home: Some("o/a".into()),
                });
                assert_eq!(shell.state.desk.place.as_deref(), Some(project));
                (shell.talk.agent().map(str::to_string),)
            })
        };
        assert_eq!(restart(cx, "o/b"), (None,));
        assert!(spiral_gpui::session::Kept::change(&home, |kept| {
            kept.project = Some("o/a".into());
        })
        .is_ok());
        assert_eq!(restart(cx, "o/a"), (Some("helper".to_string()),));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_changes_counter_opens_what_changed(cx: &mut TestAppContext) {
        let dir = repository("changes");
        let (shell, cx) = session_window(cx, &dir);
        let read = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| match &shell.changes {
                Some((_, Changes::Read { view, .. })) => Some(view.subtitle.clone()),
                _ => None,
            })
        };
        click(cx, "tipped-changes-chip");
        settle(cx, |cx| read(cx).is_some());
        assert_eq!(read(cx).as_deref(), Some("+0 -0 · 0 files"), "empty");
        assert!(cx.debug_bounds("changes-panel").is_some());
        cx.simulate_keystrokes("escape");
        assert!(!shell.read_with(cx, |shell, _| shell.changes_open));
        assert_eq!(
            screen(&shell, cx),
            Screen::NewConversation,
            "it alone closed"
        );

        assert!(std::fs::write(dir.join("new.txt"), "one\ntwo\n").is_ok());
        shell.update(cx, |shell, cx| {
            shell.tree = spiral_gpui::shell::working_tree(&dir);
            cx.notify();
        });
        cx.run_until_parked();
        // The title bar's counter is the same count and opens the same panel.
        click(cx, "tipped-title-changes-tip");
        settle(cx, |cx| {
            read(cx).is_some_and(|said| said.contains("+2 -0 · 1 file"))
        });
        click(cx, "tipped-close-changes-tip");
        assert!(!shell.read_with(cx, |shell, _| shell.changes_open));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_changes_panel_says_why_it_cannot_read(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("spiral-ui-unread-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let (shell, cx) = session_window(cx, &dir);
        shell.update_in(cx, |shell, window, cx| {
            shell.session_act(Act::ToggleChanges, window, cx)
        });
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                matches!(shell.changes, Some((_, Changes::Failed(_))))
            })
        });
        cx.run_until_parked();
        // Still no repository: Retry reads again and says why again.
        click(cx, "retry-changes");
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                matches!(shell.changes, Some((_, Changes::Failed(_))))
            })
        });
        // Once the folder reads, Retry is all it takes.
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .status();
        assert!(init.is_ok_and(|status| status.success()));
        cx.run_until_parked();
        click(cx, "retry-changes");
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                matches!(shell.changes, Some((_, Changes::Read { .. })))
            })
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_pickers_say_what_is_empty_or_broken(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("spiral-ui-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .status();
        assert!(init.is_ok_and(|status| status.success()));
        let (shell, cx) = session_window(cx, &dir);
        let said = |shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                assert!(shell.picker.is_some(), "open");
                let Some(picker) = shell.picker.as_ref() else {
                    return Default::default();
                };
                picker.said.as_deref().unwrap_or_default().to_string()
            })
        };
        open(&shell, cx, Menu::Branch);
        assert_eq!(said(&shell, cx), "No branches yet: nothing is committed.");
        cx.simulate_keystrokes("escape");

        shell.update(cx, |shell, _| {
            assert!(std::fs::write(shell.home.join("agents.toml"), "[agents").is_ok());
        });
        open(&shell, cx, Menu::Agent);
        assert!(said(&shell, cx).starts_with("agents.toml"));
        cx.simulate_keystrokes("escape");

        shell.update(cx, |shell, _| {
            for folder in shell.state.desk.folders.values_mut() {
                folder.missing = true;
            }
        });
        open(&shell, cx, Menu::Folder);
        shell.read_with(cx, |shell, _| {
            assert!(shell.picker.is_some(), "open");
            let Some(picker) = shell.picker.as_ref() else {
                return;
            };
            let rows = &picker.rows;
            assert!(rows[0].act.is_err(), "a folder that is gone is refused");
        });
        cx.simulate_keystrokes("escape");
        shell.update(cx, |shell, _| shell.state.desk.folders.clear());
        open(&shell, cx, Menu::Folder);
        assert_eq!(
            said(&shell, cx),
            "No projects yet. Add a folder to work in."
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_palette_reaches_every_chip(cx: &mut TestAppContext) {
        let dir = repository("palette");
        let (shell, cx) = session_window(cx, &dir);
        for (words, menu) in [
            ("f o l d e r", Menu::Folder),
            ("b r a n c h", Menu::Branch),
            ("a g e n t", Menu::Agent),
        ] {
            shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
            cx.simulate_keystrokes("c h o o s e space");
            if menu == Menu::Agent {
                cx.simulate_keystrokes("c o d i n g space");
            }
            cx.simulate_keystrokes(words);
            cx.simulate_keystrokes("enter");
            shell.read_with(cx, |shell, _| {
                assert_eq!(shell.picker.as_ref().map(|one| one.menu), Some(menu));
            });
            cx.simulate_keystrokes("escape");
        }
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        cx.simulate_keystrokes("s h o w space c h a n g e s enter");
        assert!(shell.read_with(cx, |shell, _| shell.changes_open));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn every_icon_control_of_the_session_screen_says_what_it_is(cx: &mut TestAppContext) {
        let dir = repository("tips");
        let (_, cx) = session_window(cx, &dir);
        resize(cx, 1440.0);
        for (part, tip) in [
            (
                "tipped-folder-chip",
                "tip: Folder: choose where this session works",
            ),
            ("tipped-branch-chip", "tip: Branch: see and switch branches"),
            (
                "tipped-changes-chip",
                "tip: Uncommitted changes: show or hide them",
            ),
            (
                "tipped-agent-chip",
                "tip: Coding agent: choose who answers (⇧⌘M)",
            ),
            (
                "tipped-leave-conversation-tip",
                "tip: Go to the Terminal (Esc)",
            ),
            (
                "tipped-conversation-menu-tip",
                "tip: This conversation has no menu yet",
            ),
            ("tipped-logo-menu-tip", "tip: Spiral menu: Settings"),
            (
                "tipped-title-changes-tip",
                "tip: Uncommitted changes: show or hide them",
            ),
        ] {
            let found = cx.debug_bounds(part);
            assert!(found.is_some(), "{part}");
            let at = found.map(|bounds| bounds.center()).unwrap_or_default();
            cx.simulate_mouse_move(at, None, Modifiers::default());
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            cx.run_until_parked();
            assert!(cx.debug_bounds(tip).is_some(), "{tip}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A window on the Terminal, its settings in a home of its own.
    fn terminal_window(cx: &mut TestAppContext) -> (gpui::Entity<Shell>, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        shell.update_in(cx, |shell, window, cx| {
            let _ = std::fs::remove_dir_all(&shell.home);
            assert_eq!(look::load(&shell.home), None);
            shell.show(Screen::Terminal, window, cx);
        });
        cx.run_until_parked();
        (shell, cx)
    }

    fn switch(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext, one: Switch, on: bool) {
        shell.update(cx, |shell, cx| {
            assert_eq!(prefs::set(&shell.home, one, on), Ok(()));
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_command_line_obeys_its_settings(cx: &mut TestAppContext) {
        let (shell, cx) = terminal_window(cx);
        shell.update(cx, |shell, _| {
            shell.on_path = Some(vec!["/bin".into()]);
            shell.command_line = "ls -a; nosuch".into();
            let marks: Vec<Mark> = shell.command_marks().into_iter().map(|one| one.1).collect();
            assert_eq!(
                marks,
                [Mark::Command, Mark::Flag, Mark::Operator, Mark::Unknown]
            );
        });
        switch(&shell, cx, Switch::Highlight, false);
        switch(&shell, cx, Switch::Underline, false);
        shell.update(cx, |shell, _| {
            assert!(shell.command_marks().is_empty());
            shell.command_line.clear();
        });
        // A slash is typed while the commands do not answer it.
        switch(&shell, cx, Switch::SlashCommands, false);
        cx.simulate_keystrokes("/");
        shell.update(cx, |shell, _| {
            assert!(!shell.palette_open);
            assert_eq!(shell.command_line, "/");
            shell.command_line.clear();
        });
        switch(&shell, cx, Switch::SlashCommands, true);
        cx.simulate_keystrokes("/");
        shell.read_with(cx, |shell, _| assert!(shell.palette_open));
    }

    #[gpui::test]
    fn a_middle_click_pastes_while_that_is_on(cx: &mut TestAppContext) {
        let (shell, cx) = terminal_window(cx);
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("make".into()));
        let click = |cx: &mut VisualTestContext| {
            let line = cx.debug_bounds("prompt-line");
            assert!(line.is_some());
            if let Some(line) = line {
                let middle = gpui::MouseButton::Middle;
                cx.simulate_mouse_down(line.center(), middle, Modifiers::default());
                cx.run_until_parked();
            }
        };
        switch(&shell, cx, Switch::MiddlePaste, false);
        click(cx);
        shell.read_with(cx, |shell, _| assert_eq!(shell.command_line, ""));
        switch(&shell, cx, Switch::MiddlePaste, true);
        click(cx);
        shell.read_with(cx, |shell, _| assert_eq!(shell.command_line, "make"));
    }

    #[gpui::test]
    fn the_terminal_shows_help_and_the_command_being_read(cx: &mut TestAppContext) {
        let (shell, cx) = terminal_window(cx);
        assert!(cx.debug_bounds("terminal-help").is_some());
        switch(&shell, cx, Switch::HelpBlock, false);
        assert!(cx.debug_bounds("terminal-help").is_none());
        shell.update(cx, |shell, cx| {
            ran(shell, 2, 200);
            shell.refresh_blocks(cx);
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("sticky-header").is_none(),
            "nothing left yet"
        );
        shell.update(cx, |shell, cx| {
            shell.blocks_scroll.scroll_by(600.0);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sticky-header").is_some());
        switch(&shell, cx, Switch::StickyHeader, false);
        assert!(cx.debug_bounds("sticky-header").is_none());
    }

    static POSTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[gpui::test]
    fn ends_and_bells_are_told_as_chosen(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;
        let (shell, cx) = terminal_window(cx);
        let rung = ["done\x07".to_string()];
        shell.update(cx, |shell, cx| {
            shell.ring(&rung, cx);
            assert_eq!(shell.bells, 0, "off until chosen");
        });
        switch(&shell, cx, Switch::Bell, true);
        shell.update(cx, |shell, cx| {
            shell.ring(&["quiet".to_string()], cx);
            shell.ring(&rung, cx);
            assert_eq!(shell.bells, 1);
        });
        shell.update(cx, |shell, cx| {
            shell.post_notice = |_| {
                POSTED.fetch_add(1, Ordering::Relaxed);
            };
            shell.finished("done", true, false, cx);
            assert!(shell.toast.take().is_some());
        });
        switch(&shell, cx, Switch::AgentNotices, false);
        switch(&shell, cx, Switch::DesktopNotices, true);
        cx.deactivate_window();
        shell.update(cx, |shell, cx| {
            shell.finished("done", true, false, cx);
            assert!(shell.toast.is_none());
        });
        assert_eq!(POSTED.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    fn the_start_and_the_close_obey_their_settings(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (shell, cx) = terminal_window(cx);
        shell.update_in(cx, |shell, window, cx| {
            // A new version is said once, and new sessions begin where chosen.
            let file = shell.home.join("settings.json");
            assert!(std::fs::create_dir_all(&shell.home).is_ok());
            let kept = r#"{"last_seen_version": "0.0.0", "default_session_mode": "terminal"}"#;
            assert!(std::fs::write(file, kept).is_ok());
            assert_eq!(look::load(&shell.home), None);
            shell.show(Screen::NewConversation, window, cx);
            shell.start_as_chosen(cx);
            assert_eq!(shell.screen, Screen::Terminal);
            let said = shell.toast.take().map(|toast| toast.0);
            assert!(said.is_some_and(|said| said.starts_with("Spiral was updated")));
            shell.start_as_chosen(cx);
            assert!(shell.toast.is_none());
            // The home folder is where the Terminal begins when chosen.
            assert_eq!(prefs::pick(&shell.home, Choice::Folder, 2), Ok(()));
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            assert_eq!(shell.terminal_folder(), home);
            // The chosen shell runs the commands.
            assert_eq!(prefs::pick(&shell.home, Choice::Shell, 2), Ok(()));
            assert_eq!(spiral_gpui::agent::shell(), "/bin/bash");
            // A run under way is asked about only while the warning is on.
            let run = spiral_gpui::agent::run("sleep 5", &std::env::temp_dir());
            shell.command = run.ok();
            assert!(shell.command.is_some());
            assert_eq!(prefs::set(&shell.home, Switch::WarnQuit, false), Ok(()));
            assert!(shell.may_close(super::Closing::Quit, window, cx));
            assert_eq!(prefs::set(&shell.home, Switch::WarnQuit, true), Ok(()));
            assert!(!shell.may_close(super::Closing::Quit, window, cx));
            shell.command = None;
        });
    }

    #[gpui::test]
    fn another_shell_is_asked_for_its_commands(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (shell, cx) = terminal_window(cx);
        shell.update(cx, |shell, cx| {
            assert_eq!(prefs::pick(&shell.home, Choice::Shell, 3), Ok(()));
            shell.find_path(cx);
        });
        cx.run_until_parked();
        shell.update(cx, |shell, cx| {
            assert_eq!(shell.path_shell.as_deref(), Some("/bin/sh".as_ref()));
            assert!(shell.on_path.is_some());
            assert_eq!(prefs::pick(&shell.home, Choice::Shell, 2), Ok(()));
            cx.notify();
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.path_shell.as_deref(), Some("/bin/bash".as_ref()));
        });
    }

    #[gpui::test]
    fn quitting_from_behind_still_asks_about_a_run(cx: &mut TestAppContext) {
        use spiral_gpui::menus::{Command, MenuCommand};
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        cx.update(super::answer_quit);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let main = cx.update(|window, _| window.window_handle().downcast::<Shell>());
        cx.update(|_, cx| cx.default_global::<super::Windows>().main = main);
        shell.update(cx, |shell, _| {
            shell.command = spiral_gpui::agent::run("sleep 5", &std::env::temp_dir()).ok();
            assert!(shell.command.is_some());
        });
        cx.deactivate_window();
        cx.update(|_, cx| cx.dispatch_action(&MenuCommand(Command::Quit)));
        cx.run_until_parked();
        shell.update(cx, |shell, _| {
            assert!(shell.asking_to_close, "the run is asked about");
            shell.command = None;
        });
    }

    #[gpui::test]
    fn an_app_without_a_window_answers_a_second_launch(cx: &mut TestAppContext) {
        use spiral_gpui::notify;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static OPENED: AtomicUsize = AtomicUsize::new(0);
        cx.executor().allow_parking();
        let home = std::env::temp_dir().join(format!("spiral-windowless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = notify::HandoffPaths::new(&home);
        assert!(notify::heartbeat(&paths).is_ok());
        cx.update(|cx| {
            let open = |_: &mut gpui::App, _: Option<super::NotificationPayload>| {
                OPENED.fetch_add(1, Ordering::Relaxed);
            };
            super::listen_without_window(home.clone(), open, cx);
        });
        let tick = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(super::Duration::from_secs(2));
            cx.run_until_parked();
        };
        tick(cx);
        assert_eq!(OPENED.load(Ordering::Relaxed), 0);
        assert!(notify::request_focus(&paths).is_ok());
        tick(cx);
        assert_eq!(OPENED.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn sessions_come_back_only_while_restoring_is_on(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        let (shell, cx) = terminal_window(cx);
        let enter = |shell: &mut Shell| {
            let folder = ProjectFolder {
                path: shell.home.to_string_lossy().into_owned(),
                branch: None,
                skills: 0,
                missing: false,
            };
            shell.state.desk.place = Some("o/a".into());
            shell.state.desk.folders.insert("o/a".into(), folder);
        };
        let reopen = |shell: &mut Shell| {
            shell.blocks = Default::default();
            shell.history.clear();
            shell.keeper = Default::default();
            shell.read_history();
            shell.place_history();
        };
        shell.update(cx, |shell, _| {
            assert!(std::fs::create_dir_all(&shell.home).is_ok());
            enter(shell);
            shell.read_history();
            ran(shell, 2, 1);
            shell.history.push("first".into());
            shell.talk.ask("fix the port", false, 1);
            shell.flush_history();
            shell.talk = Default::default();
            reopen(shell);
            assert!(!shell.blocks.is_empty());
            assert_eq!(prefs::set(&shell.home, Switch::Restore, false), Ok(()));
            reopen(shell);
            assert!(shell.blocks.is_empty() && shell.history.is_empty());
            // Closing does not write the empty window over what was kept.
            shell.flush_history();
            // Nor does new work, typed or run, while it is not put back.
            shell.command_line = "l".into();
            shell.flush_history();
            reopen(shell);
            shell.command_line.clear();
            shell.history.push("later".into());
            assert!(shell.blocks.start("later", None, 2).is_some());
            shell.flush_history();
            assert_eq!(prefs::set(&shell.home, Switch::Restore, true), Ok(()));
            shell.talk = Default::default();
            shell.parked.clear();
            reopen(shell);
            let said: Vec<String> = shell.blocks.cards(9).into_iter().map(|c| c.title).collect();
            assert_eq!(said.len(), 3, "{said:?}");
            assert_eq!(said.last().map(String::as_str), Some("later"));
            assert_eq!(shell.history.last().map(String::as_str), Some("later"));
            assert!(shell.history.len() > 1);
            assert_eq!(shell.command_line, "l");
            assert_eq!(shell.talk.title(), Some("fix the port"));
        });
    }

    /// The drafts say what is unsent: a key comes back struck out, once, and
    /// a prompt sent while sessions are not restored stays sent.
    #[gpui::test]
    fn an_unsent_prompt_comes_back_once_and_a_sent_one_stays_sent(cx: &mut TestAppContext) {
        use spiral_core::projects::ProjectFolder;
        let (shell, cx) = terminal_window(cx);
        shell.update(cx, |shell, _| {
            assert!(std::fs::create_dir_all(&shell.home).is_ok());
            let folder = ProjectFolder {
                path: shell.home.to_string_lossy().into_owned(),
                branch: None,
                skills: 0,
                missing: false,
            };
            shell.state.desk.place = Some("o/a".into());
            shell.state.desk.folders.insert("o/a".into(), folder);
            let restart = |shell: &mut Shell| {
                shell.prompt.clear();
                shell.talk = Default::default();
                shell.parked.clear();
                shell.drafts = None;
                shell.keeper = Default::default();
                shell.restore_drafts();
                shell.read_history();
                shell.place_history();
                shell.restore_prompt();
            };
            restart(shell);
            shell.prompt = format!("push with ghp_{}", "a1B2".repeat(9));
            shell.keep_drafts();
            shell.flush_history();
            restart(shell);
            assert_eq!(shell.prompt, "push with [REDACTED]");
            // Restoring off: the prompt is sent, and its draft goes.
            assert_eq!(prefs::set(&shell.home, Switch::Restore, false), Ok(()));
            restart(shell);
            shell.talk.ask("push", false, 1);
            shell.prompt.clear();
            shell.keep_drafts();
            shell.flush_history();
            assert_eq!(prefs::set(&shell.home, Switch::Restore, true), Ok(()));
            restart(shell);
            assert_eq!(shell.prompt, "");
        });
    }
}
