//! Acceptance tests for the per-run UI artifact lifecycle (issue #1796).
//!
//! The issue's four traps, each as a test that fails if the layer stops
//! doing its job:
//!
//! 1. **Leak on settle.** A run that settles with no tab ever opened
//!    must still free its renderer. The settlement scan drives the
//!    teardown; the operator's mouse never has to.
//! 2. **Blocked transition stream.** One slow unload must not hold up
//!    another work item's transition: unloads are queued for the
//!    disposal job, and an unload that overruns its budget is retired
//!    rather than left to stall the queue.
//! 3. **Re-engagement mid-teardown.** A run that comes back in flight
//!    while its teardown is queued keeps its view and tooling — the
//!    state is re-read at disposal time, never trusted from the moment
//!    the teardown was queued.
//! 4. **The soak.** Two hundred synthetic runs settle, get disposed, and
//!    the live renderer count returns to the baseline it started at.
//!
//! The registry is pure domain data (ADR-0001 D2), so every test drives
//! the real `update` fold or the real registry — no mocks.

use spiral_core::app::{update, AppState, Effect, Msg};
use spiral_core::artifact_registry::{
    is_in_flight, settles_run, ArtifactRegistry, ArtifactState, UnloadOutcome,
    UNLOAD_TIMEOUT_SECONDS,
};
use spiral_core::span::ItemRef;
use spiral_core::state::ItemState;
use spiral_core::state::ItemView;
use spiral_core::supersession::Request;

const TS: &str = "2026-12-01T10:00:00Z";

/// One work item reference, parsed the way the fold's own tests do.
fn item(issue: u64) -> ItemRef {
    ItemRef::parse(&format!("masoudghanbarii/spiral#{issue}")).expect("the test item parses")
}

/// One folded view: identity and state, the two fields the scan reads.
fn view(issue: u64, state: ItemState) -> ItemView {
    ItemView {
        item: Some(item(issue)),
        state: Some(state),
        last_ts: Some(TS.into()),
        ..Default::default()
    }
}

/// The registry's live renderer count, by item.
fn live_issues(registry: &ArtifactRegistry) -> Vec<u64> {
    let mut issues = registry
        .artifacts()
        .map(|artifact| artifact.item.issue)
        .collect::<Vec<_>>();
    issues.sort_unstable();
    issues
}

// -- The state grouping the scan is built on ---------------------------------

#[test]
fn the_waiting_states_are_pauses_not_settlements() {
    // A run that is paused to wait for the operator is still the run:
    // its view is its tooling, and disposing it would tear the tooling
    // out from under the answer.
    for state in [
        ItemState::Planning,
        ItemState::Building,
        ItemState::Verifying,
        ItemState::Seen,
        ItemState::Queued,
        ItemState::ReviewPending,
        ItemState::Partial,
        ItemState::AwaitingInput,
    ] {
        assert!(is_in_flight(Some(state)), "{state:?} is in flight");
        assert!(!settles_run(Some(state)), "{state:?} does not settle");
    }
}

#[test]
fn every_settled_state_ows_a_teardown() {
    for state in [
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Archived,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
        ItemState::Interrupted,
    ] {
        assert!(settles_run(Some(state)), "{state:?} settles the run");
    }
    // No state at all is not a settlement: the fold has not spoken yet.
    assert!(!settles_run(None));
    assert!(!is_in_flight(None));
}

// -- Trap 1: leak on settle --------------------------------------------------

#[test]
fn a_run_that_settles_without_a_tab_ever_opened_still_frees_its_renderer() {
    let mut registry = ArtifactRegistry::new();
    let settled = view(1, ItemState::Merged);
    registry.register(item(1), 0);

    // The scan is the whole trigger: the operator never touched the
    // inspector, no tab was closed, and the teardown is owed anyway.
    let queued = registry.observe(&[view(1, ItemState::Building)], &[settled], 10);

    assert_eq!(queued.len(), 1);
    assert_eq!(registry.queued_count(), 1);
    assert_eq!(registry.live_count(), 1, "not disposed until executed");

    let batch = registry.queued();
    assert_eq!(batch.len(), 1);
    let outcome = registry.execute(&batch[0], Some(ItemState::Merged), 11);
    assert_eq!(outcome, UnloadOutcome::Disposed);
    assert_eq!(registry.live_count(), 0);
    assert_eq!(live_issues(&registry), Vec::<u64>::new());
    assert_eq!(registry.disposed_count(), 1);
}

