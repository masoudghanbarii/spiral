//! spiral-core::lease - the thread-lease lifecycle (issue #4689).
//!
//! A **thread lease** is the durable per-thread reservation a run holds
//! while it is alive: which run owns the thread, since when, and until
//! what renewal deadline. Without it the only tie between a message and
//! a live consumer is timing - a delivery can land in the window where
//! the run is still the recorded owner but is no longer able to act on
//! it, be accepted and never processed, and the sender has no signal
//! that anything went wrong.
//!
//! The lifecycle rides the trace store as spans - the same source of
//! truth the state fold reads ([`crate::span`], the runner's routed
//! records):
//!
//!   - `lease_acquired` - the run took the thread at dequeue;
//!   - `lease_renewed` - a renewal moved the deadline;
//!   - `lease_released` - the run gave the thread up, ordered after the
//!     run's final events are durable (the release rides the run's
//!     teardown walk, which runs after the trail);
//!   - `delivery_decided` - every delivery decision carries its reason:
//!     a reserve accepted for a live run, a reserve held during drain
//!     for the settlement, a refusal - the case whose loss was invisible
//!     before this record existed.
//!
//! The fold ([`fold_leases`]) reads those spans into per-thread views;
//! the dashboard and the JSON API serve the map next to the existing
//! work-item states. Reconciliation ([`reconcile`]) is a pure pass the
//! runner runs on every scheduling pass: it emits release spans for the
//! leases whose owner run is no longer the recorded live owner, so a
//! superseded or crashed run's hold heals inside the running process -
//! never only at the next startup.
//!
//! The drain ([`decide_delivery`]) is a pure boundary the runner calls
//! once per attempt: it answers `Deliver` (a still-live owner takes the
//! message), `WaitForSettle` (the retry window is open), or
//! `ReleaseAndStart` (release the ended owner and start the queued
//! message under a fresh one). The wait is bounded by
//! [`DRAIN_SETTLE_ATTEMPTS`], so a reservation that never settles
//! terminates instead of looping forever.
//!
//! Pure: takes data and returns data. No file, no clock, no process
//! (ADR-0001 D2) - the writer, the renewal timer and the wiring live at
//! the edges (`spiral-exec::lease`).

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::span::Span;

/// The thread a run holds: the agent the rotation pinned the run to, or
/// [`RUNNER_THREAD`] on the single-agent lane. The lease is keyed by
/// this name in every surface - the span ids, the fold, the serve
/// payload - so a lane added later reuses the same record.
pub const RUNNER_THREAD: &str = "runner";

/// The lease's own TTL, in seconds, from acquisition to the first
/// deadline: the same five-minute window the rotation's tokens ride -
/// long enough to cover a normal run's checkpoint spans, short enough
/// that a dead run's hold heals in the next reconciliation pass.
pub const LEASE_TTL_S: u64 = 300;

/// When a renewal fires, as the fraction of the TTL that has passed:
/// sixty percent, mirroring the rotation's tokens (issue #114) - the
/// extension lands while the old deadline is still comfortably in the
/// future, and a crashed writer never leaves a lease that outlives the
/// renewal cadence by more than one TTL.
pub const RENEWAL_FRACTION: f64 = 0.6;

/// How many settle-wait rounds the drain path may take before it must
/// decide (release-and-start, or hand the rest back): a reservation
/// that never settles terminates here instead of looping.
pub const DRAIN_SETTLE_ATTEMPTS: u32 = 30;

/// The seconds one settle-wait round waits, so the attempt bound above
/// is also a wall-clock budget (30 × 1 s).
pub const DRAIN_SETTLE_WAIT_S: f64 = 1.0;

/// Why a lease came off a thread. Every release names its reason - the
/// trail distinguishes the run's own end from a reconciliation's heal
/// and from the drain's settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseReason {
    /// The lease's owner run finished its trail (the teardown walk).
    Finished,
    /// A reconciliation pass released the hold: the owner is no longer
    /// the recorded live owner (a takeover, a crash, a stale startup
    /// leftover).
    Reconciled,
    /// The drain path released the thread to start the queued message
    /// under a fresh owner.
    Drained,
}

