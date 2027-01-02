//! The app's menus, as the Kite frames "Menu - …" draw them. What each says
//! is [`items`], generated from the frames. The app shows them in the macOS
//! menu bar ([`native`]); only the previews draw them.

use gpui::prelude::*;
use gpui::{div, rgb};
use spiral_core::settings_tabs::SettingsTab;

use crate::kit::press::Feel;
use crate::kit::{menu_item, menu_panel};
use crate::look::px;
use crate::shell::{acts, inert, OnAction, ShellAction};
use crate::theme::{
    CONTROL_LINE, CONTROL_SIZE, FONT_UI, GROUND, RADIUS_CONTROL, RADIUS_LG, TEXT, TITLE_WEIGHT,
};

#[rustfmt::skip]
mod items;

pub mod native;

pub struct Menu {
    pub name: &'static str,
    pub items: &'static [Item],
}

pub struct Item {
    pub label: &'static str,
    /// Its shortcut, or the arrow of what it opens.
    pub hint: &'static str,
}

/// What a menu line does. A line without one has nothing behind it yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Settings(SettingsTab),
    Changelog,
    Documentation,
    ReportIssue,
    SettingsFile,
    Hide,
    HideOthers,
    ShowAll,
    Quit,
    CloseWindow,
    Paste,
    ClearField,
    FocusTerminal,
    Find,
    TogglePanel,
    Palette,
    NewConversation,
    Conversation,
    NextTab,
    PreviousTab,
    ClearBlocks,
    CopyBlock,
    CopyCommand,
    CopyOutput,
    Minimize,
    Zoom,
    FullScreen,
    Front,
    /// The field edits (issue #3947): the keys the Edit menu prints, on
    /// whichever keyed field is open.
    Undo,
    Redo,
    Cut,
    Copy,
    SelectAll,
    /// The Terminal's block selection.
    PreviousBlock,
    NextBlock,
    AllBlocks,
    BlockTop,
    BlockBottom,
    AttachBlocks,
    /// The window's own tabs: the conversations and the Terminal.
    RenameTab,
    CloseTab,
    CloseOtherTabs,
    CloseTabsBelow,
    Navigation,
    History,
    /// What the Terminal's blocks are searched and marked with.
    FindInTerminal,
    FindInBlock,
    BookmarkBlock,
    /// How the app looks.
    CompactMode,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    /// The window's own tabs, as the sidebar orders them.
    MoveTabUp,
    MoveTabDown,
    /// The project's files, by name.
    FilesPalette,
    /// The sidebar of projects, with the keys in its search.
    ProjectExplorer,
    /// A line of the factory file, by number.
    GoToLine,
    /// Only the palette and the Terminal's keys ask for these.
    PreviousBookmark,
    NextBookmark,
    JumpToBottom,
}

/// Every menu that has a frame.
pub static MENUS: &[Menu] = &items::ALL;

/// The menu under this name in the title bar.
pub fn menu(name: &str) -> Option<&'static Menu> {
    MENUS.iter().find(|menu| menu.name == name)
}

