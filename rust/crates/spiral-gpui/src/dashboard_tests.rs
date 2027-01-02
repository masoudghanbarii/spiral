//! Click-through of the project's tabs and Dashboard (matrix W59, W78 to
//! W87).

use std::path::PathBuf;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use spiral_core::dashboard::FilterAct;
use spiral_core::serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_gpui::folders;
use spiral_gpui::screens::dashboard::Tab;
use spiral_gpui::shell::ShellAction;
use spiral_store::trace::TraceStore;

use super::{Screen, Shell};

/// A window in one project whose home holds nothing yet.
fn window<'a>(
    name: &str,
    cx: &'a mut TestAppContext,
) -> (PathBuf, Entity<Shell>, &'a mut VisualTestContext) {
    let root = std::env::temp_dir().join(format!("spiral-dash-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (home, dir) = (root.join("home"), root.join("alpha"));
    assert!(std::fs::create_dir_all(&home).is_ok());
    assert!(std::fs::create_dir_all(&dir).is_ok());
    assert_eq!(folders::add(&home, &dir, &[]), Ok(()));
    cx.update(gpui_component::init);
    cx.executor().allow_parking();
    let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
    let from = home.clone();
    shell.update(cx, |shell, cx| {
        shell.home = from.clone();
        shell.take(folders::read(
            &folders::added(&from).unwrap_or_default(),
            &[],
        ));
        shell.refresh_talk(cx);
        cx.notify();
    });
    cx.run_until_parked();
    (home, shell, cx)
}

fn record(home: &PathBuf, ts: &str, kind: &str, factory: &str, attrs: Value) {
    record_on(1, home, ts, kind, factory, attrs);
}

/// `record` on another item, so it counts as another run.
fn record_on(issue: u64, home: &PathBuf, ts: &str, kind: &str, factory: &str, attrs: Value) {
    let item = ItemRef {
        owner: "o".into(),
        repo: "r".into(),
        issue,
    };
    let span = Span::new(
        span_id("t", &format!("{kind}:{ts}")),
        ts.into(),
        Some(item),
        kind.starts_with("run_").then_some(1),
        Stage::Build,
        kind,
        "daemon",
        factory,
        attrs.as_object().cloned().unwrap_or_default(),
    );
    let store = TraceStore::open(home);
    assert!(store.is_ok_and(|store| store.append(&span).is_ok()));
}

fn act(shell: &Entity<Shell>, cx: &mut VisualTestContext, action: ShellAction) {
    shell.update_in(cx, |shell, window, cx| shell.act(action, window, cx));
    cx.run_until_parked();
}

fn click(cx: &mut VisualTestContext, part: &str) {
    let part: &'static str = part.to_string().leak();
    let at = cx.debug_bounds(part);
    assert!(at.is_some(), "{part} is not drawn");
    if let Some(at) = at {
        cx.simulate_click(at.center(), Modifiers::none());
        cx.run_until_parked();
    }
}

fn hovers(cx: &mut VisualTestContext, part: &'static str, tip: &str) {
    let at = cx.debug_bounds(part);
    assert!(at.is_some(), "{part} is not drawn");
    let at = at.map(|bounds| bounds.center()).unwrap_or_default();
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let shown: &'static str = format!("tip: {tip}").leak();
    assert!(cx.debug_bounds(shown).is_some(), "{shown}");
}

fn screen(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Screen {
    shell.read_with(cx, |shell, _| shell.screen)
}

fn runs(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<usize> {
    shell.read_with(cx, |shell, _| {
        shell
            .dashboard
            .view
            .report
            .as_ref()
            .map(|report| report.runs)
    })
}

#[gpui::test]
fn the_tabs_switch_the_view_by_mouse_and_keys(cx: &mut TestAppContext) {
    let (_, shell, cx) = window("tabs", cx);
    hovers(
        cx,
        "tab-Dashboard",
        "What this project's runs have recorded (⌃5)",
    );
    click(cx, "tab-Dashboard");
    assert_eq!(screen(&shell, cx), Screen::Dashboard);
    click(cx, "tab-Skills");
    assert_eq!(screen(&shell, cx), Screen::Library);
    click(cx, "tab-Agents");
    assert_eq!(screen(&shell, cx), Screen::Library);
    click(cx, "tab-Factory");
    assert_eq!(screen(&shell, cx), Screen::Factory);
    click(cx, "tab-Sessions");
    assert_eq!(screen(&shell, cx), Screen::NewConversation);
    cx.simulate_keystrokes("ctrl-5");
    assert_eq!(screen(&shell, cx), Screen::Dashboard);
    cx.simulate_keystrokes("escape");
    assert_eq!(screen(&shell, cx), Screen::NewConversation);
    act(&shell, cx, ShellAction::OpenFleet);
    assert!(
        cx.debug_bounds("tab-Dashboard").is_none(),
        "not a project's"
    );
}

#[gpui::test]
fn an_empty_store_draws_no_number_and_a_broken_one_says_so(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("empty", cx);
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    assert_eq!(runs(&shell, cx), Some(0));
    shell.read_with(cx, |shell, _| {
        let report = shell.dashboard.view.report.clone().unwrap_or_default();
        let figures = spiral_gpui::screens::dashboard::headline(&report);
        assert!(figures.iter().all(|(_, said)| said.is_err()));
    });
    assert!(cx.debug_bounds("dashboard-error").is_none());

    assert!(std::fs::write(home.join("traces"), "not a folder").is_ok());
    cx.simulate_keystrokes("f");
    cx.run_until_parked();
    assert!(cx.debug_bounds("dashboard-error").is_some());
    assert!(std::fs::remove_file(home.join("traces")).is_ok());
    click(cx, "retry");
    assert!(cx.debug_bounds("dashboard-error").is_none());
}

#[gpui::test]
fn the_filters_scope_the_figures_by_mouse_and_keys(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("filters", cx);
    record(
        &home,
        "2026-12-01T00:00:00Z",
        "run_started",
        "aaa",
        json!({}),
    );
    record(
        &home,
        "2026-12-01T01:00:00Z",
        "run_finished",
        "aaa",
        json!({}),
    );
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    // The folder names no repository, so it opens on none but its own.
    assert_eq!(runs(&shell, cx), Some(0));
    act(&shell, cx, ShellAction::Dashboard(FilterAct::Repo(None)));
    assert_eq!(runs(&shell, cx), Some(1));
    for panel in [
        "panel-quality",
        "panel-per-day",
        "panel-attention",
        "panel-learning",
        "panel-blocked",
        "panel-interventions",
        "panel-cost",
        "panel-bottlenecks",
        "panel-story",
    ] {
        assert!(cx.debug_bounds(panel).is_some(), "{panel}");
    }
    hovers(
        cx,
        "repo-o/r",
        "Only the runs of o/r (R steps through them)",
    );
    click(cx, "repo-o/r");
    click(cx, "version-aaa");
    let filter = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| shell.dashboard.view.filtering.filter.clone())
    };
    assert_eq!(filter(cx).repo.as_deref(), Some("o/r"));
    assert_eq!(filter(cx).version.as_deref(), Some("aaa"));
    cx.simulate_keystrokes("r v");
    assert_eq!(filter(cx).repo, None);
    assert_eq!(filter(cx).version, None);

    click(cx, "date");
    hovers(cx, "calendar-apply", "Count only the picked days (A)");
    // A week is one row: its Monday and Sunday sit level. Of three weeks
    // around today, at least one lies wholly in the month shown.
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| (since.as_secs() / 86_400) as i64);
    let monday = today - (today + 3).rem_euclid(7);
    let row = [monday - 7, monday, monday + 7].iter().find_map(|first| {
        let mon = cx.debug_bounds(format!("day-{first}").leak())?;
        Some((mon, cx.debug_bounds(format!("day-{}", first + 6).leak())?))
    });
    assert!(row.is_some_and(|(mon, sun)| mon.origin.y == sun.origin.y));
    // The calendar opens on today: two ends, a week apart, then Apply.
    cx.simulate_keystrokes("enter up enter a");
    let range = filter(cx).range;
    assert!(range.is_some_and(|(from, to)| to - from == 7));
    assert_eq!(runs(&shell, cx), Some(0), "the run is older");
    cx.simulate_keystrokes("d 0");
    assert_eq!(filter(cx).range, None);
    assert_eq!(runs(&shell, cx), Some(1));
    click(cx, "date");
    // A custom range forgets the ends, and picks start over.
    click(cx, "calendar-custom");
    let ends = shell.read_with(cx, |shell, _| {
        let open = shell.dashboard.view.filtering.calendar.as_ref();
        open.map(|open| (open.custom, open.from, open.to))
    });
    assert_eq!(ends, Some((true, None, None)));
    click(cx, "calendar-7");
    assert!(filter(cx).range.is_some());
    click(cx, "date");
    cx.simulate_keystrokes("escape");
    assert_eq!(
        screen(&shell, cx),
        Screen::Dashboard,
        "only the calendar closes"
    );
}

/// K18: Apply on a custom range with no day picked closes the calendar and
/// keeps the days that were counted.
#[gpui::test]
fn apply_with_no_custom_day_keeps_the_days(cx: &mut TestAppContext) {
    let (_, shell, cx) = window("noday", cx);
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    click(cx, "date");
    click(cx, "calendar-7");
    let filtering = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| {
            let filtering = &shell.dashboard.view.filtering;
            (filtering.filter.range, filtering.calendar.is_some())
        })
    };
    let (week, _) = filtering(cx);
    assert!(week.is_some());
    click(cx, "date");
    assert!(cx.debug_bounds("calendar-picked").is_some());
    click(cx, "calendar-custom");
    click(cx, "calendar-apply");
    assert_eq!(filtering(cx), (week, false));
}

