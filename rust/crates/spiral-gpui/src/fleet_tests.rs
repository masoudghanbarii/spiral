//! Keys, tooltips and empty states of the Fleet screen, the work items and
//! the Inspector (matrix W36 to W41, W65, W98, W103, W104).

use std::path::PathBuf;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, ItemView};
use spiral_gpui::shell::{Pane, ShellAction};

use super::{Screen, Shell};

fn item(issue: u64) -> ItemRef {
    ItemRef {
        owner: "no-such-owner".into(),
        repo: "r".into(),
        issue,
    }
}

/// A window on the work items: #1 merged, #2 building, #3 queued, in an
/// empty home of its own, with #3 selected.
fn window<'a>(
    name: &str,
    cx: &'a mut TestAppContext,
) -> (PathBuf, Entity<Shell>, &'a mut VisualTestContext) {
    let home = std::env::temp_dir().join(format!("spiral-fleet-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    assert!(std::fs::create_dir_all(&home).is_ok());
    cx.update(gpui_component::init);
    let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
    cx.simulate_resize(gpui::size(gpui::px(1600.0), gpui::px(1000.0)));
    let from = home.clone();
    shell.update_in(cx, |shell, window, cx| {
        shell.home = from;
        shell.screen = Screen::Fleet;
        shell.field = None;
        window.focus(&shell.work_focus, cx);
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
        shell.state.selected = Some(item(3));
        shell.refresh(cx);
    });
    cx.run_until_parked();
    (home, shell, cx)
}

fn press(cx: &mut VisualTestContext, keys: &str) {
    cx.simulate_keystrokes(keys);
    cx.run_until_parked();
}

/// The pointer leaves first: a tooltip that is up does not give way.
fn hovers(cx: &mut VisualTestContext, part: &str, tip: &str) {
    let part: &'static str = part.to_string().leak();
    let found = cx.debug_bounds(part);
    assert!(found.is_some(), "{part} is not drawn");
    let at = found.map(|bounds| bounds.center()).unwrap_or_default();
    for to in [gpui::point(gpui::px(1.0), gpui::px(1.0)), at] {
        cx.simulate_mouse_move(to, None, Modifiers::default());
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
    }
    let shown: &'static str = format!("tip: {tip}").leak();
    assert!(cx.debug_bounds(shown).is_some(), "{part}: {shown}");
}

fn pane(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    shell.read_with(cx, |shell, _| shell.open_pane)
}

#[gpui::test]
fn each_work_item_control_has_a_key_and_a_tooltip(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("keys", cx);
    hovers(
        cx,
        "tipped-tip-stage",
        "Step through the stages to show (T)",
    );
    hovers(cx, "tipped-tip-sort", "Change the order of the items (S)");
    hovers(cx, "tipped-tip-close-inspector", "Close the Inspector (X)");
    hovers(
        cx,
        "tipped-tip-desk-conversation",
        "The log of this item's run (C)",
    );
    hovers(cx, "tipped-tip-desk-diff", "What this item changed (D)");
    hovers(
        cx,
        "tipped-tip-desk-archive",
        "Put the item away, or bring it back (A)",
    );
    hovers(cx, "rename-start", "Rename this work item (⏎)");

    let sort = shell.read_with(cx, |shell, _| shell.state.desk.sort);
    press(cx, "s");
    assert!(shell.read_with(cx, |shell, _| shell.state.desk.sort != sort));
    let stage = shell.read_with(cx, |shell, _| shell.state.desk.stage);
    press(cx, "t");
    assert!(shell.read_with(cx, |shell, _| shell.state.desk.stage != stage));
    press(cx, "t t t t t t t t");
    shell.update(cx, |shell, cx| {
        shell.state.desk.stage = Default::default();
        shell.state.selected = Some(item(3));
        shell.refresh(cx);
    });
    cx.run_until_parked();

    // Each pane opens by its key, says what it holds or why it holds
    // nothing, and escape closes it.
    for (key, want) in [("c", Pane::Conversation), ("d", Pane::Diff)] {
        press(cx, key);
        assert_eq!(pane(&shell, cx), Some(want));
        shell.read_with(cx, |shell, _| {
            let view = shell.pane_view.as_ref();
            assert!(
                view.is_some_and(|view| !view.cards.is_empty() || !view.blank.words().is_empty())
            );
        });
        hovers(cx, "tipped-tip-close-pane", "Back to the work items (esc)");
        hovers(
            cx,
            "tipped-tip-open-github",
            "The pull request, or the issue, on GitHub (O)",
        );
        press(cx, "escape");
        assert_eq!(pane(&shell, cx), None);
    }
    // A run log that will not read is not one that is not there (W39).
    press(cx, "c");
    shell.update(cx, |shell, _| {
        shell.follow.read = true;
        shell.follow.failed = true;
        shell.refresh_pane();
        let view = shell.pane_view.as_ref();
        assert_eq!(
            view.map(|view| view.blank.words()),
            Some("The run log could not be read")
        );
    });
    press(cx, "escape");
    // A browser that will not open says so, with the address (W41).
    shell.update(cx, |shell, _| {
        shell.browser = Some(|_| Err("no browser".into()));
    });
    press(cx, "o");
    shell.update(cx, |shell, _| {
        let said = shell.toast.take().map(|(title, _)| title);
        assert_eq!(
            said.as_deref(),
            Some("The browser did not open https://github.com/no-such-owner/r/issues/3")
        );
        shell.browser = None;
    });
    press(cx, "o");
    let opened = cx.opened_url();
    assert_eq!(
        opened.as_deref(),
        Some("https://github.com/no-such-owner/r/issues/3")
    );

    press(cx, "a");
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.archived(&item(3)), Some(true));
    });
    hovers(
        cx,
        "tipped-tip-archived",
        "Show or hide the archived items (H)",
    );
    press(cx, "h");
    assert!(shell.read_with(cx, |shell, _| shell
        .rows
        .iter()
        .any(|row| row.item == item(3))));
    press(cx, "a h");
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.archived(&item(3)), Some(false));
    });

    press(cx, "x");
    assert!(shell.read_with(cx, |shell, _| shell.state.selected.is_none()));
    // With nothing selected these keys do nothing, and no pane opens.
    press(cx, "c d a o x");
    assert_eq!(pane(&shell, cx), None);
    let _ = std::fs::remove_dir_all(home);
}

