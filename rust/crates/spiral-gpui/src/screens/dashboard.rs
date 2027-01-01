//! The Kite frames "Project - Dashboard analytics" (`173368d7`) and
//! "Dashboard - date filter open" (`0fe79851`), and the project's tab strip.
//!
//! What it shows is [`spiral_core::dashboard`]; this paints it. A panel with
//! nothing recorded says why in words and never draws a number.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, relative, rgb, SharedString};
use spiral_core::dashboard::{
    civil, day_at, month_days, Calendar, FilterAct, Filtering, Report, VersionRow, UNVERSIONED,
};

use crate::kit::press::Feel;
use crate::kit::{loader, Tip};
use crate::look::px;
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_SIZE, CONTROL_SIZE, ERROR, FONT_DISPLAY, FONT_UI, GOLD400,
    GOLD700, GOLD900, LABEL_SIZE, ON_GOLD, PAGE_TITLE_SIZE, RADIUS_CONTROL, RADIUS_LG, RADIUS_MD,
    RADIUS_SM, SECTION_TITLE_SIZE, SPACE_S1, SPACE_S2, SPACE_S3, SPACE_S4, SUCCESS, SURFACE1,
    SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT,
};

/// The project's tabs, in the order the frames draw them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Sessions,
    Agents,
    Skills,
    Factory,
    Dashboard,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Sessions,
        Tab::Agents,
        Tab::Skills,
        Tab::Factory,
        Tab::Dashboard,
    ];

    /// Its words, the key that opens it and what its tooltip says.
    pub fn parts(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Tab::Sessions => ("Sessions", "1", "This project's conversation or Terminal"),
            Tab::Agents => ("Agents", "2", "The agents of this project"),
            Tab::Skills => ("Skills", "3", "The skills in this project's folder"),
            Tab::Factory => ("Factory", "4", "This project's factory line"),
            Tab::Dashboard => ("Dashboard", "5", "What this project's runs have recorded"),
        }
    }
}

/// What the screen is painted from.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub project: SharedString,
    /// `None` until the store has been read once.
    pub report: Option<Rc<Report>>,
    pub filtering: Filtering,
    /// Why the store did not read.
    pub error: Option<String>,
    pub today: i64,
}

/// Say what a thing is while the pointer rests on it.
fn said(id: String, tip: impl Into<SharedString>, content: impl IntoElement) -> impl IntoElement {
    let tip = tip.into();
    let selector = id.clone();
    div()
        .id(SharedString::from(format!("said-{id}")))
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        .child(content)
}

/// A control: its tooltip, and the one action a click sends.
fn control(
    id: String,
    tip: impl Into<SharedString>,
    action: ShellAction,
    on: &OnAction,
    content: impl IntoElement,
) -> impl IntoElement {
    let press = SharedString::from(format!("press-{id}"));
    said(
        id,
        tip,
        acts(press, on, action, Feel::Fitted(RADIUS_CONTROL), content),
    )
}

fn chip(label: SharedString, selected: bool) -> gpui::Div {
    div()
        .px(px(SPACE_S3))
        .py(px(4.0))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(rgb(if selected { GOLD400 } else { BORDER_STRONG }))
        .when(selected, |chip| chip.bg(rgb(GOLD900)))
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .text_color(rgb(TEXT))
        .child(label)
}

