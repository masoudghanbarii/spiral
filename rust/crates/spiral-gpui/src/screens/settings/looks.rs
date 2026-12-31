//! The controls of the Appearance and Features tabs: how the app looks
//! ([`crate::look`]) and how it behaves ([`crate::prefs`]).

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement};

use crate::kit::press::Feel;
use crate::kit::{menu_panel, select, switch};
use crate::look::{self, px, Look, ZOOMS};
use crate::prefs::{self, Choice, Switch};
use crate::shell::{acts, tipped, OnAction, ShellAction};
use crate::theme::{CAPTION_SIZE, GOLD400, RADIUS_CONTROL, RADIUS_LG, RADIUS_MD, TEXT_MUTED};

use super::{Node, Page, Part};

/// One of the wired controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Zoom,
    Compact,
    Jump,
    Dividers,
    Blink,
    Switch(Switch),
    Choice(Choice),
}

/// What a click or a key on one of them asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Turn a switch over, or open or close a list.
    Press(Control),
    /// Take this size.
    Zoom(u16),
    /// Take the answer at this place in a list.
    Pick(Choice, usize),
}

/// Where the keyboard stands among them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub cursor: Option<Control>,
    /// The control whose list is open.
    pub open: Option<Control>,
}

/// The size the frame prints in the zoom's list.
const DRAWN_ZOOM: &str = "100%";

impl Control {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Control::Zoom => "setting-zoom",
            Control::Compact => "setting-compact",
            Control::Jump => "setting-jump",
            Control::Dividers => "setting-dividers",
            Control::Blink => "setting-blink",
            Control::Choice(Choice::Mode) => "setting-mode",
            Control::Choice(Choice::Shell) => "setting-shell",
            Control::Choice(Choice::Folder) => "setting-folder",
            Control::Switch(switch) => match switch {
                Switch::Ligatures => "setting-ligatures",
                Switch::Restore => "setting-restore",
                Switch::StickyHeader => "setting-sticky-header",
                Switch::WarnQuit => "setting-warn-quit",
                Switch::QuitOnClose => "setting-quit-on-close",
                Switch::Changelog => "setting-changelog",
                Switch::HelpBlock => "setting-help-block",
                Switch::DesktopNotices => "setting-desktop-notices",
                Switch::AgentNotices => "setting-agent-notices",
                Switch::Underline => "setting-underline",
                Switch::Highlight => "setting-highlight",
                Switch::MiddlePaste => "setting-middle-paste",
                Switch::SlashCommands => "setting-slash",
                Switch::MessageLine => "setting-message-line",
                Switch::Bell => "setting-bell",
            },
        }
    }

    pub(crate) fn tip(self) -> &'static str {
        match self {
            Control::Zoom => "Size of everything in the app (⌘=, ⌘-, ⌘0)",
            Control::Compact => "Less space around and inside the Terminal's blocks",
            Control::Jump => "A button to the end of a block that runs out of sight",
            Control::Dividers => "A rule between one block and the next",
            Control::Blink => "Whether the text caret blinks",
            Control::Choice(Choice::Mode) => "Where a window and a new project begin",
            Control::Choice(Choice::Shell) => "The shell the Terminal's commands run in",
            Control::Choice(Choice::Folder) => "Where the Terminal begins after a restart",
            Control::Switch(switch) => match switch {
                Switch::Ligatures => "Whether pairs like -> join into one sign in blocks",
                Switch::Restore => "Sessions and Terminal blocks come back when the app opens",
                Switch::StickyHeader => "The command stays on top while its output is read",
                Switch::WarnQuit => "Ask before quitting stops what is running",
                Switch::QuitOnClose => "Closing the last window quits the app",
                Switch::Changelog => "Say once that the app was updated",
                Switch::HelpBlock => "A Terminal with nothing run says how to begin",
                Switch::DesktopNotices => "Tell macOS when work ends while Spiral is behind",
                Switch::AgentNotices => "Say when a reply ends in a session out of sight",
                Switch::Underline => "Underline a command that cannot be found",
                Switch::Highlight => "Color commands, flags, quotes and pipes",
                Switch::MiddlePaste => "A middle click on the command line pastes",
                Switch::SlashCommands => "/ on an empty command line opens the commands",
                Switch::MessageLine => "The line of hints above the command line",
                Switch::Bell => "Sound when a command's output rings the bell",
            },
        }
    }

    /// Turn a look's switch over. The others are not the look's.
    pub fn toggle(self, look: &mut Look) {
        match self {
            Control::Compact => look.compact = !look.compact,
            Control::Jump => look.jump = !look.jump,
            Control::Dividers => look.dividers = !look.dividers,
            Control::Blink => look.blink = !look.blink,
            Control::Zoom | Control::Switch(_) | Control::Choice(_) => {}
        }
    }

    pub(crate) fn on(self, look: Look) -> bool {
        match self {
            Control::Compact => look.compact,
            Control::Jump => look.jump,
            Control::Dividers => look.dividers,
            Control::Blink => look.blink,
            Control::Switch(switch) => prefs::on(switch),
            Control::Zoom | Control::Choice(_) => false,
        }
    }
}

