//! spiral_core::artifact_registry - the per-run UI artifact lifecycle
//! (issue #1796).
//!
//! The desktop app paints one heavyweight artifact per in-flight run:
//! the live run view's renderer (today the transcript panel's block
//! buffer, tomorrow an embedded webview session). Left to the operator's
//! mouse, those artifacts leak - a fleet session that watches hundreds of
//! runs keeps hundreds of renderers alive, and memory grows linearly with
//! the run count instead of with what is on screen.
//!
//! The registry is the ownership story the ADR-0001 A4 plan was missing.
//! Three rules, and the pitfalls they close:
//!
//!   - **Settlement drives teardown, not the mouse.** Every registered
//!     artifact is keyed by its work item; when the state fold moves an
//!     item out of an in-flight state ([`observe`]), the artifact is
//!     queued for unload without waiting for a tab to be closed. A run
//!     that settles with no tab ever opened still frees its renderer.
//!   - **Unloads are asynchronous and bounded.** [`queued`] hands the
//!     pending teardowns to a dedicated job; the state fold never
//!     disposes a renderer inline, so a slow unload cannot delay another
//!     work item's transition. Each entry carries a deadline
//!     ([`UNLOAD_TIMEOUT_SECONDS`]); an unload that overruns it is
//!     retired rather than left to stall the queue.
//!   - **A re-engaged run keeps its tooling.** [`execute`] re-reads the
//!     item's *current* state before disposing. An item that went back
//!     in flight while its teardown was queued - re-queued, rebuilt,
//!     resumed - is skipped, and its generation is bumped on re-
//!     registration so a stale unload can never dispose the new view.
//!
//! Pure domain data - takes data, returns data (ADR-0001 D2). The
//! registry holds no renderer, no window and no thread: the UI layer
//! owns those and asks the registry what to dispose.

use std::collections::{BTreeMap, VecDeque};

use crate::span::ItemRef;
use crate::state::{ItemState, ItemView};

/// How long one unload may take before it is retired (issue #1796).
///
/// A renderer disposal that overruns this is abandoned rather than left
/// on the queue: the alternative - waiting forever for one stuck
/// dispose - is the blocked-transition-stream pitfall, and the abandoned
/// renderer is reclaimed by the process when its last handle drops.
pub const UNLOAD_TIMEOUT_SECONDS: u64 = 30;

/// Where one registered artifact sits in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactState {
    /// The view exists and the item is in flight: nothing to do.
    #[default]
    Live,
    /// The item settled; the unload is queued for the disposal job.
    QueuedForUnload,
    /// The disposal job is working on it right now.
    Unloading,
}

/// One registered per-run UI artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The work item whose run view this is.
    pub item: ItemRef,
    /// Which view of that item this is. Every registration bumps the
    /// item's generation, so an unload carrying an older generation is
    /// stale by construction - the guard against a re-engaged run.
    pub generation: u64,
    /// Where the artifact sits ([`ArtifactState`]).
    pub state: ArtifactState,
    /// When it was registered (`AppState::now`), for the soak report.
    pub registered_at: u64,
}

/// One queued teardown, handed from the registry to the disposal job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unload {
    /// The artifact to dispose.
    pub artifact: Artifact,
    /// The `now` this unload was queued at; the deadline is this plus
    /// [`UNLOAD_TIMEOUT_SECONDS`].
    pub queued_at: u64,
}

impl Unload {
    /// Whether this unload has overrun its budget at `now`.
    pub fn timed_out(&self, now: u64) -> bool {
        now.saturating_sub(self.queued_at) > UNLOAD_TIMEOUT_SECONDS
    }
}

/// What disposing one queued unload did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnloadOutcome {
    /// The renderer was disposed and the artifact retired.
    Disposed,
    /// The item is in flight again: its view and tooling survive and the
    /// teardown is skipped (issue #1796's re-engagement pitfall).
    CancelledReEngaged,
    /// A newer view of the item was registered while this unload waited;
    /// disposing this one would kill the live view.
    CancelledStale,
    /// The unload overran [`UNLOAD_TIMEOUT_SECONDS`]; it is retired so
    /// the queue keeps moving and the renderer is reclaimed with the
    /// process.
    TimedOut,
    /// Nothing was registered for that item - already gone, or never
    /// created. Not an error: teardown is idempotent.
    AlreadyGone,
}