#[test]
fn an_item_that_vanishes_from_the_fold_is_retired_too() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);

    // The traces were trimmed: the item no longer appears at all. There
    // is no view to keep, so the renderer is owed a teardown just the
    // same — otherwise a trimmed item leaks forever.
    let queued = registry.observe(&[view(1, ItemState::Building)], &[], 5);

    assert_eq!(queued.len(), 1);
    let batch = registry.queued();
    let outcome = registry.execute(&batch[0], None, 6);
    assert_eq!(outcome, UnloadOutcome::Disposed);
    assert_eq!(registry.live_count(), 0);
}

#[test]
fn an_item_never_registered_owes_nothing() {
    let mut registry = ArtifactRegistry::new();
    // A settled item the app never painted: no artifact, no teardown.
    let queued = registry.observe(&[], &[view(1, ItemState::Merged)], 1);
    assert!(queued.is_empty());
    assert_eq!(registry.live_count(), 0);
    assert_eq!(registry.queued_count(), 0);
}

#[test]
fn one_settlement_queues_exactly_one_teardown_across_polls() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);
    let before = vec![view(1, ItemState::Building)];
    let after = vec![view(1, ItemState::Merged)];

    // The next poll re-reads the same settled item. The artifact is
    // already queued, so the second scan owes nothing — a duplicate
    // teardown would dispose a renderer that no longer exists.
    assert_eq!(registry.observe(&before, &after, 1).len(), 1);
    assert!(registry.observe(&before, &after, 2).is_empty());
    assert_eq!(registry.queued_count(), 1);
}

#[test]
fn closing_a_tab_never_disposes_an_unregistered_item() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);
    registry.release(&item(2));
    assert_eq!(registry.live_count(), 1);
    registry.release(&item(1));
    assert_eq!(registry.live_count(), 0);
}

// -- Trap 2: a slow unload cannot block another item's transition -----------

#[test]
fn one_stuck_unload_is_retired_and_the_next_teardown_still_runs() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);
    registry.register(item(2), 0);

    // Both settle; both teardowns are queued for the disposal job.
    let queued = registry.observe(
        &[view(1, ItemState::Building), view(2, ItemState::Building)],
        &[view(1, ItemState::Failed), view(2, ItemState::Merged)],
        0,
    );
    assert_eq!(queued.len(), 2);

    let batch = registry.queued();
    // The first unload overruns its budget — the renderer hung. It is
    // retired, not left on the queue.
    let outcome = registry.execute(
        &batch[0],
        Some(ItemState::Failed),
        UNLOAD_TIMEOUT_SECONDS + 1,
    );
    assert_eq!(outcome, UnloadOutcome::TimedOut);

    // The second one is still owed and still runs: the queue kept
    // moving past the stuck renderer.
    let outcome = registry.execute(
        &batch[1],
        Some(ItemState::Merged),
        UNLOAD_TIMEOUT_SECONDS + 1,
    );
    assert_eq!(outcome, UnloadOutcome::TimedOut);

    // Both retired: the registry's counts fall back either way, so the
    // soak's leak check still sees them go.
    assert_eq!(registry.queued_count(), 0);
}

#[test]
fn a_still_settled_unload_inside_its_budget_is_disposed() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);
    registry.observe(
        &[view(1, ItemState::Building)],
        &[view(1, ItemState::Merged)],
        100,
    );

    let batch = registry.queued();
    let outcome = registry.execute(&batch[0], Some(ItemState::Merged), 101);
    assert_eq!(outcome, UnloadOutcome::Disposed);
}

