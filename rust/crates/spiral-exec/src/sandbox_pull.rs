//! spiral_exec::sandbox_pull — the fleet pull's coordinator (issue
//! #205): the resilience layer between the runner and the sandbox
//! runtime for the concurrent-run burst. The fleet sandbox create is
//! the map's container-image pull — the external, rate-limited
//! acquisition every agent run starts with — and the coordinator makes
//! one burst of N asks behave like one well-mannered pull:
//!
//!   - a **cooldown window** after a rate-limited create: every ask
//!     inside the window is answered from the window itself (the
//!     throttled reason and its remaining seconds) and the fleet API
//!     is never re-asked — the skipped items wait in the queue's park
//!     at the runner's side (issue #205: skipped during the throttle
//!     window, re-dispatched after recovery);
//!   - an **escalating backoff**: each new window doubles the last —
//!     with a deterministic ±15% jitter so a fleet of runners does not
//!     strike in unison — floored at the base, capped at the ceiling;
//!     a successful create resets the ladder;
//!   - a **burst budget**: at most `pull_concurrency` creates in
//!     flight at once; a further ask queues behind the ones in flight
//!     (the single-thread runner never contends, the shared-fleet
//!     caller queues honestly);
//!   - and **everything else exactly as shipped**: any non-429 failure
//!     rides [`SandboxAcquire::Ready`]`(None)` — the graceful degrade
//!     to the local worktree stays untouched, the pool is a benefit,
//!     never a prerequisite.
//!
//! The runner parks a throttled job itself (the loud `parked` span,
//! the run id kept) and re-dispatches when the window the wait named
//! has passed; the coordinator keeps no queue and no store — the
//! window math and the escalation are all it owns.

use crate::sandbox_manager::{PullPolicy, SandboxAcquire, SandboxLease, SandboxRuntime};
use spiral_core::span::ItemRef;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

// --------------------------------------------------------- coordinator

/// The pull coordinator's tally (issue #205): what the burst did —
/// the creates admitted, the throttles answered, the asks the open
/// window skipped without re-asking the fleet, and the concurrency
/// the budget actually shaped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PullStats {
    /// Creates in flight right now.
    pub inflight: usize,
    /// The most creates in flight at once (≤ the budget).
    pub max_inflight: usize,
    /// Leased creates.
    pub created: u64,
    /// Rate-limited creates (every window this burst opened).
    pub throttled: u64,
    /// Asks the open window answered without re-asking the fleet.
    pub skipped: u64,
    /// The escalation ladder's rung (the windows opened since the
    /// last successful create).
    pub attempt: u32,
}

/// The gate's state: the open window (if any), the escalation ladder
/// and the burst's in-flight count.
#[derive(Debug)]
struct PullState {
    /// The epoch the open window closes (0 — closed — when none).
    cooldown_until: f64,
    /// The stable reason the open window was opened with.
    cooldown_reason: String,
    /// The escalation ladder's rung: windows opened since the last
    /// successful create.
    attempt: u32,
    /// Creates in flight right now (the budget's gauge).
    inflight: usize,
    /// The most creates in flight at once.
    max_inflight: usize,
    /// Leased creates so far.
    created: u64,
    /// Rate-limited creates so far.
    throttled: u64,
    /// Window-skipped asks so far.
    skipped: u64,
}

impl PullState {
    /// The window's remaining seconds at `now_epoch`: zero once it
    /// has closed.
    fn remaining(&self, now_epoch: f64) -> f64 {
        (self.cooldown_until - now_epoch).max(0.0)
    }

    /// The answer the open window gives an ask at `now_epoch`: the
    /// stable reason, the ceiling-clamped wait and the ladder's rung.
    fn wait(
        &self,
        now_epoch: f64,
        policy: &PullPolicy,
    ) -> Option<crate::sandbox_manager::PullWait> {
        let remaining = self.remaining(now_epoch);
        if remaining <= 0.0 {
            return None;
        }
        Some(crate::sandbox_manager::PullWait {
            reason: self.cooldown_reason.clone(),
            retry_after_seconds: (remaining.ceil() as u64).clamp(1, policy.max_backoff_seconds),
            attempt: self.attempt,
        })
    }
}