/// W87: each figure along the top says what it counts.
#[gpui::test]
fn each_headline_figure_is_said(cx: &mut TestAppContext) {
    let (_, shell, cx) = window("figures", cx);
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    for (figure, tip) in [
        ("figure-merged", "Pull requests merged in the range"),
        ("figure-time", "From queued to merged, the median"),
        ("figure-every", "The average time between two merges"),
        (
            "figure-done",
            "Verifier verdicts that passed, of all of them",
        ),
        ("figure-eval", "A run's eval score, once Spiral records one"),
    ] {
        hovers(cx, figure, tip);
    }
}

/// The charts of K17 and K18 draw from two versions' runs.
#[gpui::test]
fn two_versions_draw_the_lines_and_the_dots(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("charts", cx);
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(2400.0)));
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    let attrs = json!({"outcome": "verified", "usage_cost": 2.0});
    for (issue, ts, version) in [
        (1, "2026-12-01T00:00:00Z", "aaa"),
        (2, "2026-12-02T00:00:00Z", "bbb"),
    ] {
        record_on(issue, &home, ts, "run_started", version, attrs.clone());
        record_on(issue, &home, ts, "run_finished", version, attrs.clone());
        // The verified rate is over shipped runs, so each one merges.
        let later = ts.replace("T00:", "T01:");
        record_on(issue, &home, &later, "pr_merged", version, json!({}));
    }
    // The folder names no repository, so every repository is asked for.
    act(&shell, cx, ShellAction::Dashboard(FilterAct::Repo(None)));
    cx.simulate_keystrokes("f");
    cx.run_until_parked();
    assert!(cx.debug_bounds("quality-lines").is_some());
    assert!(cx.debug_bounds("cost-dots").is_some());
}