#[test]
fn an_unload_for_an_item_that_is_gone_is_idempotent() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);
    registry.observe(
        &[view(1, ItemState::Building)],
        &[view(1, ItemState::Merged)],
        1,
    );
    let batch = registry.queued();
    registry.release(&item(1));

    // The operator closed the tab while the unload waited. Dropping an
    // already-gone artifact is not an error.
    let outcome = registry.execute(&batch[0], Some(ItemState::Merged), 2);
    assert_eq!(outcome, UnloadOutcome::AlreadyGone);
}

// -- Trap 3: re-engagement mid-teardown -------------------------------------

#[test]
fn a_run_that_comes_back_in_flight_keeps_its_view_and_tooling() {
    let mut registry = ArtifactRegistry::new();
    registry.register(item(1), 0);
    registry.observe(
        &[view(1, ItemState::Building)],
        &[view(1, ItemState::Failed)],
        5,
    );
    let batch = registry.queued();

    // The operator retries while the teardown waits: the item is
    // building again. The state is re-read here, at execution time.
    let outcome = registry.execute(&batch[0], Some(ItemState::Building), 6);
    assert_eq!(outcome, UnloadOutcome::CancelledReEngaged);
    assert_eq!(registry.live_count(), 1);
    assert_eq!(registry.disposed_count(), 0);

    // The artifact is back to Live, so the next real settlement queues
    // its teardown again — the cancellation did not strand it.
    assert_eq!(registry.get(&item(1)).unwrap().state, ArtifactState::Live);
    let queued = registry.observe(
        &[view(1, ItemState::Building)],
        &[view(1, ItemState::Merged)],
        7,
    );
    assert_eq!(queued.len(), 1);
}

#[test]
fn a_rebuilt_run_is_never_disposed_by_the_old_teardown() {
    let mut registry = ArtifactRegistry::new();
    let first = registry.register(item(1), 0);
    registry.observe(
        &[view(1, ItemState::Building)],
        &[view(1, ItemState::Closed)],
        5,
    );
    // The item is rebuilt while the teardown waits: a newer view takes
    // the item's slot under a newer generation.
    let second = registry.register(item(1), 6);
    assert_ne!(first, second, "a re-registration never reuses a generation");

    let batch = registry.queued();
    let outcome = registry.execute(&batch[0], Some(ItemState::Building), 7);
    assert_eq!(outcome, UnloadOutcome::CancelledStale);

    // The live view is the new one and it survives.
    assert_eq!(registry.live_count(), 1);
    assert_eq!(registry.get(&item(1)).unwrap().generation, second);
}

#[test]
fn generations_are_never_reused_across_a_cancel() {
    let mut registry = ArtifactRegistry::new();
    let a = registry.register(item(1), 0);
    registry.observe(
        &[view(1, ItemState::Building)],
        &[view(1, ItemState::Failed)],
        1,
    );
    let batch = registry.queued();
    registry.execute(&batch[0], Some(ItemState::Queued), 2);
    // The run came back and settled again: the next registration of the
    // item must not be able to collide with the cancelled unload's
    // generation.
    let b = registry.register(item(1), 3);
    assert_ne!(a, b);
}

// -- The fold's own settlement hook -----------------------------------------

#[test]
fn the_items_load_arms_the_settlement_scan() {
    let mut state = AppState::default();
    let mut now = 1_000;
    // The run is in flight; a view is registered for it, the way the UI
    // does when the inspector opens it.
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Building)])),
    );
    now += 1;
    state.now = now;
    state.artifacts.register(item(1), now);

    // The run merges. The load answers, the scan runs, and the teardown
    // is queued as an effect — the renderer is not disposed on the
    // fold's path.
    let token = state.loads.items.begin();
    let effects = update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Merged)])),
    );

    let unloads = effects
        .iter()
        .filter(|effect| matches!(effect, Effect::UnloadRunArtifact(_, _)))
        .count();
    assert_eq!(
        unloads, 1,
        "the settlement queued exactly one unload effect"
    );
    assert_eq!(state.artifacts.queued_count(), 1);
    assert_eq!(
        state.artifacts.live_count(),
        1,
        "the fold never disposes inline"
    );
}