/// The wired switch a frame's toggle stands for.
pub(super) fn of_toggle(id: &str) -> Option<Control> {
    let switch = match id {
        "appearance-input/compact-mode" => return Some(Control::Compact),
        "appearance-input/show-jump-to-bottom-of-block-button" => return Some(Control::Jump),
        "appearance-input/show-block-dividers" => return Some(Control::Dividers),
        "appearance-tabs/blinking-cursor" => return Some(Control::Blink),
        "appearance-input/show-ligatures-in-terminal" => Switch::Ligatures,
        "features-general/restore-windows-tabs-and-panes-on-startup" => Switch::Restore,
        "features-general/show-sticky-command-header" => Switch::StickyHeader,
        "features-general/show-warning-before-quitting-logging-out" => Switch::WarnQuit,
        "features-general/quit-when-all-windows-are-closed" => Switch::QuitOnClose,
        "features-general/show-changelog-toast-after-updates" => Switch::Changelog,
        "features-notifications/show-help-block-in-new-sessions" => Switch::HelpBlock,
        "features-notifications/receive-desktop-notifications-from-spiral" => {
            Switch::DesktopNotices
        }
        "features-notifications/show-in-app-agent-notifications" => Switch::AgentNotices,
        "features-terminal-input/error-underlining-for-commands" => Switch::Underline,
        "features-terminal-input/syntax-highlighting-for-commands" => Switch::Highlight,
        "features-terminal-input/middle-click-to-paste" => Switch::MiddlePaste,
        "features-terminal-input/enable-slash-commands-in-terminal-mode" => Switch::SlashCommands,
        "features-terminal-input/show-terminal-input-message-line" => Switch::MessageLine,
        "features-terminal-input/use-audible-bell" => Switch::Bell,
        _ => return None,
    };
    Some(Control::Switch(switch))
}

/// The wired list a frame's select stands for, by the answer it prints.
pub(super) fn of_select(drawn: &str) -> Option<Control> {
    Some(match drawn {
        DRAWN_ZOOM => Control::Zoom,
        "Agent" => Control::Choice(Choice::Mode),
        "Default" => Control::Choice(Choice::Shell),
        "Previous session's directory" => Control::Choice(Choice::Folder),
        _ => return None,
    })
}

/// The wired control this piece of a page is.
fn control_of(node: &Node) -> Option<Control> {
    match &node.part {
        Part::Toggle { id, .. } => of_toggle(id),
        Part::Select(choice) => of_select(choice),
        _ => None,
    }
}

