//! Archive tests (issue #189) — the operator's archive and restore of a
//! work item, the pure half:
//!
//!   - the `archived`/`restored` spans fold (ADR-0001 D5): the archive
//!     puts the item away, the restore brings it back to the state it
//!     held at the archive moment — a never-started one re-enters as
//!     `queued` — and the replay is deterministic (folding the same
//!     spans twice answers the same);
//!   - the clamp: while archived, every later ambient span (a replayed
//!     webhook, a run record) folds the item back to `archived` and
//!     records no fake transitions — the item's own archive and restore
//!     spans are the only transitions of an archived item;
//!   - [`plan_archive`] / [`plan_restore`]: the restore of a live item
//!     is an explicit named refusal, never a silent no-op; the archive
//!     of an already-archived item refuses too;
//!   - the span builders: the exact records the dashboard's buttons
//!     append, `spiral`-sourced, run stage, operator riding the attrs.
//!
//! The every-state round-trip of [`spiral_core::state::ItemState::
//! parse_event`] pins the status filter's vocabulary: the fold's own
//! event names are the words `?status=` speaks, `archived` included
//! alongside `closed`, `parked` and `rolled_back`.

use spiral_core::archive::{
    archive_span, plan_archive, plan_restore, restore_span, restore_view, ts_after, ARCHIVE_KIND,
    CONFIRM_ATTR, OPERATOR_ATTR, RESTORE_KIND,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_traced, ItemState, Transition};

/// One span of one item's trace; `attrs` merged in. The ts strings are
/// all distinct, so store order equals the order the tests spell.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}:{run:?}:{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Run,
        kind,
        "test",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The spans of a run still building (queued → run_started, no finish).
fn building_run(item: &str, run: u64, at: &str) -> Vec<Span> {
    vec![
        span(
            item,
            Some(run),
            &format!("{at}:00:00Z"),
            "queued",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            &format!("{at}:30:00Z"),
            "run_started",
            serde_json::json!({}),
        ),
    ]
}

/// The word the folded state speaks (the API's `state` field).
fn word(state: Option<ItemState>) -> String {
    state
        .map(|state| state.event_name().to_string())
        .unwrap_or_else(|| "none".to_string())
}

// ------------------------------------------------------------ fold

#[test]
fn test_archive_span_folds_the_item_archived_and_replays_deterministically() {
    let item = "masoudghanbarii/spiral#189";
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    spans.push(archive_span(&item.parse().unwrap(), 1_765_000_000.0, None));
    // The item holds `archived` — and folding the same history again
    // answers the same (the fold is deterministic, ADR-0001 D5).
    let once = fold(&spans);
    let twice = fold(&spans);
    assert_eq!(once.state, Some(ItemState::Archived));
    assert!(once.archived);
    assert_eq!(once.state, twice.state);
    assert_eq!(once.archived, twice.archived);
    // The archived item's own history stays readable out of the fold:
    // the runs and their names ride the view untouched.
    assert_eq!(once.runs, vec![7]);
}

#[test]
fn test_restore_returns_the_pre_archive_state() {
    let item = "masoudghanbarii/spiral#189";
    let aref = item.parse().unwrap();
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    spans.push(archive_span(&aref, 1_765_000_000.0, None));
    let restored = restore_view(&spans, &aref, 1_765_001_000.0, None);
    // The item was building at the archive moment, so the restore
    // returns it there (the state restoration the issue asks for).
    assert_eq!(restored.state, Some(ItemState::Building));
    assert!(!restored.archived);
}

