//! The Dashboard's fold (issue #4959): real figures or none, and filters
//! that narrow every panel.

use serde_json::{json, Value};
use spiral_core::dashboard::{
    civil, day_at, day_of, report, FilterAct, Filtering, History, Report, PROPOSAL_BLOCKED,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

fn item(repo: &str, issue: u64) -> ItemRef {
    ItemRef {
        owner: "o".into(),
        repo: repo.into(),
        issue,
    }
}

fn span(ts: &str, of: Option<&ItemRef>, kind: &str, factory: &str, attrs: Value) -> Span {
    Span::new(
        span_id("t", &format!("{kind}:{of:?}:{ts}")),
        ts.to_string(),
        of.cloned(),
        kind.starts_with("run_").then_some(1),
        Stage::Build,
        kind,
        "daemon",
        factory,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// One shipped item in `r`, one failed run in `other` a week later.
fn history() -> History {
    let (one, two) = (item("r", 1), item("other", 2));
    let mut history = History::default();
    history.items.insert(
        one.clone(),
        vec![
            span(
                "2026-12-01T00:00:00Z",
                Some(&one),
                "queued",
                "aaa",
                json!({}),
            ),
            span(
                "2026-12-01T00:10:00Z",
                Some(&one),
                "run_started",
                "aaa",
                json!({}),
            ),
            span(
                "2026-12-01T00:40:00Z",
                Some(&one),
                "run_finished",
                "aaa",
                json!({"status": "ok", "usage_cost": 2.5}),
            ),
            span(
                "2026-12-01T00:50:00Z",
                Some(&one),
                "verdict",
                "unversioned",
                json!({"overall": "pass"}),
            ),
            span(
                "2026-12-01T01:00:00Z",
                Some(&one),
                "pr_merged",
                "unversioned",
                json!({}),
            ),
        ],
    );
    history.items.insert(
        two.clone(),
        vec![
            span(
                "2026-12-08T00:00:00Z",
                Some(&two),
                "run_started",
                "bbb",
                json!({}),
            ),
            span(
                "2026-12-08T02:00:00Z",
                Some(&two),
                "run_finished",
                "bbb",
                json!({"status": "failed"}),
            ),
        ],
    );
    history.fleet = vec![span(
        "2026-12-02T00:00:00Z",
        None,
        PROPOSAL_BLOCKED,
        "aaa",
        json!({"repo": "o/r", "title": "Loosen the gate", "path": "factory/invariants.toml"}),
    )];
    history
}

fn all() -> Report {
    report(&history(), &Default::default())
}

#[test]
fn an_empty_store_has_no_figures() {
    let empty = report(&History::default(), &Default::default());
    assert_eq!(empty.runs, 0);
    assert_eq!(empty.merged, None);
    assert_eq!(empty.done, None);
    assert_eq!(empty.interventions, None);
    assert_eq!(empty.learning, None);
    assert!(empty.rows.is_empty() && empty.waits.is_empty() && empty.blocked.is_empty());
}

#[test]
fn the_figures_come_from_the_spans() {
    let all = all();
    assert_eq!(all.repos, ["o/other", "o/r"]);
    assert_eq!(all.versions, ["aaa", "bbb"]);
    assert_eq!(all.runs, 2);
    assert_eq!(all.merged, Some(1));
    assert_eq!(all.time_per_pr_s, Some(3600.0));
    assert_eq!(all.merge_every_s, None, "one merge has no gap");
    assert_eq!(all.done, Some((1, 1)));
    assert_eq!(
        all.rows.iter().map(|row| row.cost).collect::<Vec<_>>(),
        [Some(2.5), None]
    );
    let first = all.waits.first().map(|wait| (wait.name, wait.total_s));
    assert_eq!(first, Some(("Agent running", 9000.0)));
    assert_eq!(all.blocked.len(), 1);
    assert_eq!(all.ship_days.len(), 2);
}

#[test]
fn a_persons_action_is_counted_by_kind() {
    let mut history = history();
    let one = item("r", 1);
    history.items.entry(one.clone()).or_default().push(span(
        "2026-12-01T00:20:00Z",
        Some(&one),
        "force_started",
        "aaa",
        json!({}),
    ));
    let read = report(&history, &Default::default());
    assert_eq!(read.interventions, Some(vec![("force starts", 1)]));
    assert_eq!(read.interventions_total(), 1);
}

#[test]
fn every_filter_narrows_every_panel() {
    let day = day_at(2026, 12, 8);
    let cases = [
        Filtering {
            filter: spiral_core::dashboard::Filter {
                repo: Some("o/other".into()),
                ..Default::default()
            },
            calendar: None,
        },
        Filtering {
            filter: spiral_core::dashboard::Filter {
                version: Some("bbb".into()),
                ..Default::default()
            },
            calendar: None,
        },
        Filtering {
            filter: spiral_core::dashboard::Filter {
                range: Some((day, day)),
                ..Default::default()
            },
            calendar: None,
        },
    ];
    for case in cases {
        let one = report(&history(), &case.filter);
        assert_eq!(one.runs, 1, "{case:?}");
        assert_eq!(one.merged, Some(0), "{case:?}");
        assert_eq!(one.done, None, "{case:?}");
        assert!(one.blocked.is_empty(), "{case:?}");
        assert_eq!(one.rows.len(), 1, "{case:?}");
        assert_eq!(one.versions.len(), 2, "the chips stay");
    }
}

#[test]
fn days_read_both_ways() {
    let day = day_of("2026-12-30T23:59:59Z");
    assert_eq!(day, Some(day_at(2026, 12, 30)));
    assert_eq!(day.map(civil), Some((2026, 12, 30)));
}

#[test]
fn the_calendar_picks_a_range_and_apply_keeps_it() {
    let (today, report) = (day_at(2026, 12, 30), all());
    let mut state = Filtering::default();
    state.act(FilterAct::ToggleCalendar, &report, today);
    state.act(FilterAct::PickCursor, &report, today);
    state.act(FilterAct::Step(-7), &report, today);
    state.act(FilterAct::PickCursor, &report, today);
    assert_eq!(state.filter.range, None, "not before Apply");
    state.act(FilterAct::Apply, &report, today);
    assert_eq!(state.filter.range, Some((today - 7, today)));
    state.act(FilterAct::ToggleCalendar, &report, today);
    state.act(FilterAct::Month(2), &report, today);
    let month = state.calendar.as_ref().map(|open| civil(open.cursor));
    assert_eq!(month, Some((2027, 2, 28)));
    state.act(FilterAct::Cancel, &report, today);
    assert_eq!(state.filter.range, Some((today - 7, today)));
    state.act(FilterAct::Preset(Some(7)), &report, today);
    assert_eq!(state.filter.range, Some((today - 6, today)));
    state.act(FilterAct::Preset(None), &report, today);
    assert_eq!(state.filter.range, None);
}

#[test]
fn the_chips_step_round() {
    let report = all();
    let mut state = Filtering::default();
    for want in [Some("o/other"), Some("o/r"), None] {
        state.act(FilterAct::NextRepo, &report, 0);
        assert_eq!(state.filter.repo.as_deref(), want);
    }
    for want in [Some("aaa"), Some("bbb"), None] {
        state.act(FilterAct::NextVersion, &report, 0);
        assert_eq!(state.filter.version.as_deref(), want);
    }
}

#[test]
fn work_that_goes_round_again_is_not_counted_as_waiting() {
    let one = item("r", 1);
    let at = |time: &str, kind: &str, run: u64, attrs: Value| {
        let ts = format!("2026-12-01T{time}:00Z");
        let mut span = span(&ts, Some(&one), kind, "aaa", attrs);
        span.run = kind.starts_with("run_").then_some(run);
        span
    };
    let mut history = History::default();
    history.items.insert(
        one.clone(),
        vec![
            at("00:00", "queued", 0, json!({})),
            at("00:01", "run_started", 1, json!({})),
            // Run 1 never says it ended; hours later it goes round again.
            at("05:00", "run_requeued", 0, json!({})),
            at("05:02", "run_started", 2, json!({})),
            at("05:12", "run_finished", 2, json!({"status": "failed"})),
            at("08:00", "run_started", 3, json!({})),
            at("08:10", "run_finished", 3, json!({"status": "success"})),
            at("08:15", "ci_completed", 0, json!({"conclusion": "failure"})),
            at("09:00", "run_started", 4, json!({})),
            at("09:10", "run_finished", 4, json!({"status": "success"})),
            at("09:13", "ci_completed", 0, json!({"conclusion": "success"})),
            at("09:17", "pr_merged", 0, json!({})),
        ],
    );
    let waits = report(&history, &Default::default()).waits;
    let total = |name: &str| {
        let wait = waits.iter().find(|wait| wait.name == name);
        wait.map(|wait| (wait.total_s, wait.count))
    };
    assert_eq!(total("Waiting in the queue"), Some((180.0, 2)));
    assert_eq!(total("Agent running"), Some((1800.0, 3)));
    assert_eq!(total("Waiting for CI"), Some((480.0, 2)));
    assert_eq!(total("Waiting to merge"), Some((240.0, 1)));
}

#[test]
fn analysis_passes_are_counted_for_the_repositories_they_looked_at() {
    let mut history = history();
    history.fleet = vec![span(
        "2026-12-02T00:00:00Z",
        None,
        "analysis_run",
        "aaa",
        json!({"repos": ["o/r"]}),
    )];
    let of = |repo: &str| {
        let filter = spiral_core::dashboard::Filter {
            repo: Some(repo.into()),
            ..Default::default()
        };
        report(&history, &filter).analyses
    };
    assert_eq!((of("o/r"), of("o/other")), (1, 0));
}

#[test]
fn a_kept_improvement_is_the_learning_figure() {
    let mut history = history();
    let baseline = spiral_core::metrics::fleet_metrics(&[]);
    let trial = item("r", 4);
    history.items.insert(
        trial.clone(),
        vec![
            span(
                "2026-12-01T00:00:00Z",
                Some(&trial),
                "experiment_started",
                "aaa",
                json!({"baseline": baseline}),
            ),
            span(
                "2026-12-03T00:00:00Z",
                Some(&trial),
                "experiment_kept",
                "aaa",
                json!({}),
            ),
        ],
    );
    let seen = report(&history, &Default::default());
    assert_eq!(seen.learning, Some((2.0 * 86_400.0, 1)));
}
