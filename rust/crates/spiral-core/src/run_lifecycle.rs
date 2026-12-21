//! spiral_core::run_lifecycle — the retention policy of the daemon's
//! in-memory run slots (issue #176), pure: data in, data out.
//!
//! A long-lived process tracks work it has served in keyed in-memory
//! maps — the dashboard server's double-submit slots (retry,
//! force-start, archive, restore), the runner's pending-run tables.
//! Those maps only shrink on purpose if every entry's lifecycle ends
//! twice over: once when the run finishes, once when the entry leaves
//! memory. Nothing guarantees the finish was observed locally — a run
//! is merged by another replica or closed by an operator — so the
//! policy pairs terminal-state eviction with a time-based fallback: an
//! entry leaves when its run is terminal, or when no update has
//! touched it inside the staleness threshold, whichever comes first.
//!
//! The prune itself must never be conditional on one narrow signal —
//! an expired-lease count, a map size, the presence of a single entry —
//! or it stops firing exactly when the fleet's completions happen
//! outside the watching process. The caller drives it on a fixed
//! schedule ([`crate::run_lifecycle::prune`]'s caller owns the clock
//! and the tick; this module owns only the per-entry predicate).
//!
//! Pure: takes the map and the clock as parameters, mutates the map in
//! place, returns the count. No I/O, no thread, no spawning
//! (ADR-0001 D2).

use std::collections::HashMap;

/// One in-memory run entry's lifecycle facts, as the retention policy
/// reads them: when its state was last updated, and whether its run
/// ended — in any way, locally observed or externally arrived.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Slot {
    /// Wall-clock seconds of the entry's last update, in the caller's
    /// clock (epoch seconds).
    pub updated_s: f64,
    /// The entry's run reached a terminal state — `merged`, `closed`,
    /// `failed`, `parked`, released, rolled back: a final state nothing
    /// is watched for further. A terminal entry is prunable on the
    /// next pass, however the completion arrived.
    pub terminal: bool,
}

impl Slot {
    /// A fresh, in-flight entry stamped at `now_s`.
    pub fn fresh(now_s: f64) -> Slot {
        Slot {
            updated_s: now_s,
            terminal: false,
        }
    }

    /// One terminal entry stamped at `now_s` — the completion (local
    /// or external) rides the next prune pass, no staleness wait.
    pub fn terminal(now_s: f64) -> Slot {
        Slot {
            updated_s: now_s,
            terminal: true,
        }
    }
}

