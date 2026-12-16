//! spiral-test-timing — the deterministic test-timing infrastructure
//! (issue #156). The suite's timing-sensitive tests — concurrency,
//! timeouts, clock ordering, expensive shared fixtures — must not lean on
//! wall-clock sleeps or arbitrary delays: they flake under CI load and
//! erode the CI signal. The harness here removes the clock from the
//! equation, the same way `wait_for` (spiral #16) removed the process:
//!
//!   - [`TestClock`], [`WallClock`] and [`VirtualClock`] — the injectable
//!     clock: production code calls `clock.now()` / `clock.sleep(..)`,
//!     tests hand in a virtual clock whose sleeps advance simulated time
//!     instantly and deterministically (manual [`VirtualClock::advance`],
//!     auto-advance on every wait, monotonic by construction);
//!   - [`ReadinessGate`] and [`ReadinessGuard`] — the channel-style
//!     barrier: a spawned task signals readiness and the test blocks on
//!     the signal, never on a guessed delay;
//!   - [`BuildOnce`] — the build-once harness: an expensive fixture or
//!     artifact is built at most once per test binary invocation, shared
//!     by every parallel test that asks (a `OnceLock` underneath);
//!   - [`check_headroom`] and [`assert_headroom`] — the timeout-headroom
//!     validator: a test's timeout must hold at least
//!     [`HEADROOM_FACTOR`] (3x) tick intervals, or the configuration is
//!     rejected with a clear message instead of flaking under load.
//!
//! Test plumbing only, std only: no external dependency (ADR-0001 D13),
//! no production behavior beyond [`WallClock`]'s honest mapping to real
//! time. Every piece is fail-loud — a failed shared build fails the
//! waiting tests with its name, never a silent hang.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How one piece of code experiences time (issue #156). Production
/// callers drive [`WallClock`]; tests inject a [`VirtualClock`] and
/// control every step of time by hand, so no test ever waits on the wall
/// clock. The trait generalizes the injected-sleep pattern `wait_for`
/// (spiral #16) already used.
pub trait TestClock {
    /// The clock's current point in monotonic time: two calls with no
    /// [`TestClock::sleep`] or [`VirtualClock::advance`] in between read
    /// the same, and time never goes backwards.
    fn now(&self) -> Duration;
    /// Wait one step: real for [`WallClock`], simulated (an instant
    /// advance of the clock, no waiting at all) for [`VirtualClock`].
    fn sleep(&mut self, duration: Duration);
}

/// The wall clock (issue #156): the shipping implementation of
/// [`TestClock`]. `now` is the elapsed real time since the clock was
/// built (a monotonic `Instant` underneath); `sleep` is an ordinary
/// blocking sleep. Code under test receives one of these by default,
/// and tests never see it — they inject the virtual clock instead.
#[derive(Debug, Clone)]
pub struct WallClock {
    start: Instant,
}

impl WallClock {
    /// A clock whose zero point is now.
    pub fn new() -> Self {
        WallClock {
            start: Instant::now(),
        }
    }
}

impl Default for WallClock {
    fn default() -> Self {
        Self::new()
    }
}

impl TestClock for WallClock {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// The shared core of a [`VirtualClock`]: one monotonic offset behind a
/// mutex, so concurrent advances and the reads around them stay
/// ordered.
#[derive(Debug, Default)]
struct VirtualCore {
    now: Mutex<Duration>,
}

/// The virtual clock (issue #156): time moves only when the test moves
/// it, and a wait is an instant advance — the test controls the whole
/// timeline, nothing waits on wall-clock time, and every ordering
/// assertion is reproducible under any load.
///
/// Handles clone and share state across threads, so one clock drives
/// every concurrent party of a test. Monotonic by construction: `now`
/// only ever grows — a zero step keeps it where it is, and there is no
/// way to set it back.
#[derive(Debug, Clone, Default)]
pub struct VirtualClock {
    core: Arc<VirtualCore>,
}

impl VirtualClock {
    /// A clock standing at zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// The clock standing at `start` (for tests that care about a
    /// specific epoch, e.g. a timestamp-ordering scenario).
    pub fn starting_at(start: Duration) -> Self {
        VirtualClock {
            core: Arc::new(VirtualCore {
                now: Mutex::new(start),
            }),
        }
    }

    /// Move time forward by hand (issue #156, manual advancement): the
    /// clock jumps the given step instantly and stays monotonic. A zero
    /// step is a no-op.
    pub fn advance(&self, step: Duration) {
        *self.lock() += step;
    }

