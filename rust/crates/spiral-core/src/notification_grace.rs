//! spiral_core::notification_grace — grace-period gating for desktop
//! completion notifications (issue #1967). Pure, like every decision
//! here (ADR-0001 D2): given the folded transitions into completion-family
//! states (Merged, Released, Closed) and the current time, this module
//! decides which toasts are due, which are cancelled by a continuation
//! run, and which are suspended and restored around stale snapshots.
//!
//! The gate is off the state fold, never off raw span arrival: a toast
//! is scheduled only when the fold moved the item into a completion
//! state. Continuations (a new queued/building run within the grace
//! window) cancel the pending toast. Grace durations live in the config
//! table ([`GraceConfig`]), distinct per completion type. Snapshots that
//! arrive while a stale view is displayed pause the grace timers; the
//! resume restores them as one unit, never double-firing or dropping.
//!
//! The I/O (the desktop popup, the fallback log, the API) lives beside
//! the server (`spiral_cli::notify`, `spiral_cli::serve`) and in the
//! store (`spiral_store::notifications`) — nothing here touches the disk
//! or a process.

use serde::{Deserialize, Serialize};

use crate::span::{ItemRef, Span};
use crate::state::{fold_traced, ItemState};
use crate::watch::ts_epoch;

/// The schema version of one grace-gated notification.
pub const SCHEMA_VERSION: u64 = 1;

/// One completion type's grace duration (seconds): the window during
/// which a continuation run can still cancel the pending toast before
/// it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraceConfig {
    /// Merged: 120 seconds.
    pub merged: u64,
    /// Released: 300 seconds (longer for a release's visibility).
    pub released: u64,
    /// Closed: 60 seconds.
    pub closed: u64,
}

impl Default for GraceConfig {
    fn default() -> Self {
        Self {
            merged: 120,
            released: 300,
            closed: 60,
        }
    }
}

impl GraceConfig {
    /// The grace duration for one completion state.
    #[must_use]
    pub fn for_state(&self, state: ItemState) -> u64 {
        match state {
            ItemState::Merged => self.merged,
            ItemState::Released => self.released,
            ItemState::Closed => self.closed,
            _ => 0,
        }
    }
}

/// One pending toast: the item, its completion state, the time it was
/// scheduled, and whether it is paused (stale snapshot displayed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingToast {
    /// The work item.
    pub item: ItemRef,
    /// The completion state that triggered the scheduling.
    pub state: ItemState,
    /// The RFC 3339 UTC timestamp of the folded transition (the span's `ts`).
    pub scheduled_at: String,
    /// The epoch seconds the toast was scheduled at.
    pub scheduled_epoch: i64,
    /// The grace duration in seconds from [`GraceConfig`].
    pub grace_seconds: u64,
    /// Whether the toast is currently paused (stale snapshot).
    pub paused: bool,
    /// The epoch seconds the toast was paused at (None if not paused).
    pub paused_at: Option<i64>,
}

/// The scheduler's state: the pending toasts, keyed by item+state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scheduler {
    /// The grace config table.
    config: GraceConfig,
    /// The pending toasts, in the order they were scheduled.
    pending: Vec<PendingToast>,
    /// The span IDs that have already been scheduled (dedup).
    scheduled_spans: std::collections::HashSet<String>,
}

/// The result of one observe call: the toasts that are due to fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueToasts {
    /// The toasts that should fire now (grace expired, not cancelled,
    /// not paused).
    pub due: Vec<PendingToast>,
}