#[gpui::test]
fn a_project_with_no_runs_shows_none_of_another(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("own", cx);
    record(
        &home,
        "2026-12-01T00:00:00Z",
        "run_started",
        "aaa",
        json!({}),
    );
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    shell.read_with(cx, |shell, _| {
        let report = shell.dashboard.view.report.clone().unwrap_or_default();
        assert_eq!(report.runs, 0);
        assert!(shell.dashboard.view.filtering.filter.repo.is_some());
    });
}

#[test]
fn a_remote_address_names_its_repository() {
    for url in [
        "git@github.com:o/r.git\n",
        "https://github.com/o/r",
        "ssh://git@host/o/r.git/",
    ] {
        assert_eq!(super::slug_of(url).as_deref(), Some("o/r"), "{url}");
    }
}

/// Matrix W78 and W82 to W86: each panel says what it is under the pointer, and the
/// keys scroll, read again and leave.
#[gpui::test]
fn each_panel_is_said_and_the_page_answers_the_keys(cx: &mut TestAppContext) {
    let (home, shell, cx) = window("panels", cx);
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(1800.0)));
    act(&shell, cx, ShellAction::ProjectTab(Tab::Dashboard));
    for (panel, tip) in [
        (
            "panel-quality",
            "Each factory version's runs: verdicts passed, CI green first time, runs failed",
        ),
        ("panel-attention", "Human minutes per merged pull request"),
        (
            "panel-learning",
            "From an improvement's first record to its being kept by its trial",
        ),
        (
            "panel-blocked",
            "Proposals of spiral analyze that asked to change a frozen path",
        ),
        (
            "panel-bottlenecks",
            "Where runs spent time, the longest total first",
        ),
        (
            "panel-interventions",
            "Force starts, stops, answered questions and review decisions",
        ),
        (
            "panel-cost",
            "The usage cost the runs record, beside their verified rate",
        ),
    ] {
        cx.simulate_mouse_move(
            gpui::point(gpui::px(1.0), gpui::px(1.0)),
            None,
            Modifiers::default(),
        );
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        hovers(cx, panel, tip);
    }
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(500.0)));
    cx.run_until_parked();
    let at = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| shell.dashboard.scroll.offset().y)
    };
    let top = at(&shell, cx);
    cx.simulate_keystrokes("down");
    assert!(at(&shell, cx) < top, "the arrows scroll");
    assert!(std::fs::write(home.join("traces"), "not a folder").is_ok());
    cx.simulate_keystrokes("f");
    cx.run_until_parked();
    shell.read_with(cx, |shell, _| assert!(shell.dashboard.view.error.is_some()));
    cx.simulate_keystrokes("escape");
    assert_eq!(screen(&shell, cx), Screen::NewConversation);
}

/// Matrix W59: with no project the tabs' keys say why they do nothing.
#[gpui::test]
fn a_tab_with_no_project_says_why(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
    cx.run_until_parked();
    shell.update_in(cx, |shell, window, cx| {
        shell.state.desk.place = None;
        shell.open_tab(Tab::Dashboard, window, cx);
    });
    shell.read_with(cx, |shell, _| {
        assert_eq!(
            shell.toast.as_ref().map(|toast| toast.0.as_str()),
            Some("Open a project first")
        );
    });
}