    /// Emit an event stamp for timestamp-ordering tests: advance time
    /// and hand the new point back, so the caller stamps the event with
    /// the same value the clock now holds — no wall clock involved.
    pub fn tick(&self, step: Duration) -> Duration {
        self.advance(step);
        self.now()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Duration> {
        // Poisoned while a party holds it across a panic: the value is
        // still coherent (each advance is atomic), so read through the
        // poison — the same tolerance the suite's stores use.
        self.core
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl TestClock for VirtualClock {
    fn now(&self) -> Duration {
        *self.lock()
    }

    /// Auto-advance on wait (issue #156): sleeping steps the clock by
    /// the requested duration and returns at once — the same contract a
    /// real sleep has for the caller, minus the wall-clock time. A long
    /// "sleep" costs nothing, so a timeout test that would flake under
    /// CI load never waits on real time.
    fn sleep(&mut self, duration: Duration) {
        self.advance(duration);
    }
}

/// Why a [`ReadinessGate::wait`] ended: the gate signalled, or the
/// timeout closed the wait (the caller then fails the test with its own
/// message — `wait` itself never panics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// The concurrent party signalled readiness.
    Ready,
    /// The wait's timeout expired first.
    Timeout,
}

/// The channel-style readiness barrier (issue #156): a spawned task
/// signals, the test blocks on the signal. The structure makes the
/// arbitrary-delay pattern ("sleep 200 ms and hope the task has
/// started") impossible to write by accident — a wait ends on the
/// actual state change or on an explicit, headroom-checked timeout,
/// never on a guessed duration.
///
/// Clonable: clones share one gate, so the test and every task it
/// spawned coordinate on the same barrier.
#[derive(Debug, Clone, Default)]
pub struct ReadinessGate {
    inner: Arc<GateInner>,
}

#[derive(Debug, Default)]
struct GateInner {
    ready: Mutex<bool>,
    signalled: Condvar,
}

impl ReadinessGate {
    /// A gate nobody has signalled yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Signal readiness (idempotent): every current and future waiter
    /// wakes. Call it at the point the task is actually ready
    /// (started, parked, listening — whatever the test needs).
    pub fn ready(&self) {
        let mut ready = self
            .inner
            .ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *ready = true;
        drop(ready);
        self.inner.signalled.notify_all();
    }

    /// Whether the gate has been signalled — never blocks.
    pub fn is_ready(&self) -> bool {
        *self.flag()
    }

    /// Block (bounded by `timeout`) until the gate is signalled.
    /// Spurious or racing wakeups re-check; the answer is
    /// [`Readiness::Ready`] only on a real signal.
    pub fn wait(&self, timeout: Duration) -> Readiness {
        let mut ready = self.flag();
        if *ready {
            return Readiness::Ready;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Readiness::Timeout;
            }
            let (woken, _result) = self
                .inner
                .signalled
                .wait_timeout(ready, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ready = woken;
            if *ready {
                return Readiness::Ready;
            }
        }
    }

    /// A drop guard for the task side (issue #156): the spawned closure
    /// binds it (`let _ready = gate.guard();`) and the signal fires the
    /// moment the guard drops — or while the task unwinds. Readiness
    /// then never depends on the task returning.
    pub fn guard(&self) -> ReadinessGuard {
        ReadinessGuard { gate: self.clone() }
    }

    fn flag(&self) -> std::sync::MutexGuard<'_, bool> {
        self.inner
            .ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The task-side guard ([`ReadinessGate::guard`]): signals on drop.
#[derive(Debug)]
pub struct ReadinessGuard {
    gate: ReadinessGate,
}

impl Drop for ReadinessGuard {
    fn drop(&mut self) {
        self.gate.ready();
    }
}

/// The standard headroom factor (issue #156, agent handoff step 4): a
/// test's timeout must be at least 3x its tick interval, so a busy
/// runner that misses a few consecutive ticks still lands its check
/// before the deadline.
pub const HEADROOM_FACTOR: u64 = 3;

/// The timeout-headroom validation (issue #156): `timeout` must hold at
/// least `factor` (the default is [`HEADROOM_FACTOR`]) `tick` intervals,
/// or the configuration is rejected — at the top of the test, loudly,
/// where the fix is a two-line edit, instead of as a spurious timeout in
/// CI under load. A zero tick or a zero factor is rejected too:
/// headroom against no tick means nothing.
///
/// On success the margin is the number of whole extra tick intervals
/// the timeout holds beyond the required floor (`0` = exactly 3x with
/// the default factor, the minimum).
pub fn check_headroom_at(
    tick: Duration,
    timeout: Duration,
    factor: u64,
) -> Result<u64, HeadroomError> {
    if tick.is_zero() || factor == 0 {
        return Err(HeadroomError {
            tick,
            timeout,
            factor,
        });
    }
    let ticks_held = (timeout.as_nanos() / tick.as_nanos()) as u64;
    if ticks_held < factor {
        return Err(HeadroomError {
            tick,
            timeout,
            factor,
        });
    }
    Ok(ticks_held - factor)
}

/// [`check_headroom_at`] at the standard [`HEADROOM_FACTOR`].
pub fn check_headroom(tick: Duration, timeout: Duration) -> Result<u64, HeadroomError> {
    check_headroom_at(tick, timeout, HEADROOM_FACTOR)
}

/// Why a headroom configuration was rejected: [`assert_headroom`]'s
/// message names the numbers — the tick, the timeout and the factor the
/// timeout fell short of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadroomError {
    /// The tick interval the test asked about.
    pub tick: Duration,
    /// The timeout the test asked about.
    pub timeout: Duration,
    /// The factor the timeout had to hold above the tick.
    pub factor: u64,
}

impl std::fmt::Display for HeadroomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let need = self.tick * self.factor as u32;
        write!(
            f,
            "insufficient timeout headroom: the timeout {:?} is below the required \
             {:?} ({}x the {:?} tick) — the margin must absorb load-induced tick \
             overruns, or the test times out spuriously under CI load",
            self.timeout, need, self.factor, self.tick
        )
    }
}

/// The panicking form of [`check_headroom`]: a setup-time assertion —
/// the test never starts on an under-margined configuration.
///
/// # Panics
///
/// Panics with [`HeadroomError`]'s message when the margin is too
/// small, the tick is zero, or the factor is zero.
pub fn assert_headroom(tick: Duration, timeout: Duration) {
    if let Err(error) = check_headroom(tick, timeout) {
        panic!("test timing: {error}");
    }
}

/// The build-once harness (issue #156, agent handoff step 3): an
/// expensive artifact — a compiled binary, a built fixture — is built at
/// most once per test binary invocation, and every parallel test that
/// asks for it shares the same `Arc`. The pattern is the lazy `OnceLock`
/// under a counted, test-observable surface: [`BuildOnce::builds`]
/// names the actual build count, so the once-per-binary contract is
/// itself a test assertion, not folklore.
///
/// A build that panics marks the cache failed: the first caller's test
/// fails loudly on the build, and every concurrent caller fails with a
/// name instead of hanging behind a never-set [`OnceLock`].
pub struct BuildOnce<T> {
    build: Mutex<Option<Box<dyn FnOnce() -> T + Send>>>,
    built: OnceLock<Option<Arc<T>>>,
    builds: std::sync::atomic::AtomicU64,
}

impl<T> std::fmt::Debug for BuildOnce<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildOnce")
            .field(
                "builds",
                &self.builds.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field("built", &self.built.get().is_some())
            .finish()
    }
}

