//! Acceptance tests for the auto-refreshing diff tab (issue #1567).
//!
//! The issue's three traps, each as a test over the real `update` fold
//! (no mocks):
//!
//! 1. **The cadence.** The re-read rides its own `DIFF_INTERVAL_SECONDS`
//!    gate while the Diff tab is open and the selected item is live;
//!    inside the window — or on a non-live item, or with the tab closed —
//!    no read goes out. The first entry asks for exactly one.
//! 2. **Scroll survives the refresh** (pitfall 2). A fresh answer keeps
//!    the viewer's anchor; an answer the operator scrolled away from
//!    releases it. A superseded answer writes nothing at all.
//! 3. **The fold's subject gate.** An answer whose item is not the shown
//!    selection is dropped — not the files, not the anchor.
//!
//! The run-summary tests' shape: the fold's own messages drive a real
//! `AppState`, and effects are asserted by value (issue #353 tokens
//! come from the state's own streams, as the worker would have echoed).
//!
//! `worktree_watch`'s pure anchor logic is unit-tested in its own
//! module and is not re-tested here — these tests cover the app state's
//! behavior only.

use spiral_core::app::{
    update, AppState, DiffFile, DiffView, Effect, InspectorTab, Msg, WorktreeDiff,
};
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, ItemView};
use spiral_core::supersession::Request;
use spiral_core::user_state::UserStateSync;
use spiral_core::worktree_watch::ScrollAnchor;

const REF: &str = "masoudghanbarii/spiral#24";
const OTHER_REF: &str = "masoudghanbarii/spiral#25";

/// A unix-second `now` the tests that do not care about the instant
/// carry: the epoch + 2026, far past any cadence's starting edge.
const NOW: u64 = 1_800_000_000;

fn item() -> ItemRef {
    ItemRef::parse(REF).expect("the test item parses")
}

fn other_item() -> ItemRef {
    ItemRef::parse(OTHER_REF).expect("the other test item parses")
}

/// One folded view for a test row: identity and state, the two fields
/// the diff's live gate reads.
fn view(ref_: &str, state: ItemState) -> ItemView {
    ItemView {
        item: Some(ItemRef::parse(ref_).expect("the test item parses")),
        state: Some(state),
        ..Default::default()
    }
}

/// One file's slice of a worktree diff.
fn file(path: &str) -> DiffFile {
    DiffFile {
        path: path.into(),
        kind: "modified".into(),
        diff: format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n"),
    }
}

/// One answer from the worker to a `LoadDiff`: the item's worktree as
/// the factory left it, one changed file, the change stamped.
fn diff(item: &ItemRef) -> WorktreeDiff {
    WorktreeDiff {
        item: item.clone(),
        worktree: Some("wt/issue-24".into()),
        files: vec![file("src/lib.rs")],
        complete: true,
        changed_at: Some(NOW as f64 - 0.5),
    }
}

/// The Diff tab open on a live (building) selection: the shape the real
/// window holds right after `Msg::SetTab(InspectorTab::Diff)`. The user
/// state is marked fetched — the real window's first fetch landed at
/// startup — so a tick's only candidate effects are the diff's own.
fn state_with_live_item() -> AppState {
    AppState {
        selected: Some(item()),
        tab: InspectorTab::Diff,
        items: vec![view(REF, ItemState::Building)],
        user_state: UserStateSync {
            fetched: true,
            ..Default::default()
        },
        ..AppState::default()
    }
}

/// The first entry into the Diff tab: one read, with the diff stream's
/// next supersession token (issue #353), for the selected item.
#[test]
fn entering_the_diff_tab_asks_for_one_read() {
    let mut state = AppState {
        selected: Some(item()),
        items: vec![view(REF, ItemState::Building)],
        ..AppState::default()
    };
    assert_eq!(
        update(&mut state, Msg::SetTab(InspectorTab::Diff)),
        vec![Effect::LoadDiff {
            token: state.loads.diff.latest_token().unwrap(),
            item: item(),
        }],
    );
    assert_eq!(state.tab, InspectorTab::Diff);

    // A first entry with nothing selected asks for nothing — the diff
    // has no subject to read.
    let mut empty = AppState::default();
    assert!(update(&mut empty, Msg::SetTab(InspectorTab::Diff)).is_empty());
}