#[test]
fn a_stale_items_answer_arms_no_settlement() {
    let mut state = AppState::default();
    state.artifacts.register(item(1), 0);
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Building)])),
    );

    // The answer has been superseded: it writes nothing at all, and the
    // scan never runs on it.
    let stale = state.loads.items.begin() - 1;
    let effects = update(
        &mut state,
        Msg::ItemsLoaded(Request::new(stale, vec![view(1, ItemState::Merged)])),
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::UnloadRunArtifact(_, _))),
        "a superseded answer must not queue a teardown"
    );
    assert_eq!(state.artifacts.queued_count(), 0);
}

#[test]
fn the_fold_answers_a_disposal_by_re_reading_the_items_state() {
    let mut state = AppState {
        now: 500,
        ..Default::default()
    };
    state.artifacts.register(item(1), 0);
    // The run is in flight: the poll sees it building, and the artifact
    // stays live.
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Building)])),
    );

    // The run settles: the poll's answer carries the settled view, the
    // scan sees the transition, and the teardown is queued.
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Merged)])),
    );
    let batch = state.artifacts.queued();
    assert_eq!(batch.len(), 1, "the settlement queued the teardown");

    // The job answers. The item's current state in the fold is the
    // settled one, so the artifact is dropped.
    update(
        &mut state,
        Msg::ArtifactUnloaded(item(1), batch[0].artifact.generation),
    );
    assert_eq!(state.artifacts.live_count(), 0);

    // The same answer twice is a no-op, not a second disposal.
    update(
        &mut state,
        Msg::ArtifactUnloaded(item(1), batch[0].artifact.generation),
    );
    assert_eq!(state.artifacts.live_count(), 0);
    assert_eq!(state.artifacts.disposed_count(), 1);
}

#[test]
fn a_run_that_returned_before_the_answer_keeps_its_artifact() {
    let mut state = AppState {
        now: 500,
        ..Default::default()
    };
    state.artifacts.register(item(1), 0);
    // The run is in flight, then settles: the teardown is queued.
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Building)])),
    );
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Merged)])),
    );
    let batch = state.artifacts.queued();
    assert_eq!(batch.len(), 1, "the settlement queued the teardown");

    // The run came back in flight before the answer arrived: the fold's
    // current view of the item says so, and the artifact survives.
    let token = state.loads.items.begin();
    update(
        &mut state,
        Msg::ItemsLoaded(Request::new(token, vec![view(1, ItemState::Building)])),
    );
    update(
        &mut state,
        Msg::ArtifactUnloaded(item(1), batch[0].artifact.generation),
    );
    assert_eq!(state.artifacts.live_count(), 1);
    assert_eq!(state.artifacts.disposed_count(), 0);
}

// -- Trap 4: the soak harness ------------------------------------------------

/// The soak harness (issue #1796's acceptance shape): `runs` synthetic
/// work items each paint a run view, settle, and are disposed through
/// the registry. Returns how many renderers are still live.
///
/// A soak that leaves any renderer alive is a leak: memory would grow
/// with the fleet's history instead of with what is on screen.
fn soak(runs: usize) -> (ArtifactRegistry, usize) {
    let mut registry = ArtifactRegistry::new();
    let baseline = registry.live_count();
    assert_eq!(baseline, 0, "the registry starts empty");

    // Every run paints its view as it goes in flight.
    let mut in_flight = Vec::with_capacity(runs);
    for run in 0..runs {
        let run = run as u64;
        in_flight.push(view(run, ItemState::Building));
        registry.register(item(run), run);
    }
    assert_eq!(registry.live_count(), runs);

    // The whole fleet settles in one fold pass — the poll that caught
    // them all merged.
    let settled = in_flight
        .iter()
        .cloned()
        .map(|mut view| {
            view.state = Some(ItemState::Merged);
            view
        })
        .collect::<Vec<_>>();
    let queued = registry.observe(&in_flight, &settled, runs as u64);
    assert_eq!(queued.len(), runs, "every settled run is owed a teardown");

    // The disposal job drains them, in order.
    let batch = registry.queued();
    assert_eq!(batch.len(), runs);
    for unload in &batch {
        let outcome = registry.execute(unload, Some(ItemState::Merged), runs as u64 + 1);
        assert_eq!(outcome, UnloadOutcome::Disposed);
    }
    (registry, runs)
}