/// The project's tab strip: Sessions, Agents, Skills, Factory, Dashboard.
pub fn project_tabs(active: Tab, on: &OnAction) -> impl IntoElement {
    div()
        .debug_selector(|| "project-tabs".into())
        .flex()
        .flex_row()
        .flex_shrink_0()
        .gap(px(SPACE_S4))
        .px(px(18.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .font_family(FONT_UI)
        .children(Tab::ALL.into_iter().map(|tab| {
            let (label, key, tip) = tab.parts();
            let here = tab == active;
            control(
                format!("tab-{label}"),
                format!("{tip} (⌃{key})"),
                ShellAction::ProjectTab(tab),
                on,
                div()
                    .py(px(SPACE_S2))
                    .border_b_2()
                    .border_color(if here {
                        rgb(GOLD400).into()
                    } else {
                        gpui::transparent_black()
                    })
                    .text_size(px(CONTROL_SIZE))
                    .line_height(px(17.0))
                    .text_color(rgb(if here { TEXT } else { TEXT_SOFT }))
                    .child(label),
            )
        }))
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `21 Dec`, from a day number.
pub fn short_day(day: i64) -> String {
    let (_, month, date) = civil(day);
    let name = MONTHS.get((month - 1) as usize).copied().unwrap_or("");
    let short: String = name.chars().take(3).collect();
    format!("{date} {short}")
}

fn range_words(range: Option<(i64, i64)>) -> String {
    match range {
        None => "All time".into(),
        Some((from, to)) if from == to => short_day(from),
        Some((from, to)) => format!("{} – {}", short_day(from), short_day(to)),
    }
}

/// A length of time, in the unit that reads best.
pub fn span_words(seconds: f64) -> String {
    match seconds {
        s if s < 90.0 => format!("{s:.0} s"),
        s if s < 5400.0 => format!("{:.1} min", s / 60.0),
        s if s < 172_800.0 => format!("{:.1} h", s / 3600.0),
        s => format!("{:.1} days", s / 86_400.0),
    }
}

fn percent(rate: Option<f64>) -> String {
    rate.map_or_else(|| "n/a".into(), |rate| format!("{:.0}%", rate * 100.0))
}

/// What one card says: a figure with its note, or why there is none.
type Said = Result<(String, String), &'static str>;

/// The five figures along the top.
pub fn headline(report: &Report) -> [(&'static str, Said); 5] {
    let no_merges = "No merge is recorded: GitHub facts have not been ingested.";
    let merged = match report.merged {
        Some(count) => Ok((count.to_string(), "in the range".to_string())),
        None => Err(no_merges),
    };
    let time = match report.time_per_pr_s {
        Some(secs) => Ok((span_words(secs), "median, queued to merged".to_string())),
        None => Err("No merge with its queued time in the range."),
    };
    let every = match report.merge_every_s {
        Some(secs) => Ok((span_words(secs), "between merges, on average".to_string())),
        None => Err("Fewer than two merges in the range."),
    };
    let done = match report.done {
        Some((passed, all)) => Ok((
            percent(Some(passed as f64 / all as f64)),
            format!("{passed} of {all} verdicts passed"),
        )),
        None => Err("No verifier verdict is recorded in the range."),
    };
    [
        ("PRS MERGED", merged),
        ("TIME PER PR", time),
        ("ONE MERGE EVERY", every),
        ("DONE RATE", done),
        ("EVAL SCORE", Err("Spiral records no eval score for a run.")),
    ]
}

/// What each figure along the top counts, in `headline`'s order.
const ABOUT: [(&str, &str); 5] = [
    ("figure-merged", "Pull requests merged in the range"),
    ("figure-time", "From queued to merged, the median"),
    ("figure-every", "The average time between two merges"),
    (
        "figure-done",
        "Verifier verdicts that passed, of all of them",
    ),
    ("figure-eval", "A run's eval score, once Spiral records one"),
];

fn card(title: &'static str, id: &'static str, tip: &'static str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .min_w(px(0.0))
        .p(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(said(
            format!("panel-{id}"),
            tip,
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(CONTROL_SIZE))
                .child(title),
        ))
}

fn note(words: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .text_color(rgb(TEXT_MUTED))
        .child(words.into())
}

fn figure(words: impl Into<SharedString>) -> gpui::Div {
    div()
        .font_family(FONT_DISPLAY)
        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
        .text_size(px(SECTION_TITLE_SIZE))
        .child(words.into())
}

/// A bar filled to `share` of its width.
fn bar(share: f64, color: u32) -> impl IntoElement {
    div()
        .h(px(6.0))
        .w_full()
        .rounded(px(RADIUS_CONTROL))
        .bg(rgb(SURFACE2))
        .child(
            div()
                .h_full()
                .w(relative(share.clamp(0.0, 1.0) as f32))
                .rounded(px(RADIUS_CONTROL))
                .bg(rgb(color)),
        )
}

fn line(name: impl Into<SharedString>, value: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .justify_between()
        .gap(px(SPACE_S3))
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .child(div().min_w(px(0.0)).truncate().child(name.into()))
        .child(div().flex_shrink_0().child(value.into()))
}

fn version_words(version: &str) -> String {
    match version {
        UNVERSIONED => "unversioned".into(),
        other => other.chars().take(7).collect(),
    }
}

fn quality(report: &Report) -> gpui::Div {
    let panel = card(
        "Quality by Spiral version",
        "quality",
        "Each factory version's runs: verdicts passed, CI green first time, runs failed",
    );
    if report.rows.is_empty() {
        return panel.child(note("No finished or running run is recorded in the range."));
    }
    let panel = match report.rows.len() {
        0 | 1 => panel,
        _ => panel.child(quality_lines(&report.rows)),
    };
    panel
        .children(report.rows.iter().map(|row| {
            let metrics = &row.metrics;
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(line(
                    format!(
                        "{} · {}",
                        version_words(&row.version),
                        row.first_day.map_or_else(String::new, short_day)
                    ),
                    format!(
                        "{} runs · verified {} · first-pass CI {} · failed {}",
                        metrics.runs,
                        percent(metrics.verifier_pass_rate),
                        percent(metrics.first_pass_ci_rate),
                        percent(metrics.fail_rate),
                    ),
                ))
                .when_some(metrics.verifier_pass_rate, |row, rate| {
                    row.child(bar(rate, SUCCESS))
                })
        }))
        .when(
            report.rows.iter().all(|row| {
                row.metrics.verifier_pass_rate.is_none() && row.metrics.first_pass_ci_rate.is_none()
            }),
            |panel| {
                panel.child(note(
                    "n/a means no run records it: verdicts and CI results come from GitHub.",
                ))
            },
        )
}

/// The height of the line and scatter charts.
const CHART_HEIGHT: f32 = 120.0;

/// A rate of each version, as one line of the quality chart.
type Rate = fn(&VersionRow) -> Option<f64>;

/// The lines of the quality chart: what each is, its colour and its figure.
const RATES: [(&str, u32, Rate); 3] = [
    ("Verified", SUCCESS, |row| row.metrics.verifier_pass_rate),
    ("First-pass CI", TEXT, |row| row.metrics.first_pass_ci_rate),
    ("Failed", TEXT_MUTED, |row| row.metrics.fail_rate),
];

/// The three rates over the versions, 0 at the foot and 100% at the top. A
/// version that records no rate breaks its line.
fn quality_lines(rows: &[VersionRow]) -> gpui::Div {
    let series: Vec<(u32, Vec<Option<f64>>)> = RATES
        .iter()
        .map(|(_, color, rate)| (*color, rows.iter().map(rate).collect()))
        .collect();
    let count = rows.len();
    let plot = gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let column = bounds.size.width / count as f32;
            for (color, rates) in &series {
                let at = |version: usize, rate: f64| {
                    bounds.origin
                        + gpui::point(
                            column * (version as f32 + 0.5),
                            px((1.0 - rate as f32) * (CHART_HEIGHT - 8.0) + 4.0),
                        )
                };
                let mut last = None;
                for (version, rate) in rates.iter().enumerate() {
                    let Some(rate) = rate else {
                        last = None;
                        continue;
                    };
                    let here = at(version, *rate);
                    let mut path = gpui::PathBuilder::stroke(px(2.0));
                    // A lone point still shows, as a short dash.
                    path.move_to(last.unwrap_or(here - gpui::point(px(3.0), px(0.0))));
                    path.line_to(here);
                    if let Ok(path) = path.build() {
                        window.paint_path(path, rgb(*color));
                    }
                    last = Some(here);
                }
            }
        },
    )
    .w_full()
    .h(px(CHART_HEIGHT));
    div()
        .debug_selector(|| "quality-lines".into())
        .flex()
        .flex_col()
        .gap(px(SPACE_S1))
        .text_size(px(CAPTION_SIZE))
        .text_color(rgb(TEXT_MUTED))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(SPACE_S3))
                .children(RATES.iter().map(|(name, color, _)| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(SPACE_S1))
                        .child(div().w(px(12.0)).h(px(2.0)).bg(rgb(*color)))
                        .child(*name)
                })),
        )
        .child(plot)
        .child(div().flex().flex_row().children(rows.iter().map(|row| {
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .flex()
                .justify_center()
                .child(version_words(&row.version))
        })))
}

