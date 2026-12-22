//! spiral_core::grouping — the desktop sidebar's group tree (issue #302).
//!
//! The sidebar's flat presentation stops scaling once the fleet grows
//!: dozens of runs across several containers force a linear scan. This
//! module is the grouping layer the issue asks for: it derives a
//! `container → workspace → item` hierarchy from the fold's views and
//! turns it into [`GroupNode`] values the app crate paints. Pure: takes
//! data and returns data — no I/O, no clock (ADR-0001 D2); the window
//! supplies the filter and the persisted collapse set each frame.
//!
//! The pieces, in the issue's words:
//!
//!   - [`GroupKey`] captures container and workspace from run metadata
//!     (the item reference's repo — the bare name the sidebar's repo
//!     rows have always carried — and `ItemView::workspace`'s newest
//!     `attrs.workspace` stamp) and spells the *semantic keys*
//!     the collapse state is persisted by — container and workspace
//!     names, never a row index, so items joining or leaving leave
//!     every group's state untouched.
//!   - [`GroupNode`] / [`group_tree`] accept the flat list and a filter
//!     and produce the tree; the filter runs *before* the build, so
//!     groups with no visible children never appear, while a child
//!     that matches stays nested under its parents.
//!   - [`TREE_THRESHOLD`] / [`fleet_tree_active`] decide when the tree
//!     is the default presentation: below it the sidebar keeps today's
//!     repo-row shape, and every existing small-fleet paint is
//!     unchanged.
//!
//! Collapse state lives outside this module: the fold owns
//! `Settings::tree_collapsed` (a set of [`GroupKey`] semantic strings)
//! and `Msg::ToggleTreeGroup` flips one key at a time — a parent's
//! collapse never rewrites its children's keys, so re-expanding
//! restores every child to its prior state for free.

use std::collections::{BTreeMap, BTreeSet};

use crate::app::Filter;
use crate::span::{ts_key, ItemRef};
use crate::state::{ItemState, ItemView};

/// The item count past which the sidebar stops flat and starts the
/// group tree (issue #302: "more than a small threshold"). Well above
/// every fleet the existing paints and tests show, so the threshold
/// change is invisible to them, and far below the dozens the issue
/// speaks of.
pub const TREE_THRESHOLD: usize = 20;

/// Is the group tree (rather than the flat repo rows alone) the
/// sidebar's default presentation at this item count? Pure.
#[must_use]
pub fn fleet_tree_active(item_count: usize) -> bool {
    item_count > TREE_THRESHOLD
}

/// The grouping key of one work item (issue #302's handoff step 1):
/// the container the item names (the reference's repo — the bare name,
/// `spiral` in `owner/spiral#12`) and the workspace its work ran in
/// (the fold's [`ItemView::workspace`]). `None` is the unnamed default
/// workspace — the spelling every pre-#302 span implies. Derives the
/// trait set the handoff asks for: stable equality, stable ordering
/// (deterministic tree order, `None` workspaces first) and hashing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct GroupKey {
    /// The container: the item reference's repo (the bare name).
    pub container: String,
    /// The named workspace the item's work ran in; `None` is the
    /// unnamed default the container implies.
    pub workspace: Option<String>,
}

impl GroupKey {
    /// The node's semantic key: stable across item churn, unique
    /// across the tree, and the exact string
    /// `Settings::tree_collapsed` persists (`container:<repo>` for a
    /// container node, `container:<repo>|workspace:<name>` for a
    /// workspace node; the unnamed default spells
    /// `container:<repo>|workspace:` — an empty name no real stamp can
    /// produce, so the two spellings never collide).
    #[must_use]
    pub fn as_key(&self) -> String {
        format!(
            "container:{}|workspace:{}",
            self.container,
            self.workspace.clone().unwrap_or_default()
        )
    }

    /// The container-only key: the string a container node carries and
    /// toggles.
    #[must_use]
    pub fn container_key(&self) -> String {
        format!("container:{}", self.container)
    }

    /// The workspace node's display name; `None` reads as the run
    /// record's default spelling.
    #[must_use]
    pub fn workspace_label(&self) -> &str {
        self.workspace.as_deref().unwrap_or("workspace")
    }
}