#[test]
fn test_restore_of_a_never_started_item_reenters_queued() {
    let item = "masoudghanbarii/spiral#190";
    let aref = item.parse().unwrap();
    // A never-started item has no state spans at all (the fold's `None`
    // pre-archive); the restore cannot answer `None` — it queues.
    let spans = vec![archive_span(&aref, 1_765_000_000.0, None)];
    assert_eq!(fold(&spans).state, Some(ItemState::Archived));
    assert_eq!(
        word(restore_view(&spans, &aref, 1_765_001_000.0, None).state),
        "queued"
    );
    // A merely-seen item is not never-started, though: it restores to
    // `seen`, the state it actually held at the archive moment.
    let mut seen = vec![span(
        item,
        None,
        "2026-12-10T21:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    seen.push(archive_span(&aref, 1_765_000_100.0, None));
    assert_eq!(fold(&seen).state, Some(ItemState::Archived));
    assert_eq!(
        word(restore_view(&seen, &aref, 1_765_001_100.0, None).state),
        "seen"
    );
}

#[test]
fn test_terminal_states_restore_back_to_their_own_word() {
    let item = "masoudghanbarii/spiral#189";
    let aref = item.parse().unwrap();
    // Closed, parked and rolled-back items archive and restore to the
    // state they held — the archive is one explicit operator act, not a
    // rewrite of the terminal state.
    for (kind, expected) in [
        ("issue_closed", ItemState::Closed),
        ("parked", ItemState::Parked),
        ("rolled_back", ItemState::RolledBack),
    ] {
        let mut spans = building_run(item, 7, "2026-12-10T21:00");
        spans.push(span(
            item,
            Some(7),
            "2026-12-10T21:40:00Z",
            kind,
            serde_json::json!({}),
        ));
        let pre = fold(&spans).state;
        assert_eq!(pre, Some(expected));
        spans.push(archive_span(&aref, 1_765_000_000.0, None));
        assert_eq!(fold(&spans).state, Some(ItemState::Archived));
        let back = restore_view(&spans, &aref, 1_765_001_000.0, None);
        assert_eq!(back.state, Some(expected));
    }
}

#[test]
fn test_archived_item_holds_against_ambient_spans_without_fake_transitions() {
    let item = "masoudghanbarii/spiral#189";
    let aref = item.parse().unwrap();
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    spans.push(archive_span(&aref, 1_765_000_000.0, None));
    // Ambient arrivals an archived item normally gets: a replayed run
    // record, a CI feedback round, a fresh merge signal.
    spans.push(span(
        item,
        Some(7),
        "2026-12-11T09:00:00Z",
        "run_started",
        serde_json::json!({}),
    ));
    spans.push(span(
        item,
        None,
        "2026-12-11T10:00:00Z",
        "ci_feedback_retried",
        serde_json::json!({}),
    ));
    spans.push(span(
        item,
        Some(7),
        "2026-12-11T11:00:00Z",
        "pr_merged",
        serde_json::json!({}),
    ));
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Archived));
    // No fake transitions: the trace records the building run's own
    // moves plus the archive span — and nothing from the ambient spans
    // that arrived afterwards. The archive is a recorded transition
    // (None of the ambient ones is — the clamp holds the state at
    // `Archived` before the trace ever sees a move).
    let mut trace = Vec::new();
    fold_traced(&spans, Some(&mut trace));
    let causing: Vec<&str> = trace
        .iter()
        .map(|t: &Transition| t.span_id.as_str())
        .collect();
    let archive_id = archive_span(&aref, 1_765_000_000.0, None).id;
    assert_eq!(trace.len(), 3, "queued, run_started and the archive itself");
    assert_eq!(
        trace.last().map(|t| t.span_id.as_str()),
        Some(archive_id.as_str())
    );
    for ambient in [
        span(
            item,
            Some(7),
            "2026-12-11T09:00:00Z",
            "run_started",
            serde_json::json!({}),
        ),
        span(
            item,
            None,
            "2026-12-11T10:00:00Z",
            "ci_feedback_retried",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(7),
            "2026-12-11T11:00:00Z",
            "pr_merged",
            serde_json::json!({}),
        ),
    ] {
        assert!(
            !causing.contains(&ambient.id.as_str()),
            "an ambient span recorded a state move on an archived item: {}",
            ambient.kind
        );
    }
    // The restore still answers with the archive moment's state:
    // building — the ambient pr_merged never rewrote the return target.
    assert_eq!(
        restore_view(&spans, &aref, 1_765_002_000.0, None).state,
        Some(ItemState::Building)
    );
}