/// The cadence gate (the issue's "once a second while the tab is open"):
/// a tick inside the window issues no read; a tick at the window's edge
/// re-reads. The gate is `now >= last_load + DIFF_INTERVAL_SECONDS`, so
/// the edge is inclusive — the read goes out on the first tick that is a
/// full second past the last one.
#[test]
fn the_tick_rides_the_diff_cadence_only() {
    let mut state = state_with_live_item();
    state.now = NOW;
    state.diff.last_load = NOW; // the window's edge is one second out

    // The same second as the last read: inside the window, quiet.
    assert!(update(&mut state, Msg::Tick(NOW)).is_empty());

    // At the edge the read goes out — the diff stream's next token, and
    // nothing else: the load cycle's own gate (issue #1989) stays shut
    // while the window is unfocused, which is the default, and the
    // user-state re-ask is answered by the helper's fetched marker.
    assert_eq!(
        update(&mut state, Msg::Tick(NOW + 1)),
        vec![Effect::LoadDiff {
            token: state.loads.diff.latest_token().unwrap(),
            item: item(),
        }],
    );
    assert_eq!(state.diff.last_load, NOW + 1);

    // The cadence is one read per second, every second, while the tab
    // is open and the item live: the next tick — the new window's edge —
    // reads again, with the diff stream's next token.
    assert_eq!(
        update(&mut state, Msg::Tick(NOW + 2)),
        vec![Effect::LoadDiff {
            token: state.loads.diff.latest_token().unwrap(),
            item: item(),
        }],
    );
    assert_eq!(state.diff.last_load, NOW + 2);
}

/// A tick never re-reads the diff of an item that is not live: the gate
/// reads the fold's own view of the item, and a missing item is not
/// live either.
#[test]
fn the_tick_stays_quiet_for_a_non_live_selection() {
    // Merged: the run is done, the worktree stopped moving.
    let mut state = AppState {
        selected: Some(item()),
        tab: InspectorTab::Diff,
        items: vec![view(REF, ItemState::Merged)],
        user_state: UserStateSync {
            fetched: true,
            ..Default::default()
        },
        ..AppState::default()
    };
    state.now = NOW;
    assert!(update(&mut state, Msg::Tick(NOW + 5)).is_empty());

    // The item missing from the fold entirely is not live either.
    let mut missing = AppState {
        selected: Some(item()),
        tab: InspectorTab::Diff,
        user_state: UserStateSync {
            fetched: true,
            ..Default::default()
        },
        ..AppState::default()
    };
    missing.now = NOW;
    assert!(update(&mut missing, Msg::Tick(NOW + 5)).is_empty());

    // Nothing selected: no subject, no read.
    let mut empty = state_with_live_item();
    empty.selected = None;
    empty.now = NOW;
    assert!(update(&mut empty, Msg::Tick(NOW + 5)).is_empty());

    // The tab closed: the gate is the tab's, not the item's.
    let mut closed = state_with_live_item();
    closed.tab = InspectorTab::Detail;
    closed.now = NOW;
    assert!(update(&mut closed, Msg::Tick(NOW + 5)).is_empty());
}

/// The first entry into the Diff tab after a selection re-reads
/// immediately, whatever the diff's own cadence says: a detail answer
/// that moved the tab's subject owes one catch-up read (the same catch-up
/// the Run tab gets, issue #1567's own comment).
#[test]
fn the_first_detail_after_selecting_catches_the_diff_up() {
    let mut state = AppState {
        selected: Some(item()),
        tab: InspectorTab::Diff,
        items: vec![view(REF, ItemState::Building)],
        ..AppState::default()
    };
    let token = state.loads.detail.begin();
    let effects = update(
        &mut state,
        Msg::DetailLoaded(Request::new(
            token,
            Box::new(spiral_core::app::detail(&item(), &[])),
        )),
    );
    assert_eq!(
        effects,
        vec![Effect::LoadDiff {
            token: state.loads.diff.latest_token().unwrap(),
            item: item(),
        }],
    );
}

/// A fresh diff answer folds in whole: the item, the files, the
/// worktree and the freshness stamp. The anchor and the scroll state
/// survive untouched (pitfall 2): the fold only replaces `diff`.
#[test]
fn a_fresh_answer_folds_in_and_keeps_the_anchor() {
    let mut state = state_with_live_item();
    let anchor = ScrollAnchor {
        line: 3,
        col: 2,
        offset: 40,
    };
    state.diff.anchor = Some(anchor);
    state.diff.item = Some(item());

    let token = state.loads.diff.begin();
    let effects = update(
        &mut state,
        Msg::DiffLoaded(Request::new(token, diff(&item()))),
    );
    assert!(effects.is_empty());

    assert_eq!(state.diff.item, Some(item()));
    let landed = state.diff.diff.as_ref().expect("the diff landed");
    assert_eq!(landed.item, item());
    assert_eq!(landed.worktree.as_deref(), Some("wt/issue-24"));
    assert_eq!(landed.files, vec![file("src/lib.rs")]);
    assert!(landed.complete);
    assert_eq!(landed.changed_at, Some(NOW as f64 - 0.5));
    // The viewer's position survives the refresh (pitfall 2).
    assert_eq!(state.diff.anchor, Some(anchor));
    assert!(!state.diff.scrolled_away);
}

