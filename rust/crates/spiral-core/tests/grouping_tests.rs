//! Acceptance tests for the sidebar's group tree (issue #302): the
//! `container → workspace → item` hierarchy [`group_tree`] builds, the
//! threshold that decides when it is the default presentation, the
//! collapse state persisted by semantic keys, and every pitfall the
//! issue lists — collapse preserving children, empty groups after
//! filtering, hierarchy under a child match, and item churn leaving
//! group state intact.

use std::collections::BTreeSet;

use spiral_core::app::{update, AppState, Effect, Filter, Msg, Settings};
use spiral_core::grouping::{fleet_tree_active, group_tree, GroupKey, GroupNode, TREE_THRESHOLD};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState, ItemView};

const ITEM: &str = "masoudghanbarii/spiral#14";

/// One folded view with a named workspace, the shorthand most tree
/// tests use. The container a view groups under is the item reference's
/// repo (`spiral` in `acme/spiral#12`), the same identity the sidebar's
/// repo rows have always carried.
fn view_ws(ref_: &str, workspace: Option<&str>, ts: &str) -> ItemView {
    ItemView {
        item: Some(ref_.parse::<ItemRef>().unwrap()),
        state: Some(ItemState::Building),
        runs: vec![1],
        last_ts: Some(ts.into()),
        workspace: workspace.map(str::to_string),
        ..ItemView::default()
    }
}

/// The mock fleet of issue #302's handoff step 8, shrunk to one
/// container: nine items across two workspaces — five in `alpha`, four
/// in `beta` — plus one workspace-less item under the default (unnamed)
/// workspace.
fn nine_items() -> Vec<ItemView> {
    let mut items = Vec::new();
    for n in 0..5 {
        items.push(view_ws(
            &format!("acme/spiral#{n}"),
            Some("alpha"),
            &format!("2026-12-01T10:0{n}:00Z"),
        ));
    }
    for n in 0..4 {
        items.push(view_ws(
            &format!("acme/spiral#{n}"),
            Some("beta"),
            &format!("2026-12-01T11:0{n}:00Z"),
        ));
    }
    items.push(view_ws("acme/other#1", None, "2026-12-02T09:00:00Z"));
    items
}

/// The one `Filter` that matches everything (the everyday sidebar
/// state).
fn no_filter() -> Filter {
    Filter::default()
}

/// A tree by its container names, in the order the build returns.
fn containers(tree: &[GroupNode]) -> Vec<&str> {
    tree.iter().map(|node| node.label.as_str()).collect()
}

// ------------------------------------------------------------------ shape

/// The tree buckets by container, then workspace, then item: sorted
/// containers, the default (unnamed) workspace first under each, named
/// workspaces lexicographic.
#[test]
fn the_tree_groups_container_then_workspace() {
    let items = vec![
        view_ws("acme/web#1", Some("ws-b"), "2026-12-01T10:00:00Z"),
        view_ws("acme/web#2", Some("ws-a"), "2026-12-01T10:01:00Z"),
        view_ws("acme/web#3", None, "2026-12-01T10:02:00Z"),
        view_ws("acme/db#4", Some("main"), "2026-12-01T10:03:00Z"),
        view_ws("spiral/app#5", None, "2026-12-01T10:04:00Z"),
    ];

    let tree = group_tree(&items, &no_filter(), &BTreeSet::new());

    // Containers: lexicographic, one node each.
    assert_eq!(containers(&tree), vec!["app", "db", "web"]);
    assert_eq!(tree[2].count, 3, "the container counts its whole subtree");

    // The unnamed (default) workspace sorts first, then named ones
    // lexicographically.
    let workspaces: Vec<(&str, usize)> = tree[2]
        .children
        .iter()
        .map(|node| (node.label.as_str(), node.count))
        .collect();
    assert_eq!(workspaces, vec![("workspace", 1), ("ws-a", 1), ("ws-b", 1)]);
    assert_eq!(
        tree[2].children[0].children.len(),
        1,
        "a workspace holds its item leaves"
    );
}