/// Each version's cost per costed run and verified rate, where it records
/// both. The total would only say which version ran more.
fn per_run(rows: &[VersionRow]) -> Vec<(&VersionRow, f64, f64)> {
    rows.iter()
        .filter_map(|row| {
            let cost = row.cost? / row.costed_runs.max(1) as f64;
            Some((row, cost, row.metrics.verifier_pass_rate?))
        })
        .collect()
}

/// A dot for each version: cost per run to the right, rate upward.
/// One dot for versions that fall on the same spot, named for all of them,
/// so that no name covers another.
fn named(dots: Vec<(&VersionRow, f64, f64)>) -> Vec<(String, f64, f64)> {
    let mut out: Vec<(String, f64, f64)> = Vec::new();
    for (row, cost, rate) in dots {
        let name = version_words(&row.version);
        match out.iter_mut().find(|dot| (dot.1, dot.2) == (cost, rate)) {
            Some(dot) => dot.0 = format!("{}, {name}", dot.0),
            None => out.push((name, cost, rate)),
        }
    }
    out
}

fn cost_dots(rows: &[VersionRow]) -> Option<gpui::Div> {
    let dots = per_run(rows);
    let most = dots.iter().map(|(_, cost, _)| *cost).fold(0.0, f64::max);
    (!dots.is_empty()).then(|| {
        let plot = div()
            .relative()
            .w_full()
            .h(px(CHART_HEIGHT))
            .border_l_1()
            .border_b_1()
            .border_color(rgb(BORDER))
            .children(named(dots).into_iter().map(|(names, cost, rate)| {
                div()
                    .absolute()
                    // Room on the right for the dearest dot and its name.
                    .left(relative((cost / most.max(f64::EPSILON) * 0.8) as f32))
                    .bottom(px(rate as f32 * (CHART_HEIGHT - 16.0)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S1))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded(px(RADIUS_SM))
                            .bg(rgb(TEXT_SOFT)),
                    )
                    .child(names)
            }));
        div()
            .debug_selector(|| "cost-dots".into())
            .flex()
            .flex_col()
            .gap(px(SPACE_S1))
            .text_size(px(CAPTION_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child("↑ verified")
            .child(plot)
            .child(div().flex().justify_end().child("cost per run →"))
    })
}

/// The tallest column of the merges-per-day chart.
const PER_DAY_HEIGHT: f64 = 112.0;

fn per_day(report: &Report) -> gpui::Div {
    let panel = card(
        "PRs merged per day",
        "per-day",
        "Merged pull requests by UTC day, the last 14 days that have any",
    );
    let most = report.per_day.iter().map(|(_, count)| *count).max();
    let Some(most) = most else {
        return panel.child(note(match report.merged {
            None => "No merge is recorded: GitHub facts have not been ingested.",
            Some(_) => "No merge in the range.",
        }));
    };
    // Columns as the frame draws them, the best day in gold.
    panel.child(
        div()
            .flex()
            .flex_row()
            .items_end()
            .justify_between()
            .gap(px(SPACE_S1))
            .children(report.per_day.iter().map(|(day, count)| {
                let share = *count as f64 / most as f64;
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(SPACE_S1))
                    .text_size(px(CAPTION_SIZE))
                    .child(count.to_string())
                    .child(
                        div()
                            .w_full()
                            .max_w(px(34.0))
                            .h(px((share * PER_DAY_HEIGHT).max(2.0) as f32))
                            .rounded(px(RADIUS_SM))
                            .bg(rgb(if *count == most {
                                GOLD400
                            } else {
                                BORDER_STRONG
                            })),
                    )
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_color(rgb(TEXT_MUTED))
                            .child(short_day(*day)),
                    )
            })),
    )
}

