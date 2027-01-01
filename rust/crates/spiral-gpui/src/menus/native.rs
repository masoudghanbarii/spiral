//! The native macOS menu bar: the only place the running app shows its
//! menus. The window's title bar draws none.
//!
//! The menus of [`super::items`] are the Kite frames' design. Every wired
//! line of theirs stands in this system bar, carried as a [`MenuCommand`];
//! a line nothing handles yet is left out. File and Help have no frame, so
//! their lines are written here.
//! The bar is what gives the printed shortcuts their life: macOS turns a
//! bound item's key equivalent into a real system shortcut, and a click
//! dispatches the same command into the window. The keys come from
//! [`super::keys`], so one table answers for the bar and the keys.

use gpui::{App, Menu, MenuItem, SystemMenuType};

use super::{command, menu, MenuCommand};

/// The groups of the menus whose lines are chosen here, a separator
/// between each two.
const SPIRAL: &[&[&str]] = &[
    &["About Spiral"],
    &[
        "Invite People…",
        "⚙ Settings…",
        "View Latest Changelog",
        "Privacy Policy…",
    ],
    &["Hide Spiral", "Hide Others", "Show All"],
    &["Quit Spiral"],
];
const FILE: &[&[&str]] = &[
    &["New Agent Conversation", "Open Terminal"],
    &["Open Settings File"],
    &["Close Window"],
];
const HELP: &[&[&str]] = &[
    &["Spiral Documentation", "Keyboard Shortcuts"],
    &["View Latest Changelog", "Report an Issue…"],
];

/// The bar, in the order the frames' title bar names the menus: the app
/// menu first, as macOS wants it.
pub fn bar() -> Vec<Menu> {
    crate::shell::MENUS
        .into_iter()
        .map(|name| {
            let items = match name {
                "Spiral" => app_menu(),
                "File" => grouped(FILE),
                "Help" => grouped(HELP),
                _ => menu(name)
                    .into_iter()
                    .flat_map(|menu| menu.items)
                    .filter(|item| command(item.label).is_some())
                    .map(|item| wired_item(item.label))
                    .collect(),
            };
            Menu::new(name).items(items)
        })
        .filter(|menu| !menu.items.is_empty())
        .collect()
}

/// The app menu, with the system's Services before the lines that hide.
fn app_menu() -> Vec<MenuItem> {
    let mut items = grouped(SPIRAL);
    let hide = items
        .iter()
        .position(|item| matches!(item, MenuItem::Action { name, .. } if name == "Hide Spiral"));
    if let Some(at) = hide {
        let services = MenuItem::os_submenu("Services", SystemMenuType::Services);
        items.splice(at..at, [services, MenuItem::separator()]);
    }
    items
}

fn grouped(groups: &[&[&'static str]]) -> Vec<MenuItem> {
    let mut items = Vec::new();
    for group in groups {
        if !items.is_empty() {
            items.push(MenuItem::separator());
        }
        items.extend(group.iter().copied().map(wired_item));
    }
    items
}

/// A line's words without the glyph the frames draw before them: a system
/// menu has its own place for icons and check marks.
fn words(label: &str) -> &str {
    label.trim_start_matches(['⚙', '✓', ' '])
}

/// One menu line that does something, carried as its command.
fn wired_item(label: &'static str) -> MenuItem {
    MenuItem::action(
        words(label),
        MenuCommand(command(label).expect("a wired line")),
    )
}

/// Bind the bar's and the fields' keys. The keymap is one with the bar:
/// the same [`MenuCommand`] rides both, so a menu line and its key can
/// not drift apart.
pub fn bind(cx: &mut App) {
    cx.bind_keys(super::keys());
}

#[cfg(test)]
mod tests {
    use super::super::Command;
    use super::*;

    /// The bar's labels, skipping separators.
    fn labels(menu: &Menu) -> Vec<&str> {
        menu.items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_bar_shows_every_menu_in_the_frames_order() {
        let bar = bar();
        let names: Vec<_> = bar.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(names, crate::shell::MENUS);
        for menu in &bar {
            assert!(!labels(menu).is_empty(), "{} stands empty", menu.name);
        }
    }

    #[test]
    fn file_and_help_have_their_lines() {
        let bar = bar();
        let of = |name: &str| labels(bar.iter().find(|menu| menu.name.as_ref() == name).unwrap());
        assert_eq!(
            of("File"),
            [
                "New Agent Conversation",
                "Open Terminal",
                "Open Settings File",
                "Close Window"
            ]
        );
        assert_eq!(
            of("Help"),
            [
                "Spiral Documentation",
                "Keyboard Shortcuts",
                "View Latest Changelog",
                "Report an Issue…"
            ]
        );
    }

    #[test]
    fn the_app_menu_carries_the_system_lifelines() {
        let bar = bar();
        let labels = labels(bar.first().unwrap());
        for wanted in [
            "About Spiral",
            "Settings…",
            "View Latest Changelog",
            "Hide Spiral",
            "Quit Spiral",
        ] {
            assert!(
                labels.contains(&wanted),
                "{wanted} stands on no app menu: {labels:?}"
            );
        }
    }

    #[test]
    fn the_app_menu_carries_the_systems_services() {
        let bar = bar();
        assert!(bar
            .iter()
            .take(1)
            .any(|menu| menu.items.iter().any(|item| matches!(
                item,
                MenuItem::SystemMenu(menu) if menu.name.as_ref() == "Services"
            ))));
    }

    #[test]
    fn a_bar_line_does_what_its_frame_line_does() {
        for menu in bar() {
            let Some(drawn) = super::menu(&menu.name) else {
                continue;
            };
            for item in &menu.items {
                let MenuItem::Action { name, action, .. } = item else {
                    continue;
                };
                let carried = action
                    .as_any()
                    .downcast_ref::<MenuCommand>()
                    .expect("bar lines carry commands")
                    .0;
                let line = drawn
                    .items
                    .iter()
                    .find(|line| words(line.label) == name.as_ref())
                    .unwrap_or_else(|| panic!("{name} stands on no {} frame", menu.name));
                assert_eq!(Some(carried), command(line.label), "{name}");
            }
        }
    }

    /// Teams, Drive and sharing have no server, so no line offers them
    /// (#4959, B3).
    #[test]
    fn no_line_offers_what_has_no_server() {
        for menu in bar() {
            for label in labels(&menu) {
                assert!(
                    !["Team", "Shared", "Share ", "Drive", "Personal"]
                        .iter()
                        .any(|word| label.contains(word)),
                    "{label} stands on the {} menu",
                    menu.name
                );
            }
        }
    }

    /// The bar carries every key-bound command.
    #[test]
    fn every_bound_command_stands_on_the_bar() {
        let carried: Vec<Command> = bar()
            .iter()
            .flat_map(|menu| {
                menu.items.iter().filter_map(|item| match item {
                    MenuItem::Action { action, .. } => Some(
                        action
                            .as_any()
                            .downcast_ref::<MenuCommand>()
                            .expect("bar lines carry commands")
                            .0,
                    ),
                    _ => None,
                })
            })
            .collect();
        for key in super::super::keys() {
            let command = key
                .action()
                .as_any()
                .downcast_ref::<MenuCommand>()
                .expect("keys binds commands")
                .0;
            assert!(
                carried.contains(&command),
                "{command:?} is bound but stands on no bar"
            );
        }
    }
}