impl ReleaseReason {
    /// The attribute spelling the spans and the fold carry.
    pub fn as_str(self) -> &'static str {
        match self {
            ReleaseReason::Finished => "finished",
            ReleaseReason::Reconciled => "reconciled",
            ReleaseReason::Drained => "drained",
        }
    }
}

/// One thread's lease, folded from its lifecycle spans. The view the
/// dashboard and the JSON API serve next to the work-item states: the
/// owner run the thread is reserved for, the acquisition, the current
/// renewal deadline, and - once released - the reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseView {
    /// The thread the reservation is keyed on.
    pub thread: String,
    /// The run that owns (or owned) the reservation.
    pub owner: u64,
    /// The run's work item, spelled `owner/repo#issue`, when the run
    /// carried one - read from the record's attrs, never the routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// Unix seconds of the acquisition.
    pub acquired: u64,
    /// Unix seconds of the current renewal deadline.
    pub deadline: u64,
    /// Set once a release exists; the reason is always carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<ReleaseReason>,
    /// How many renewals the lease has recorded, for the API's
    /// liveness display (a zero-renewal lease is one the renewal
    /// scheduler has not ticked on yet).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub renewals: u32,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// The deadline the first renewal fires before: sixty percent of the
/// TTL past `now`, rounded up to the second - the same cadence the
/// rotation's tokens ride, so the extension lands while the old
/// deadline still holds.
#[must_use]
pub fn next_deadline(now_epoch: u64, ttl_s: u64, fraction: f64) -> u64 {
    now_epoch + ((ttl_s as f64) * fraction).ceil() as u64
}

/// Whether the lease is due for renewal at the given epoch: the
/// deadline is within one renewal window of the clock. A released lease
/// is never due - the renewal scheduler checks this first and stops.
#[must_use]
pub fn renewal_due(view: &LeaseView, now_epoch: u64, ttl_s: u64, fraction: f64) -> bool {
    view.released.is_none()
        && view.deadline <= now_epoch + ((ttl_s as f64) * fraction).ceil() as u64
}

// ------------------------------------------------------ the spans

fn lease_attrs(acquired: u64, deadline: u64) -> Map<String, Value> {
    let mut attrs = Map::new();
    attrs.insert("acquired".into(), json!(acquired));
    attrs.insert("deadline".into(), json!(deadline));
    attrs
}

fn lease_span(
    kind: &str,
    id: String,
    run: u64,
    item_text: Option<&str>,
    ts_iso: &str,
    attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    // The lease spans stay item-less: they file in the fleet stream
    // (`traces/fleet/<date>.jsonl`), the cross-item source the
    // reconciliation pass and the serve payload read - a lease is the
    // thread's record, not the item's. The item the run held rides the
    // attrs, and the owner run ties the hold back to the item trail.
    let mut span = Span::new(
        crate::span::span_id(crate::runner::RUNNER_SOURCE, &id),
        ts_iso.to_string(),
        None,
        Some(run),
        crate::span::Stage::Build,
        kind,
        crate::runner::RUNNER_SOURCE,
        factory_version,
        attrs,
    );
    if let Some(item) = item_text {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            span.attrs.insert("item".into(), json!(trimmed));
        }
    }
    span
}

#[allow(clippy::too_many_arguments)]
fn lease_stamp(
    kind: &str,
    thread: &str,
    run: u64,
    item_text: Option<&str>,
    ts_epoch: u64,
    attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    lease_stamp_with_id(
        format!("{kind}:{thread}:{run}"),
        kind,
        thread,
        run,
        item_text,
        ts_epoch,
        attrs,
        factory_version,
    )
}

#[allow(clippy::too_many_arguments)]
fn lease_stamp_with_id(
    id: String,
    kind: &str,
    thread: &str,
    run: u64,
    item_text: Option<&str>,
    ts_epoch: u64,
    mut attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    let _ = ts_epoch;
    // The thread rides the attributes: the store hashes the span id,
    // so the fold and the API read the name from the record itself.
    attrs.insert("thread".into(), json!(thread));
    lease_span(
        kind,
        id,
        run,
        item_text,
        &crate::lifecycle::iso(Some(ts_epoch as f64)).unwrap_or_default(),
        attrs,
        factory_version,
    )
}

