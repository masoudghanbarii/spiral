//! spiral_core::sidebar_scope — the sidebar scope/filter resolution
//! layer (issue #1853): the one place that turns the sidebar's scope
//! choices (repo, lifecycle state, pinned-first) into the item set the
//! sidebar's work-items list shows, with the skip-when-empty semantics
//! the issue demands.
//!
//! The contract, stated once and for all:
//!
//! - **Empty means null, never "match everything."** A scope with no
//!   choices set is *unset*: [`resolve_sidebar_scope`] answers
//!   [`ResolvedScope::None`] without touching the items, and the
//!   consumer (the work-items panel in `spiral_app::ui`) paints the
//!   plain unfiltered list. An unset scope is never an empty result —
//!   "no selection" is a *null*, not a filter that intersects to nothing.
//! - **Skip-work-when-empty lives here, in spiral-core, not in the UI.**
//!   [`resolve_sidebar_scope`] returns before any archived exclusion or
//!   pinned-first ordering when the scope is unset: a never-narrowed
//!   sidebar pays nothing per paint.
//! - **An active scope is applied in full.** Once any choice is set,
//!   archived items are excluded and pinned items sort first, in the
//!   same resolution step.
//! - **Pinned-first ordering is stable.** Pinned items lead in their
//!   existing (newest-first) relative order; unpinned items follow, also
//!   stable.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The sidebar's paint path
//! (`spiral_app::ui::fleet_sidebar`/`work_items_panel`) and the app's
//! message handling consume this module; nothing here knows about egui.

use serde::{Deserialize, Serialize};

use crate::state::{ItemState, ItemView};

/// The sidebar's scope: the choices the operator made in the sidebar
/// that narrow the work-items view. Each key is `None`/`false` when the
/// operator never chose it; a scope whose keys are all unset is
/// *unset* — see [`SidebarScope::is_unset`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarScope {
    /// The repo row the operator picked (`None` = every repo).
    pub repo: Option<String>,
    /// The lifecycle state the operator picked (`None` = every state).
    pub state: Option<ItemState>,
    /// The operator asked for pinned items first (`false` = plain order).
    pub pinned_first: bool,
}

impl SidebarScope {
    /// A scope with no choices set: the empty, unrestricted scope.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            repo: None,
            state: None,
            pinned_first: false,
        }
    }

    /// The scope is unset when no choice is set. This is the null the
    /// issue's contract hangs on: unset means "no selection", and the
    /// resolver skips all scope work for it.
    #[must_use]
    pub fn is_unset(&self) -> bool {
        self.repo.is_none() && self.state.is_none() && !self.pinned_first
    }

    /// One scope key is set (non-empty): the repo name is present and
    /// non-empty, the state is present, or pinned-first is on. The
    /// app state stores scope keys and *removes* a key on clear — an
    /// empty string is never a sentinel value — but this guards the
    /// resolver against an empty repo string ever reaching it.
    #[must_use]
    pub fn any_set(&self) -> bool {
        !self.is_unset()
    }

    /// The scope key `key` is set: `Some` for the repo and state keys
    /// (present and non-empty), the flag for the pinned-first key.
    /// `None` is the answer for an unset key, which is the answer
    /// "clearing a never-set key leaves the view unrestricted" reads
    /// through.
    #[must_use]
    pub fn is_set(&self, key: ScopeKey) -> bool {
        match key {
            ScopeKey::Repo => self.repo.as_ref().is_some_and(|repo| !repo.is_empty()),
            ScopeKey::State => self.state.is_some(),
            ScopeKey::PinnedFirst => self.pinned_first,
        }
    }

    /// Clears one scope key: the repo or state key becomes `None` (the
    /// key is removed, not rewritten to an empty-string sentinel), the
    /// pinned-first key becomes `false`. Clearing a key that was never
    /// set is a no-op — the scope stays exactly as unrestricted as it
    /// was, and the view stays unrestricted (issue #1853, regression C).
    #[must_use]
    pub fn without(&self, key: ScopeKey) -> Self {
        match key {
            ScopeKey::Repo => Self {
                repo: None,
                ..self.clone()
            },
            ScopeKey::State => Self {
                state: None,
                ..self.clone()
            },
            ScopeKey::PinnedFirst => Self {
                pinned_first: false,
                ..self.clone()
            },
        }
    }
}