fn budget() -> gpui::Div {
    card(
        "Human attention budget",
        "attention",
        "Human minutes per merged pull request",
    )
    .child(note(
        "Nothing records the minutes a person spends approving, reviewing or unblocking, so there \
         is no figure.",
    ))
}

fn learning(report: &Report) -> gpui::Div {
    let panel = card(
        "Learning velocity",
        "learning",
        "From an improvement's first record to its being kept by its trial",
    );
    match report.learning {
        Some((median, count)) => panel
            .child(figure(span_words(median)))
            .child(note(format!("median of {count} kept improvements"))),
        None => panel.child(note(
            "No improvement has finished its trial and been kept in the range.",
        )),
    }
}

fn blocked(report: &Report) -> gpui::Div {
    let panel = card(
        "Proposals blocked by boundary",
        "blocked",
        "Proposals of spiral analyze that asked to change a frozen path",
    );
    if report.blocked.is_empty() {
        return panel.child(note(match report.analyses {
            0 => "No analysis pass is recorded in the range, so nothing has been checked.",
            _ => "No blocked proposal is recorded. Blocks are recorded from this version on.",
        }));
    }
    panel
        .child(figure(format!("{} blocked", report.blocked.len())))
        .children(
            report
                .blocked
                .iter()
                .take(5)
                .map(|(title, path)| line(title.clone(), path.clone())),
        )
}

