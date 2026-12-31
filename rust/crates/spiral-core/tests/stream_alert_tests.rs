//! The stream health alert rules (issue #5240).

use serde_json::{json, Map};
use spiral_core::factory::{AlertRule, AlertSignal};
use spiral_core::span::{Span, Stage};
use spiral_core::stream_alerts::{judge, AlertState, Verdict, CADENCE_S};
use spiral_core::watch::ts_epoch;

const START: &str = "2026-12-30T10:00:00Z";

fn rule(window: u64) -> AlertRule {
    AlertRule {
        name: "relay".into(),
        signal: AlertSignal::StreamHealth,
        window_minutes: window,
        fire_percent: 50,
        clear_percent: None,
        enabled: true,
    }
}

fn start() -> i64 {
    ts_epoch(START).unwrap_or_default()
}

fn span(seconds: i64, kind: &str) -> Span {
    let ts = format!(
        "2026-12-30T{:02}:{:02}:{:02}Z",
        10 + seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    let mut attrs = Map::new();
    attrs.insert("seq".into(), json!(seconds));
    Span::new(
        format!("{seconds:016x}"),
        ts,
        None,
        None,
        Stage::Intake,
        kind,
        "spiral",
        "f",
        attrs,
    )
}

/// A loss of `down` seconds every `every`, for `count` waves.
fn waves(every: i64, down: i64, count: i64) -> Vec<Span> {
    (0..count)
        .flat_map(|n| {
            [
                span(n * every, "stream_error"),
                span(n * every + down, "stream_recovered"),
            ]
        })
        .collect()
}

fn one(spans: &[Span], window: u64, seconds: i64) -> Verdict {
    judge(&[rule(window)], spans, start() + seconds).remove(0)
}

#[test]
fn reconnect_waves_and_jitter_stay_quiet_and_stay_in_sight() {
    // 30s lost every 5 minutes is a tenth of a 30 minute window.
    let spans = waves(300, 30, 24);
    for minute in 0..120 {
        assert_ne!(one(&spans, 30, minute * 60).state, AlertState::Firing);
    }
    let read = one(&spans, 30, 7200);
    assert_eq!(
        (read.state, read.losses, read.longest_loss_seconds),
        (AlertState::Ok, 6, 30)
    );
}

#[test]
fn a_sustained_loss_fires_within_the_bound_and_clears_with_hysteresis() {
    let mut spans = vec![span(0, "stream_open"), span(3600, "stream_error")];
    // Half of 30 minutes, to the next evaluation.
    let bound = 15 * 60 + CADENCE_S;
    assert_eq!(one(&spans, 30, 3600 + 14 * 60).state, AlertState::Pending);
    assert_eq!(one(&spans, 30, 3600 + bound).state, AlertState::Firing);
    spans.push(span(3600 + 20 * 60, "stream_recovered"));
    // 40% is under the firing share and over the clearing one.
    assert_eq!(one(&spans, 30, 3600 + 38 * 60).state, AlertState::Firing);
    assert_eq!(one(&spans, 30, 3600 + 45 * 60).state, AlertState::Ok);
}

#[test]
fn the_chart_holds_the_figures_the_state_was_decided_on() {
    let spans = vec![span(0, "stream_error")];
    let read = one(&spans, 10, 3 * 60);
    assert_eq!(read.series.len(), 10);
    let last = read
        .series
        .last()
        .map(|s| (s.at - start(), s.unhealthy_percent));
    assert_eq!(last, Some((180, 30.0)));
    assert_eq!(read.state, AlertState::Pending);
    let mut off = rule(10);
    off.enabled = false;
    let verdict = judge(&[off], &spans, start() + 3600).remove(0);
    assert_eq!(verdict.state, AlertState::Disabled);
}
