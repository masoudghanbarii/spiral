//! The pull request summary on the work-item listing (issue #5135).

use serde_json::{json, Value};
use spiral_cli::serve::workitems_payload;
use spiral_core::span::{span_id, Span, Stage};
use spiral_store::trace::TraceStore;

type Try = Result<(), Box<dyn std::error::Error>>;

fn span(store: &TraceStore, item: &str, ts: &str, kind: &str, attrs: Value) -> Try {
    store.append(&Span::new(
        span_id("test", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse()?),
        None,
        Stage::Verify,
        kind,
        "daemon",
        "test",
        attrs.as_object().cloned().unwrap_or_default(),
    ))?;
    Ok(())
}

#[test]
fn a_row_carries_what_was_last_read_of_its_pull_request() -> Try {
    let home = tempfile::tempdir()?;
    let store = TraceStore::open(home.path())?;
    let path = home.path().to_string_lossy().into_owned();
    let item = "o/r#1";
    span(
        &store,
        item,
        "2026-12-10T10:00:00Z",
        "pr_opened",
        json!({"pr": 5, "sha": "a1"}),
    )?;
    span(&store, "o/r#2", "2026-12-10T09:00:00Z", "queued", json!({}))?;

    let rows = workitems_payload(&path);
    // No reading yet: the row and its number stay, mergeability unknown.
    assert_eq!(
        rows["items"][0]["pr_summary"],
        json!({"number": 5, "head_sha": "a1", "mergeability": "unknown"})
    );
    assert_eq!(rows["items"][1].get("pr_summary"), None);

    span(
        &store,
        item,
        "2026-12-11T10:00:00Z",
        "pr_observed",
        json!({"pr": 5, "sha": "b2", "mergeability": "conflicts"}),
    )?;
    let row = workitems_payload(&path)["items"][0].clone();
    assert_eq!(
        row["pr_summary"],
        json!({"number": 5, "head_sha": "b2", "mergeability": "conflicts",
            "observed_at": "2026-12-11T10:00:00Z"})
    );
    // The old keys stand, and a reading is not the item's activity.
    assert_eq!(
        (&row["pr"], &row["head_sha"], &row["last_ts"]),
        (&json!(5), &json!("a1"), &json!("2026-12-10T10:00:00Z"))
    );
    Ok(())
}
