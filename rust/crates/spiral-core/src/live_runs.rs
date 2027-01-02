//! spiral_core::live_runs - the Fleet sidebar's live-run section (issue
//! #1516): the in-flight runs the desktop asserts, and the fallback chain
//! an open action walks to reach a run's live pane.
//!
//! Two rules, and the traps they close:
//!
//! - **A live row is only ever a CONFIRMED pairing.** The sidebar never
//!   paints a fold-only row: a work item whose fold reads Building or
//!   Verifying with no answered daemon reading behind it could be this
//!   viewing session's activity or another reader's - the section asserts
//!   only what the session's own daemon read confirms, item plus run
//!   ([`rows`]). The read must have ANSWERED first (pitfall 1, of
//!   #1516): a pending, unanswered read is treated as "no exclusions
//!   yet" - which renders nothing, because an in-flight read can confirm
//!   nothing and a fold-only list would claim it all.
//! - **An open never drops, never duplicates, never panics** ([`landing`],
//!   [`OpenLanding`]). Resolving a click's destination walks the chain:
//!   a live pane this window owns resumes; a pane another live window
//!   owns routes there; a stale reference (closed, or its window gone)
//!   falls back to the run record - the destination is always a valid one.

use std::collections::BTreeSet;

use crate::app::AppState;
use crate::desk;
use crate::run_liveness::{self, Liveness};
use crate::span::ItemRef;

/// One sidebar row of in-flight work (issue #1516): the confirmed run
/// pairing, its fold state, health, elapsed time and agent.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveRunRow {
    /// The work item the run works on.
    pub item: ItemRef,
    /// The run number the pairing confirmed.
    pub run: u64,
    /// The state the fold gives the item (`None` while the fold has no
    /// view of it yet - the pairing is still the confirmation).
    pub state: Option<crate::state::ItemState>,
    /// Run health, the one liveness derivation every view reads.
    pub health: Liveness,
    /// Time in the run, said the fleet's way.
    pub elapsed: Option<String>,
    /// The agent the assignment map read when the pairing was read.
    pub agent: Option<String>,
    /// When this row is a continuation run, the parent run it continues
    /// (issue #3075). `None` for root run rows.
    pub parent_run: Option<u64>,
}

/// The sidebar's live-run rows (issue #1516).
///
/// The daemon reading is the gate: `state.desk.daemon` is the session's
/// read of the issue agent's own registry, and:
///
/// - `None` - a pending, unanswered read ("no exclusions yet") - renders
///   NOTHING. The fold's in-flight-looking items stay unasserted: a read
///   in flight confirms nothing, so the sidebar displays no rows.
/// - `Some(snapshot)` - the read answered: one row per run the pairing
///   confirms, joined with the fold's view for its state, health and
///   agent. A fold-only Building item the pairing does not confirm is
///   never a row - activity another reader owns never shows.
///
/// The order is `started` first: the longest-running lead the section.
pub fn rows(state: &AppState) -> Vec<LiveRunRow> {
    let Some(daemon) = state.desk.daemon.as_ref() else {
        return Vec::new();
    };
    let mut made: Vec<(u64, LiveRunRow)> = daemon
        .live
        .iter()
        .map(|live| {
            let view = state
                .items
                .iter()
                .find(|view| view.item.as_ref() == Some(&live.item));
            let this = LiveRunRow {
                item: live.item.clone(),
                run: live.run,
                state: view.and_then(|view| desk::state_now(state, view)),
                health: view
                    .and_then(|view| view.last_ts.as_deref())
                    .map_or(Liveness::Idle, |ts| {
                        run_liveness::derive_liveness_from_ts(Some(ts), state.now as f64, None)
                    }),
                elapsed: Some(desk::duration(state.now.saturating_sub(live.started))),
                agent: live.agent.clone(),
                parent_run: None,
            };
            (live.started, this)
        })
        .collect();
    made.sort_by_key(|(started, row)| (*started, row.run));
    let mut out: Vec<LiveRunRow> = made.into_iter().map(|(_, row)| row).collect();
    // Open continuation runs (issue #3075): the agent settled and the daemon's
    // live pairing can already treat the parent session as idle while its
    // background continuation is still running. Surface every open linked
    // continuation run in the fleet sidebar, linked to its parent run, once
    // the daemon read has answered.
    let mut cont_rows: Vec<LiveRunRow> = Vec::new();
    for view in &state.items {
        let Some(item) = &view.item else { continue };
        for cr in view.continuation_runs.iter().filter(|cr| cr.open) {
            if out
                .iter()
                .chain(cont_rows.iter())
                .any(|row| &row.item == item && row.run == cr.run)
            {
                continue;
            }
            cont_rows.push(LiveRunRow {
                item: item.clone(),
                run: cr.run,
                state: Some(crate::state::ItemState::Settling),
                health: view.last_ts.as_deref().map_or(Liveness::Idle, |ts| {
                    run_liveness::derive_liveness_from_ts(Some(ts), state.now as f64, None)
                }),
                elapsed: None,
                agent: view.agent.clone(),
                parent_run: Some(cr.parent_run),
            });
        }
    }
    cont_rows.sort_by_key(|row| (row.parent_run, row.run));
    out.extend(cont_rows);
    out
}