/// The fleet pull's coordinator (issue #205): one burst, one
/// well-mannered pull. Wrap any [`SandboxRuntime`] — the shipped wiring
/// wraps the fleet's [`LifecycleManager`](crate::sandbox_manager::
/// LifecycleManager) — and hand the runner the coordinator instead.
pub struct PullCoordinator<I> {
    /// The wrapped runtime: the coordinator answers from its window
    /// and escalates on the wrapped runtime's throttles, never in the
    /// fleet's place.
    inner: I,
    /// The burst budget and the window ladder's bounds.
    policy: PullPolicy,
    /// The window, the ladder and the in-flight gauge.
    state: Mutex<PullState>,
    /// The admission signal: a settle wakes every queued ask.
    admitted: Condvar,
}

impl<I: SandboxRuntime> PullCoordinator<I> {
    /// A coordinator over any runtime, under `policy`'s budget and
    /// backoff bounds.
    pub fn new(inner: I, policy: PullPolicy) -> Self {
        PullCoordinator {
            inner,
            policy,
            state: Mutex::new(PullState {
                cooldown_until: 0.0,
                cooldown_reason: String::new(),
                attempt: 0,
                inflight: 0,
                max_inflight: 0,
                created: 0,
                throttled: 0,
                skipped: 0,
            }),
            admitted: Condvar::new(),
        }
    }

    /// The tally so far: what this burst's life has been.
    pub fn stats(&self) -> PullStats {
        let state = Self::lock(&self.state);
        PullStats {
            inflight: state.inflight,
            max_inflight: state.max_inflight,
            created: state.created,
            throttled: state.throttled,
            skipped: state.skipped,
            attempt: state.attempt,
        }
    }

    /// The gate ask (issue #205): `Ok(())` when no window is open —
    /// the runner may begin the run exactly as shipped — `Err` with
    /// the window's remaining answer when a throttle is in force, so
    /// the job parks before any lease, label or span of the run
    /// itself.
    pub fn gate(&self, now_epoch: f64) -> Result<(), crate::sandbox_manager::PullWait> {
        let state = Self::lock(&self.state);
        match state.wait(now_epoch, &self.policy) {
            None => Ok(()),
            Some(wait) => Err(wait),
        }
    }

