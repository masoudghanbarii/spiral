//! spiral_core::stream_alerts - windowed alert rules over the intake
//! stream's health (issue #5240).
//!
//! The signal is the intake's own stream spans: `stream_error` and a
//! `stream_state` other than `live` start an unhealthy stretch;
//! `stream_open`, `stream_recovered` and `live` end it. Time before the
//! first of them counts as healthy, so an intake that dies without a
//! word is not seen here.
//!
//! A rule is judged once a minute over its trailing window. Nothing is
//! stored: the state is replayed from the spans, so the chart's points
//! are the very figures the state was decided on.
//!
//! Pure: the caller hands in the spans and the clock (ADR-0001 D2).

use serde::Serialize;

use crate::factory::AlertRule;
use crate::span::Span;
use crate::watch::ts_epoch;

/// The evaluation cadence, in seconds.
pub const CADENCE_S: i64 = 60;
/// The shortest replay behind `now`; a wide window replays four of itself.
const MIN_REPLAY_S: i64 = 86_400;

/// A rule's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertState {
    Ok,
    Pending,
    Firing,
    Disabled,
}

/// One evaluation: the unhealthy share of the window ending at `at`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Sample {
    pub at: i64,
    pub unhealthy_percent: f64,
}

/// One rule, judged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Verdict {
    pub name: String,
    pub state: AlertState,
    pub window_minutes: u64,
    pub fire_percent: u64,
    pub clear_percent: u64,
    /// Every evaluation inside the last window, oldest first.
    pub series: Vec<Sample>,
    /// Separate unhealthy stretches touching the window: reconnect waves
    /// stay in sight even while the rule is quiet.
    pub losses: u64,
    pub longest_loss_seconds: i64,
}

/// The unhealthy stretches as `(from, until)`; an open one ends at `now`.
fn losses(spans: &[Span], now: i64) -> Vec<(i64, i64)> {
    let mut changes: Vec<(i64, u64, bool)> = spans
        .iter()
        .filter_map(|span| {
            let down = match span.kind.as_str() {
                "stream_error" => true,
                "stream_open" | "stream_recovered" => false,
                "stream_state" => span.attrs.get("state")?.as_str()? != "live",
                _ => return None,
            };
            let at = ts_epoch(&span.ts).filter(|at| *at <= now)?;
            let seq = span.attrs.get("seq").and_then(serde_json::Value::as_u64);
            Some((at, seq.unwrap_or(0), down))
        })
        .collect();
    changes.sort_unstable_by_key(|(at, seq, _)| (*at, *seq));
    let mut stretches = Vec::new();
    let mut since = None;
    for (at, _, down) in changes {
        if down {
            since.get_or_insert(at);
        } else if let Some(from) = since.take() {
            stretches.push((from, at));
        }
    }
    if let Some(from) = since {
        stretches.push((from, now));
    }
    stretches
}

fn down_seconds(stretches: &[(i64, i64)], from: i64, until: i64) -> i64 {
    stretches
        .iter()
        .map(|(start, end)| (until.min(*end) - from.max(*start)).max(0))
        .sum()
}

/// Judge every rule at `now`.
#[must_use]
pub fn judge(rules: &[AlertRule], spans: &[Span], now: i64) -> Vec<Verdict> {
    let stretches = losses(spans, now);
    rules
        .iter()
        .map(|rule| judge_one(rule, &stretches, now))
        .collect()
}

fn judge_one(rule: &AlertRule, stretches: &[(i64, i64)], now: i64) -> Verdict {
    let window = i64::try_from(rule.window_minutes)
        .unwrap_or(1)
        .clamp(1, 1440)
        * CADENCE_S;
    let fire = rule.fire_percent;
    let clear = rule.clear_at();
    let steps = MIN_REPLAY_S.max(4 * window) / CADENCE_S;
    let mut state = AlertState::Ok;
    let mut series = Vec::new();
    for step in (0..=steps).rev() {
        let at = now - step * CADENCE_S;
        let down = down_seconds(stretches, at - window, at);
        let share = down.unsigned_abs().saturating_mul(100);
        let of = window.unsigned_abs();
        let fires = share >= fire.saturating_mul(of);
        let above_clear = share > clear.saturating_mul(of);
        state = match state {
            AlertState::Firing if above_clear => AlertState::Firing,
            _ if fires => AlertState::Firing,
            _ if above_clear => AlertState::Pending,
            _ => AlertState::Ok,
        };
        if at > now - window {
            series.push(Sample {
                at,
                unhealthy_percent: down as f64 * 100.0 / window as f64,
            });
        }
    }
    let touching: Vec<i64> = stretches
        .iter()
        .filter(|(_, until)| *until > now - window)
        .map(|(from, until)| until - from)
        .collect();
    Verdict {
        name: rule.name.clone(),
        state: if rule.enabled {
            state
        } else {
            AlertState::Disabled
        },
        window_minutes: rule.window_minutes,
        fire_percent: fire,
        clear_percent: clear,
        series,
        losses: touching.len() as u64,
        longest_loss_seconds: touching.into_iter().max().unwrap_or(0),
    }
}