/// `lease_acquired` (issue #4689): the run reserved the thread. The
/// deadline is the acquisition plus [`LEASE_TTL_S`]. The span id names
/// the thread and the run, so a renewed run over the same item holds
/// its own record, never a deduped shadow of an earlier hold.
#[must_use]
pub fn lease_acquired_span(
    thread: &str,
    run: u64,
    item_text: Option<&str>,
    ts_epoch: u64,
    factory_version: &str,
) -> Span {
    lease_stamp(
        "lease_acquired",
        thread,
        run,
        item_text,
        ts_epoch,
        lease_attrs(ts_epoch, ts_epoch + LEASE_TTL_S),
        factory_version,
    )
}

/// `lease_renewed`: the deadline moved. The id carries the new deadline
///   - two renewals to the same deadline deduplicate for free (the same
///     quiet-state re-renewal never spams the trail), a real extension
///     is its own record.
#[must_use]
pub fn lease_renewed_span(
    thread: &str,
    run: u64,
    item_text: Option<&str>,
    ts_epoch: u64,
    deadline: u64,
    factory_version: &str,
) -> Span {
    let attrs = lease_attrs(ts_epoch, deadline);
    lease_stamp_with_id(
        format!("lease_renewed:{thread}:{run}:{deadline}"),
        "lease_renewed",
        thread,
        run,
        item_text,
        ts_epoch,
        attrs,
        factory_version,
    )
}

/// `lease_released`: the run gave the thread up, naming the reason.
/// Ordered after the run's final events are durable - the release is
/// among the last spans the run's teardown appends.
#[must_use]
pub fn lease_released_span(
    thread: &str,
    run: u64,
    item_text: Option<&str>,
    ts_epoch: u64,
    reason: ReleaseReason,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(reason.as_str()));
    lease_stamp(
        "lease_released",
        thread,
        run,
        item_text,
        ts_epoch,
        attrs,
        factory_version,
    )
}

/// `delivery_decided` (issue #4689, handoff step 5): every delivery
/// decision, named - the thread, the intended owner and the reason.
/// The reserve a message made for a run that already ended leaves its
/// trail here instead of disappearing.
#[must_use]
pub fn delivery_decided_span(
    thread: &str,
    owner: Option<u64>,
    item_text: Option<&str>,
    ts_epoch: u64,
    decision: &str,
    reason: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("decision".into(), json!(decision));
    attrs.insert("reason".into(), json!(reason));
    if let Some(run) = owner {
        attrs.insert("owner".into(), json!(run));
    }
    let key_owner = owner
        .map(|r| r.to_string())
        .unwrap_or_else(|| "none".into());
    let id = format!("delivery_decided:{thread}:{key_owner}:{ts_epoch}");
    let _ = item_text;
    crate::runner::runner_span(
        id,
        &crate::lifecycle::iso(Some(ts_epoch as f64)).unwrap_or_default(),
        None,
        owner,
        "delivery_decided",
        {
            attrs.insert("thread".into(), json!(thread));
            attrs
        },
        factory_version,
    )
}

// ------------------------------------------------------- the fold