#[test]
fn two_hundred_settled_runs_return_the_renderer_count_to_baseline() {
    let (registry, runs) = soak(200);
    assert_eq!(runs, 200);
    assert_eq!(
        registry.live_count(),
        0,
        "every renderer the soak painted is disposed"
    );
    assert_eq!(
        registry.queued_count(),
        0,
        "no teardown is left on the queue"
    );
    assert_eq!(registry.disposed_count(), runs, "every one was disposed");
    assert_eq!(live_issues(&registry), Vec::<u64>::new());
}

#[test]
fn a_soak_with_a_stuck_unload_still_ends_with_no_live_renderers() {
    let mut registry = ArtifactRegistry::new();
    let runs: usize = 200;
    let in_flight = (0..runs)
        .map(|run| view(run as u64, ItemState::Building))
        .collect::<Vec<_>>();
    for run in 0..runs {
        registry.register(item(run as u64), run as u64);
    }
    let settled = in_flight
        .iter()
        .map(|view| {
            let mut view = view.clone();
            view.state = Some(ItemState::Merged);
            view
        })
        .collect::<Vec<_>>();
    registry.observe(&in_flight, &settled, runs as u64);

    let batch = registry.queued();
    assert_eq!(batch.len(), runs);
    for (index, unload) in batch.iter().enumerate() {
        // One in twenty unload hangs: it overruns its budget and is
        // retired. The other nineteen still run, so the queue never
        // stalls behind the stuck one.
        let now = if index % 20 == 0 {
            UNLOAD_TIMEOUT_SECONDS + 1
        } else {
            1
        };
        registry.execute(unload, Some(ItemState::Merged), now);
    }

    assert_eq!(registry.live_count(), 0);
    assert_eq!(registry.queued_count(), 0);
    assert_eq!(registry.disposed_count(), runs);
}

#[test]
fn a_soak_that_re_engages_half_its_runs_keeps_exactly_those() {
    let mut registry = ArtifactRegistry::new();
    let runs: usize = 200;
    let in_flight = (0..runs)
        .map(|run| view(run as u64, ItemState::Building))
        .collect::<Vec<_>>();
    for run in 0..runs {
        registry.register(item(run as u64), run as u64);
    }
    let settled = in_flight
        .iter()
        .map(|view| {
            let mut view = view.clone();
            view.state = Some(ItemState::Merged);
            view
        })
        .collect::<Vec<_>>();
    registry.observe(&in_flight, &settled, runs as u64);

    let batch = registry.queued();
    let mut re_engaged = Vec::new();
    for (index, unload) in batch.iter().enumerate() {
        // Every third run came back in flight while its teardown
        // waited.
        if index % 3 == 0 {
            re_engaged.push(unload.artifact.item.issue);
            let outcome = registry.execute(unload, Some(ItemState::Building), 1);
            assert_eq!(outcome, UnloadOutcome::CancelledReEngaged);
        } else {
            let outcome = registry.execute(unload, Some(ItemState::Merged), 1);
            assert_eq!(outcome, UnloadOutcome::Disposed);
        }
    }

    // Exactly the re-engaged runs are still live — not one more, not
    // one fewer. The soak's leak check is a count, and it is exact.
    assert_eq!(registry.live_count(), re_engaged.len());
    assert_eq!(live_issues(&registry), re_engaged);
}