/// The controls of a tab, in the order it shows them.
pub fn order(pages: &[&Page]) -> Vec<Control> {
    fn walk(node: &Node, into: &mut Vec<Control>) {
        into.extend(control_of(node));
        if let Part::Group { nodes, .. } = &node.part {
            nodes.iter().for_each(|node| walk(node, into));
        }
    }
    let mut all = Vec::new();
    for node in pages.iter().flat_map(|page| page.nodes.iter()) {
        walk(node, &mut all);
    }
    all
}

/// The top part of a tab that holds `control`, to scroll to.
pub fn part_of(pages: &[&Page], control: Control) -> Option<usize> {
    fn holds(node: &Node, control: Control) -> bool {
        control_of(node) == Some(control)
            || matches!(&node.part, Part::Group { nodes, .. }
                if nodes.iter().any(|node| holds(node, control)))
    }
    let mut parts = pages.iter().flat_map(|page| page.nodes.iter());
    parts.position(|node| holds(node, control))
}

/// Draw the keyboard's ring around a control, over it, so nothing moves.
fn ringed(view: View, control: Control, content: AnyElement) -> gpui::Div {
    let ring = (view.cursor == Some(control)).then(|| {
        div()
            .absolute()
            .top(px(-3.0))
            .bottom(px(-3.0))
            .left(px(-3.0))
            .right(px(-3.0))
            .rounded(px(RADIUS_LG))
            .border_2()
            .border_color(rgb(GOLD400))
            .debug_selector(move || format!("{}-focused", control.id()))
    });
    div().relative().child(content).children(ring)
}

/// A wired switch, showing what is in force.
pub(super) fn toggle(view: View, control: Control, on: &OnAction) -> AnyElement {
    let now = control.on(look::current());
    let feel = if now {
        Feel::Gold(RADIUS_LG)
    } else {
        Feel::Fitted(RADIUS_LG)
    };
    let press = ShellAction::Look(Act::Press(control));
    let content = acts(control.id(), on, press, feel, switch(now));
    ringed(
        view,
        control,
        tipped(control.id(), control.tip(), content).into_any_element(),
    )
    .into_any_element()
}

/// The zoom or a choice: what is in force, and under it the list while it is
/// open.
pub(super) fn list(view: View, control: Control, on: &OnAction) -> AnyElement {
    let zoom = look::current().zoom;
    // Each line: its words, whether it is in force and what it asks for.
    let lines: Vec<(String, bool, Act)> = match control {
        Control::Choice(choice) => choice
            .answers()
            .iter()
            .enumerate()
            .map(|(at, (kept, said))| {
                let chosen = prefs::picked(choice) == *kept;
                (said.to_string(), chosen, Act::Pick(choice, at))
            })
            .collect(),
        _ => ZOOMS
            .iter()
            .map(|size| (format!("{size}%"), *size == zoom, Act::Zoom(*size)))
            .collect(),
    };
    let now = lines.iter().find(|line| line.1);
    let now = now.map_or_else(String::new, |line| line.0.clone());
    let closed = acts(
        control.id(),
        on,
        ShellAction::Look(Act::Press(control)),
        Feel::Fitted(RADIUS_MD),
        select(now.into()),
    );
    let open = (view.open == Some(control)).then(|| {
        let entries = lines.into_iter().enumerate();
        menu_panel()
            .debug_selector(move || format!("{}-list", control.id()))
            .children(entries.map(|(at, (said, chosen, act))| {
                let line = div()
                    .px(px(10.0))
                    .py(px(4.0))
                    .text_size(px(CAPTION_SIZE))
                    .when(!chosen, |line| line.text_color(rgb(TEXT_MUTED)))
                    .child(match chosen {
                        true => format!("✓ {said}"),
                        false => said,
                    });
                acts(
                    (control.id(), at),
                    on,
                    ShellAction::Look(act),
                    Feel::Fitted(RADIUS_CONTROL),
                    line,
                )
            }))
    });
    let content = div()
        .flex()
        .flex_col()
        .child(tipped(control.id(), control.tip(), closed))
        .children(open);
    ringed(view, control, content.into_any_element()).into_any_element()
}