/// Every lease, keyed by thread, ordered by acquisition. An acquire
/// (re)takes the thread even over a live hold - the later acquisition
/// wins, the prior hold is closed by the takeover's spelling, never
/// merged into two live holds. A renewal moves the deadline only on
/// the open lease that names its thread and run; a release closes it.
///
/// Stamps are whole seconds and the store orders a second's spans by id,
/// so within one second the acquisitions are folded first.
#[must_use]
pub fn fold_leases(spans: &[Span]) -> Vec<LeaseView> {
    let mut out: Vec<LeaseView> = Vec::new();
    let held = |out: &[LeaseView], thread: &str, run: u64| -> Option<usize> {
        out.iter()
            .position(|l| l.thread == thread && l.owner == run && l.released.is_none())
    };
    let mut ordered: Vec<&Span> = spans
        .iter()
        .filter(|s| {
            matches!(
                s.kind.as_str(),
                "lease_acquired" | "lease_renewed" | "lease_released"
            )
        })
        .collect();
    ordered.sort_by_key(|s| {
        let rank = match s.kind.as_str() {
            "lease_acquired" => 0u8,
            "lease_renewed" => 1,
            _ => 2,
        };
        (s.ts_key(), rank, s.run)
    });
    for span in ordered {
        let thread = match span.attrs.get("thread").and_then(Value::as_str) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => continue,
        };
        let run = match span.run {
            Some(r) => r,
            None => continue,
        };
        let ts = crate::lifecycle::to_epoch(&Value::String(span.ts.clone()))
            .map(|e| e as u64)
            .unwrap_or(0);
        match span.kind.as_str() {
            "lease_acquired" => {
                let deadline = span
                    .attrs
                    .get("deadline")
                    .and_then(Value::as_u64)
                    .unwrap_or(ts);
                // A fresh acquisition of the same thread supersedes a
                // still-open hold - the takeover's spelling.
                out.retain(|l| l.thread != thread);
                out.push(LeaseView {
                    thread,
                    owner: run,
                    item: span
                        .attrs
                        .get("item")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    acquired: span
                        .attrs
                        .get("acquired")
                        .and_then(Value::as_u64)
                        .unwrap_or(ts),
                    deadline,
                    released: None,
                    renewals: 0,
                });
            }
            "lease_renewed" => {
                let deadline = match span.attrs.get("deadline").and_then(Value::as_u64) {
                    Some(d) => d,
                    None => continue,
                };
                if let Some(idx) = held(&out, &thread, run) {
                    out[idx].deadline = deadline;
                    out[idx].renewals += 1;
                }
            }
            _ => {
                if let Some(idx) = held(&out, &thread, run) {
                    out[idx].released = Some(release_reason_of(span));
                }
            }
        }
    }
    out.sort_by_key(|l| l.acquired);
    out
}

fn release_reason_of(span: &Span) -> ReleaseReason {
    match span
        .attrs
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "reconciled" => ReleaseReason::Reconciled,
        "drained" => ReleaseReason::Drained,
        _ => ReleaseReason::Finished,
    }
}

// --------------------------------------------------- the drain boundary

/// What the drain path may do with a delivery that reserves a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Deliver the message to the still-live owner run.
    Deliver,
    /// The reservation has not settled yet: wait one bounded round.
    WaitForSettle,
    /// The reservation settled (or the bound closed): release the
    /// ended owner's lease and start the queued message under a fresh
    /// owner.
    ReleaseAndStart,
}

impl DeliveryOutcome {
    /// The `decision` attribute the record carries.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryOutcome::Deliver => "delivered",
            DeliveryOutcome::WaitForSettle => "held",
            DeliveryOutcome::ReleaseAndStart => "released_and_started",
        }
    }
}

/// The pure drain boundary (issue #4689): one call per attempt.
///
///  - `settled` - whether the reservation has settled (the prior
///    owner's lease is released).
///  - `owner_live` - whether the thread's owner run is still live.
///  - `draining` - the drain flag state.
///  - `attempt` - the zero-based retry round; the bound
///    [`DRAIN_SETTLE_ATTEMPTS`] makes the retry terminate.
///
/// The runner's drain branch walks exactly this: wait while the bound
/// holds, then release-and-start; a settled reservation delivers
/// straight away. A message whose owner has ended and whose bound
/// closed without a start still names its refusal in the
/// delivery_decided record - never a silent drop.
#[must_use]
pub fn decide_delivery(
    settled: bool,
    owner_live: bool,
    draining: bool,
    attempt: u32,
) -> DeliveryOutcome {
    let _ = draining;
    if settled && owner_live {
        return DeliveryOutcome::Deliver;
    }
    if settled || attempt >= DRAIN_SETTLE_ATTEMPTS {
        return DeliveryOutcome::ReleaseAndStart;
    }
    DeliveryOutcome::WaitForSettle
}