#[test]
fn test_repeat_archives_keep_the_first_pre_archive() {
    let item = "masoudghanbarii/spiral#189";
    let aref = item.parse().unwrap();
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    spans.push(archive_span(&aref, 1_765_000_000.0, None));
    // A second archive span (double submit escaped the guard) is inert:
    // the fold records nothing new and keeps the first archive moment.
    spans.push(archive_span(&aref, 1_765_001_000.0, None));
    assert_eq!(fold(&spans).state, Some(ItemState::Archived));
    assert_eq!(
        restore_view(&spans, &aref, 1_765_002_000.0, None).state,
        Some(ItemState::Building)
    );
}

#[test]
fn test_restore_span_on_a_live_item_is_a_fold_no_op() {
    let item = "masoudghanbarii/spiral#189";
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    // The API layer refuses a restore of a non-archived item with an
    // explicit 409; if one still reaches the store, the fold stays put
    // — deterministic in both directions, never a stray move.
    spans.push(restore_span(&item.parse().unwrap(), 1_765_000_000.0, None));
    assert_eq!(fold(&spans).state, Some(ItemState::Building));
    assert!(!fold(&spans).archived);
    // ... and a restored span on a never-started item leaves it at its
    // default, too: no state, no queue jump.
    let bare = vec![restore_span(
        &"masoudghanbarii/spiral#191".parse().unwrap(),
        1_765_000_000.0,
        None,
    )];
    assert_eq!(fold(&bare).state, None);
}

// The every-status round trip: the filter vocabulary of issue #189.

#[test]
fn test_every_state_word_round_trips_through_the_filter_parser() {
    let states = [
        ItemState::Seen,
        ItemState::Queued,
        ItemState::Building,
        ItemState::Verifying,
        ItemState::ReviewPending,
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
        ItemState::Interrupted,
        ItemState::Partial,
        ItemState::Archived,
    ];
    for state in states {
        let word = state.event_name();
        assert_eq!(ItemState::parse_event(word), Some(state));
    }
    // The archived word is part of the same vocabulary the status
    // filter enumerates — never a special case.
    assert_eq!(
        ItemState::parse_event("archived"),
        Some(ItemState::Archived)
    );
    assert_eq!(word(Some(ItemState::Archived)), "archived");
}

// ------------------------------------------------------------ plans

#[test]
fn test_plan_archive_refuses_an_already_archived_item() {
    let item = "masoudghanbarii/spiral#189";
    let aref = item.parse().unwrap();
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    assert_eq!(plan_archive(&spans), Ok(()));
    spans.push(archive_span(&aref, 1_765_000_000.0, None));
    let rejection = plan_archive(&spans).expect_err("a second archive refuses");
    assert_eq!(rejection.code(), "already_archived");
    assert!(rejection.message().contains("restore"));
}