/// A leaf is the item itself: the reference as key and label, no
/// children, never collapsed — even a leaf-named spell-alike key in the
/// persisted set reads as nothing on a leaf.
#[test]
fn leaves_carry_the_item_and_never_collapse() {
    let items = vec![view_ws("acme/web#1", Some("ws-a"), "2026-12-01T10:00:00Z")];
    let collapsed = BTreeSet::from([
        "container:web".to_string(),
        "container:web|workspace:ws-a".to_string(),
    ]);

    let tree = group_tree(&items, &no_filter(), &collapsed);
    assert!(tree[0].collapsed);
    assert!(tree[0].children[0].collapsed);
    let leaf = &tree[0].children[0].children[0];

    assert_eq!(leaf.item.as_ref().unwrap().to_string(), "acme/web#1");
    assert_eq!(leaf.label, "acme/web#1");
    assert_eq!(leaf.count, 1);
    assert!(leaf.children.is_empty(), "a leaf has no children");
    assert!(
        !leaf.collapsed,
        "a leaf never collapses: its parent hides it, it does not hide itself"
    );
    assert_eq!(
        leaf.state,
        Some(ItemState::Building),
        "the leaf carries its folded state for the glyph"
    );
}

/// Leaves sort newest-first, mirroring `app::visible`'s order; equal
/// timestamps keep the store's order (a stable sort).
#[test]
fn leaves_sort_newest_first() {
    let items = vec![
        view_ws("acme/web#1", Some("ws-a"), "2026-12-01T10:00:00Z"),
        view_ws("acme/web#2", Some("ws-a"), "2026-12-01T12:00:00Z"),
        view_ws("acme/web#3", Some("ws-a"), "2026-12-01T11:00:00Z"),
        // A timestamp with no parseable sort key sorts last.
        view_ws("acme/web#4", Some("ws-a"), "not-a-timestamp"),
    ];

    let tree = group_tree(&items, &no_filter(), &BTreeSet::new());
    let labels: Vec<&str> = tree[0].children[0]
        .children
        .iter()
        .map(|leaf| leaf.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["acme/web#2", "acme/web#3", "acme/web#1", "acme/web#4"]
    );
}

// --------------------------------------------------------------- threshold

/// Below the threshold the flat presentation stays the default; past
/// it — and only past it — the tree takes over.
#[test]
fn the_tree_is_the_default_only_past_the_threshold() {
    assert!(
        !fleet_tree_active(TREE_THRESHOLD),
        "exactly the threshold is still the flat list"
    );
    assert!(
        fleet_tree_active(TREE_THRESHOLD + 1),
        "one item past it, the tree takes over"
    );
}

// ------------------------------------------------------- the filter's role

/// The filter runs before the build: groups every visible child of
/// which was filtered out never appear (issue #302 pitfall (c)), while
/// a matching child keeps its full parent chain (pitfall (d)).
#[test]
fn the_filter_hides_empty_groups_and_keeps_matches_nested() {
    let items = nine_items();

    // Everything matches → all groups exist: `other`'s default
    // workspace and `spiral`'s `alpha` and `beta`.
    let tree = group_tree(&items, &no_filter(), &BTreeSet::new());
    assert_eq!(containers(&tree), vec!["other", "spiral"]);
    assert_eq!(
        tree[1].children.len(),
        2,
        "alpha and beta — every spiral item runs in a named workspace"
    );

    // A query naming only `beta` (its workspace name): `alpha` and the
    // default workspace vanish — no visible children, no group — while
    // `beta` keeps its leaves nested under its container.
    let filter = Filter {
        query: "beta".into(),
        ..no_filter()
    };
    let tree = group_tree(&items, &filter, &BTreeSet::new());
    assert_eq!(containers(&tree), vec!["spiral"]);
    let workspaces: Vec<&str> = tree[0].children.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(workspaces, vec!["beta"], "empty groups must not render");
    assert_eq!(tree[0].count, 4, "the container counts only what survived");
    assert_eq!(
        tree[0].children[0].children.len(),
        4,
        "the matched leaves stay nested"
    );
}

/// A query also matches the workspace name (issue #302: the group key
/// the item reference cannot name), with the same case-insensitivity
/// the reference match has.
#[test]
fn a_query_matches_the_workspace_name() {
    let items = vec![
        view_ws("acme/web#1", Some("Alpha-1"), "2026-12-01T10:00:00Z"),
        view_ws("acme/web#2", Some("beta"), "2026-12-01T10:01:00Z"),
    ];

    let filter = Filter {
        query: "ALPHA".into(),
        ..no_filter()
    };
    let tree = group_tree(&items, &filter, &BTreeSet::new());
    assert_eq!(containers(&tree), vec!["web"]);
    assert_eq!(
        tree[0].children.len(),
        1,
        "only the `alpha` workspace survived"
    );
    assert_eq!(tree[0].children[0].children[0].label, "acme/web#1");
}