/// Where an open action lands once the fallback chain resolved (issue
/// #1516, known pitfall 2 and 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenLanding {
    /// The live pane is this window's open pane: resume it. Never a
    /// duplicate route, never a re-open.
    Resume,
    /// The pane's reference is stale (never opened, closed, or its
    /// window is gone): open the run record in this window. The open is
    /// never dropped and never a no-op.
    Record,
    /// The pane is another live window's open pane: route the open
    /// there, so the destination is not lost and nothing opens twice.
    Route(String),
}

/// Resolve where a click on one live row lands (issue #1516).
///
/// `owner` is the window the pane registry holds for the item, `here`
/// the window the click landed in, `live` the windows painting right
/// now. The chain:
///
/// 1. no owner - a fresh open: the run record;
/// 2. this window's own pane - resume;
/// 3. a live window's pane - route there;
/// 4. an owner whose window is gone (a stale reference) - the record,
///    in this window: the fallback lands, it does not drop.
pub fn landing(owner: Option<&str>, here: &str, live: &BTreeSet<String>) -> OpenLanding {
    match owner {
        None => OpenLanding::Record,
        Some(owner) if owner == here => OpenLanding::Resume,
        Some(owner) if live.contains(owner) => OpenLanding::Route(owner.to_string()),
        Some(_) => OpenLanding::Record,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{update, InspectorTab, Msg};
    use crate::desk::{DaemonSnapshot, LiveRun};
    use crate::span::ItemRef;
    use crate::state::{ItemState, ItemView};

    /// `masoudghanbarii/spiral#<issue>`, the fleet's own repo.
    fn item(issue: u64) -> ItemRef {
        ItemRef {
            owner: "masoudghanbarii".into(),
            repo: "spiral".into(),
            issue,
        }
    }

    /// The fold's newest span, read against the tests' `NOW`.
    const LAST_TS: &str = "2026-12-25T18:00:00Z";

    /// The fixed now: [`LAST_TS`] is 30s old here, inside the liveness
    /// window, and every `started` the tests use counts back from this.
    const NOW: u64 = 1_798_221_630;

    fn view(issue: u64, state: ItemState) -> ItemView {
        ItemView {
            item: Some(item(issue)),
            state: Some(state),
            last_ts: Some(LAST_TS.into()),
            ..ItemView::default()
        }
    }

    /// One in-flight run in the issue agent's own registry.
    fn live_run(issue: u64, run: u64, started: u64) -> LiveRun {
        LiveRun {
            item: item(issue),
            run,
            started,
            agent: Some("qwen4".into()),
        }
    }

    /// A state with the daemon reading answered and the fold given `views`.
    fn answered_state(views: Vec<ItemView>, live: Vec<LiveRun>, now: u64) -> AppState {
        AppState {
            items: views,
            now,
            desk: crate::desk::Desk {
                daemon: Some(DaemonSnapshot {
                    live,
                    queue: Vec::new(),
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    // ------------------------------------------------ pitfall 1, #1516

    /// An ownership read that never resolves renders no rows - and no
    /// foreign run appears at any point: the fold's Building items stay
    /// unasserted while the answer has not arrived.
    #[test]
    fn a_pending_read_renders_no_live_rows() {
        let mut state = AppState {
            items: vec![view(1516, ItemState::Building)],
            now: NOW,
            ..Default::default()
        };
        update(&mut state, Msg::Tick(NOW));
        assert!(
            state.desk.daemon.is_none(),
            "no DaemonLoaded has answered yet"
        );
        assert!(rows(&state).is_empty());
    }

    /// The read answered and confirmed exactly one pair: that row is the
    /// sidebar's whole list, and the fold-only item (other readers'
    /// activity in the shared store) never leaks in.
    #[test]
    fn an_answered_read_paints_only_the_confirmed_pairing() {
        let state = answered_state(
            vec![
                view(1516, ItemState::Building),
                view(2001, ItemState::Building),
            ],
            vec![live_run(1516, 2227, NOW - 150)],
            NOW,
        );
        let shown = rows(&state);
        assert_eq!(shown.len(), 1, "only the confirmed pairing is a row");
        let row = &shown[0];
        assert_eq!(row.item, item(1516));
        assert_eq!(row.run, 2227);
        assert_eq!(row.state, Some(ItemState::Building));
        assert_eq!(row.health, Liveness::Working);
        assert_eq!(row.agent.as_deref(), Some("qwen4"));
        assert_eq!(row.elapsed.as_deref(), Some("02:30"));
    }

    /// The fold's state is the row's state, corrected where the live run
    /// has outrun the fold's word - the fold is the data model, never a
    /// parallel one.
    #[test]
    fn a_confirmed_row_reads_the_folds_corrected_state() {
        let state = answered_state(
            vec![view(1516, ItemState::Verifying)],
            vec![live_run(1516, 2227, NOW - 150)],
            NOW,
        );
        let shown = rows(&state);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].state, Some(ItemState::Verifying));
    }

    /// An item the pairing confirms but the fold has no view of yet is
    /// still a row: the pairing is the confirmation; the state reads as
    /// an honest "-" until the fold catches up.
    #[test]
    fn a_confirmed_run_without_a_fold_view_is_still_a_row() {
        let state = answered_state(Vec::new(), vec![live_run(1516, 2227, NOW - 150)], NOW);
        let shown = rows(&state);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].state, None);
        assert_eq!(shown[0].health, Liveness::Idle);
    }

    /// Rows lead with the longest-running: `started` ascending.
    #[test]
    fn rows_lead_with_the_longest_running() {
        let state = answered_state(
            Vec::new(),
            vec![live_run(1516, 2227, 500), live_run(2118, 2210, 100)],
            600,
        );
        let shown = rows(&state);
        assert!(shown.len() >= 2);
        assert_eq!(shown[0].item, item(2118), "started 100 leads over 500");
        assert_eq!(shown[1].item, item(1516));
    }

    // -------------------------------------------- pitfall 2 and 3, #1516

    /// Pitfall 2: the live pane is deleted between render and click - the
    /// open falls back to the run record: no panic, not a no-op.
    #[test]
    fn a_stale_pane_reference_falls_back_to_the_run_record() {
        let mut state = answered_state(Vec::new(), vec![live_run(1516, 2227, NOW - 150)], NOW);
        let open = open_msg("main");
        update(&mut state, Msg::Select(item(1516)));
        update(&mut state, open.clone());
        assert_eq!(
            state.live_panes.get(&item(1516)),
            Some(&"main".to_string()),
            "the open registers the pane's owner"
        );
        update(&mut state, Msg::SetTab(InspectorTab::Detail));
        assert!(
            !state.live_panes.contains_key(&item(1516)),
            "the pane closed; its reference is gone"
        );
        // The click on the row again: the stale reference lands on the
        // run record - selected, the Run tab, and the tail ask.
        state.run.run = Some(2227); // the detail's newest run, as the fold holds it
        let effects = update(&mut state, open);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                crate::app::Effect::TailRunLog {
                    run: 2227,
                    item: wanted,
                    ..
                } if *wanted == item(1516)
            )),
            "the record's transcript is asked for: {effects:?}"
        );
        assert_eq!(state.selected, Some(item(1516)));
        assert_eq!(state.tab, InspectorTab::Run);
        assert_eq!(
            state.live_panes.get(&item(1516)),
            Some(&"main".to_string()),
            "the open re-registers the pane this window now holds"
        );
    }

    /// Pitfall 3: a second window owns the pane - the open routes there,
    /// the route is not dropped and not duplicated in this window.
    #[test]
    fn a_pane_owned_by_another_window_routes_the_open_there() {
        let mut state = answered_state(Vec::new(), vec![live_run(1516, 2227, NOW - 150)], NOW);
        state.live_panes.insert(item(1516), "side".to_string());
        let effects = update(
            &mut state,
            Msg::OpenLiveRun {
                item: item(1516),
                window: "main".into(),
                live: windows(&["main", "side"]),
            },
        );
        assert_eq!(
            effects,
            vec![crate::app::Effect::RouteLivePane {
                item: item(1516),
                to: "side".into(),
            }],
            "the whole open hands off to the owning window"
        );
        assert_eq!(
            state.selected, None,
            "no duplicate open lands in this window"
        );
        assert_eq!(
            state.live_panes.get(&item(1516)),
            Some(&"side".to_string()),
            "the owning window keeps the pane"
        );
    }

    /// The routed window vanished since the open: the reference is
    /// stale, and the fallback takes it - the record opens HERE, the
    /// route is never dropped.
    #[test]
    fn a_route_to_a_window_that_is_gone_falls_back_to_the_record() {
        let mut state = answered_state(Vec::new(), vec![live_run(1516, 2227, NOW - 150)], NOW);
        state.live_panes.insert(item(1516), "gone".to_string());
        let effects = update(&mut state, open_msg("main"));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, crate::app::Effect::LoadDetail(..))),
            "the record opens here: {effects:?}"
        );
        assert_eq!(
            state.live_panes.get(&item(1516)),
            Some(&"main".to_string()),
            "the stale owner is replaced by the window that took the open"
        );
    }

    /// An open of a pane this window already shows resumes without a
    /// duplicate route and without re-asking the reads.
    #[test]
    fn a_same_window_pane_resumes_without_duplicating() {
        let mut state = answered_state(Vec::new(), vec![live_run(1516, 2227, NOW - 150)], NOW);
        update(&mut state, Msg::Select(item(1516)));
        update(&mut state, open_msg("main"));
        // The pane is this window's. Another click: nothing routes,
        // nothing re-opens.
        let effects = update(&mut state, open_msg("main"));
        assert!(
            effects.is_empty(),
            "a resume is not a second route: {effects:?}"
        );
        assert_eq!(state.tab, InspectorTab::Run);
    }

    /// The pure chain, directly: every case of the fallback ladder.
    #[test]
    fn the_landing_chain_is_exact() {
        let two = windows(&["main", "side"]);
        assert_eq!(
            landing(None, "main", &two),
            OpenLanding::Record,
            "no owner: a fresh record open"
        );
        assert_eq!(
            landing(Some("main"), "main", &two),
            OpenLanding::Resume,
            "this window's pane: resume"
        );
        assert_eq!(
            landing(Some("side"), "main", &two),
            OpenLanding::Route("side".into()),
            "another live window's pane: route"
        );
        assert_eq!(
            landing(Some("gone"), "main", &two),
            OpenLanding::Record,
            "an owner whose window is gone: the record - never a drop"
        );
        assert_eq!(
            landing(Some("gone"), "main", &windows(&[])),
            OpenLanding::Record,
            "no live windows at all: still the record"
        );
    }

    /// The click a sidebar row produces: window `window`, the live set
    /// that names `window`.
    fn open_msg(window: &str) -> Msg {
        Msg::OpenLiveRun {
            item: item(1516),
            window: window.to_string(),
            live: windows(&[window]),
        }
    }

    fn windows(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }
}