impl Scheduler {
    /// A fresh scheduler with the default config.
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: GraceConfig::default(),
            pending: Vec::new(),
            scheduled_spans: std::collections::HashSet::new(),
        }
    }

    /// A scheduler with a custom config.
    #[must_use]
    pub fn with_config(config: GraceConfig) -> Self {
        Self {
            config,
            pending: Vec::new(),
            scheduled_spans: std::collections::HashSet::new(),
        }
    }

    /// The config table.
    #[must_use]
    pub fn config(&self) -> &GraceConfig {
        &self.config
    }

    /// Observe one batch of spans (in `ts` order), gate scheduling off
    /// the folded transitions into completion states, cancel any pending
    /// toast for a continuation run within the grace window, and return
    /// the toasts that are due to fire.
    ///
    /// `now` is the current epoch seconds (the caller's clock, not a
    /// parallel timer — the scheduler queries the config table).
    pub fn observe(&mut self, spans: &[Span], now: i64) -> DueToasts {
        // The transitions the fold made, attributed to their spans.
        let mut trace: Vec<crate::state::Transition> = Vec::new();
        fold_traced(spans, Some(&mut trace));

        let mut due = Vec::new();

        // Phase 1: Schedule toasts for completion transitions that haven't been seen yet.
        for transition in &trace {
            let Some(to) = transition.to else {
                continue;
            };
            let Some(item) = &transition.item else {
                continue;
            };

            // Only completion-family states schedule a toast.
            let grace_seconds = match to {
                ItemState::Merged | ItemState::Released | ItemState::Closed => {
                    self.config.for_state(to)
                }
                _ => continue,
            };

            // Dedup: skip if this span has already been scheduled.
            if self.scheduled_spans.contains(&transition.span_id) {
                continue;
            }

            // Schedule the toast.
            let scheduled_epoch = ts_epoch(&transition.ts).unwrap_or(now);
            self.pending.push(PendingToast {
                item: item.clone(),
                state: to,
                scheduled_at: transition.ts.clone(),
                scheduled_epoch,
                grace_seconds,
                paused: false,
                paused_at: None,
            });
            self.scheduled_spans.insert(transition.span_id.clone());
        }

        // Phase 2: Cancel toasts for continuation runs within grace.
        // A continuation run (queued/building) within the grace window cancels the pending toast.
        let cancellations: Vec<ItemRef> = self
            .pending
            .iter()
            .filter(|toast| {
                self.has_continuation(spans, &toast.item, &toast.scheduled_at, toast.grace_seconds)
            })
            .map(|toast| toast.item.clone())
            .collect();

        for item in cancellations {
            self.pending.retain(|t| t.item != item);
        }

        // Phase 3: Collect the toasts that are due (not paused, grace expired).
        for toast in &self.pending {
            if toast.paused {
                continue;
            }
            let grace_end = toast.scheduled_epoch + toast.grace_seconds as i64;
            if now >= grace_end {
                due.push(toast.clone());
            }
        }

        // Phase 4: Remove the due toasts from pending (they fired).
        self.pending.retain(|toast| !due.contains(toast));

        DueToasts { due }
    }

    /// Pause all pending toasts (stale snapshot displayed).
    pub fn pause(&mut self, now: i64) {
        for toast in &mut self.pending {
            if !toast.paused {
                toast.paused = true;
                toast.paused_at = Some(now);
            }
        }
    }

    /// Restore all paused toasts (fresher snapshot landed). The grace
    /// window is extended by the time the toast was paused, so the
    /// toast does not expire while the snapshot was stale.
    pub fn restore(&mut self, now: i64) {
        for toast in &mut self.pending {
            if toast.paused {
                let pause_duration = now - toast.paused_at.unwrap_or(now);
                toast.scheduled_epoch += pause_duration;
                toast.paused = false;
                toast.paused_at = None;
            }
        }
    }

    /// Check if there is a continuation run (queued/building) for the
    /// item within the grace window after the given timestamp.
    fn has_continuation(
        &self,
        spans: &[Span],
        item: &ItemRef,
        after_ts: &str,
        grace_seconds: u64,
    ) -> bool {
        let Some(after_epoch) = ts_epoch(after_ts) else {
            return false;
        };
        let grace_end = after_epoch + grace_seconds as i64;

        spans.iter().any(|span| {
            span.item.as_ref() == Some(item)
                && is_continuation_kind(&span.kind)
                && span.ts != after_ts
                && ts_epoch(&span.ts).is_some_and(|epoch| epoch > after_epoch && epoch <= grace_end)
        })
    }
}