// ---------------------------------------------------------------- collapse

/// A group node reads its collapsed flag from the persisted set, by its
/// semantic key; nothing else collapses.
#[test]
fn group_nodes_read_their_state_from_the_persisted_keys() {
    let items = nine_items();
    let some_collapsed = BTreeSet::from([
        "container:spiral".to_string(),
        "container:spiral|workspace:alpha".to_string(),
        // A key for a group that no longer exists reads as nothing —
        // dormant state, never corruption.
        "container:gone|workspace:phantom".to_string(),
    ]);

    let tree = group_tree(&items, &no_filter(), &some_collapsed);
    // `spiral`'s workspaces: `alpha` first (lexicographic named order;
    // no unnamed workspace exists under `spiral`), then `beta`.
    assert!(tree[1].collapsed, "the container's key collapsed it");
    assert!(
        tree[1].children[0].collapsed,
        "the workspace collapsed under its own key"
    );
    assert!(
        !tree[1].children[1].collapsed,
        "siblings keep their own state"
    );
    assert!(
        !tree[0].children[0].collapsed,
        "a key naming no group here reads as nothing"
    );
}

/// The semantic key spellings are stable and unambiguous (issue #302:
/// "semantic keys, not positional indices") — they survive the items
/// they were minted from.
#[test]
fn group_keys_are_the_persisted_spellings() {
    let key = GroupKey {
        container: "acme/web".into(),
        workspace: Some("ws-a".into()),
    };
    let default_key = GroupKey {
        container: "acme/web".into(),
        workspace: None,
    };

    assert_eq!(key.as_key(), "container:acme/web|workspace:ws-a");
    assert_eq!(key.container_key(), "container:acme/web");
    assert_eq!(
        default_key.as_key(),
        "container:acme/web|workspace:",
        "no real name is empty, so the default's spelling cannot collide"
    );
    assert_eq!(key.workspace_label(), "ws-a");
    assert_eq!(default_key.workspace_label(), "workspace");
    // Stable equality and ordering (the handoff's requirement): a copy
    // equals the original and sorts beside it, the default workspace
    // sorting first.
    assert_eq!(key.clone(), key);
    assert!(default_key < key);
}

// ------------------------------------------------------------- item churn

/// Adding or removing items leaves every group's persisted state
/// untouched (issue #302 pitfall (e)): the set names keys, never rows.
#[test]
fn item_churn_leaves_group_state_intact() {
    let items = nine_items();
    let collapsed = BTreeSet::from([
        "container:spiral".to_string(),
        "container:spiral|workspace:beta".to_string(),
    ]);

    let before = group_tree(&items, &no_filter(), &collapsed);
    assert!(before[1].collapsed);
    assert!(before[1].children[1].collapsed);

    // Remove two items (two of `alpha`'s leaves): the same persisted
    // set reads exactly the same state.
    let fewer: Vec<ItemView> = items.into_iter().skip(2).collect();
    let after = group_tree(&fewer, &no_filter(), &collapsed);

    assert!(
        after[1].collapsed,
        "the container's key is not row-indexed: it survives churn"
    );
    assert!(
        after[1].children[1].collapsed,
        "the workspace's key survives its siblings' leaves shrinking"
    );
    assert_eq!(
        after[1].children[0].children.len(),
        3,
        "only the surviving leaves group"
    );

    // The re-expanded read: drop the container key only — the
    // workspace's state is exactly what it was before the parent
    // collapsed and re-expanded.
    let mut reopened = collapsed.clone();
    reopened.remove("container:spiral");
    let expanded = group_tree(&fewer, &no_filter(), &reopened);
    assert!(!expanded[1].collapsed);
    assert!(
        expanded[1].children[1].collapsed,
        "the child's preserved state returns on the re-expand"
    );
}

// ------------------------------------------------------------------- fold