impl<T: Send + Sync + 'static> BuildOnce<T> {
    /// A cache for one `build` closure. The closure runs at most once,
    /// on whichever caller gets there first — every other caller shares
    /// its result.
    pub fn new(build: impl FnOnce() -> T + Send + 'static) -> Self {
        BuildOnce {
            build: Mutex::new(Some(Box::new(build))),
            built: OnceLock::new(),
            builds: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The shared artifact (issue #156): the first caller builds it,
    /// every caller (including the ones racing in on other threads)
    /// shares the same `Arc`. Exactly one successful build per cache.
    pub fn get(&self) -> Arc<T> {
        if let Some(value) = self.built.get().and_then(|state| state.as_ref()) {
            return value.clone();
        }
        // Exactly one caller takes the closure: after a take the slot
        // stays empty whatever the build does next (success or panic),
        // so no caller can ever build twice.
        {
            let mut slot = self
                .build
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(build) = slot.take() {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build));
                // The `None` arm marks the failed build: concurrent
                // waiters behind the `OnceLock` wake and fail loudly.
                let _ = self.built.set(outcome.ok().map(Arc::new));
                self.builds
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        match self.built.wait() {
            // A successful build: the shared artifact.
            Some(value) => value.clone(),
            // The build panicked: fail loudly here too — the owning
            // thread's test already failed on the build itself.
            None => panic!(
                "test timing: the shared build-once fixture panicked; \
                 the failing test holds the panic"
            ),
        }
    }

    /// How many builds ran — `1` after the first successful
    /// [`BuildOnce::get`], still `1` after the hundredth, `1` even when
    /// the build panicked (the attempt happened), `0` when nobody
    /// asked yet.
    pub fn builds(&self) -> u64 {
        self.builds.load(std::sync::atomic::Ordering::SeqCst)
    }
}