/// Reconciliation (issue #4689, handoff step 6): the release spans for
/// the leases whose owner is no longer the recorded live owner. The
/// pass runs on the runner's scheduling pass - the fold in, the fresh
/// live owner id in, the release spans out for the runner to append.
#[must_use]
pub fn reconcile<F>(leases: &[LeaseView], live_owner: Option<u64>, stamp: F) -> Vec<Span>
where
    F: Fn(&LeaseView) -> Span,
{
    leases
        .iter()
        .filter(|l| l.released.is_none() && Some(l.owner) != live_owner)
        .map(stamp)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    fn acquire(thread: &str, run: u64, ts: u64) -> Span {
        lease_acquired_span(thread, run, Some("o/r#1"), ts, "v")
    }

    fn release(thread: &str, run: u64, ts: u64, reason: ReleaseReason) -> Span {
        lease_released_span(thread, run, Some("o/r#1"), ts, reason, "v")
    }

    /// Pitfall 1: the release is ordered after the run's final events
    /// are durable. While the lease is open, the fold reads the trail's
    /// `run_finished` with the hold still active; only the release
    /// span turns it off - so a writer that released before the trail
    /// would fold as released-too-early and the test's ordering
    /// (a release span appended after the finished record) is the only
    /// spelling that shows the closed hold.
    #[test]
    fn release_is_a_folding_step_after_the_final_events() {
        let finished = crate::runner::agent_exit_span(
            &ItemRef::parse("o/r#1").expect("item"),
            1,
            "m",
            0,
            1.0,
            None,
            None,
            None,
            None,
            None,
            "2026-01-01T00:00:01Z",
            "v",
        );
        let active = fold_leases(&[acquire("agent/1", 7, 60), finished.clone()]);
        assert_eq!(active[0].released, None, "active along the trail");
        let closed = fold_leases(&[
            acquire("agent/1", 7, 60),
            finished,
            release("agent/1", 7, 90, ReleaseReason::Finished),
        ]);
        assert_eq!(closed[0].released, Some(ReleaseReason::Finished));
    }

    /// Pitfall 2: a reservation during drain still starts the queued
    /// message and releases the lease - the boundary walks wait →
    /// release-and-start at the bound, never an early return.
    #[test]
    fn drain_reservation_starts_the_queued_message_and_releases() {
        let out = decide_delivery(true, false, true, 0);
        assert_eq!(out, DeliveryOutcome::ReleaseAndStart);
        for attempt in 0..DRAIN_SETTLE_ATTEMPTS {
            assert_eq!(
                decide_delivery(false, false, true, attempt),
                DeliveryOutcome::WaitForSettle
            );
        }
        assert_eq!(
            decide_delivery(false, false, true, DRAIN_SETTLE_ATTEMPTS),
            DeliveryOutcome::ReleaseAndStart,
            "the bound terminates into a decision"
        );
    }

    /// Pitfall 3: a stopped renewal timer cannot renew a released
    /// lease - the fold reads the released state and the due check
    /// answers false whatever the clock says.
    #[test]
    fn renewal_cannot_touch_a_released_lease() {
        let fold = fold_leases(&[
            acquire("agent/1", 7, 60),
            lease_renewed_span("agent/1", 7, Some("o/r#1"), 120, 400, "v"),
            release("agent/1", 7, 300, ReleaseReason::Finished),
        ]);
        assert_eq!(fold[0].renewals, 1, "the renewal lands while open");
        assert_eq!(fold[0].released, Some(ReleaseReason::Finished));
        assert!(!renewal_due(&fold[0], 350, LEASE_TTL_S, RENEWAL_FRACTION));
    }

    /// Pitfall 4: a refused delivery produces its named record - the
    /// decision span carries the thread, the owner and the reason, so
    /// the message that would have been dropped leaves a trail.
    #[test]
    fn refusal_carries_the_named_log_line() {
        let span = delivery_decided_span(
            "agent/1",
            Some(7),
            Some("o/r#1"),
            500,
            "refused",
            "owner ended",
            "v",
        );
        assert_eq!(span.kind, "delivery_decided");
        assert_eq!(span.attrs.get("decision"), Some(&json!("refused")));
        assert_eq!(span.attrs.get("reason"), Some(&json!("owner ended")));
        assert_eq!(span.attrs.get("owner"), Some(&json!(7)));
        assert_eq!(span.run, Some(7));
    }

    /// Pitfall 5: reconciliation releases a stale lease without a
    /// restart - the pass sees the owner is gone and folds the release.
    #[test]
    fn reconciliation_releases_the_stale_owner() {
        let folded = fold_leases(&[acquire("agent/1", 7, 60)]);
        let spans = reconcile(&folded, Some(8), |view| {
            lease_released_span(
                &view.thread,
                view.owner,
                view.item.as_deref(),
                400,
                ReleaseReason::Reconciled,
                "v",
            )
        });
        assert_eq!(spans.len(), 1);
        let after = fold_leases(&[acquire("agent/1", 7, 60), spans[0].clone()]);
        assert_eq!(after[0].released, Some(ReleaseReason::Reconciled));
    }

    /// Pitfall 6: a reservation that never settles terminates at the
    /// retry bound - the machine hands the decision to the
    /// release-and-start arm exactly at [`DRAIN_SETTLE_ATTEMPTS`].
    #[test]
    fn the_settle_bound_terminates() {
        let mut decisions = Vec::new();
        for attempt in 0..=DRAIN_SETTLE_ATTEMPTS {
            decisions.push(decide_delivery(false, false, true, attempt));
        }
        assert_eq!(
            decisions.last(),
            Some(&DeliveryOutcome::ReleaseAndStart),
            "the bound closed the loop"
        );
    }

    /// Pitfall 7 (the takeover spelling): a fresh acquisition of the
    /// same thread closes the prior hold - the fold never leaves two
    /// live holds on one thread.
    #[test]
    fn a_new_owner_takes_the_thread() {
        let folded = fold_leases(&[acquire("agent/1", 7, 60), acquire("agent/1", 8, 70)]);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].owner, 8);
    }

    /// The store orders same-second spans by id, a hash, so a renewal or
    /// a release can read back ahead of the acquire it belongs to.
    #[test]
    fn a_same_second_renewal_or_release_read_first_still_counts() {
        let renewed = lease_renewed_span("agent/1", 7, Some("o/r#1"), 60, 400, "v");
        let folded = fold_leases(&[renewed, acquire("agent/1", 7, 60)]);
        assert_eq!((folded[0].renewals, folded[0].deadline), (1, 400));
        let released = release("agent/1", 7, 60, ReleaseReason::Finished);
        let folded = fold_leases(&[released, acquire("agent/1", 7, 60)]);
        assert_eq!(folded[0].released, Some(ReleaseReason::Finished));
    }

    /// The renewal's deadline arithmetic: sixty percent of the TTL
    /// from now, rounded up to the second - and the renewal span's id
    /// deduplicates when the same deadline is re-stamped.
    #[test]
    fn the_next_deadline_is_the_fraction_past_now() {
        assert_eq!(next_deadline(1000, 300, 0.6), 1180);
        assert_eq!(next_deadline(1000, 300, 1.0), 1300);
        let a = lease_renewed_span("agent/1", 7, Some("o/r#1"), 100, 1180, "v");
        let b = lease_renewed_span("agent/1", 7, Some("o/r#1"), 101, 1180, "v");
        assert_eq!(a.id, b.id, "the same deadline stamps the same id");
        let c = lease_renewed_span("agent/1", 7, Some("o/r#1"), 102, 1181, "v");
        assert_ne!(a.id, c.id, "a real extension is its own record");
    }

    /// The thread may carry colons (an email or a credential id reads
    /// like one) - the id split keeps the run at the tail and the
    /// thread whole.
    #[test]
    fn thread_names_with_colons_survive_the_id() {
        let folded = fold_leases(&[acquire("agent:a:b", 9, 60)]);
        assert_eq!(folded[0].thread, "agent:a:b");
        assert_eq!(folded[0].owner, 9);
    }
}