/// Whether a state means the run is still moving: the artifact is live
/// and must not be disposed.
///
/// The waiting states count as in flight on purpose. `ReviewPending`,
/// `Partial` and `AwaitingInput` are pauses, not stops - the operator
/// may answer and the same run resumes, so its view is still the run's
/// tooling.
pub fn is_in_flight(state: Option<ItemState>) -> bool {
    matches!(
        state,
        Some(
            ItemState::Planning
                | ItemState::Building
                | ItemState::Verifying
                | ItemState::Seen
                | ItemState::Queued
                | ItemState::ReviewPending
                | ItemState::Partial
                | ItemState::AwaitingInput
                // The wait resumes in the same worktree (issue #5188).
                | ItemState::Blocked
        )
    )
}

/// Whether a state settles the run: the item left flight, so its per-run
/// artifact is no longer needed and teardown is owed.
pub fn settles_run(state: Option<ItemState>) -> bool {
    state.is_some() && !is_in_flight(state)
}

/// The registry of every live per-run UI artifact, keyed by work item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtifactRegistry {
    /// Registered artifacts, by item. An item holds at most one: the
    /// app paints one run view per item, and re-registering replaces the
    /// previous one under a newer generation.
    live: BTreeMap<ItemRef, Artifact>,
    /// The teardowns waiting for the disposal job, in queue order.
    pending: VecDeque<Unload>,
    /// How many artifacts this session disposed - the soak harness's
    /// leak counter.
    disposed: usize,
    /// The newest generation handed out per item, so a re-registration
    /// after a cancellation never reuses a number an unload may hold.
    generations: BTreeMap<ItemRef, u64>,
}

impl ArtifactRegistry {
    /// An empty registry: nothing painted, nothing to clean up.
    pub fn new() -> Self {
        Self::default()
    }

    /// How many artifacts are registered and not yet disposed - the
    /// renderer count the soak harness asserts returns to baseline.
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// How many teardowns are waiting for the disposal job.
    pub fn queued_count(&self) -> usize {
        self.pending.len()
    }

    /// How many artifacts this session disposed.
    pub fn disposed_count(&self) -> usize {
        self.disposed
    }

    /// The artifact registered for `item`, if any.
    pub fn get(&self, item: &ItemRef) -> Option<&Artifact> {
        self.live.get(item)
    }

    /// Every registered artifact, in item order.
    pub fn artifacts(&self) -> impl Iterator<Item = &Artifact> {
        self.live.values()
    }

    /// Register the view of `item`'s run at `now`, returning its
    /// generation. Re-registering an item that already holds an artifact
    /// (a rebuild, a re-open after a cancellation) replaces it under a
    /// newer generation, so any unload already queued for the old view
    /// goes stale and is skipped at execution time.
    pub fn register(&mut self, item: ItemRef, now: u64) -> u64 {
        let generation = self.next_generation(&item);
        self.live.insert(
            item.clone(),
            Artifact {
                item,
                generation,
                state: ArtifactState::Live,
                registered_at: now,
            },
        );
        generation
    }

    /// The operator closed a tab: drop the artifact without a settlement.
    /// Teardown stays idempotent - closing an unregistered item's tab is
    /// a no-op, not an error.
    pub fn release(&mut self, item: &ItemRef) {
        self.live.remove(item);
        self.pending.retain(|unload| &unload.artifact.item != item);
    }

    /// The settlement scan (issue #1796's hook): compare the fold's item
    /// list before and after a load and queue the teardown of every
    /// artifact whose item just left an in-flight state.
    ///
    /// This is the whole lifecycle trigger - no user action, no tab
    /// closing. Items that merely appeared settled without ever having
    /// been registered owe nothing, and items still in flight keep
    /// theirs.
    pub fn observe(&mut self, before: &[ItemView], after: &[ItemView], now: u64) -> Vec<Unload> {
        let mut queued = Vec::new();
        for view in after {
            let Some(item) = view.item.clone() else {
                continue;
            };
            let was = before
                .iter()
                .find(|old| old.item.as_ref() == Some(&item))
                .and_then(|old| old.state);
            if !is_in_flight(was) || !settles_run(view.state) {
                continue;
            }
            if let Some(unload) = self.queue(&item, now) {
                queued.push(unload);
            }
        }
        // An item that vanished from the fold entirely (its traces were
        // trimmed) has no view to keep: retire it too.
        for item in self.live.keys().cloned().collect::<Vec<_>>() {
            if !after.iter().any(|view| view.item.as_ref() == Some(&item)) {
                if let Some(unload) = self.queue(&item, now) {
                    queued.push(unload);
                }
            }
        }
        queued
    }