pub fn command(label: &str) -> Option<Command> {
    Some(match label {
        "About Spiral" => Command::Settings(SettingsTab::About),
        "Invite People…" => Command::Settings(SettingsTab::Referrals),
        "⚙ Settings…" => Command::Settings(SettingsTab::Account),
        "Privacy Policy…" => Command::Settings(SettingsTab::Privacy),
        "View Latest Changelog" => Command::Changelog,
        "Open Settings File" => Command::SettingsFile,
        "Close Window" => Command::CloseWindow,
        "Spiral Documentation" => Command::Documentation,
        "Keyboard Shortcuts" => Command::Settings(SettingsTab::Shortcuts),
        "Report an Issue…" => Command::ReportIssue,
        "Hide Spiral" => Command::Hide,
        "Hide Others" => Command::HideOthers,
        "Show All" => Command::ShowAll,
        "Quit Spiral" => Command::Quit,
        "Paste" => Command::Paste,
        "Undo" => Command::Undo,
        "Redo" => Command::Redo,
        "Cut" => Command::Cut,
        "Copy" => Command::Copy,
        "Select All" => Command::SelectAll,
        "Clear Command Editor" => Command::ClearField,
        "Focus Terminal Input" | "Open Terminal" => Command::FocusTerminal,
        "Open Left Panel" => Command::TogglePanel,
        "Command Palette" => Command::Palette,
        "Command Search" => Command::Palette,
        "New Agent Pane" | "New Agent Conversation" => Command::NewConversation,
        "Left Panel: Agent Conversations" | "✓ New agent conversation" => Command::Conversation,
        "Left Panel: Global Search" => Command::Find,
        "Open AI Rules" => Command::Settings(SettingsTab::Knowledge),
        "Open MCP Servers" => Command::Settings(SettingsTab::McpServers),
        "Switch to Next Tab" => Command::NextTab,
        "Switch to Previous Tab" => Command::PreviousTab,
        "Clear Blocks" => Command::ClearBlocks,
        "Copy Command and Output" => Command::CopyBlock,
        "Copy Command" => Command::CopyCommand,
        "Copy Command Output" => Command::CopyOutput,
        "Minimize" => Command::Minimize,
        "Zoom" => Command::Zoom,
        "Enter Full Screen" => Command::FullScreen,
        "Bring All to Front" => Command::Front,
        "Select Previous Block" => Command::PreviousBlock,
        "Select Next Block" => Command::NextBlock,
        "Select All Blocks" => Command::AllBlocks,
        "Scroll to Top of Selected Block" => Command::BlockTop,
        "Scroll to Bottom of Selected Block" => Command::BlockBottom,
        "Attach Selection as Agent Context" => Command::AttachBlocks,
        "Rename the Current Tab" => Command::RenameTab,
        "Close the Current Tab" => Command::CloseTab,
        "Close Other Tabs" => Command::CloseOtherTabs,
        "Close Tabs Below" => Command::CloseTabsBelow,
        "Navigation Palette" => Command::Navigation,
        "Show History" => Command::History,
        "Find in Terminal" => Command::FindInTerminal,
        "Find Within Selected Block" => Command::FindInBlock,
        "Bookmark Selected Block" => Command::BookmarkBlock,
        "Compact Mode" => Command::CompactMode,
        "Zoom In" => Command::ZoomIn,
        "Zoom Out" => Command::ZoomOut,
        "Reset Zoom" => Command::ZoomReset,
        "Move Tab Up" => Command::MoveTabUp,
        "Move Tab Down" => Command::MoveTabDown,
        "Toggle Files Palette" => Command::FilesPalette,
        "Left Panel: Project Explorer" => Command::ProjectExplorer,
        "Go to Line" => Command::GoToLine,
        _ => return None,
    })
}

/// One menu command on its way through GPUI (issue #3946): the native
/// menu bar carries it as a menu item, the bound keys as a keystroke, and
/// the window answers it the same way a click on the drawn menu does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuCommand(pub Command);

impl gpui::Action for MenuCommand {
    fn boxed_clone(&self) -> Box<dyn gpui::Action> {
        Box::new(*self)
    }

    fn partial_eq(&self, action: &dyn gpui::Action) -> bool {
        action.as_any().downcast_ref::<Self>() == Some(self)
    }

    fn name(&self) -> &'static str {
        Self::name_for_type()
    }

    fn name_for_type() -> &'static str {
        "MenuCommand"
    }

    /// Commands reach the keymap only as `keys()` builds them from real
    /// values; there is nothing to load a JSON command from.
    fn build(_: gpui::private::serde_json::Value) -> gpui::Result<Box<dyn gpui::Action>> {
        Err(std::io::Error::other("MenuCommand has no JSON form").into())
    }
}