fn interventions(report: &Report) -> gpui::Div {
    let panel = card(
        "Human interventions",
        "interventions",
        "Force starts, stops, answered questions and review decisions",
    );
    let Some(kinds) = &report.interventions else {
        return panel.child(note(
            "The store records no human action yet: no force start, stop, answer or review.",
        ));
    };
    let total = report.interventions_total();
    let per_run = (report.runs > 0).then_some(total as f64 / report.runs as f64);
    panel
        .child(figure(match per_run {
            Some(rate) => format!("{rate:.1} per run"),
            None => format!("{total} recorded"),
        }))
        .child(note(format!("{total} over {} runs", report.runs)))
        .children(
            kinds
                .iter()
                .map(|(kind, count)| line(*kind, count.to_string())),
        )
}

fn cost_of(row: &VersionRow) -> Option<gpui::Div> {
    let cost = row.cost?;
    Some(line(
        version_words(&row.version),
        format!(
            "${cost:.2} over {} of {} runs · verified {}",
            row.costed_runs,
            row.metrics.runs,
            percent(row.metrics.verifier_pass_rate)
        ),
    ))
}

fn cost(report: &Report) -> gpui::Div {
    let panel = card(
        "Cost vs quality by Spiral version",
        "cost",
        "The usage cost the runs record, beside their verified rate",
    );
    let rows: Vec<gpui::Div> = report.rows.iter().filter_map(cost_of).collect();
    if rows.is_empty() {
        return panel.child(note(
            "No run in the range records a usage cost, so cost cannot be set against quality.",
        ));
    }
    panel.children(cost_dots(&report.rows)).children(rows)
}

fn bottlenecks(report: &Report) -> gpui::Div {
    let panel = card(
        "Top bottlenecks",
        "bottlenecks",
        "Where runs spent time, the longest total first",
    );
    let Some(longest) = report.waits.first().map(|wait| wait.total_s) else {
        return panel.child(note("No run in the range records both ends of a wait."));
    };
    panel.children(report.waits.iter().enumerate().map(|(at, wait)| {
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(line(
                format!("{} {}", at + 1, wait.name),
                format!(
                    "median {} · total {} · {}×",
                    span_words(wait.median_s),
                    span_words(wait.total_s),
                    wait.count
                ),
            ))
            .child(bar(
                wait.total_s / longest.max(1.0),
                if at == 0 { GOLD400 } else { TEXT_MUTED },
            ))
    }))
}

fn story(report: &Report) -> gpui::Div {
    let panel = card(
        "Version story",
        "story",
        "The factory versions in the order they first ran",
    );
    if report.versions.is_empty() {
        return panel.child(note("No run is recorded yet."));
    }
    let words: Vec<String> = report
        .rows
        .iter()
        .map(|row| {
            let day = row.first_day.map_or_else(String::new, short_day);
            format!("{} from {day}", version_words(&row.version))
        })
        .collect();
    panel.child(note(match words.is_empty() {
        true => "No version ran in the range.".to_string(),
        false => words.join("  →  "),
    }))
}

fn filters(view: &View, report: &Report, on: &OnAction) -> impl IntoElement {
    let filter = &view.filtering.filter;
    let act = |act| ShellAction::Dashboard(act);
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(SPACE_S2))
        .child(
            crumbs(
                &view.project,
                "Dashboard",
                filter.repo.as_deref().unwrap_or("All Spirals"),
            )
            .mr(px(SPACE_S3)),
        )
        .child(control(
            "repo-all".into(),
            "Every repository's Spiral (R steps through them)",
            act(FilterAct::Repo(None)),
            on,
            chip("All Spirals".into(), filter.repo.is_none()),
        ));
    for repo in &report.repos {
        let selected = filter.repo.as_ref() == Some(repo);
        row = row.child(control(
            format!("repo-{repo}"),
            format!("Only the runs of {repo} (R steps through them)"),
            act(FilterAct::Repo(Some(repo.clone()))),
            on,
            chip(repo.clone().into(), selected),
        ));
    }
    row = row.child(control(
        "version-all".into(),
        "Every factory version (V steps through them)",
        act(FilterAct::Version(None)),
        on,
        chip("All versions".into(), filter.version.is_none()),
    ));
    for version in &report.versions {
        let selected = filter.version.as_ref() == Some(version);
        row = row.child(control(
            format!("version-{version}"),
            format!("Only the runs of factory version {version} (V steps through them)"),
            act(FilterAct::Version(Some(version.clone()))),
            on,
            chip(version_words(version).into(), selected),
        ));
    }
    row.child(div().ml_auto().child(control(
        "date".into(),
        "Choose the days every panel counts (D)",
        act(FilterAct::ToggleCalendar),
        on,
        chip(
            format!("▦ {} ▾", range_words(filter.range)).into(),
            view.filtering.calendar.is_some(),
        ),
    )))
}