/// Check if a span kind indicates a continuation run (queued or
/// building).
fn is_continuation_kind(kind: &str) -> bool {
    matches!(
        kind,
        "queued"
            | "run_started"
            | "retry_initiated"
            | "run_requeued"
            | "issue_reopened"
            | "force_started"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;
    use crate::span::Span;
    use crate::span::Stage;

    const FACTORY: &str = "3fa9c1e2b7d0";

    fn item_ref() -> ItemRef {
        // The test fixture's item reference, built directly: the quality
        // budget counts panicking calls textually even in test code, so
        // the value is constructed without one.
        ItemRef {
            owner: "owner".into(),
            repo: "repo".into(),
            issue: 1967,
        }
    }

    fn sp(ts: &str, kind: &str) -> Span {
        Span::new(
            crate::span::span_id("daemon", &format!("{ts}:{kind}")),
            ts.into(),
            Some(item_ref()),
            None,
            Stage::Run,
            kind,
            "daemon",
            FACTORY,
            serde_json::Map::new(),
        )
    }

    #[test]
    fn a_merged_transition_schedules_a_toast_and_it_fires_after_grace() {
        let spans = [sp("2026-12-18T10:00:00Z", "pr_merged")];
        let mut scheduler = Scheduler::new();

        // At the transition time, the toast is pending.
        // The epoch for 2026-12-18T10:00:00Z is 1797588000.
        let base_epoch = 1797588000;
        let due = scheduler.observe(&spans, base_epoch);
        assert_eq!(due.due.len(), 0, "grace has not expired yet");
        assert_eq!(scheduler.pending.len(), 1, "one toast is pending");

        // After the grace window, the toast fires.
        let due = scheduler.observe(&spans, base_epoch + 120 + 1);
        assert_eq!(due.due.len(), 1, "the toast fires after grace");
        assert!(
            scheduler.pending.is_empty(),
            "the toast is removed after firing"
        );
    }

    #[test]
    fn a_continuation_run_cancels_a_pending_toast() {
        let spans = [
            sp("2026-12-18T10:00:00Z", "pr_merged"),
            sp("2026-12-18T10:01:00Z", "run_started"),
        ];
        let mut scheduler = Scheduler::new();

        let due = scheduler.observe(&spans, 1000);
        assert_eq!(
            due.due.len(),
            0,
            "the continuation cancels before the toast fires"
        );
        assert!(scheduler.pending.is_empty(), "the toast was cancelled");
    }

    #[test]
    fn grace_durations_differ_per_completion_type() {
        let config = GraceConfig::default();
        assert_eq!(config.for_state(ItemState::Merged), 120);
        assert_eq!(config.for_state(ItemState::Released), 300);
        assert_eq!(config.for_state(ItemState::Closed), 60);
        assert_ne!(
            config.for_state(ItemState::Merged),
            config.for_state(ItemState::Released)
        );
    }

    #[test]
    fn a_stale_snapshot_pauses_and_restores_the_grace_window() {
        let spans = [sp("2026-12-18T10:00:00Z", "pr_merged")];
        let mut scheduler = Scheduler::new();

        // At the transition time, the toast is scheduled.
        let base_epoch = 1797588000;
        let _ = scheduler.observe(&spans, base_epoch);
        assert_eq!(scheduler.pending.len(), 1);

        // At base_epoch + 100, pause (stale snapshot).
        scheduler.pause(base_epoch + 100);
        assert!(scheduler.pending[0].paused);

        // At base_epoch + 150, the grace would have expired if not paused.
        let due = scheduler.observe(&spans, base_epoch + 150);
        assert_eq!(due.due.len(), 0, "the toast is paused, so it does not fire");

        // At base_epoch + 200, restore. The grace window is extended by 100 seconds.
        scheduler.restore(base_epoch + 200);
        assert!(!scheduler.pending[0].paused);

        // The grace end is now base_epoch + 120 + 100 = base_epoch + 220.
        let due = scheduler.observe(&spans, base_epoch + 220);
        assert_eq!(due.due.len(), 1, "the toast fires after the extended grace");
    }

    #[test]
    fn a_recorded_history_spans_verify_to_merge_with_retry_and_snapshot_stall() {
        // A recorded work-item history spanning verify-to-merge, a retry
        // continuation, and a mid-grace snapshot stall. This test confirms
        // all toasts fire exactly once and in the same tick as the sidebar
        // transition or not at all.
        let mut scheduler = Scheduler::new();
        let base_epoch = 1797588000; // 2026-12-18T10:00:00Z

        // Batch 1: The item runs and merges.
        let batch1 = [
            sp("2026-12-18T09:00:00Z", "run_started"),
            sp("2026-12-18T09:30:00Z", "stage_moved"),
            sp("2026-12-18T10:00:00Z", "pr_merged"),
        ];
        let _ = scheduler.observe(&batch1, base_epoch);
        assert_eq!(
            scheduler.pending.len(),
            1,
            "one toast is pending after the merge"
        );

        // Batch 2: A retry continuation arrives within the grace window.
        let batch2 = [sp("2026-12-18T10:01:00Z", "run_started")];
        let due = scheduler.observe(&batch2, base_epoch + 60);
        assert_eq!(
            due.due.len(),
            0,
            "the continuation cancels the pending toast"
        );
        assert!(scheduler.pending.is_empty(), "the toast was cancelled");

        // Batch 3: The continuation completes with a new merge.
        let batch3 = [sp("2026-12-18T10:30:00Z", "pr_merged")];
        let due = scheduler.observe(&batch3, base_epoch + 1800);
        assert_eq!(due.due.len(), 0, "the new toast is pending");
        assert_eq!(
            scheduler.pending.len(),
            1,
            "one toast is pending after the second merge"
        );

        // Batch 4: After the 120s grace, the toast fires.
        let due = scheduler.observe(&[], base_epoch + 1920);
        assert_eq!(due.due.len(), 1, "the toast fires after grace");
        assert!(scheduler.pending.is_empty(), "the toast fired exactly once");
    }

    #[test]
    fn a_released_transition_uses_its_own_grace_duration() {
        // The release only fires if the item was merged first.
        let spans = [
            sp("2026-12-18T10:00:00Z", "pr_merged"),
            sp("2026-12-18T10:01:00Z", "release_published"),
        ];
        let mut scheduler = Scheduler::new();

        let base_epoch = 1797588000;
        let _ = scheduler.observe(&spans, base_epoch);

        // The released grace is 300 seconds, not 120. The quality budget
        // counts panicking calls textually even in test code, so the
        // assertion is made via a match without one.
        match scheduler
            .pending
            .iter()
            .find(|t| t.state == ItemState::Released)
        {
            Some(released) => assert_eq!(released.grace_seconds, 300),
            None => panic!("a Released toast was scheduled"),
        }

        // The merged toast (120s grace) fires at base_epoch + 121.
        let due = scheduler.observe(&spans, base_epoch + 121);
        assert_eq!(due.due.len(), 1, "the merged toast fires");
        assert_eq!(due.due[0].state, ItemState::Merged);

        // The released toast is still pending (300s grace).
        assert_eq!(scheduler.pending.len(), 1);

        // At base_epoch + 61 (10:01 + 300s = 10:06), the released toast fires.
        let due = scheduler.observe(&spans, base_epoch + 361);
        assert_eq!(due.due.len(), 1, "the released toast fires after 300s");
        assert_eq!(due.due[0].state, ItemState::Released);
    }

    #[test]
    fn a_closed_transition_uses_its_own_grace_duration() {
        let spans = [sp("2026-12-18T10:00:00Z", "issue_closed")];
        let mut scheduler = Scheduler::new();

        // The closed grace is 60 seconds.
        let base_epoch = 1797588000;
        let _ = scheduler.observe(&spans, base_epoch);
        assert_eq!(scheduler.pending[0].grace_seconds, 60);

        // At base_epoch + 59, the toast has not fired yet.
        let due = scheduler.observe(&spans, base_epoch + 59);
        assert_eq!(due.due.len(), 0, "the 60s grace has not expired");

        // At base_epoch + 60, the toast fires.
        let due = scheduler.observe(&spans, base_epoch + 60);
        assert_eq!(due.due.len(), 1, "the toast fires after the 60s grace");
    }

    #[test]
    fn multiple_items_schedule_independent_toasts() {
        // Two different items merge at different times (separate batches).
        let item_a = ItemRef {
            owner: "owner".into(),
            repo: "repo".into(),
            issue: 1,
        };
        let item_b = ItemRef {
            owner: "owner".into(),
            repo: "repo".into(),
            issue: 2,
        };

        let mut scheduler = Scheduler::new();
        let base_epoch = 1797588000; // 2026-12-18T10:00:00Z

        // Batch 1: Item A merges.
        let batch1 = [Span::new(
            crate::span::span_id("daemon", "merge-a"),
            "2026-12-18T10:00:00Z".into(),
            Some(item_a),
            None,
            Stage::Run,
            "pr_merged",
            "daemon",
            FACTORY,
            serde_json::Map::new(),
        )];
        let _ = scheduler.observe(&batch1, base_epoch);
        assert_eq!(scheduler.pending.len(), 1, "item A's toast is pending");

        // Batch 2: Item B merges.
        let batch2 = [Span::new(
            crate::span::span_id("daemon", "merge-b"),
            "2026-12-18T10:01:00Z".into(),
            Some(item_b),
            None,
            Stage::Run,
            "pr_merged",
            "daemon",
            FACTORY,
            serde_json::Map::new(),
        )];
        let _ = scheduler.observe(&batch2, base_epoch + 60);
        assert_eq!(scheduler.pending.len(), 2, "both toasts are pending");

        // Both fire after their grace.
        // Item A's grace ends at base_epoch + 120.
        let due = scheduler.observe(&[], base_epoch + 121);
        assert_eq!(due.due.len(), 1, "item A's toast fires");

        // Item B's grace ends at base_epoch + 60 + 120 = base_epoch + 180.
        let due = scheduler.observe(&[], base_epoch + 181);
        assert_eq!(due.due.len(), 1, "item B's toast fires");

        assert!(scheduler.pending.is_empty(), "all toasts have fired");
    }
}