/// A superseded answer writes nothing at all — not the files, not the
/// anchor (pitfall 2: the scroll belongs to the newest answer's frame).
/// The in-flight marker stays set until the latest answer settles.
#[test]
fn a_superseded_answer_writes_nothing() {
    let mut state = state_with_live_item();
    let stale_token = state.loads.diff.begin();
    let fresh_token = state.loads.diff.begin();

    let effects = update(
        &mut state,
        Msg::DiffLoaded(Request::new(stale_token, diff(&item()))),
    );
    assert!(effects.is_empty());
    assert_eq!(state.diff.diff, None);
    assert_eq!(state.diff.item, None);
    // The stale answer never touched the in-flight marker.
    assert!(state.loads.diff.loading());

    // The fresh one lands and settles.
    let effects = update(
        &mut state,
        Msg::DiffLoaded(Request::new(fresh_token, diff(&item()))),
    );
    assert!(effects.is_empty());
    assert_eq!(
        state.diff.diff.as_ref().map(|d| d.item.clone()),
        Some(item())
    );
    assert!(!state.loads.diff.loading());
}

/// The fold's subject gate: an answer whose item is not the shown
/// selection is dropped — the old subject's files never surface over a
/// new one's, and the new subject's anchor is not touched.
#[test]
fn an_answer_for_another_item_is_dropped() {
    let mut state = state_with_live_item();
    let anchor = ScrollAnchor {
        line: 7,
        col: 0,
        offset: 99,
    };
    state.diff.anchor = Some(anchor);

    let token = state.loads.diff.begin();
    let effects = update(
        &mut state,
        Msg::DiffLoaded(Request::new(token, diff(&other_item()))),
    );
    assert!(effects.is_empty());
    assert_eq!(state.diff.diff, None);
    assert_eq!(state.diff.item, None);
    // The dropped answer left the shown selection's anchor alone.
    assert_eq!(state.diff.anchor, Some(anchor));
}

/// The scroll-away release (pitfall 2's second half): once the operator
/// moved off the anchor, a refresh releases the anchor so the next
/// refresh re-anchors from the top instead of fighting the scroll.
#[test]
fn a_refresh_releases_the_anchor_once_scrolled_away() {
    let mut state = state_with_live_item();
    state.diff.anchor = Some(ScrollAnchor {
        line: 5,
        col: 1,
        offset: 60,
    });
    state.diff.scrolled_away = true;

    let token = state.loads.diff.begin();
    let effects = update(
        &mut state,
        Msg::DiffLoaded(Request::new(token, diff(&item()))),
    );
    assert!(effects.is_empty());
    // The files still land — the release is the anchor's, not the
    // answer's.
    assert_eq!(
        state.diff.diff.as_ref().map(|d| d.item.clone()),
        Some(item())
    );
    assert_eq!(state.diff.anchor, None);
    assert!(state.diff.scrolled_away);
}

/// The selection move (pitfall 3's boundary): a step to another item
/// resets the diff view entirely — the old subject's files, anchor,
/// scroll state and cadence stamp — while the run view resets with it.
#[test]
fn stepping_the_selection_resets_the_diff_view() {
    let mut state = state_with_live_item();
    state.items.push(view(OTHER_REF, ItemState::Building));
    state.diff = DiffView {
        item: Some(item()),
        diff: Some(diff(&item())),
        last_load: NOW,
        anchor: Some(ScrollAnchor {
            line: 2,
            col: 0,
            offset: 10,
        }),
        scrolled_away: true,
    };

    let effects = update(&mut state, Msg::SelectNext);
    // The step owes the new subject's detail (the run view's reset is
    // state, not an effect).
    assert_eq!(
        effects,
        vec![Effect::LoadDetail(
            state.loads.detail.latest_token().unwrap(),
            other_item(),
        )],
    );
    assert_eq!(state.selected, Some(other_item()));
    // The old subject's diff view is gone, cadence stamp included.
    assert_eq!(state.diff, DiffView::default());
    assert_eq!(state.run, spiral_core::app::RunView::default());
}

/// `SelectPrevious` owes the same reset — the gate reads the new
/// selection's position, not the direction.
#[test]
fn stepping_back_resets_the_diff_view_too() {
    let mut state = state_with_live_item();
    state.items.push(view(OTHER_REF, ItemState::Building));
    // Select the last row so the step back moves.
    state.selected = Some(other_item());
    state.diff = DiffView {
        item: Some(other_item()),
        diff: Some(diff(&other_item())),
        ..DiffView::default()
    };

    let effects = update(&mut state, Msg::SelectPrevious);
    assert_eq!(
        effects,
        vec![Effect::LoadDetail(
            state.loads.detail.latest_token().unwrap(),
            item(),
        )],
    );
    assert_eq!(state.selected, Some(item()));
    assert_eq!(state.diff, DiffView::default());
}