/// The fold's workspace capture: every span may stamp
/// `attrs.workspace`, the newest non-empty stamp wins, an empty one
/// keeps the last-carried name, and no stamp means the unnamed default.
#[test]
fn the_fold_carries_the_newest_workspace_stamp() {
    let sp = |ts: &str, attrs: serde_json::Value| {
        Span::new(
            span_id("daemon", ts),
            ts.into(),
            Some(ITEM.parse::<ItemRef>().unwrap()),
            Some(11),
            Stage::Intake,
            "run_started",
            "daemon",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    };

    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            serde_json::json!({ "workspace": "ws-old" }),
        ),
        sp(
            "2026-12-10T22:00:00Z",
            serde_json::json!({ "workspace": "ws-new" }),
        ),
    ]);
    assert_eq!(
        view.workspace.as_deref(),
        Some("ws-new"),
        "the newest stamp wins"
    );

    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            serde_json::json!({ "workspace": "ws-old" }),
        ),
        sp(
            "2026-12-10T22:00:00Z",
            serde_json::json!({ "workspace": "  " }),
        ),
    ]);
    assert_eq!(
        view.workspace.as_deref(),
        Some("ws-old"),
        "an empty stamp keeps the last-carried name"
    );

    let view = fold(&[sp("2026-12-10T21:00:00Z", serde_json::json!({}))]);
    assert_eq!(
        view.workspace, None,
        "no stamp is the unnamed default workspace"
    );
    // A pre-#302 view serialises exactly as before: no workspace field
    // on the JSON.
    let text = serde_json::to_string(&view).unwrap();
    assert!(
        !text.contains("workspace"),
        "an unnamed workspace must be absent from the JSON, not null: {text}"
    );
}

// ------------------------------------------------------- the fold's UI state

/// Toggling a group flips exactly its own key and asks (only) for the
/// settings save (issue #302): a parent's collapse never rewrites its
/// children's keys, so every child's state survives it.
#[test]
fn a_toggle_touches_only_its_own_key() {
    let mut state = AppState::default();
    update(&mut state, Msg::SettingsLoaded(Settings::default()));

    let effects = update(&mut state, Msg::ToggleTreeGroup("container:web".into()));
    assert_eq!(
        state.settings.tree_collapsed,
        BTreeSet::from(["container:web".to_string()])
    );
    assert_eq!(
        effects.len(),
        1,
        "the toggle asks for the settings save and nothing else"
    );
    assert!(matches!(&effects[0], Effect::SaveSettings(_)));

    // A nested toggle joins without disturbing the parent.
    update(
        &mut state,
        Msg::ToggleTreeGroup("container:web|workspace:ws-a".into()),
    );
    assert_eq!(
        state.settings.tree_collapsed,
        BTreeSet::from([
            "container:web".to_string(),
            "container:web|workspace:ws-a".to_string(),
        ]),
        "the parent's collapse must not have been rewritten by the child's"
    );

    // Toggling again re-expands: exactly the own key leaves the set.
    update(&mut state, Msg::ToggleTreeGroup("container:web".into()));
    assert_eq!(
        state.settings.tree_collapsed,
        BTreeSet::from(["container:web|workspace:ws-a".to_string()])
    );
}

/// The collapse state is persisted across app restarts (issue #302):
/// the settings carry it through serialisation and a fold that reads
/// the saved settings back collapses the tree again.
#[test]
fn collapse_state_rides_the_settings_across_a_restart() {
    let mut state = AppState::default();
    update(&mut state, Msg::SettingsLoaded(Settings::default()));
    update(&mut state, Msg::ToggleTreeGroup("container:spiral".into()));

    // The save: the same serialisation the settings file writes.
    let text = serde_json::to_string(&state.settings).unwrap();
    let saved: Settings = serde_json::from_str(&text).unwrap();
    assert_eq!(saved.tree_collapsed, state.settings.tree_collapsed);

    // The restart: a fresh fold reads the saved settings back.
    let mut restarted = AppState::default();
    update(&mut restarted, Msg::SettingsLoaded(saved));
    assert_eq!(
        restarted.settings.tree_collapsed,
        state.settings.tree_collapsed
    );

    let tree = group_tree(
        &nine_items(),
        &no_filter(),
        &restarted.settings.tree_collapsed,
    );
    assert!(
        tree[1].collapsed,
        "the tree collapses again after the restart"
    );
}