#[test]
fn test_plan_restore_refuses_a_non_archived_item_explicitly() {
    let item = "masoudghanbarii/spiral#189";
    let spans = building_run(item, 7, "2026-12-10T21:00");
    let rejection = plan_restore(&spans).expect_err("a live item's restore refuses");
    assert_eq!(rejection.code(), "not_archived");
    assert!(rejection.message().contains("building"));
    // A never-started one refuses with the bare sentence.
    let bare = vec![span(
        item,
        None,
        "2026-12-10T21:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    let rejection = plan_restore(&bare).expect_err("a seen item's restore refuses");
    assert_eq!(rejection.code(), "not_archived");
    assert!(rejection.message().contains("not archived"));
    // An empty history too.
    let rejection = plan_restore(&[]).expect_err("a no-history item's restore refuses");
    assert_eq!(rejection.code(), "not_archived");
}

#[test]
fn test_plan_restore_accepts_an_archived_item() {
    let item = "masoudghanbarii/spiral#189";
    let aref = item.parse().unwrap();
    let mut spans = building_run(item, 7, "2026-12-10T21:00");
    spans.push(archive_span(&aref, 1_765_000_000.0, None));
    assert_eq!(
        plan_archive(&spans),
        Err(spiral_core::archive::ArchiveRejection::AlreadyArchived)
    );
    assert_eq!(plan_restore(&spans), Ok(()));
}

// ---------------------------------------------------- span builders

#[test]
fn test_archive_and_restore_spans_are_the_records_the_buttons_append() {
    let aref: ItemRef = "masoudghanbarii/spiral#189".parse().unwrap();
    let s = archive_span(&aref, 1_765_000_000.0, Some("  operator  "));
    assert_eq!(s.kind, ARCHIVE_KIND);
    assert_eq!(s.item, Some(aref.clone()));
    assert_eq!(s.source, "spiral");
    assert_eq!(s.stage, Stage::Run);
    assert_eq!(s.run, None);
    assert_eq!(
        s.attrs.get(OPERATOR_ATTR),
        Some(&serde_json::json!("operator"))
    );
    // The id is the store's hash spelling (16 hex); the archive and the
    // restore never collide at the same timestamp, and a later archive
    // lands its own id.
    assert!(s.id.len() == 16 && s.id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(s.id, restore_span(&aref, 1_765_000_000.0, None).id);
    assert_ne!(s.id, archive_span(&aref, 1_765_000_001.0, None).id);
    let r = restore_span(&aref, 1_765_000_000.0, Some("operator"));
    assert_eq!(r.kind, RESTORE_KIND);
    assert_ne!(r.id, s.id);
    // An absent or blank operator rides nothing.
    let s = archive_span(&aref, 1_765_000_000.0, None);
    assert_eq!(s.attrs.get(OPERATOR_ATTR), None);
    let s = archive_span(&aref, 1_765_000_000.0, Some("   "));
    assert_eq!(s.attrs.get(OPERATOR_ATTR), None);
}

#[test]
fn test_confirmation_word_is_the_spelling_the_api_gates_on() {
    // The attribute name is the body field the dashboard sends and the
    // endpoint requires: a literal true, anything else is no span.
    assert_eq!(CONFIRM_ATTR, "confirm");
    assert_eq!(ARCHIVE_KIND, "archived");
    assert_eq!(RESTORE_KIND, "restored");
}

// ------------------------------------------------ ordered appends

/// The next appended span strictly sorts after the item's newest span
/// (issue #189): `iso` truncates to whole seconds, and same-key spans
/// read in hash-id order — the same-second restore must land at the
/// next second, or a restore read before its archive never un-archives.
#[test]
fn test_ts_after_orders_appends_strictly_after_the_newest_span() {
    let item: ItemRef = "masoudghanbarii/spiral#189".parse().unwrap();
    // No history: the wall clock's own whole second.
    assert_eq!(ts_after(&[], 1_765_000_123.7), 1_765_000_123.0);
    // A history that already sorts before the clock: the clock wins.
    let mut spans = vec![archive_span(&item, 1_765_000_000.0, None)];
    assert_eq!(ts_after(&spans, 1_765_000_123.7), 1_765_000_123.0);
    // The same second as the newest span: the next one.
    spans.push(archive_span(&item, 1_765_000_123.0, None)); // same iso second
    let next = ts_after(&spans, 1_765_000_123.7);
    assert_eq!(next, 1_765_000_124.0);
    // The bumped ts really sorts after: the key comparison agrees.
    let newest_key = spans.iter().filter_map(Span::ts_key).max().unwrap();
    let next_key = spiral_core::span::ts_key(&spiral_core::lifecycle::iso(Some(next)).unwrap());
    assert!(next_key > Some(newest_key));
    // The archive appended at the bump then restores in that same new
    // second: bumped again, one more second — the pair never shares a
    // ts, whatever the clocks say.
    spans.push(archive_span(&item, next, None));
    assert_eq!(ts_after(&spans, next + 0.2), next + 1.0);
    // A far-future newest span (a seeded future ts): still strictly
    // after it — ordering beats the clock.
    let future = vec![archive_span(&item, 4_000_000_000.0, None)];
    assert!(ts_after(&future, 1_765_000_123.0) > 4_000_000_000.0);
}