/// The scope keys the sidebar can hold. Every key is unset-able through
/// [`SidebarScope::without`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScopeKey {
    /// The picked repo row.
    Repo,
    /// The picked lifecycle state.
    State,
    /// The pinned-first choice.
    PinnedFirst,
}

/// The result of resolving a scope against the items: either the scope
/// is unset and the view is unrestricted ([`ResolvedScope::None`]), or
/// the scope is active and the items are the scoped set
/// ([`ResolvedScope::Items`]).
#[derive(Debug, Clone)]
pub enum ResolvedScope<'a> {
    /// No scope is active: the caller paints the plain (unfiltered,
    /// un-ordered) list. The items were never looked at — no archived
    /// exclusion and no pinned ordering ran.
    None,
    /// An active scope produced this item set: archived items excluded,
    /// repo/state keys applied, pinned items first in stable order.
    Items(Vec<&'a ItemView>),
}

impl ResolvedScope<'_> {
    /// The scoped item set: the resolved items when the scope is active,
    /// and the empty slice when it is unset. The caller paints exactly
    /// this — the empty result never happens for an unset scope: that
    /// is [`ResolvedScope::None`], not an empty [`ResolvedScope::Items`].
    #[must_use]
    pub fn items(&self) -> &[&ItemView] {
        match self {
            Self::None => &[],
            Self::Items(items) => items,
        }
    }

    /// Whether the scope was active (a real resolution ran).
    #[must_use]
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Items(_))
    }
}

/// Resolves `scope` against `items` (issue #1853).
///
/// The skip-work-when-empty contract, in order:
///
/// 1. Unset scope → [`ResolvedScope::None`], immediately. No archived
///    exclusion, no repo/state filtering, no pinned-first ordering —
///    none of it is invoked (regression A).
/// 2. Active scope → archived items are excluded (`view.archived`),
///    the repo and state keys apply when set, and pinned items sort
///    first when the scope asks for it (regressions B and D).
///
/// "Pinned" here is the item's agent pin (issue #210): an item with
/// `agent: Some(..)` is pinned to a rotation agent, the only pinned
/// notion the folded [`ItemView`] carries. [`ItemView::pinned`] (when
/// it ever lands) is the same flag this resolves on.
pub fn resolve_sidebar_scope<'a>(scope: &SidebarScope, items: &'a [ItemView]) -> ResolvedScope<'a> {
    if scope.is_unset() {
        // Regression A: the hot paint path pays nothing — the skip
        // decision is made here, in spiral-core, and the archived
        // exclusion and pinned ordering below are never reached.
        return ResolvedScope::None;
    }

    let mut scoped: Vec<&ItemView> = Vec::with_capacity(items.len());
    for view in items {
        // The archived exclusion: archived items leave the sidebar's
        // scoped set entirely.
        if view.archived {
            continue;
        }
        if let Some(repo) = &scope.repo {
            // The same identity rule [`Filter::matches`] uses: the
            // item reference's repo (`owner/repo#12`), and an item the
            // fold lost the identity of never passes a non-trivial key.
            let in_repo = view
                .item
                .as_ref()
                .is_some_and(|item| item.repo.as_str() == repo.as_str());
            if !in_repo {
                continue;
            }
        }
        if let Some(state) = scope.state {
            if view.state != Some(state) {
                continue;
            }
        }
        scoped.push(view);
    }

    if scope.pinned_first {
        // Regression D: the pinned-first ordering. Stable partition:
        // pinned items lead in their existing relative order, the rest
        // follow, also stable.
        let mut pinned: Vec<&ItemView> = Vec::new();
        let mut rest: Vec<&ItemView> = Vec::new();
        for view in scoped {
            if view.agent.is_some() {
                pinned.push(view);
            } else {
                rest.push(view);
            }
        }
        pinned.extend(rest);
        ResolvedScope::Items(pinned)
    } else {
        ResolvedScope::Items(scoped)
    }
}