/// The days marked in the open calendar, as Apply would take them.
fn picked_words(from: Option<i64>, to: Option<i64>) -> String {
    match (from, to) {
        (Some(from), Some(to)) if to != from => {
            format!("{} – {} selected", short_day(from), short_day(to))
        }
        (Some(day), _) => format!("{} selected", short_day(day)),
        (None, _) => "No day selected".into(),
    }
}

/// The preset the picked days are, if they are one.
fn preset_of(open: &Calendar, today: i64) -> Option<Option<i64>> {
    match (open.from, open.to) {
        _ if open.custom => None,
        // No day picked is what Apply reads as all time, wherever the keys are.
        (None, None) => Some(None),
        (Some(from), Some(to)) if to == today => {
            let days = today - from + 1;
            [1, 7, 30].contains(&days).then_some(Some(days))
        }
        _ => None,
    }
}

/// The frames' way back to where a screen sits: the project, the screen in
/// bold, then what the screen is showing.
pub(crate) fn crumbs(project: &str, screen: &'static str, showing: &str) -> gpui::Div {
    let part = |words: String, color: u32| {
        div()
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(color))
            .child(words)
    };
    div()
        .debug_selector(|| "crumbs".into())
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(SPACE_S2))
        .child(part(format!("{project} project /"), TEXT_SOFT))
        .child(part(screen.into(), TEXT).font_weight(gpui::FontWeight(TITLE_WEIGHT as f32)))
        .child(part(format!("/ {showing}"), TEXT_SOFT))
}

/// The open date filter: presets, a month with the days a version first ran
/// marked, and Apply.
fn calendar(open: &Calendar, report: &Report, today: i64, on: &OnAction) -> impl IntoElement {
    let act = |act| ShellAction::Dashboard(act);
    let (year, month, _) = civil(open.cursor);
    let first = day_at(year, month, 1);
    // 1970-01-01 was a Thursday; the week starts on Monday.
    let lead = (first + 3).rem_euclid(7);
    let name = MONTHS.get((month - 1) as usize).copied().unwrap_or("");
    let presets = [
        ("today", "Today", "Only today (1)", Some(1)),
        (
            "7",
            "Last 7 days",
            "Today and the 6 days before (7)",
            Some(7),
        ),
        (
            "30",
            "Last 30 days",
            "Today and the 29 days before (3)",
            Some(30),
        ),
        ("all", "All time", "Every day recorded (0)", None),
    ];
    let cell = || div().w(px(40.0)).h(px(34.0));
    let days = (0..month_days(year, month)).map(|at| {
        let day = first + at;
        let ends = [open.from, open.to].contains(&Some(day));
        let inside = matches!((open.from, open.to), (Some(a), Some(b)) if day > a && day < b);
        let shipped = report.ship_days.get(&day);
        let released = report.release_days.contains(&day);
        let mut tip = short_day(day);
        let keys = " (arrows move, ⏎ picks an end)";
        if let Some(versions) = shipped {
            tip.push_str(&format!(": first run of version {}", versions.join(", ")));
        }
        if released {
            tip.push_str(": a release was published");
        }
        let marked = shipped.is_some() || released;
        tip.push_str(keys);
        control(
            format!("day-{day}"),
            tip,
            act(FilterAct::Pick(day)),
            on,
            cell()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .rounded(px(RADIUS_CONTROL))
                .border_1()
                .border_color(rgb(match (day == open.cursor, ends) {
                    (true, _) => TEXT,
                    (false, true) => GOLD700,
                    (false, false) => SURFACE2,
                }))
                .when(inside || ends, |cell| cell.bg(rgb(GOLD900)))
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(if day > today { TEXT_MUTED } else { TEXT }))
                .child((at + 1).to_string())
                .when(marked, |cell| {
                    cell.child(div().text_size(px(CAPTION_SIZE)).child(match shipped {
                        Some(versions) => format!(
                            "●{}",
                            versions.first().map_or_else(String::new, |v| version_words(v))
                        ),
                        None => "○".to_string(),
                    }))
                }),
        )
    });
    let button = |id: &'static str, label: &'static str, tip: &'static str, what: FilterAct| {
        control(
            format!("calendar-{id}"),
            tip,
            act(what),
            on,
            chip(label.into(), false),
        )
    };
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(SPACE_S3))
        // Seven days, the padding and the 1px border on each side.
        .w(px(7.0 * 40.0 + 2.0 * SPACE_S4 + 2.0))
        .p(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER_STRONG))
        .bg(rgb(SURFACE2))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(SPACE_S2))
                .children(presets.into_iter().map(|(id, label, tip, days)| {
                    control(
                        format!("calendar-{id}"),
                        tip,
                        act(FilterAct::Preset(days)),
                        on,
                        chip(label.into(), preset_of(open, today) == Some(days)),
                    )
                }))
                .child(control(
                    "calendar-custom".into(),
                    "Pick the first and last day yourself (C)",
                    act(FilterAct::Custom),
                    on,
                    chip("Custom range".into(), preset_of(open, today).is_none()),
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(SPACE_S1))
                .child(
                    div()
                        .flex_1()
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(CONTROL_SIZE))
                        .child(format!("{name} {year}")),
                )
                .child(button(
                    "back",
                    "‹",
                    "The month before ([)",
                    FilterAct::Month(-1),
                ))
                .child(button(
                    "on",
                    "›",
                    "The month after (])",
                    FilterAct::Month(1),
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .children(["MO", "TU", "WE", "TH", "FR", "SA", "SU"].map(|day| {
                    div()
                        .w(px(40.0))
                        .flex()
                        .justify_center()
                        .text_size(px(CAPTION_SIZE))
                        .text_color(rgb(TEXT_MUTED))
                        .child(day)
                }))
                .children((0..lead).map(|_| cell()))
                .children(days),
        )
        // One row as the frame draws it: what the marks mean, then the days picked.
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(SPACE_S2))
                .pt(px(SPACE_S2))
                .border_t_1()
                .border_color(rgb(BORDER))
                .child(note("● version's first run · ○ release"))
                .child(
                    note(picked_words(open.from, open.to))
                        .debug_selector(|| "calendar-picked".into())
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_color(rgb(GOLD400)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(SPACE_S2))
                .child(button(
                    "cancel",
                    "Cancel",
                    "Close, and keep the days as they were (esc)",
                    FilterAct::Cancel,
                ))
                .child(control(
                    "calendar-apply".into(),
                    "Count only the picked days (A)",
                    act(FilterAct::Apply),
                    on,
                    chip("Apply range".into(), false)
                        .bg(rgb(GOLD400))
                        .border_color(rgb(GOLD400))
                        .text_color(rgb(ON_GOLD)),
                )),
        )
}