/// The keystroke each command answers, with its spot: a command of the
/// whole window is on everywhere, the field edits only where a field is
/// typing (`TextField`), the block keys only on the Terminal (`Terminal`).
/// The native menu bar shows these as a line's ⌘.
pub fn keys() -> Vec<gpui::KeyBinding> {
    let on = |strokes: &'static str, command: Command, context: Option<&'static str>| {
        gpui::KeyBinding::new(strokes, MenuCommand(command), context)
    };
    let bound =
        |strokes, command, in_field: bool| on(strokes, command, in_field.then_some("TextField"));
    let terminal = |strokes, command| on(strokes, command, Some("Terminal"));
    vec![
        bound("cmd-q", Command::Quit, false),
        bound("cmd-h", Command::Hide, false),
        bound("alt-cmd-h", Command::HideOthers, false),
        bound("cmd-m", Command::Minimize, false),
        bound("cmd-w", Command::CloseWindow, false),
        bound("ctrl-r", Command::Palette, false),
        bound("cmd-z", Command::Undo, true),
        bound("shift-cmd-z", Command::Redo, true),
        bound("cmd-x", Command::Cut, true),
        bound("cmd-c", Command::Copy, true),
        bound("cmd-v", Command::Paste, true),
        bound("cmd-a", Command::SelectAll, true),
        bound("shift-cmd-p", Command::Navigation, false),
        bound("cmd-o", Command::FilesPalette, false),
        bound("ctrl-g", Command::GoToLine, false),
        terminal("cmd-up", Command::PreviousBlock),
        terminal("cmd-down", Command::NextBlock),
        terminal("shift-cmd-up", Command::BlockTop),
        terminal("shift-cmd-down", Command::BlockBottom),
        terminal("ctrl-shift-space", Command::AttachBlocks),
        bound("cmd-=", Command::ZoomIn, false),
        bound("cmd--", Command::ZoomOut, false),
        bound("cmd-0", Command::ZoomReset, false),
        bound("ctrl-shift-left", Command::MoveTabUp, false),
        bound("ctrl-shift-right", Command::MoveTabDown, false),
        terminal("cmd-b", Command::BookmarkBlock),
        terminal("cmd-f", Command::FindInTerminal),
        bound("cmd-l", Command::FocusTerminal, false),
        // Not the Terminal's: there ⌃Space is NUL.
        on("ctrl-space", Command::NewConversation, Some("!Terminal")),
        bound("alt-cmd-o", Command::Changelog, false),
        terminal("shift-cmd-c", Command::CopyCommand),
        terminal("alt-shift-cmd-c", Command::CopyOutput),
        // Over the field's ⌘C: a field with a selection still copies that.
        on("cmd-c", Command::CopyBlock, Some("BlockPicked")),
        // The later binding wins: with a block selected, ⌘F looks in it.
        on("cmd-f", Command::FindInBlock, Some("BlockPicked")),
    ]
}

/// An open menu: its panel, as wide as the frame draws it. A line without
/// what it does is dimmed, not silent: it is drawn disabled (issue #3953).
pub fn panel(menu: &'static Menu, on: &OnAction) -> impl IntoElement {
    menu_panel()
        .w(px(300.0))
        .children(menu.items.iter().enumerate().map(|(at, item)| {
            match command(item.label) {
                Some(command) => acts(
                    ("menu-item", at),
                    on,
                    ShellAction::Menu(command),
                    Feel::Fitted(RADIUS_CONTROL),
                    menu_item(item.label.into(), item.hint.into(), true),
                )
                .into_any_element(),
                None => menu_item(item.label.into(), item.hint.into(), false).into_any_element(),
            }
        }))
}

