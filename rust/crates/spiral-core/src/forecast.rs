//! spiral_core::forecast - what is left of the hourly run cap, and when
//! it would be reached at the current rate (issue #5008).
//!
//! The allowance is `[budgets] runs_per_hour`, the figure intake admits
//! against, and a run counts as intake counts it: one webhook admission
//! (`queued` or `fast_path_resolved` with its `delivery`) in the trailing
//! hour. Retries and forced starts do not pass that gate. The daemon
//! keeps its count in memory, so just after a restart it may admit more
//! than this reads.
//!
//! Pure: the caller hands in the spans and the clock (ADR-0001 D2).

use std::collections::{BTreeMap, VecDeque};

use serde::Serialize;

use crate::span::Span;
use crate::watch::ts_epoch;

/// The window of the enforced cap, in seconds.
const CAP_WINDOW_S: i64 = 3600;
/// The most future arrivals one projection walks.
const MAX_STEPS: u64 = 100_000;

/// One repository's share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetSpend {
    pub repo: String,
    /// Admissions in the trailing hour.
    pub used: u64,
    /// Admissions in the burn window.
    pub in_window: u64,
}

/// The projection. The rate and the exhaustion are absent while the
/// trace does not yet cover the burn window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Forecast {
    pub allowance: u64,
    pub used: u64,
    pub runs_remaining: u64,
    pub window_seconds: u64,
    pub sufficient: bool,
    pub runs_per_hour_now: Option<f64>,
    /// Seconds until the cap refuses a run: 0 when it does already,
    /// absent when this rate never reaches it.
    pub exhausted_in_seconds: Option<u64>,
    pub targets: Vec<TargetSpend>,
}

/// Project the cap from `spans` at `now`, with the burn rate taken over
/// the trailing `window_s` seconds.
#[must_use]
pub fn forecast(spans: &[Span], allowance: u64, now: i64, window_s: u64) -> Forecast {
    let window = i64::try_from(window_s).unwrap_or(CAP_WINDOW_S).max(1);
    let mut oldest = None;
    let mut admitted: BTreeMap<&str, (i64, String)> = BTreeMap::new();
    for span in spans {
        let Some(at) = ts_epoch(&span.ts).filter(|at| *at <= now) else {
            continue;
        };
        oldest = Some(oldest.map_or(at, |first: i64| first.min(at)));
        if matches!(span.kind.as_str(), "queued" | "fast_path_resolved")
            && span.attrs.contains_key("delivery")
        {
            let repo = span
                .item
                .as_ref()
                .map(|item| format!("{}/{}", item.owner, item.repo))
                .unwrap_or_default();
            admitted.insert(span.id.as_str(), (at, repo));
        }
    }
    let mut targets: BTreeMap<String, TargetSpend> = BTreeMap::new();
    let mut hour = Vec::new();
    let mut in_window = 0u64;
    for (at, repo) in admitted.into_values() {
        let capped = at >= now - CAP_WINDOW_S;
        let burning = at >= now - window;
        if !capped && !burning {
            continue;
        }
        let target = targets.entry(repo.clone()).or_insert(TargetSpend {
            repo,
            used: 0,
            in_window: 0,
        });
        if capped {
            target.used += 1;
            hour.push(at);
        }
        if burning {
            target.in_window += 1;
            in_window += 1;
        }
    }
    hour.sort_unstable();
    let used = hour.len() as u64;
    let sufficient = oldest.is_some_and(|first| now - first >= window);
    let rate = sufficient.then(|| in_window as f64 * CAP_WINDOW_S as f64 / window as f64);
    let exhausted_in_seconds = if used >= allowance {
        Some(0)
    } else {
        rate.and_then(|rate| reaches_cap(hour, allowance, now, rate))
    };
    Forecast {
        allowance,
        used,
        runs_remaining: allowance.saturating_sub(used),
        window_seconds: window_s,
        sufficient,
        runs_per_hour_now: rate,
        exhausted_in_seconds,
        targets: targets.into_values().collect(),
    }
}

/// Walk runs arriving evenly at `rate` while old ones leave the hour, to
/// the arrival that fills the cap. After one hour the count only repeats.
fn reaches_cap(hour: Vec<i64>, allowance: u64, now: i64, rate: f64) -> Option<u64> {
    if rate <= 0.0 {
        return None;
    }
    let every = CAP_WINDOW_S as f64 / rate;
    let mut live: VecDeque<f64> = hour.into_iter().map(|at| at as f64).collect();
    for step in 1..=MAX_STEPS {
        let after = every * step as f64;
        let at = now as f64 + after;
        while live
            .front()
            .is_some_and(|first| *first < at - CAP_WINDOW_S as f64)
        {
            live.pop_front();
        }
        live.push_back(at);
        if live.len() as u64 >= allowance {
            return Some(after.ceil() as u64);
        }
        if after > 2.0 * CAP_WINDOW_S as f64 {
            break;
        }
    }
    None
}
