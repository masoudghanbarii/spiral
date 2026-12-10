//! spiral_core::app — the pure state of the Spiral desktop app (ADR-0001
//! A1, issue #24). The app window is only a view over [`AppState`]: it
//! paints what this module holds and forwards every interaction as a
//! [`Msg`], and [`update`] folds messages into state and returns the
//! [`Effect`]s the app should run on its background thread — refreshing
//! the work-item list and the reactor health from the trace store. The
//! `spiral-app` crate only paints and forwards input; it never decides.
//!
//! Pure: takes data and returns data — no I/O, no clock, no process
//! spawning (ADR-0001 D2). Time enters through `Msg::Tick` (unix
//! seconds), never from a clock read here.

use crate::span::ItemRef;
use crate::state::{ItemState, ItemView};

/// The load gate (ADR-0001 A1): a `Msg::Tick` returns the load effects
/// only when at least this many seconds passed since the last one. The UI
/// ticks every frame; without the gate every frame would re-read the
/// whole trace store.
pub const LOAD_INTERVAL_SECONDS: u64 = 2;

/// The health of the machine as a work machine (ADR-0001 A1): the time of
/// the last ingest and the state of the smee stream, shown in the app's
/// top bar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReactorHealth {
    /// The `ts` of the newest span in the store; `None` when nothing has
    /// been ingested (or the store has no traces yet).
    pub last_ingest_ts: Option<String>,
    /// The smee stream health, shown as a word by
    /// [`StreamHealth::word`]. The trace store holds no stream spans yet —
    /// the daemon's stream kinds arrive with [F3] — so this stays
    /// [`StreamHealth::NoData`] until then.
    pub stream: StreamHealth,
}

/// The smee webhook stream's health, one word in the top bar: `up`,
/// `down` or `no-data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamHealth {
    /// Deliveries flow: the newest open outlived the newest error.
    Up,
    /// The newest error outlives the newest open.
    Down,
    /// No stream spans to judge by — the only value until [F3].
    #[default]
    NoData,
}

impl StreamHealth {
    /// The word the top bar shows.
    pub fn word(self) -> &'static str {
        match self {
            StreamHealth::Up => "up",
            StreamHealth::Down => "down",
            StreamHealth::NoData => "no-data",
        }
    }
}

/// Everything the app window shows (ADR-0001 A1). The pure fold of all
/// messages this session received; the fold [`update`] owns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppState {
    /// The work items of the fleet, as the store folds them. Sorted by
    /// the store (owner, repo, issue) until [A2] brings real ordering.
    pub items: Vec<ItemView>,
    /// Placeholder scope filter: [A2] replaces this with the real
    /// `Filter` type and the messages that drive it.
    pub filter: Option<String>,
    /// The selected work item, if any — the inspector's subject.
    pub selected: Option<ItemRef>,
    /// The reactor health shown in the top bar.
    pub health: ReactorHealth,
    /// The newest `now` this session saw (unix seconds, from `Msg::Tick`).
    pub now: u64,
    /// The `now` of the last load-triggering tick; starts at `0`, so the
    /// first tick of a session (at 2 real seconds or later) loads.
    pub last_load: u64,
}

/// One message from the world to the app (ADR-0001 A1). The window sends
/// the selection messages; its reader thread answers the load effects
/// with the loaded messages.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// `Effect::LoadItems` finished: the folded work items, in store order.
    ItemsLoaded(Vec<ItemView>),
    /// `Effect::LoadHealth` finished: the reactor health.
    HealthLoaded(ReactorHealth),
    /// The operator selected (clicked) a work item.
    Select(ItemRef),
    /// The operator closed the inspector.
    ClearSelection,
    /// Time passed: `now` is unix seconds. Tick carries the only time the
    /// app ever sees (ADR-0001 D2).
    Tick(u64),
}

/// One request from the core to the app's background reader thread
/// (ADR-0001 A1). Effects are requests to re-read the trace store; their
/// answers come back as messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Re-read the store: every item, folded.
    LoadItems,
    /// Re-read the store: the reactor health.
    LoadHealth,
}

/// Fold one message into the app state (ADR-0001 A1) and return the
/// effects to run. Load messages replace their slice of state and ask for
/// no effect; the selection messages move the inspector's subject; `Tick`
/// records `now` and returns `LoadItems` then `LoadHealth` when at least
/// [`LOAD_INTERVAL_SECONDS`] passed since the last load.
pub fn update(state: &mut AppState, msg: Msg) -> Vec<Effect> {
    match msg {
        Msg::ItemsLoaded(items) => {
            state.items = items;
            Vec::new()
        }
        Msg::HealthLoaded(health) => {
            state.health = health;
            Vec::new()
        }
        Msg::Select(item) => {
            state.selected = Some(item);
            Vec::new()
        }
        Msg::ClearSelection => {
            state.selected = None;
            Vec::new()
        }
        Msg::Tick(now) => {
            state.now = now;
            if now >= state.last_load + LOAD_INTERVAL_SECONDS {
                state.last_load = now;
                vec![Effect::LoadItems, Effect::LoadHealth]
            } else {
                Vec::new()
            }
        }
    }
}

