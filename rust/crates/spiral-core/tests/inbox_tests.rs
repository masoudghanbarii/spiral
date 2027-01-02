//! spiral_core::inbox (issue #5049).

use serde_json::{json, Map};
use spiral_core::inbox::{inbox, Inbox};
use spiral_core::span::{ItemRef, Span, Stage};
use std::collections::{BTreeMap, BTreeSet};

type Tested = Result<(), Box<dyn std::error::Error>>;
type Board = BTreeMap<ItemRef, Vec<Span>>;

fn span(item: &ItemRef, id: &str, kind: &str, minute: u8) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!("why"));
    Span::new(
        id.to_string(),
        format!("2026-01-01T00:{minute:02}:00Z"),
        Some(item.clone()),
        Some(1),
        Stage::Run,
        kind,
        "spiral",
        "v",
        attrs,
    )
}

fn feed(board: &Board, read: &[&str]) -> Inbox {
    let read: BTreeSet<String> = read.iter().map(|id| id.to_string()).collect();
    let found = inbox(board, 1_900_000_000.0, &read, &|item| item.issue == 2);
    assert_eq!(
        found.unread,
        found.entries.iter().filter(|entry| !entry.read).count()
    );
    found
}

#[test]
fn an_empty_board_has_a_zero_badge() {
    let found = feed(&Board::new(), &[]);
    assert_eq!((found.unread, found.entries.len()), (0, 0));
}

#[test]
fn marks_follow_the_transition_and_detached_items_stay_clearable() -> Tested {
    let (one, two) = (ItemRef::parse("o/r#1")?, ItemRef::parse("o/r#2")?);
    let mut board = Board::from([
        (one.clone(), vec![span(&one, "a", "parked", 1)]),
        (two.clone(), vec![span(&two, "b", "run_started", 2)]),
    ]);
    let found = feed(&board, &[]);
    let kinds: Vec<_> = found.entries.iter().map(|e| (e.kind, e.detached)).collect();
    assert_eq!(kinds, [("stalled", true), ("parked", false)]);

    let ids: Vec<&str> = found.entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(feed(&board, &ids[..1]).unread, 1);
    assert_eq!(feed(&board, &ids).unread, 0);

    // The same condition again keeps its mark; a new transition is unread.
    board
        .entry(one.clone())
        .or_default()
        .push(span(&one, "c", "parked", 3));
    assert_eq!(feed(&board, &ids).unread, 0);
    board.entry(one.clone()).or_default().extend([
        span(&one, "d", "run_started", 4),
        span(&one, "e", "parked", 5),
    ]);
    assert_eq!(feed(&board, &ids).unread, 1);
    Ok(())
}

#[test]
fn a_hold_to_confirm_and_an_untimed_block_are_listed_but_a_timed_wait_is_not() -> Tested {
    let item = ItemRef::parse("o/r#1")?;
    let with = |id: &str, kind: &str, minute: u8, attrs: serde_json::Value| {
        let mut span = span(&item, id, kind, minute);
        span.attrs = attrs.as_object().cloned().unwrap_or_default();
        span
    };
    let kinds = |spans: Vec<Span>| -> Vec<&'static str> {
        let board = Board::from([(item.clone(), spans)]);
        feed(&board, &[]).entries.iter().map(|e| e.kind).collect()
    };
    let start = with("a", "run_started", 1, json!({}));
    let wait = with("b", "quota_wait", 2, json!({"token": "t"}));
    assert!(kinds(vec![start.clone(), wait.clone()]).is_empty());
    let confirm = with("c", "hold_awaiting_confirmation", 3, json!({"token": "t"}));
    assert_eq!(
        kinds(vec![start.clone(), wait, confirm]),
        ["awaiting_input"]
    );
    let refused = with(
        "d",
        "run_finished",
        2,
        json!({"status": "failed", "blocked": "provider_refusal"}),
    );
    assert_eq!(kinds(vec![start, refused]), ["blocked"]);
    Ok(())
}
