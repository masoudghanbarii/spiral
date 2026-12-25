//! The native macOS menu bar (issue #3946), beside the drawn menus.
//!
//! The drawn menus of [`super::items`] are the Kite frames' design: they
//! stand in the window's title bar. Every wired line of theirs also
//! stands in this system bar, with the same words and the same ⌘, carried
//! as a [`MenuCommand`]; a line nothing handles yet stands in neither.
//! The bar is what gives the printed shortcuts their life: macOS turns a
//! bound item's key equivalent into a real system shortcut, and a click
//! dispatches the same command into the window. The keys come from
//! [`super::keys`], so one table answers for the bar and the keys.

use gpui::{App, Menu, MenuItem};

use super::{command, MenuCommand, MENUS};

/// The bar: the app menu first, as macOS wants it, then the frames'
/// menus in the order the frames stack them, each reduced to its wired
/// lines.
pub fn bar() -> Vec<Menu> {
    let mut bar = Vec::new();
    let app = MENUS.iter().find(|menu| menu.name == "Spiral");
    if let Some(menu) = app {
        let mut items = vec![wired_item("About Spiral")];
        items.push(MenuItem::separator());
        for line in ["Invite People…", "⚙ Settings…", "Privacy Policy…"] {
            items.push(wired_item(line));
        }
        items.push(MenuItem::separator());
        for line in ["Hide Spiral", "Hide Others", "Show All"] {
            items.push(wired_item(line));
        }
        items.push(MenuItem::separator());
        items.push(wired_item("Quit Spiral"));
        bar.push(Menu::new(menu.name).items(items));
    }
    for menu in MENUS.iter().filter(|menu| menu.name != "Spiral") {
        let items: Vec<MenuItem> = menu
            .items
            .iter()
            .map(|item| item.label)
            .filter(|label| command(label).is_some())
            .map(wired_item)
            .collect();
        if !items.is_empty() {
            bar.push(Menu::new(menu.name).items(items));
        }
    }
    bar
}

/// One menu line that does something, carried as its command.
fn wired_item(label: &'static str) -> MenuItem {
    MenuItem::action(label, MenuCommand(command(label).expect("a wired line")))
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
    fn the_bar_names_the_drawn_menus_the_shell_shows() {
        let bar = bar();
        assert_eq!(
            bar.first().unwrap().name.as_ref(),
            "Spiral",
            "the app menu leads"
        );
        for menu in &bar {
            assert!(
                MENUS.iter().any(|drawn| drawn.name == menu.name.as_ref()),
                "{} stands on no frame",
                menu.name
            );
            assert!(!menu.items.is_empty(), "{} stands empty", menu.name);
            for label in labels(menu) {
                assert!(
                    command(label).is_some(),
                    "{label} stands on the bar doing nothing"
                );
            }
        }
    }

    #[test]
    fn the_app_menu_carries_the_system_lifelines() {
        let bar = bar();
        let labels = labels(bar.first().unwrap());
        for wanted in ["About Spiral", "⚙ Settings…", "Hide Spiral", "Quit Spiral"] {
            assert!(
                labels.contains(&wanted),
                "{wanted} stands on no app menu: {labels:?}"
            );
        }
    }

    #[test]
    fn a_bar_line_and_its_drawn_line_do_the_same_thing() {
        for menu in bar() {
            let drawn = MENUS
                .iter()
                .find(|drawn| drawn.name == menu.name.as_ref())
                .expect("the bar names drawn menus");
            for item in &menu.items {
                let MenuItem::Action { name, action, .. } = item else {
                    continue;
                };
                let carried = action
                    .as_any()
                    .downcast_ref::<MenuCommand>()
                    .expect("bar lines carry commands")
                    .0;
                assert_eq!(
                    Some(carried),
                    command(name),
                    "{name} does another thing on the bar than in the window"
                );
                assert!(
                    drawn.items.iter().any(|line| line.label == name.as_ref()),
                    "{name} stands on no drawn {} menu",
                    menu.name
                );
            }
        }
    }

    /// The bar carries every key-bound command; ⌘W is the window's own
    /// key by the Mac's habit, printed by no drawn line.
    #[test]
    fn every_bound_command_but_close_window_stands_on_the_bar() {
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
                command == Command::CloseWindow || carried.contains(&command),
                "{command:?} is bound but stands on no bar"
            );
        }
    }
}