/// One node of the sidebar's tree (issue #302's handoff step 2): a
/// group header (a container or a workspace, zero or more children)
/// or a leaf (one work item, no children). The paint reads `label`
/// and `count` for a header's `"{name} · {count}"` text and clicks
/// it through `Msg::ToggleTreeGroup(key)`; a leaf paints its state
/// glyph next to [`GroupNode::item`] and selects through
/// `Msg::Select`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupNode {
    /// The node's semantic key ([`GroupKey::as_key`] for a group; the
    /// item reference's string for a leaf) — the identity the
    /// persisted collapse set names, never a positional index.
    pub key: String,
    /// The display name: the container's repo name, the workspace
    /// name, or the item reference for a leaf.
    pub label: String,
    /// The visible items under this node (leaves included) — the
    /// count a section header shows.
    pub count: usize,
    /// Whether this group node renders collapsed. Read from the
    /// persisted set at build time; leaves are always expanded.
    pub collapsed: bool,
    /// The child nodes, in the tree's order: containers and
    /// workspaces lexicographic (the default workspace first), leaves
    /// newest-first.
    pub children: Vec<GroupNode>,
    /// The leaf's work item; `None` on a group node.
    pub item: Option<ItemRef>,
    /// The leaf's folded state, for its glyph; `None` on a group node.
    pub state: Option<ItemState>,
}

/// The sidebar's group tree (issue #302's handoff steps 2 and 4): the
/// views that pass `filter`, bucketed `container → workspace → item`.
/// The filter runs *before* the build — a group every child of which
/// was filtered out never exists, and a matching child keeps its full
/// parent chain. Returns the top-level container nodes, sorted
/// lexicographically; workspaces sit under their container in
/// [`Option`] order (the unnamed default first, then named ones
/// lexicographically); leaves sit under their workspace newest-first.
/// Pure: takes data and returns data.
#[must_use]
pub fn group_tree(
    items: &[ItemView],
    filter: &Filter,
    collapsed: &BTreeSet<String>,
) -> Vec<GroupNode> {
    // The pre-tree filter (handoff step 4): only visible items group,
    // so empty groups cannot appear.
    let mut containers: BTreeMap<String, BTreeMap<Option<String>, Vec<&ItemView>>> =
        BTreeMap::new();
    for view in items {
        let Some(item) = &view.item else {
            continue;
        };
        if !filter.matches(view) {
            continue;
        }
        let workspace = view.workspace.clone();
        containers
            .entry(item.repo.clone())
            .or_default()
            .entry(workspace)
            .or_default()
            .push(view);
    }

    containers
        .into_iter()
        .map(|(container, workspaces)| {
            let count: usize = workspaces.values().map(Vec::len).sum();
            let key = GroupKey {
                container: container.clone(),
                workspace: None,
            };
            let children = workspaces
                .into_iter()
                .map(|(workspace, views)| {
                    let mut leaves: Vec<&ItemView> = views;
                    // Mirror `app::visible`: newest first, an unknown
                    // timestamp last, equal timestamps keeping the
                    // store's order (a stable sort).
                    leaves.sort_by_key(|view| {
                        std::cmp::Reverse(ts_key(view.last_ts.as_deref().unwrap_or("")))
                    });
                    let key = GroupKey {
                        container: container.clone(),
                        workspace: workspace.clone(),
                    };
                    let collapsed = collapsed.contains(&key.as_key());
                    GroupNode {
                        key: key.as_key(),
                        label: key.workspace_label().to_string(),
                        count: leaves.len(),
                        collapsed,
                        children: leaves.iter().map(|view| leaf_node(view)).collect(),
                        item: None,
                        state: None,
                    }
                })
                .collect();
            let collapsed = collapsed.contains(&key.container_key());
            GroupNode {
                key: key.container_key(),
                label: container,
                count,
                collapsed,
                children,
                item: None,
                state: None,
            }
        })
        .collect()
}

/// One leaf node: the item's reference, its folded state and nothing
/// else — a leaf has no children and never collapses.
fn leaf_node(view: &ItemView) -> GroupNode {
    GroupNode {
        key: view
            .item
            .as_ref()
            .map(std::string::ToString::to_string)
            .unwrap_or_default(),
        label: view
            .item
            .as_ref()
            .map(std::string::ToString::to_string)
            .unwrap_or_default(),
        count: 1,
        collapsed: false,
        children: Vec::new(),
        item: view.item.clone(),
        state: view.state,
    }
}