    /// Queue one registered artifact's teardown. Returns `None` when
    /// there is nothing registered to tear down.
    fn queue(&mut self, item: &ItemRef, now: u64) -> Option<Unload> {
        let artifact = self.live.get_mut(item)?;
        if artifact.state != ArtifactState::Live {
            // Already queued or already being disposed: one teardown per
            // settlement, never two.
            return None;
        }
        artifact.state = ArtifactState::QueuedForUnload;
        let unload = Unload {
            artifact: artifact.clone(),
            queued_at: now,
        };
        self.pending.push_back(unload.clone());
        Some(unload)
    }

    /// Hand every queued teardown to the disposal job, in queue order.
    /// The job owns these copies from here; [`execute`] reports what
    /// happened and retires the entry. The registry keeps its queue
    /// until then, so the answer carries the deadline it was queued
    /// with - a job that loses the entry still cannot make the unload
    /// outlive its budget.
    pub fn queued(&mut self) -> Vec<Unload> {
        let batch: Vec<Unload> = self.pending.iter().cloned().collect();
        for unload in &batch {
            if let Some(artifact) = self.live.get_mut(&unload.artifact.item) {
                if artifact.generation == unload.artifact.generation {
                    artifact.state = ArtifactState::Unloading;
                }
            }
        }
        batch
    }

    /// Run one queued teardown against the item's *current* state
    /// (issue #1796's race guard): the state is re-read here, at
    /// execution time, never trusted from the moment the teardown was
    /// queued.
    ///
    /// A re-engaged item - re-queued, rebuilt, resumed - comes back with
    /// `current` in flight, and its view survives. An item whose view was
    /// replaced while the unload waited comes back with a newer
    /// generation, and the stale unload is dropped. Only a still-settled
    /// item of the same generation is disposed.
    pub fn execute(
        &mut self,
        unload: &Unload,
        current: Option<ItemState>,
        now: u64,
    ) -> UnloadOutcome {
        if unload.timed_out(now) {
            // The budget is spent: retire it so the queue keeps moving.
            self.retire(unload);
            return UnloadOutcome::TimedOut;
        }
        let registered = match self.live.get(&unload.artifact.item) {
            Some(artifact) => artifact.clone(),
            None => {
                self.pending.retain(|queued| queued != unload);
                return UnloadOutcome::AlreadyGone;
            }
        };
        if registered.generation != unload.artifact.generation {
            // A newer view took the item's slot; this unload is stale.
            self.pending.retain(|queued| queued != unload);
            return UnloadOutcome::CancelledStale;
        }
        if is_in_flight(current) {
            // The run came back. Its tooling stays.
            self.pending.retain(|queued| queued != unload);
            self.reinstate(&unload.artifact);
            return UnloadOutcome::CancelledReEngaged;
        }
        self.live.remove(&unload.artifact.item);
        self.pending.retain(|queued| queued != unload);
        self.disposed += 1;
        UnloadOutcome::Disposed
    }

    /// Retire one queued teardown the fold can answer without the job's
    /// `Unload` in hand - the answer path in [`crate::app::update`],
    /// which carries only the item and its generation.
    pub fn finish(
        &mut self,
        item: &ItemRef,
        generation: u64,
        current: Option<ItemState>,
        now: u64,
    ) -> UnloadOutcome {
        let queued_at = self
            .pending
            .iter()
            .find(|unload| {
                &unload.artifact.item == item && unload.artifact.generation == generation
            })
            .map(|unload| unload.queued_at)
            .unwrap_or(now);
        let unload = Unload {
            artifact: Artifact {
                item: item.clone(),
                generation,
                state: ArtifactState::Unloading,
                registered_at: now,
            },
            queued_at,
        };
        self.execute(&unload, current, now)
    }

    /// Put a cancelled artifact back to `Live`: the item is in flight
    /// again and its view is the run's tooling.
    fn reinstate(&mut self, artifact: &Artifact) {
        if let Some(current) = self.live.get_mut(&artifact.item) {
            if current.generation == artifact.generation {
                current.state = ArtifactState::Live;
            }
        }
    }

