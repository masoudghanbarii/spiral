//! The hourly cap forecast (issue #5008).

use serde_json::{json, Map};
use spiral_core::forecast::forecast;
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_core::watch::ts_epoch;

fn span(n: u64, repo: &str, minute: u64, kind: &str, delivery: bool) -> Span {
    let mut attrs = Map::new();
    if delivery {
        attrs.insert("delivery".into(), json!(format!("d{n}")));
    }
    Span::new(
        format!("{n:016x}"),
        format!("2026-12-30T{:02}:{:02}:00Z", 10 + minute / 60, minute % 60),
        Some(ItemRef {
            owner: "o".into(),
            repo: repo.into(),
            issue: n,
        }),
        None,
        Stage::Intake,
        kind,
        "spiral",
        "f",
        attrs,
    )
}

fn at(time: &str) -> i64 {
    ts_epoch(time).unwrap_or_default()
}

#[test]
fn the_cap_is_counted_as_intake_counts_it_and_projected_by_hand() {
    // Oldest first: one before the hour, then 10:30, 10:45 and 10:55.
    let spans = [
        span(1, "a", 0, "queued", true),
        span(2, "a", 30, "queued", true),
        span(3, "b", 45, "fast_path_resolved", true),
        span(4, "a", 55, "queued", true),
        // A retry passes no hourly gate, and a repeated line is one run.
        span(5, "a", 56, "queued", false),
        span(4, "a", 55, "queued", true),
    ];
    let now = at("2026-12-30T11:05:00Z");
    let read = forecast(&spans, 5, now, 3600);
    assert_eq!(
        (read.used, read.runs_remaining, read.sufficient),
        (3, 2, true)
    );
    assert_eq!(read.runs_per_hour_now, Some(3.0));
    // Three an hour never makes five within one hour.
    assert_eq!(read.exhausted_in_seconds, None);
    let shares: Vec<_> = read
        .targets
        .iter()
        .map(|t| (t.repo.as_str(), t.used))
        .collect();
    assert_eq!(shares, [("o/a", 2), ("o/b", 1)]);
    // Two in the last 20 minutes are 6 an hour, one every 600s: with 10:30
    // still counted at 11:15, the cap of 5 fills at the second, 1200s on.
    let burning = forecast(&spans, 5, now, 1200);
    assert_eq!(burning.runs_per_hour_now, Some(6.0));
    assert_eq!(burning.exhausted_in_seconds, Some(1200));
    // A changed definition changes the answer, and a full hour says so.
    assert_eq!(forecast(&spans, 3, now, 3600).exhausted_in_seconds, Some(0));
}

#[test]
fn too_little_history_gives_no_rate() {
    let spans = [span(1, "a", 0, "queued", true)];
    let read = forecast(&spans, 5, at("2026-12-30T10:10:00Z"), 3600);
    assert_eq!((read.used, read.sufficient), (1, false));
    assert_eq!(
        (read.runs_per_hour_now, read.exhausted_in_seconds),
        (None, None)
    );
    assert!(!forecast(&[], 5, at("2026-12-30T10:10:00Z"), 300).sufficient);
}
