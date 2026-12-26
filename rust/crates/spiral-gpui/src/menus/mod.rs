//! The title bar's menus, as the Kite frames "Menu — …" draw them. What
//! each says is [`items`], generated from the frames.

use gpui::prelude::*;
use gpui::{div, px, rgb};
use spiral_core::settings_tabs::SettingsTab;

use crate::kit::{menu_item, menu_panel};
use crate::shell::{acts, inert, OnAction, ShellAction};
use crate::theme::{CONTROL_LINE, CONTROL_SIZE, FONT_UI, GROUND, RADIUS_LG, TEXT, TITLE_WEIGHT};

#[rustfmt::skip]
mod items;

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
    Hide,
    HideOthers,
    ShowAll,
    Quit,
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
        "Hide Spiral" => Command::Hide,
        "Hide Others" => Command::HideOthers,
        "Show All" => Command::ShowAll,
        "Quit Spiral" => Command::Quit,
        "Paste" => Command::Paste,
        "Clear Command Editor" => Command::ClearField,
        "Focus Terminal Input" => Command::FocusTerminal,
        "Open Left Panel" => Command::TogglePanel,
        "Command Palette" => Command::Palette,
        "New Agent Pane" => Command::NewConversation,
        "Left Panel: Agent Conversations" | "✓ New agent conversation" => Command::Conversation,
        "Left Panel: Global Search" => Command::Find,
        "Open AI Rules" => Command::Settings(SettingsTab::Knowledge),
        "Open MCP Servers" => Command::Settings(SettingsTab::McpServers),
        "Open Team Settings" => Command::Settings(SettingsTab::Teams),
        "View Shared Blocks…" => Command::Settings(SettingsTab::SharedBlocks),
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
        _ => return None,
    })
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
        for label in ["Quit Spiral", "Open Left Panel", "Clear Blocks", "Zoom"] {
            assert!(labels.contains(&label), "{label}");
            assert!(command(label).is_some(), "{label}");
        }
        let wired = labels.iter().filter(|label| command(label).is_some());
        // "Open Left Panel", "Open AI Rules" and "Open MCP Servers" are each
        // on more than one menu.
        assert_eq!(wired.count(), 35);
    }

    /// The drawn lines, against the hands-on pass (issue #3953): the 107
    /// lines, of which 35 do something and 72 wait, drawn disabled.
    #[test]
    fn the_disabled_lines_are_the_pass_these_come_from() {
        let all: Vec<_> = MENUS.iter().flat_map(|menu| menu.items.iter()).collect();
        let wired = all.iter().filter(|item| command(item.label).is_some());
        assert_eq!((all.len(), wired.count()), (107, 35));
    }
}