/// Drop every prunable entry in `slots` in place; return how many
/// entries left (issue #176). An entry is prunable when its run is
/// terminal, or when `now_s - updated_s >= stale_after_s` — the
/// time-based fallback that evicts externally-completed and
/// externally-terminated runs whose terminal signal never arrived in
/// this process. The predicates are per-entry; nothing else gates the
/// removal, so a caller driving this on a schedule prunes regardless
/// of any lease bookkeeping's drift: zero expired leases is exactly
/// where the fallback must still fire, and it does — the count is a
/// report, never a trigger.
pub fn prune(slots: &mut HashMap<String, Slot>, now_s: f64, stale_after_s: f64) -> usize {
    let before = slots.len();
    slots.retain(|_, slot| !slot.terminal && now_s - slot.updated_s < stale_after_s);
    before - slots.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots_of(marks: &[(&str, f64, bool)]) -> HashMap<String, Slot> {
        marks
            .iter()
            .map(|(id, at, terminal)| {
                (
                    id.to_string(),
                    if *terminal {
                        Slot::terminal(*at)
                    } else {
                        Slot::fresh(*at)
                    },
                )
            })
            .collect()
    }

    /// The conditional-pruning pitfall (issue #176): entries whose runs
    /// complete externally — no release, no terminal mark, zero
    /// expired leases anywhere — still leave on the next pass, by the
    /// time fallback alone.
    #[test]
    fn the_time_fallback_prunes_externally_completed_entries_without_any_lease_count() {
        let mut slots = slots_of(&[
            ("retry:owner/repo#1", 1000.0, false),
            ("force_start:owner/repo#2", 1200.0, false),
            ("archive:owner/repo#3", 1400.0, false),
        ]);
        // Three ticks with no release and no completion observed here:
        // nothing to gate the prune on but the schedule itself — each
        // abandoned entry leaves on the tick that crosses its stamp.
        assert_eq!(prune(&mut slots, 1001.0, 300.0), 0);
        assert_eq!(prune(&mut slots, 1301.0, 300.0), 1);
        assert_eq!(prune(&mut slots, 1501.0, 300.0), 1);
        assert_eq!(prune(&mut slots, 1701.0, 300.0), 1);
        assert!(slots.is_empty(), "every abandoned entry left: {slots:?}");
    }

    /// A terminal entry — the run's final state, how it ever arrived —
    /// is prunable on the very next pass, with no waiting for the age
    /// threshold and no dependence on the pass observing anything.
    #[test]
    fn a_terminal_entry_prunes_on_the_next_pass_with_no_staleness_wait() {
        let mut slots = slots_of(&[
            ("force_start:owner/repo#7", 100.0, false),
            ("retry:owner/repo#8", 100.0, true),
        ]);
        // The terminal entry just landed (now == its stamp): it still
        // leaves, the fresh one stays.
        assert_eq!(prune(&mut slots, 100.0, 300.0), 1);
        assert_eq!(
            slots.get("force_start:owner/repo#7").map(|s| s.updated_s),
            Some(100.0)
        );
    }

    /// The mixed long-running case: local completions (terminal marks)
    /// and external ones (staleness) both drain; the in-flight entry
    /// survives every pass until its time comes.
    #[test]
    fn a_mixed_fleet_drains_while_the_in_flight_entry_survives() {
        let mut slots = slots_of(&[
            ("retry:owner/repo#1", 1000.0, false),
            ("restore:owner/repo#2", 1000.0, true),
            ("archive:owner/repo#3", 1000.0, false),
        ]);
        // Tick 1: the terminal entry leaves; the others hold.
        assert_eq!(prune(&mut slots, 1150.0, 300.0), 1);
        assert_eq!(slots.len(), 2);
        // Tick 2: still inside the window for both.
        assert_eq!(prune(&mut slots, 1250.0, 300.0), 0);
        assert_eq!(slots.len(), 2);
        // Tick 3: the fallback frees both abandoned entries.
        assert_eq!(prune(&mut slots, 1310.0, 300.0), 2);
        assert!(slots.is_empty());
    }

    /// Zero prunable entries answer a zero count — and the empty map
    /// passes through untouched, so a schedule may call forever.
    #[test]
    fn an_empty_map_prunes_zero_and_stays_empty() {
        let mut slots: HashMap<String, Slot> = HashMap::new();
        assert_eq!(prune(&mut slots, 0.0, 300.0), 0);
        assert!(slots.is_empty());
    }

    /// A slot touched again (admitted a second time) counts its age
    /// from the refresh, so a busy item is never pruned mid-window.
    #[test]
    fn a_refreshed_slot_counts_its_age_from_the_refresh() {
        let mut slots = slots_of(&[("retry:owner/repo#4", 0.0, false)]);
        slots.insert("retry:owner/repo#4".into(), Slot::fresh(2000.0));
        assert_eq!(prune(&mut slots, 2200.0, 300.0), 0);
        assert_eq!(prune(&mut slots, 2301.0, 300.0), 1);
    }

    /// The one policy function every caller takes: the count comes from
    /// [`prune`] itself, the loop around it stays the caller's.
    #[test]
    fn the_prune_returns_the_removed_entry_count() {
        let mut slots = slots_of(&[
            ("a", 0.0, true),
            ("b", 0.0, false),
            ("c", 400.0, false),
            ("d", 400.0, true),
        ]);
        assert_eq!(prune(&mut slots, 400.0, 300.0), 3);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots.get("c").map(|s| s.updated_s), Some(400.0));
    }
}