pub fn dashboard(view: &View, scroll: &gpui::ScrollHandle, on: &OnAction) -> impl IntoElement {
    let page = div()
        .id("dashboard")
        .debug_selector(|| "dashboard".into())
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .p(px(18.0))
        .flex()
        .flex_col()
        .gap(px(SPACE_S3))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        // Until the runs are read there is no filter row to lead.
        .when(view.report.is_none(), |page| {
            let showing = view.filtering.filter.repo.as_deref();
            page.child(crumbs(
                &view.project,
                "Dashboard",
                showing.unwrap_or("All Spirals"),
            ))
        })
        .when_some(view.error.clone(), |page, why| {
            page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_S2))
                    .child(
                        div()
                            .debug_selector(|| "dashboard-error".into())
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(ERROR))
                            .child(format!("The trace store did not read: {why}")),
                    )
                    .child(div().flex().child(control(
                        "retry".into(),
                        "Read the store again (F)",
                        ShellAction::RefreshDashboard,
                        on,
                        chip("Try again".into(), false),
                    ))),
            )
        });
    let Some(report) = view.report.clone() else {
        return page.when(view.error.is_none(), |page| {
            page.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S2))
                    .child(loader::draw("dashboard-loading", loader::INLINE, TEXT))
                    .child(note("Reading the trace store…")),
            )
        });
    };
    page.child(filters(view, &report, on))
        .when_some(view.filtering.calendar.as_ref(), |page, open| {
            page.child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .h(px(0.0))
                    // Takes back the gap above it, so nothing moves.
                    .mt(px(-SPACE_S3))
                    .child(gpui::deferred(
                        div()
                            .absolute()
                            .right(px(0.0))
                            .top(px(SPACE_S3 - SPACE_S2))
                            .occlude()
                            .child(calendar(open, &report, view.today, on)),
                    )),
            )
        })
        .when(report.unreadable > 0, |page| {
            page.child(note(format!(
                "{} lines of the store did not read and are not counted.",
                report.unreadable
            )))
        })
        .child(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .gap(px(SPACE_S3))
                .children(
                    headline(&report)
                        .into_iter()
                        .zip(ABOUT)
                        .map(|(figured, about)| {
                            let ((title, said), (id, tip)) = (figured, about);
                            let (value, words) = match said {
                                Ok((value, words)) => (value, words),
                                Err(why) => ("n/a".to_string(), why.to_string()),
                            };
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .p(px(SPACE_S3))
                                .rounded(px(RADIUS_LG))
                                .border_1()
                                .border_color(rgb(BORDER))
                                .bg(rgb(SURFACE1))
                                .child(self::said(
                                    id.into(),
                                    tip,
                                    div()
                                        .text_size(px(CAPTION_SIZE))
                                        .text_color(rgb(TEXT_MUTED))
                                        .child(title),
                                ))
                                .child(figure(value).text_size(px(PAGE_TITLE_SIZE)))
                                .child(note(words))
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_start()
                .gap(px(SPACE_S3))
                .child(quality(&report).flex_grow(2.0).flex_basis(px(0.0)))
                .child(per_day(&report).flex_grow(1.0).flex_basis(px(0.0))),
        )
        .child(row([budget(), learning(&report), blocked(&report)]))
        .child(row([
            interventions(&report),
            cost(&report),
            bottlenecks(&report),
        ]))
        .child(story(&report).flex_shrink_0())
        .child(div().flex_shrink_0().child(note(
            "Filters scope every card. Only what Spiral's trace store records is shown. Days \
                 are UTC.",
        )))
}

fn row<const N: usize>(cards: [gpui::Div; N]) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_start()
        .gap(px(SPACE_S3))
        .children(cards.map(|card| card.flex_1()))
}

/// Snapshot subject: the screen over a sample report, the date filter open or
/// not.
pub struct Preview {
    pub calendar: bool,
}

impl gpui::Render for Preview {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let today = day_at(2026, 12, 25);
        let per_day = [42, 276, 284, 362, 272]
            .into_iter()
            .enumerate()
            .map(|(at, count)| (today - 4 + at as i64, count))
            .collect();
        let row = |version: &str, verified: f64, ci: f64, cost: f64| VersionRow {
            version: version.into(),
            first_day: Some(today - 4),
            metrics: spiral_core::metrics::FleetMetrics {
                runs: 5,
                verifier_pass_rate: Some(verified),
                first_pass_ci_rate: Some(ci),
                fail_rate: Some(1.0 - verified),
                ..spiral_core::metrics::fleet_metrics(&[])
            },
            cost: Some(cost),
            costed_runs: 5,
        };
        let report = Report {
            rows: vec![
                row("v9", 0.62, 0.55, 9.1),
                row("v10", 0.74, 0.66, 8.2),
                row("v11", 0.72, 0.64, 7.4),
                row("v12", 0.86, 0.8, 6.0),
                row("v13", 0.94, 0.86, 4.8),
            ],
            repos: vec!["ship".into(), "docs".into()],
            runs: 20,
            merged: Some(1_236),
            per_day,
            time_per_pr_s: Some(2_520.0),
            merge_every_s: Some(342.0),
            done: Some((94, 100)),
            ..Report::default()
        };
        let mut filtering = Filtering::default();
        filtering.filter.range = Some((today - 4, today));
        filtering.calendar = self.calendar.then_some(Calendar {
            cursor: today,
            from: Some(today - 4),
            to: Some(today),
            custom: false,
        });
        let view = View {
            project: "spiral".into(),
            report: Some(Rc::new(report)),
            filtering,
            error: None,
            today,
        };
        let on = crate::shell::inert();
        crate::shell::framed_screen(
            None,
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .child(project_tabs(Tab::Dashboard, &on))
                .child(dashboard(&view, &gpui::ScrollHandle::new(), &on)),
        )
    }
}

#[cfg(test)]
mod chart_tests {
    use super::{per_run, VersionRow};

    #[test]
    fn a_dot_is_cost_per_run_not_the_total() {
        let row = |cost, costed_runs| {
            let mut row = VersionRow {
                cost: Some(cost),
                costed_runs,
                ..VersionRow::default()
            };
            row.metrics.verifier_pass_rate = Some(0.5);
            row
        };
        let rows = [row(12.0, 6), row(6.0, 1)];
        let costs: Vec<f64> = per_run(&rows).iter().map(|dot| dot.1).collect();
        assert_eq!(costs, [2.0, 6.0]);
    }
}