/// Snapshot subject: one menu frame.
pub struct Preview(pub &'static Menu);

impl Render for Preview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div().size_full().bg(rgb(GROUND)).child(
            div()
                .w(px(340.0))
                .p(px(20.0))
                .rounded(px(RADIUS_LG))
                .font_family(FONT_UI)
                .child(
                    div()
                        .mb(px(10.0))
                        .text_size(px(CONTROL_SIZE))
                        .line_height(px(CONTROL_LINE))
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_color(rgb(TEXT))
                        .child(format!("{} menu", self.0.name)),
                )
                .child(panel(self.0, &inert())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_bar_names_every_drawn_menu() {
        let named: Vec<_> = crate::shell::MENUS
            .into_iter()
            .filter(|name| menu(name).is_some())
            .collect();
        assert_eq!(named.len(), MENUS.len());
    }

    /// A renamed line must not silently lose what it does.
    #[test]
    fn every_command_is_on_a_menu() {
        let labels: Vec<_> = MENUS
            .iter()
            .flat_map(|menu| menu.items.iter().map(|item| item.label))
            .collect();
        for label in [
            "Quit Spiral",
            "Open Left Panel",
            "Clear Blocks",
            "Zoom",
            "Undo",
            "Select All",
        ] {
            assert!(labels.contains(&label), "{label}");
            assert!(command(label).is_some(), "{label}");
        }
        let wired = labels.iter().filter(|label| command(label).is_some());
        // "Open Left Panel", "Open AI Rules" and "Open MCP Servers" are each
        // on more than one menu.
        assert_eq!(wired.count(), 63);
    }

    /// A keystroke as the drawn hints say it: ⌘ is the platform key,
    /// then ⇧ ⌥ ⌃, then the key itself.
    type Hint = (bool, bool, bool, bool, String);

    /// One keystroke answers one printed hint (issue #3946): a key the
    /// `keys()` table binds is the same ⌘ the drawn menus print for the
    /// same line. ⌘W closes the window by the Mac's own habit; no drawn
    /// line prints it.
    #[test]
    fn every_bound_key_is_a_line_printed_hint() {
        fn hint_keystroke(hint: &str) -> Hint {
            let mut modifiers = (false, false, false, false);
            let mut key = String::new();
            for glyph in hint.chars() {
                match glyph {
                    '⌘' => modifiers.0 = true,
                    '⇧' => modifiers.1 = true,
                    '⌥' => modifiers.2 = true,
                    '⌃' => modifiers.3 = true,
                    '↑' => key = "up".into(),
                    '↓' => key = "down".into(),
                    '←' => key = "left".into(),
                    '→' => key = "right".into(),
                    _ => key.push(glyph),
                }
            }
            let lowered = key.to_lowercase();
            assert!(
                matches!(
                    lowered.as_str(),
                    "a" | "c"
                        | "h"
                        | "l"
                        | "m"
                        | "p"
                        | "q"
                        | "r"
                        | "v"
                        | "x"
                        | "z"
                        | "up"
                        | "down"
                        | "space"
                        | "b"
                        | "f"
                        | "g"
                        | "o"
                        | "="
                        | "-"
                        | "0"
                        | "left"
                        | "right"
                ),
                "a printed key this table does not check: {lowered}"
            );
            (modifiers.0, modifiers.1, modifiers.2, modifiers.3, lowered)
        }

        let strokes: Vec<(Command, Hint)> = keys()
            .into_iter()
            .map(|key| {
                let keystroke = &key.keystrokes()[0];
                let command = key
                    .action()
                    .as_any()
                    .downcast_ref::<MenuCommand>()
                    .expect("keys binds menu commands")
                    .0;
                (
                    command,
                    (
                        keystroke.modifiers().platform,
                        keystroke.modifiers().shift,
                        keystroke.modifiers().alt,
                        keystroke.modifiers().control,
                        keystroke.key().to_string(),
                    ),
                )
            })
            .collect();
        for (bound, keystroke) in strokes {
            let labels: Vec<(&str, &str)> = MENUS
                .iter()
                .flat_map(|menu| menu.items.iter())
                .filter(|item| command(item.label) == Some(bound))
                .map(|item| (item.label, item.hint))
                .collect();
            let (label, hint) = if bound == Command::Palette {
                // The palette answers two lines; ⌃R is the Command Search's.
                *(labels
                    .iter()
                    .find(|(label, _)| *label == "Command Search")
                    .expect("Command Search is drawn"))
            } else {
                if labels.is_empty() {
                    assert!(
                        bound == Command::CloseWindow,
                        "{bound:?} is bound but no drawn line carries it"
                    );
                    continue;
                }
                labels[0]
            };
            assert_eq!(
                hint_keystroke(hint),
                keystroke,
                "{label} prints {hint} where the key answers otherwise"
            );
        }
    }

    /// The drawn lines, against the hands-on pass (issue #3953): the 107
    /// lines, of which 63 do something and 44 wait, drawn disabled.
    #[test]
    fn the_disabled_lines_are_the_pass_these_come_from() {
        let all: Vec<_> = MENUS.iter().flat_map(|menu| menu.items.iter()).collect();
        let wired = all.iter().filter(|item| command(item.label).is_some());
        assert_eq!((all.len(), wired.count()), (107, 63));
    }
}