/// The house glyph for a work-item state (ADR-0001 A1): `●` running,
/// `○` waiting, `✓` done, `⚡` needs attention. The match is exhaustive and
/// deliberately has no wildcard — a new `ItemState` variant is a compile
/// error here, and `tests`' `ALL_STATES` array forces the test list to
/// grow in the same commit.
pub fn glyph(state: ItemState) -> &'static str {
    match state {
        ItemState::Building | ItemState::Verifying => "●",
        ItemState::Seen | ItemState::Queued => "○",
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered => "✓",
        ItemState::Failed | ItemState::Parked | ItemState::RolledBack => "⚡",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `ItemState` variant, exactly once. Adding a variant without
    /// growing this array breaks the compile; the array then drives the
    /// glyph tests below, so the new variant cannot skip its glyph.
    const ALL_STATES: [ItemState; 12] = [
        ItemState::Seen,
        ItemState::Queued,
        ItemState::Building,
        ItemState::Verifying,
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
    ];

    /// A convenient `owner/repo#issue`, parsed rather than constructed, so
    /// a `ItemRef` change surfaces here first.
    fn item(text: &str) -> ItemRef {
        ItemRef::parse(text).unwrap_or_else(|e| panic!("test item {text:?} does not parse: {e}"))
    }

    #[test]
    fn load_messages_replace_their_slice_of_state() {
        let mut state = AppState::default();

        // `ItemsLoaded` replaces the whole list.
        let effects = update(
            &mut state,
            Msg::ItemsLoaded(vec![ItemView {
                item: Some(item("masoudghanbarii/spiral#24")),
                ..Default::default()
            }]),
        );
        assert!(effects.is_empty());
        assert_eq!(state.items.len(), 1);

        // `HealthLoaded` replaces the health.
        let effects = update(
            &mut state,
            Msg::HealthLoaded(ReactorHealth {
                last_ingest_ts: Some("2026-12-01T10:00:00Z".into()),
                stream: StreamHealth::Up,
            }),
        );
        assert!(effects.is_empty());
        assert_eq!(state.health.stream.word(), "up");
        assert_eq!(
            state.health.last_ingest_ts.as_deref(),
            Some("2026-12-01T10:00:00Z")
        );
    }

    #[test]
    fn selection_messages_move_and_clear_the_inspector() {
        let mut state = AppState::default();
        let item = item("masoudghanbarii/spiral#11");

        assert!(update(&mut state, Msg::Select(item.clone())).is_empty());
        assert_eq!(state.selected, Some(item.clone()));

        assert!(update(&mut state, Msg::ClearSelection).is_empty());
        assert_eq!(state.selected, None);
    }

    #[test]
    fn tick_records_now() {
        let mut state = AppState::default();
        assert_eq!(state.now, 0);
        // A fresh state has `last_load = 0`, so any real-world tick (years
        // after the epoch, at least 2 seconds in) loads on first contact —
        // and records `now`.
        assert_eq!(
            update(&mut state, Msg::Tick(1_800_000_000)),
            vec![Effect::LoadItems, Effect::LoadHealth]
        );
        assert_eq!(state.now, 1_800_000_000);
    }

    #[test]
    fn tick_loads_only_after_two_seconds() {
        let mut state = AppState::default();
        // The load gate: no effects before 2s since the last load. A fresh
        // state has `last_load = 0`, so the first Tick under `2s` is quiet.
        assert_eq!(update(&mut state, Msg::Tick(0)), Vec::<Effect>::new());
        assert_eq!(update(&mut state, Msg::Tick(1)), Vec::<Effect>::new());

        // Two whole seconds: both load effects, in this order.
        assert_eq!(
            update(&mut state, Msg::Tick(2)),
            vec![Effect::LoadItems, Effect::LoadHealth]
        );
        // …and the next tick inside the window is quiet again.
        assert_eq!(update(&mut state, Msg::Tick(3)), Vec::<Effect>::new());

        // Two more seconds: loads again, then quiet.
        assert_eq!(
            update(&mut state, Msg::Tick(4)),
            vec![Effect::LoadItems, Effect::LoadHealth]
        );
        assert_eq!(update(&mut state, Msg::Tick(5)), Vec::<Effect>::new());
    }

    #[test]
    fn glyph_maps_every_state_to_a_house_glyph() {
        // The exhaustive `match` in `glyph` keeps a new variant from
        // compiling unmapped; this loop keeps every state covered in
        // tests. No state may map to an empty string.
        for state in ALL_STATES {
            assert!(!glyph(state).is_empty());
        }
    }

    #[test]
    fn glyph_groups_follow_the_house_rules() {
        for state in ALL_STATES {
            match glyph(state) {
                "●" => assert!(
                    matches!(state, ItemState::Building | ItemState::Verifying),
                    "● is only for running states, saw {state:?}"
                ),
                "○" => assert!(
                    matches!(state, ItemState::Seen | ItemState::Queued),
                    "○ is only for waiting states, saw {state:?}"
                ),
                "✓" => assert!(
                    matches!(
                        state,
                        ItemState::Merged
                            | ItemState::Released
                            | ItemState::Live
                            | ItemState::Closed
                            | ItemState::Answered
                    ),
                    "✓ is only for done states, saw {state:?}"
                ),
                "⚡" => assert!(
                    matches!(
                        state,
                        ItemState::Failed | ItemState::Parked | ItemState::RolledBack
                    ),
                    "⚡ is only for attention states, saw {state:?}"
                ),
                other => panic!("unmapped glyph {other:?} for {state:?}"),
            }
        }
    }

    #[test]
    fn glyph_samples() {
        assert_eq!(glyph(ItemState::Building), "●");
        assert_eq!(glyph(ItemState::Queued), "○");
        assert_eq!(glyph(ItemState::Merged), "✓");
        assert_eq!(glyph(ItemState::Failed), "⚡");
    }

    #[test]
    fn stream_health_spells_itself_out() {
        assert_eq!(StreamHealth::Up.word(), "up");
        assert_eq!(StreamHealth::Down.word(), "down");
        // The default is no-data: the store holds no stream spans yet.
        assert_eq!(StreamHealth::default().word(), "no-data");
        assert_eq!(StreamHealth::default(), StreamHealth::NoData);
    }
}
