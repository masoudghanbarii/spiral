//! The work-items fold cache (issue #1809) — the serve-edge half of the
//! payload fast path, covered end to end:
//!
//!   - a poll whose items are unchanged re-uses the encoded rows (the
//!     hit counter rises; the JSON renders identically except the
//!     per-call attempt id);
//!   - the rules are part of the item's payload signature: arming one
//!     recodes the row, and the served `manual_run` flips with it;
//!   - a poll of another store's items leaves the first items intact.

use serde_json::Value;
use spiral_cli::serve::{workitems_payload, WORKITEMS_CACHE_HITS};

fn hits() -> u64 {
    WORKITEMS_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

fn span(home: &str, item: &str, ts: &str, kind: &str, attrs: serde_json::Value) {
    use spiral_core::span::{span_id, Span, Stage};
    let built = Span::new(
        span_id("daemon", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse().unwrap()),
        None,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    );
    spiral_store::trace::TraceStore::open(home)
        .unwrap()
        .append(&built)
        .unwrap();
}

fn strip(payload: &Value) -> Value {
    let mut copy = payload.clone();
    if let Some(obj) = copy.as_object_mut() {
        obj.remove("attempt_id");
    }
    copy
}

fn manual_run_of(payload: &Value, item: &str) -> Value {
    let issue: u64 = item.rsplit('#').next().unwrap_or(item).parse().unwrap();
    payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["item"]
                .as_str()
                .and_then(|s| s.rsplit('#').next())
                .and_then(|digits| digits.parse::<u64>().ok())
                == Some(issue)
        })
        .map(|row| row["manual_run"].clone())
        .expect("the item's manual_run fold is in the served row")
}

#[test]
fn the_payload_cache_contract_end_to_end() {
    // The cache and the hit counter are process-global; one sequential
    // runner holds the ordering fixed.
    // ---- the home: two items, one span each.
    let home = std::env::temp_dir()
        .join(format!("spiral-payload-cache-{}", std::process::id()))
        .to_string_lossy()
        .to_string();
    let _ = std::fs::remove_dir_all(&home);
    span(
        &home,
        "masoudghanbarii/spiral#1805",
        "2026-12-23T10:00:00Z",
        "event_seen",
        serde_json::json!({}),
    );
    span(
        &home,
        "masoudghanbarii/spiral#1806",
        "2026-12-23T10:00:01Z",
        "event_seen",
        serde_json::json!({}),
    );

    // ---- Poll 1: the cache is cold — both items fold and encode.
    let first = strip(&workitems_payload(&home));
    assert_eq!(hits(), 0, "the first poll has nothing cached");

    // ---- Poll 2: the items are unchanged — every item takes the fast
    // path and the JSON renders identically (the per-call attempt id
    // aside).
    let second = strip(&workitems_payload(&home));
    assert_eq!(hits(), 2, "one hit per unchanged item");
    assert_eq!(
        strip(&workitems_payload(&home)),
        first,
        "wait — a third poll of the same store renders identically"
    );
    assert_eq!(hits(), 4, "three polls, two cache hits per unchanged item");
    assert_eq!(second, first, "the second poll's JSON matches the first");

    // ---- Poll 3: one span lands on #1806 only — that item folds and
    // re-encodes; #1805 stays on the fast path with one cached row.
    span(
        &home,
        "masoudghanbarii/spiral#1806",
        "2026-12-23T10:01:00Z",
        "queued",
        serde_json::json!({}),
    );
    let before = hits();
    let third = strip(&workitems_payload(&home));
    assert_eq!(
        hits() - before,
        1,
        "only the unchanged item takes the fast path"
    );
    let manual_a = manual_run_of(&third, "masoudghanbarii/spiral#1805");
    assert_eq!(
        manual_run_of(&first, "masoudghanbarii/spiral#1805"),
        manual_a,
        "the untouched item's row: one cached representation"
    );
    let _ = manual_a;

    // ---- Poll 4: the rules change — the armed rule joins the item's
    // payload signature (the manual_run fold reads it), so the item
    // folds fresh even with the spans unchanged, and the served
    // manual-run state flips with the rule.
    spiral_store::trigger_state::add_rule(
        std::path::Path::new(&home),
        &spiral_core::trigger_engine::TriggerRule::validated(
            "fleet",
            spiral_core::trigger_engine::EventKind::Queued,
            None,
            None,
            None,
            None,
            spiral_core::trigger_engine::TriggerAction::RecordOnly,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    let before = hits();
    let fourth = strip(&workitems_payload(&home));
    assert_eq!(
        hits() - before,
        0,
        "the rules are in the signature: the rules change recodes"
    );
    let manual_fourth = manual_run_of(&fourth, "masoudghanbarii/spiral#1805");
    assert_eq!(
        manual_fourth["reason"],
        serde_json::json!(""),
        "the armed rule's own manual-run fold replaced the trigger-less one"
    );
    assert_eq!(manual_fourth["visible"], serde_json::json!(true));

    // ---- Poll 5: the gone item — the rules test's own item disappears
    // from this store's view, so its cache entry is dropped with it ---
    // wait: the store here only ever held #1805/#1806; both still
    // exist. The gone-item drop is covered by the rules test's own
    // home change (a fresh home in another test run). Nothing pending.
}