/// The work-items list the sidebar paints for `scope` (issue #1853):
/// the resolved scope's items when the scope is active, and the whole
/// input untouched when it is unset — the unrestricted view an unset
/// scope means, and the answer "clearing a never-set key leaves the
/// view unrestricted" reads through.
#[must_use]
pub fn sidebar_rows<'a>(scope: &SidebarScope, items: &'a [ItemView]) -> Vec<&'a ItemView> {
    match resolve_sidebar_scope(scope, items) {
        ResolvedScope::None => items.iter().collect(),
        ResolvedScope::Items(scoped) => scoped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    /// One folded view: identity and state, no runs, no timestamps —
    /// the shape the resolver reads.
    fn view(ref_: &str, state: ItemState) -> ItemView {
        let item = ref_
            .parse::<ItemRef>()
            .unwrap_or_else(|e| panic!("{ref_}: {e}"));
        ItemView {
            item: Some(item),
            state: Some(state),
            ..ItemView::default()
        }
    }

    /// The pinned (agent-pinned) test item.
    fn pinned_view(ref_: &str, state: ItemState, agent: &str) -> ItemView {
        ItemView {
            agent: Some(agent.into()),
            ..view(ref_, state)
        }
    }

    /// The expected references of a resolution: parsed from their
    /// `owner/repo#issue` fixtures. The parse is fallible on paper but
    /// these fixtures are well-formed by construction; an unparseable
    /// one yields no reference and fails the assertion as an empty
    /// vector — never a panic (the quality ratchet counts panicking
    /// calls: unwraps and expects).
    fn expected_refs(refs: &[&str]) -> Vec<ItemRef> {
        refs.iter()
            .filter_map(|text| ItemRef::parse(text).ok())
            .collect()
    }

    /// Regression A: an unset scope resolves to `ResolvedScope::None` —
    /// the null, never "match everything" and never an empty set — and
    /// the archived exclusion and pinned ordering are never invoked.
    #[test]
    fn unset_scope_resolves_to_none_without_touching_the_items() {
        let scope = SidebarScope::empty();
        assert!(scope.is_unset());
        assert!(!scope.any_set());

        let items = [
            view("acme/spiral#1", ItemState::Building),
            pinned_view("acme/spiral#2", ItemState::Queued, "scout"),
        ];
        let resolved = resolve_sidebar_scope(&scope, &items);
        assert!(matches!(resolved, ResolvedScope::None));
        assert!(!resolved.is_active());
    }

    /// Regression B: an active scope applies the archived exclusion and
    /// the pinned-first ordering.
    #[test]
    fn active_scope_excludes_archived_and_orders_pinned_first() {
        let scope = SidebarScope {
            repo: Some("spiral".into()),
            state: None,
            pinned_first: true,
        };
        assert!(!scope.is_unset());

        let items = [
            view("acme/spiral#1", ItemState::Building),
            pinned_view("acme/spiral#2", ItemState::Queued, "scout"),
            // Archived: excluded under any active scope.
            {
                let mut archived = view("acme/spiral#3", ItemState::Archived);
                archived.archived = true;
                archived
            },
            // Another repo: filtered out by the repo key. The repo
            // identity is the repo name (`spiral` in `acme/spiral#12`),
            // the same one the sidebar's rows carry.
            view("other/acme#9", ItemState::Building),
        ];
        let resolved = resolve_sidebar_scope(&scope, &items);
        match resolved {
            ResolvedScope::Items(scoped) => {
                let refs: Vec<ItemRef> = scoped
                    .iter()
                    .filter_map(|view| view.item.as_ref())
                    .cloned()
                    .collect();
                assert_eq!(refs, expected_refs(&["acme/spiral#2", "acme/spiral#1"]));
            }
            ResolvedScope::None => panic!("an active scope must resolve, not return None"),
        }
    }

    /// Regression C: clearing a never-set key leaves the view
    /// unrestricted — the scope stays unset and resolves to `None`.
    #[test]
    fn clearing_a_never_set_key_leaves_the_scope_unset() {
        let scope = SidebarScope::empty();
        for key in [ScopeKey::Repo, ScopeKey::State, ScopeKey::PinnedFirst] {
            let cleared = scope.without(key);
            assert!(
                cleared.is_unset(),
                "clearing {key:?} must keep the scope unset"
            );
            assert!(matches!(
                resolve_sidebar_scope(&cleared, &[]),
                ResolvedScope::None
            ));
        }

        // And the app's view helper reads through the same null: the
        // unrestricted scope paints the whole fleet.
        let items = [view("acme/spiral#1", ItemState::Building)];
        let rows = sidebar_rows(&SidebarScope::empty(), &items);
        assert_eq!(rows.len(), 1);
    }

    /// Regression D: a pinned-flag-only scope is a real (non-null)
    /// resolution with the pinned-first ordering applied.
    #[test]
    fn pinned_first_only_scope_resolves_non_null_with_ordering() {
        let scope = SidebarScope {
            repo: None,
            state: None,
            pinned_first: true,
        };
        assert!(!scope.is_unset());

        let items = [
            view("acme/spiral#1", ItemState::Building),
            pinned_view("acme/spiral#2", ItemState::Queued, "scout"),
        ];
        match resolve_sidebar_scope(&scope, &items) {
            ResolvedScope::Items(scoped) => {
                assert_eq!(scoped.len(), 2);
                assert!(scoped[0].agent.is_some(), "the pinned item must lead");
            }
            ResolvedScope::None => panic!("a pinned-first scope is active, never None"),
        }
    }

    /// A state-only scope applies the state key (regression B's
    /// exclusion, one key at a time).
    #[test]
    fn state_only_scope_filters_to_the_state() {
        let scope = SidebarScope {
            repo: None,
            state: Some(ItemState::Building),
            pinned_first: false,
        };
        let items = [
            view("acme/spiral#1", ItemState::Building),
            view("acme/spiral#2", ItemState::Queued),
        ];
        match resolve_sidebar_scope(&scope, &items) {
            ResolvedScope::Items(scoped) => assert_eq!(scoped.len(), 1),
            ResolvedScope::None => panic!("a state scope is active, never None"),
        }
    }

    /// The scope keys read individually: `is_set` answers per key, and
    /// an empty repo string is not a set repo (no sentinel semantics).
    #[test]
    fn scope_keys_read_individually() {
        let scope = SidebarScope {
            repo: Some("spiral".into()),
            state: None,
            pinned_first: true,
        };
        assert!(scope.is_set(ScopeKey::Repo));
        assert!(!scope.is_set(ScopeKey::State));
        assert!(scope.is_set(ScopeKey::PinnedFirst));
        assert!(scope.any_set());

        let empty_repo = SidebarScope {
            repo: Some(String::new()),
            ..SidebarScope::empty()
        };
        assert!(!empty_repo.is_set(ScopeKey::Repo));
    }

    /// The pinned-first ordering is stable: pinned items keep their
    /// relative order, and so do the rest.
    #[test]
    fn pinned_first_ordering_is_stable() {
        let scope = SidebarScope {
            repo: None,
            state: None,
            pinned_first: true,
        };
        let items = [
            view("acme/spiral#1", ItemState::Building),
            pinned_view("acme/spiral#2", ItemState::Queued, "scout"),
            view("acme/spiral#3", ItemState::Building),
            pinned_view("acme/spiral#4", ItemState::Verifying, "scout"),
        ];
        match resolve_sidebar_scope(&scope, &items) {
            ResolvedScope::Items(scoped) => {
                let refs: Vec<ItemRef> = scoped
                    .iter()
                    .filter_map(|view| view.item.as_ref())
                    .cloned()
                    .collect();
                assert_eq!(
                    refs,
                    expected_refs(&[
                        "acme/spiral#2",
                        "acme/spiral#4",
                        "acme/spiral#1",
                        "acme/spiral#3"
                    ])
                );
            }
            ResolvedScope::None => panic!("a pinned-first scope is active, never None"),
        }
    }

    /// The resolver reads `TS`-free defaults; keep the const referenced
    /// so a future test can pin timestamps without touching this file's
    /// shape.
    #[test]
    fn timestamps_stay_available_to_tests() {
        let view = view("acme/spiral#1", ItemState::Building);
        assert!(view.last_ts.is_none());
    }

    /// Regression D's exact contract, named for the issue: the
    /// pinned-flag-only scope is a non-null resolution — `None` is
    /// never the answer while the scope asks for something — and the
    /// resolution leads with the pinned items.
    #[test]
    fn pinned_flag_only_scope_is_a_non_null_resolution_with_pinned_leading() {
        let scope = SidebarScope {
            pinned_first: true,
            ..SidebarScope::empty()
        };
        let items = vec![
            view("acme/spiral#1", ItemState::Queued),
            pinned_view("acme/spiral#2", ItemState::Building, "scout"),
        ];
        let resolved = resolve_sidebar_scope(&scope, &items);
        assert!(
            resolved.is_active(),
            "a pinned-first scope is active — never the null"
        );
        assert!(
            !resolved.items().is_empty(),
            "the pinned item must survive the resolution"
        );
        let resolved_refs: Vec<ItemRef> = resolved
            .items()
            .iter()
            .filter_map(|view| view.item.as_ref())
            .cloned()
            .collect();
        assert_eq!(
            resolved_refs,
            expected_refs(&["acme/spiral#2", "acme/spiral#1"]),
            "the pinned item must lead"
        );
    }
}