    /// Retire an unload that overran its budget: the artifact leaves the
    /// registry so the renderer count falls back, and the disposal is
    /// counted so the soak's leak check still sees it go.
    fn retire(&mut self, unload: &Unload) {
        let stale = match self.live.get(&unload.artifact.item) {
            Some(artifact) => artifact.generation != unload.artifact.generation,
            None => true,
        };
        if !stale {
            self.live.remove(&unload.artifact.item);
            self.disposed += 1;
        }
        self.pending.retain(|queued| queued != unload);
    }

    /// The next generation for `item`, never repeating a number this
    /// registry already handed out.
    fn next_generation(&mut self, item: &ItemRef) -> u64 {
        let next = self.generations.get(item).copied().unwrap_or(0) + 1;
        self.generations.insert(item.clone(), next);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(issue: u64) -> ItemRef {
        ItemRef {
            owner: "masoudghanbarii".into(),
            repo: "spiral".into(),
            issue,
        }
    }

    fn view(issue: u64, state: ItemState) -> ItemView {
        ItemView {
            item: Some(item(issue)),
            state: Some(state),
            ..Default::default()
        }
    }

    #[test]
    fn a_settled_item_ows_its_teardown_without_any_user_action() {
        let mut registry = ArtifactRegistry::new();
        let before = vec![view(1, ItemState::Building)];
        registry.register(item(1), 0);
        assert_eq!(registry.live_count(), 1);

        let after = vec![view(1, ItemState::Merged)];
        let queued = registry.observe(&before, &after, 10);

        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].artifact.generation, 1);
        assert_eq!(registry.queued_count(), 1);
    }

    #[test]
    fn a_waiting_state_is_not_a_settlement() {
        let mut registry = ArtifactRegistry::new();
        registry.register(item(1), 0);
        let before = vec![view(1, ItemState::Building)];
        let after = vec![view(1, ItemState::ReviewPending)];
        assert!(registry.observe(&before, &after, 1).is_empty());
        assert_eq!(registry.live_count(), 1);
    }

    #[test]
    fn a_re_engaged_item_keeps_its_view() {
        let mut registry = ArtifactRegistry::new();
        registry.register(item(1), 0);
        registry.observe(
            &[view(1, ItemState::Building)],
            &[view(1, ItemState::Failed)],
            5,
        );
        let batch = registry.queued();
        assert_eq!(batch.len(), 1);

        let outcome = registry.execute(&batch[0], Some(ItemState::Queued), 6);
        assert_eq!(outcome, UnloadOutcome::CancelledReEngaged);
        assert_eq!(registry.live_count(), 1);
        assert_eq!(registry.disposed_count(), 0);
    }

    #[test]
    fn a_stale_unload_never_disposes_the_new_view() {
        let mut registry = ArtifactRegistry::new();
        registry.register(item(1), 0);
        registry.observe(
            &[view(1, ItemState::Building)],
            &[view(1, ItemState::Closed)],
            5,
        );
        // The item is rebuilt while the teardown waits: a newer view
        // takes the slot.
        registry.register(item(1), 6);
        let batch = registry.queued();
        assert_eq!(batch.len(), 1);

        let outcome = registry.execute(&batch[0], Some(ItemState::Building), 7);
        assert_eq!(outcome, UnloadOutcome::CancelledStale);
        assert_eq!(registry.live_count(), 1);
    }

    #[test]
    fn an_overrun_unload_is_retired_not_left_on_the_queue() {
        let mut registry = ArtifactRegistry::new();
        registry.register(item(1), 0);
        let queued = registry.observe(
            &[view(1, ItemState::Building)],
            &[view(1, ItemState::Failed)],
            0,
        );
        let batch = registry.queued();
        assert_eq!(queued.len(), 1);

        let outcome = registry.execute(&batch[0], Some(ItemState::Failed), 900);
        assert_eq!(outcome, UnloadOutcome::TimedOut);
        assert_eq!(registry.live_count(), 0);
        assert_eq!(registry.queued_count(), 0);
    }

    #[test]
    fn one_settlement_queues_exactly_one_teardown() {
        let mut registry = ArtifactRegistry::new();
        registry.register(item(1), 0);
        let before = vec![view(1, ItemState::Building)];
        registry.observe(&before, &[view(1, ItemState::Closed)], 1);
        // The next poll re-reads the same settled item.
        registry.observe(&before, &[view(1, ItemState::Closed)], 2);
        assert_eq!(registry.queued_count(), 1);
    }
}