#[gpui::test]
fn the_fleet_screen_is_walked_by_the_arrows_and_says_what_it_counts(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("overview", cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.act(ShellAction::OpenFleet, window, cx)
    });
    cx.run_until_parked();
    hovers(cx, "fleet-counter-0", "Runs being built now");
    hovers(
        cx,
        "fleet-counter-4",
        "Runs that stopped and wait for a decision",
    );
    let names: Vec<String> = shell.read_with(cx, |shell, _| {
        spiral_core::desk::overview(&shell.state)
            .rows
            .into_iter()
            .map(|row| row.agent.name)
            .collect()
    });
    assert!(names.len() > 1);
    hovers(
        cx,
        "fleet-agent-0",
        &format!("Show {}'s work items (↑ ↓, then ⏎)", names[0]),
    );
    // ⏎ with no row picked does nothing.
    press(cx, "enter");
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Overview));
    press(cx, "down down up down");
    assert!(cx.debug_bounds("fleet-agent-picked-1").is_some());
    press(cx, "enter");
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.screen, Screen::Fleet);
        assert_eq!(shell.state.desk.agent.as_ref(), Some(&names[1]));
    });
    hovers(
        cx,
        "tipped-tip-agent-filter",
        "Show every agent's items again (F)",
    );
    press(cx, "f");
    assert!(shell.read_with(cx, |shell, _| shell.state.desk.agent.is_none()));
    let _ = std::fs::remove_dir_all(home);
}

/// W37 and W87: with nothing to list the screen says so; it draws no row.
#[gpui::test]
fn an_empty_fleet_says_so(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("empty", cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.state.items.clear();
        shell.state.selected = None;
        shell.healthy = Some(true);
        shell.refresh(cx);
        shell.act(ShellAction::OpenFleet, window, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("fleet-agent-0").is_none());
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.blank().words(), "No work items yet");
    });
    press(cx, "up down enter");
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Overview));
    shell.update(cx, |shell, _| shell.unreadable = true);
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.blank().words(), "The trace store cannot be read");
    });
    let _ = std::fs::remove_dir_all(home);
}

/// Matrix W2, W40 and W101: the stream's state, and the two controls a diff
/// pane offers over a live or a failed read.
#[gpui::test]
fn the_stream_and_the_diff_controls_are_said_and_keyed(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("diff", cx);
    shell.update(cx, |shell, cx| {
        shell.healthy = Some(true);
        cx.notify();
    });
    cx.run_until_parked();
    hovers(
        cx,
        "tipped-stream-state",
        "Whether the agent's stream is arriving",
    );
    press(cx, "d");
    shell.update(cx, |shell, cx| {
        let diff = "diff --git a/a b/a\n@@ -0,0 +1 @@\n+a\n";
        let mut change = spiral_core::run_diff::Change::new(None, None, diff);
        change.latest = Some(0);
        shell.review.item = shell.desk_target();
        shell.review.change = Some(change);
        shell.review.read = Some(shell.now_secs());
        shell.review.reading = false;
        shell.review.failed = true;
        shell.refresh_pane();
        cx.notify();
    });
    cx.run_until_parked();
    hovers(cx, "tipped-tip-retry-read", "Read the change again (R)");
    hovers(
        cx,
        "tipped-tip-follow-latest",
        "Open the file the run wrote last (L)",
    );
    press(cx, "l");
    assert!(shell.read_with(cx, |shell, _| shell.review.following));
    press(cx, "l");
    assert!(shell.read_with(cx, |shell, _| !shell.review.following));
    let _ = std::fs::remove_dir_all(home);
}

/// W36, W37 and W65: a filter that leaves nothing and a store that cannot be
/// read are each said, and ← → open and fold a row's runs.
#[gpui::test]
fn the_filtered_and_unreadable_lists_say_so(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("filtered", cx);
    shell.update(cx, |shell, cx| {
        shell.state.items[1].indeterminate = true;
        shell.state.selected = Some(item(2));
        shell.refresh(cx);
    });
    cx.run_until_parked();
    let expanded = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| {
            let row = shell.rows.iter().find(|row| row.item == item(2));
            row.is_some_and(|row| row.expanded)
        })
    };
    press(cx, "right");
    assert!(expanded(cx));
    press(cx, "left");
    assert!(!expanded(cx));
    press(cx, "t");
    shell.read_with(cx, |shell, _| {
        assert!(shell.rows.is_empty());
        assert_eq!(shell.blank().words(), "No work items match");
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.state.items.clear();
        shell.unreadable = true;
        shell.healthy = Some(true);
        shell.act(ShellAction::OpenFleet, window, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("fleet-agent-0").is_none());
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.blank().words(), "The trace store cannot be read");
    });
    let _ = std::fs::remove_dir_all(home);
}