    /// The state mutex, poisoning tolerated (the coordinator's state
    /// is evidence, never a contract).
    fn lock(state: &Mutex<PullState>) -> MutexGuard<'_, PullState> {
        state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<I: SandboxRuntime> SandboxRuntime for PullCoordinator<I> {
    /// The coordinate begin (issue #205): the open window answers
    /// first (the fleet API is never re-asked inside it, and the skip
    /// is tallied), the budget admits bounded concurrency, and the
    /// wrapped runtime's throttle opens — or extends — the window with
    /// the escalated backoff. A lease resets the ladder; every other
    /// failure is the shipped `Ready(None)` degrade, untouched.
    fn begin_gated(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> SandboxAcquire {
        // The fast skip first: a throttled spec never re-asks the
        // fleet — the ask is answered from the window itself and
        // tallied as skipped (issue #205: items skipped during the
        // throttle window, re-dispatched after recovery).
        let mut state = Self::lock(&self.state);
        loop {
            if let Some(wait) = state.wait(now_epoch, &self.policy) {
                state.skipped = state.skipped.saturating_add(1);
                return SandboxAcquire::Throttled(wait);
            }
            // The burst budget: queues behind the creates in flight
            // (a settle wakes every waiter — and the window it may
            // have opened is re-checked above on wake, so a waiter
            // never re-asks into a fresh 429).
            if state.inflight < self.policy.concurrency as usize {
                state.inflight = state.inflight.saturating_add(1);
                state.max_inflight = state.max_inflight.max(state.inflight);
                break;
            }
            state = self
                .admitted
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        // The create itself: never under the gate's lock.
        drop(state);
        let answer = self
            .inner
            .begin_gated(item, run, expected_run_seconds, now_epoch);
        let mut state = Self::lock(&self.state);
        state.inflight = state.inflight.saturating_sub(1);
        self.admitted.notify_all();
        match answer {
            SandboxAcquire::Throttled(wait) => {
                state.throttled = state.throttled.saturating_add(1);
                let backoff =
                    escalation_backoff(&self.policy, state.attempt, jitter_seed(item, run));
                state.cooldown_until = now_epoch + backoff as f64;
                state.cooldown_reason = wait.reason.clone();
                state.attempt = state.attempt.saturating_add(1);
                SandboxAcquire::Throttled(crate::sandbox_manager::PullWait {
                    reason: wait.reason,
                    retry_after_seconds: backoff,
                    attempt: state.attempt - 1,
                })
            }
            SandboxAcquire::Ready(Some(_)) => {
                state.created = state.created.saturating_add(1);
                // The fleet answered: the ladder resets — the next 429
                // starts a fresh window, not the spent run's.
                state.attempt = 0;
                answer
            }
            SandboxAcquire::Ready(None) => answer,
        }
    }

    /// The dequeue-time gate (issue #205): the window's own answer,
    /// before the run starts.
    fn pull_gate(
        &self,
        _item: &ItemRef,
        now_epoch: f64,
    ) -> Result<(), crate::sandbox_manager::PullWait> {
        self.gate(now_epoch)
    }

    /// Uncoordinated begin (the shipped trait method's shape): rides
    /// the wrapped runtime directly — the runner uses the gate-aware
    /// one.
    fn begin(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> Option<SandboxLease> {
        self.inner.begin(item, run, expected_run_seconds, now_epoch)
    }

    fn heartbeat(&self, lease: &mut SandboxLease, now_epoch: f64) {
        self.inner.heartbeat(lease, now_epoch);
    }

    fn teardown(&self, lease: SandboxLease, status: &str, now_epoch: f64) {
        self.inner.teardown(lease, status, now_epoch);
    }
}

// ---------------------------------------------------------- backoff

/// The escalated window (issue #205): `base * 2^attempt` with a
/// deterministic ±15% jitter — the same (item, run) strike always
/// waits the same, a fleet of runners does not strike in unison —
/// floored at one second, capped at the ceiling.
pub fn escalation_backoff(policy: &PullPolicy, attempt: u32, seed: u64) -> u64 {
    let exponent = attempt.min(16);
    let ladder = policy.base_backoff_seconds.saturating_mul(1u64 << exponent);
    let capped = ladder.max(1).min(policy.max_backoff_seconds);
    let frac = ((seed ^ 0x9E37_79B9_7F4A_7C15).wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 33) % 31;
    let scaled = capped as f64 * (0.85 + frac as f64 / 100.0);
    (scaled.round() as u64).clamp(1, policy.max_backoff_seconds)
}

/// The jitter's seed: the run's own identity, so the same run's
/// strikes pace identically and two runs' do not.
fn jitter_seed(item: &ItemRef, run: u64) -> u64 {
    item.issue.wrapping_mul(0xD1B5_4A32_D192_ED03) ^ run.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

// ------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{FakeProvider, ResourceDefaults, SandboxError, SandboxStatus};
    use crate::sandbox_manager::{
        FakeSandboxRuntime, LifecycleManager, PullWait, SandboxAcquire, TtlPolicy,
        SANDBOX_RATE_LIMITED_REASON,
    };
    use spiral_store::trace::TraceStore;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Barrier;

    /// The item of these tests.
    fn item() -> ItemRef {
        "octo/spiral#205".parse().expect("owner/repo#issue")
    }

    static N: AtomicU64 = AtomicU64::new(0);

    /// A unique temp path for one test's store.
    fn temp_dir(label: &str) -> std::path::PathBuf {
        let id = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("spiral-pull-{label}-{}-{id}", std::process::id()))
    }

    /// A temp store for the wrapped manager's spans.
    fn store(label: &str) -> TraceStore {
        TraceStore::open(temp_dir(label)).expect("temp store opens")
    }

    /// A manager over the provider, the resource defaults the e2e
    /// tests use.
    fn manager(provider: FakeProvider, label: &str) -> LifecycleManager {
        LifecycleManager::new(
            Box::new(provider),
            TtlPolicy::default(),
            ResourceDefaults {
                cpu: 2,
                memory: 4096,
                disk: 20,
            },
            store(label),
            "test-factory",
        )
    }

    /// The hand-built 429: the classified class rides `Status`, the
    /// exact shape the fleet's rate limiter produces.
    fn rate_limited() -> SandboxError {
        SandboxError::Status {
            code: 429,
            class: "rate_limited",
            detail: "rate limited".to_string(),
        }
    }

    /// The one running status the tests script as a create's answer.
    fn ok_status(id: &str) -> SandboxStatus {
        SandboxStatus {
            id: id.to_string(),
            state: "running".to_string(),
            ttl_remaining_seconds: 3000,
        }
    }

    /// The policy of these tests: one-second base, a 16-second
    /// ceiling, the full budget — small windows the stepped clocks
    /// walk past.
    fn policy() -> PullPolicy {
        PullPolicy {
            concurrency: 4,
            base_backoff_seconds: 1,
            max_backoff_seconds: 16,
        }
    }

    /// A successful pull rides through: a lease, one counted create,
    /// and a gate that stayed open throughout.
    #[test]
    fn a_successful_pull_passes_through_and_tallies() {
        let provider = FakeProvider::new().with_create_fallback("sb-pull");
        let coordinator = PullCoordinator::new(manager(provider, "pass"), policy());
        let answer = coordinator.begin_gated(&item(), 7, 60, 1000.0);
        match answer {
            SandboxAcquire::Ready(Some(lease)) => {
                assert_eq!(lease.id, "sb-pull-1", "the wrapped runtime's lease");
            }
            other => panic!("a successful create is a lease, got {other:?}"),
        }
        let stats = coordinator.stats();
        assert_eq!(stats.created, 1);
        assert_eq!(stats.inflight, 0, "the settle freed the slot");
        assert_eq!(stats.throttled, 0);
        assert_eq!(stats.skipped, 0, "no window ever opened");
        assert_eq!(stats.attempt, 0, "no ladder rung");
        assert!(coordinator.pull_gate(&item(), 1000.0).is_ok());
    }

    /// A rate-limited pull opens the window: the first ask throttles,
    /// the asks inside the window skip the fleet entirely, and the ask
    /// after the window's end re-dispatches — the resumed create
    /// resets the ladder.
    #[test]
    fn the_window_skips_the_fleet_and_the_ask_resumes_after_it() {
        let provider =
            FakeProvider::new().with_create(vec![Err(rate_limited()), Ok(ok_status("sb-resume"))]);
        let coordinator = PullCoordinator::new(manager(provider, "window"), policy());
        let it = item();

        // The first ask strikes: throttled, rung 0, the base window.
        let first = coordinator.begin_gated(&it, 1, 60, 1000.0);
        let wait = match &first {
            SandboxAcquire::Throttled(wait) => wait.clone(),
            other => panic!("the 429 throttles, got {other:?}"),
        };
        assert_eq!(wait.reason, SANDBOX_RATE_LIMITED_REASON);
        assert_eq!(wait.attempt, 0);
        assert_eq!(wait.retry_after_seconds, 1, "the base window");
        assert_eq!(coordinator.stats().throttled, 1);

        // The asks inside the window: throttled without re-asking the
        // fleet — the skip is tallied, the second scripted answer
        // still waits.
        let in_window = coordinator.begin_gated(&it, 2, 60, 1000.5);
        assert!(
            matches!(in_window, SandboxAcquire::Throttled(_)),
            "inside the window, throttled"
        );
        assert_eq!(coordinator.stats().skipped, 1, "the skip is tallied");

        // The gate, at the same moment, parks the dequeue too.
        assert!(coordinator.pull_gate(&it, 1000.5).is_err(), "window open");

        // Past the window's end, the ask re-dispatches: the second
        // scripted create is the lease.
        let resumed = coordinator.begin_gated(&it, 1, 60, 1001.0);
        match resumed {
            SandboxAcquire::Ready(Some(lease)) => {
                assert_eq!(lease.id, "sb-resume", "the resumed create leased");
            }
            other => panic!("past the window the pull re-dispatches, got {other:?}"),
        }
        let stats = coordinator.stats();
        assert_eq!(stats.created, 1);
        assert_eq!(stats.attempt, 0, "the ladder reset on the success");
        assert_eq!(stats.throttled, 1);
        assert_eq!(stats.skipped, 1);
        assert!(coordinator.pull_gate(&it, 9999.0).is_ok(), "gate re-opened");
    }

    /// The window escalates: every new strike doubles the last (within
    /// the deterministic jitter band the run's identity seeds), the
    /// ceiling caps the growth, and a mid-window ask's wait counts
    /// down, never past the window's own close.
    #[test]
    fn the_window_escalates_and_never_passes_the_ceiling() {
        let provider = FakeProvider::new().with_create(vec![Err(rate_limited()); 12]);
        let coordinator = PullCoordinator::new(manager(provider, "escalate"), policy());
        let it = item();

        let mut now = 1000.0;
        let mut last = 0u64;
        for strike in 0..10u32 {
            let answer = coordinator.begin_gated(&it, 1, 60, now);
            let wait = match answer {
                SandboxAcquire::Throttled(wait) => wait,
                other => panic!("strike {strike} throttles, got {other:?}"),
            };
            assert_eq!(wait.attempt, strike, "the rung names the strike");
            assert!(
                wait.retry_after_seconds <= 16,
                "the ceiling caps: {}",
                wait.retry_after_seconds
            );
            assert!(
                wait.retry_after_seconds >= last,
                "the ladder never shrinks: {} after {}",
                wait.retry_after_seconds,
                last
            );
            last = wait.retry_after_seconds;
            // Waiting past the wait re-dispatches into the next strike.
            now += wait.retry_after_seconds as f64 + 1.0;
        }
        let stats = coordinator.stats();
        assert_eq!(stats.throttled, 10);
        assert_eq!(stats.skipped, 0, "every ask waited out its window");
        // The gate is closed exactly while the window is: the tenth
        // strike opened it at `now - 1 - last`; half a second before
        // its close the ask waits out the remainder, never the ladder.
        let mid = coordinator.pull_gate(&it, now - 1.5);
        let remaining = match mid {
            Err(wait) => wait.retry_after_seconds,
            Ok(()) => panic!("the last window is open"),
        };
        assert!(
            remaining <= 16,
            "the mid-window wait counts down: {remaining}"
        );
        assert!(coordinator.pull_gate(&it, now + last as f64).is_ok());
    }

    /// A non-429 failure never throttles: the transport outage and the
    /// pool's server error ride the shipped degrade — the gate stays
    /// open, the next ask re-asks the fleet, nothing skipped.
    #[test]
    fn another_failure_never_throttles_the_pull() {
        let provider = FakeProvider::new().with_create(vec![
            Err(SandboxError::Transport("connect refused".into())),
            Err(SandboxError::Status {
                code: 500,
                class: "infrastructure_block",
                detail: "pool outage".to_string(),
            }),
            Ok(ok_status("sb-after")),
        ]);
        let coordinator = PullCoordinator::new(manager(provider, "degrade"), policy());
        let it = item();
        for attempt in 0..2u64 {
            let answer = coordinator.begin_gated(&it, attempt, 60, 1000.0 + attempt as f64);
            assert!(
                matches!(answer, SandboxAcquire::Ready(None)),
                "attempt {attempt}: the degrade stays a degrade"
            );
            assert!(
                coordinator.pull_gate(&it, 1001.0 + attempt as f64).is_ok(),
                "the gate never closed for a non-429"
            );
        }
        let stats = coordinator.stats();
        assert_eq!(stats.skipped, 0);
        assert_eq!(stats.throttled, 0);
        let third = coordinator.begin_gated(&it, 2, 60, 1002.0);
        assert!(
            matches!(third, SandboxAcquire::Ready(Some(_))),
            "the third create leases"
        );
        assert_eq!(coordinator.stats().created, 1);
    }

    /// The shipped fake (whose begin never fails) rides the
    /// coordinator unchanged: a runtime that has not opted into the
    /// gate behaves exactly as before — the default `begin_gated`
    /// wraps its `begin`.
    #[test]
    fn a_default_runtime_rides_the_coordinator_unchanged() {
        let coordinator = PullCoordinator::new(FakeSandboxRuntime::new(), policy());
        let it = item();
        let first = coordinator.begin_gated(&it, 1, 60, 1000.0);
        assert!(
            matches!(first, SandboxAcquire::Ready(Some(_))),
            "the fake's lease rides Ready"
        );
        assert_eq!(coordinator.stats().created, 1);
        assert!(coordinator.pull_gate(&it, 1000.0).is_ok());
    }

    /// A runtime that answers the fleet's 429 directly — what the
    /// burst's thread test needs: it counts the direct asks it
    /// receives (the coordinator's admitted ones, never the window's
    /// skips) and always throttles.
    struct BurstyRuntime {
        asks: AtomicU64,
    }

    impl SandboxRuntime for BurstyRuntime {
        fn begin(
            &self,
            _item: &ItemRef,
            _run: u64,
            _expected_run_seconds: u64,
            _now_epoch: f64,
        ) -> Option<SandboxLease> {
            panic!("a throttled burst never reaches begin");
        }

        fn begin_gated(
            &self,
            _item: &ItemRef,
            _run: u64,
            _expected_run_seconds: u64,
            _now_epoch: f64,
        ) -> SandboxAcquire {
            self.asks.fetch_add(1, Ordering::Relaxed);
            SandboxAcquire::Throttled(PullWait {
                reason: SANDBOX_RATE_LIMITED_REASON.to_string(),
                retry_after_seconds: 30,
                attempt: 0,
            })
        }

        fn heartbeat(&self, _lease: &mut SandboxLease, _now_epoch: f64) {}

        fn teardown(&self, _lease: SandboxLease, _status: &str, _now_epoch: f64) {}
    }

    /// The burst's acceptance shape (issue #205): fifty concurrent
    /// begins in flight at once — the coordinator's budget shapes the
    /// pull, so the wrapped fleet sees at most the budget's asks at
    /// once and every one of the fifty ends leased.
    #[test]
    fn fifty_concurrent_pulls_share_one_budget() {
        let coordinator = PullCoordinator::new(FakeSandboxRuntime::new(), policy());
        let it = item();
        let bar_item = &it;
        let barrier = Barrier::new(50);
        let seq = AtomicU64::new(1);
        std::thread::scope(|scope| {
            for _ in 0..50 {
                let barrier = &barrier;
                let coordinator = &coordinator;
                let seq = &seq;
                let it_ref = &bar_item;
                scope.spawn(move || {
                    barrier.wait();
                    let run = seq.fetch_add(1, Ordering::Relaxed);
                    assert!(matches!(
                        coordinator.begin_gated(it_ref, run, 60, 1000.0),
                        SandboxAcquire::Ready(Some(_))
                    ));
                });
            }
        });
        let stats = coordinator.stats();
        assert_eq!(stats.created, 50, "every run leased");
        assert_eq!(stats.inflight, 0, "the settles freed every slot");
        assert!(
            stats.max_inflight <= 4,
            "the budget shaped the burst: {}",
            stats.max_inflight
        );
        assert!(stats.max_inflight >= 1);
        assert!(stats.throttled == 0 && stats.skipped == 0, "nothing 429'd");
    }

    /// The throttled burst (issue #205): fifty concurrent begins, the
    /// fleet rate-limited — at most the budget's worth of asks ever
    /// reaches the fleet (the window answers the rest from itself, the
    /// skips tallied), every one of the fifty parks with the throttle.
    #[test]
    fn fifty_rate_limited_pulls_ask_the_fleet_at_most_the_budget() {
        let runtime = BurstyRuntime {
            asks: AtomicU64::new(0),
        };
        let coordinator = PullCoordinator::new(runtime, policy());
        let it = item();
        let bar_item = &it;
        let barrier = Barrier::new(50);
        let seq = AtomicU64::new(1);
        std::thread::scope(|scope| {
            for _ in 0..50 {
                let barrier = &barrier;
                let coordinator = &coordinator;
                let seq = &seq;
                let it_ref = &bar_item;
                scope.spawn(move || {
                    barrier.wait();
                    let run = seq.fetch_add(1, Ordering::Relaxed);
                    let answer = coordinator.begin_gated(it_ref, run, 60, 1000.0);
                    assert!(
                        matches!(answer, SandboxAcquire::Throttled(_)),
                        "a rate-limited burst throttles"
                    );
                });
            }
        });
        let stats = coordinator.stats();
        let asks = coordinator.inner.asks.load(Ordering::Relaxed);
        assert!(
            (1..=4).contains(&asks),
            "the fleet saw only the budget's asks: {asks}"
        );
        assert_eq!(stats.throttled, asks, "every direct ask counted");
        assert_eq!(stats.skipped, 50 - asks, "the window answered the rest");
        assert_eq!(stats.inflight, 0, "the settles freed every slot");
        assert!(coordinator.pull_gate(&it, 1000.0).is_err(), "window open");
    }
}
