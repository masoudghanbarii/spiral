//! `spiral-cli::connection_lifecycle` — the owner of every connection the
//! daemon and CLI establish (issue #135): the full setup sequence
//! (connect, authenticate, declare, consume) runs inside one owned scope,
//! the handle is stored the instant connect returns, and every failure
//! path after connect closes the connection before the error propagates.
//!
//! Before the scope existed, a connection opened and a later setup step
//! failed meant the handle was lost with the error: an idle connection
//! left on the broker until the process died. Over repeated failures that
//! exhausts the broker's connection limit and races two reconnection
//! routines into duplicate consumers on exclusive queues. The scope makes
//! the leak unreachable in both directions:
//!
//!   - [`ConnectionScope::establish`] runs the whole sequence; on any
//!     failure after connect it calls [`ConnectionScope::cleanup`] — close
//!     the handle, then set it to `None` — before returning the error.
//!   - [`Drop`] for the scope runs the same cleanup, so a caller that
//!     forgets an explicit close still releases the remote resources.
//!   - [`try_begin_reconnect`] / [`begin_reconnect`] serialize the
//!     reconnection path: only one routine holds the lock, so only one
//!     routine can re-consume an exclusive queue.
//!   - [`connection_count`] reports the connections currently open under
//!     the module's management — the tests' baseline check and the
//!     operators' leak detector.
//!
//! The steps of [`ConnectionScope::establish`] are closures, the tests'
//! injectable edges exactly like [`crate::intake::stream_loop`]'s opener
//! and hooks: the shipped real edge passes the actual channel/socket
//! steps, the tests pass fakes that record every close.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// The process-wide count of connections currently open under the
/// lifecycle's management. Raised the moment a handle is stored in a
/// scope (after connect), lowered the moment it is closed ([`ConnectionScope::cleanup`]
/// or the scope's [`Drop`]).
static OPEN_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

/// The reconnection path's single lock: a second routine that arrives
/// while a reconnect runs either skips ([`try_begin_reconnect`]) or queues
/// ([`begin_reconnect`]) — never competes for the same exclusive queue.
static RECONNECT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn reconnect_lock() -> &'static Mutex<()> {
    RECONNECT_LOCK.get_or_init(|| Mutex::new(()))
}

/// The number of connections currently open under the lifecycle's
/// management (issue #135): after every failed setup sequence the count
/// reads the baseline again — the tests' leak check, and the metric an
/// operator watches when the broker reports stuck connections.
pub fn connection_count() -> usize {
    OPEN_CONNECTIONS.load(Ordering::SeqCst)
}

/// Issue #143 (test support): the counter back to pristine - an
/// open-connection leak a test left behind must not poison the next
/// test's leak assertions. `doc(hidden)` test plumbing.
#[doc(hidden)]
pub fn reset_connection_count_for_tests() {
    OPEN_CONNECTIONS.store(0, Ordering::SeqCst);
}

/// Issue #352 (test support): the model discovery cache's generation
/// back to pristine - a stale generation a test left behind must not
/// poison the next test's invalidation assertions. `doc(hidden)` test
/// plumbing.
#[doc(hidden)]
pub fn reset_discovery_generation_for_tests() {
    crate::model_discovery_state::reset_for_tests();
}

/// Which step of the setup sequence failed. The error a step closure
/// returns; [`ConnectionScope::establish`] passes it through after the
/// cleanup ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStage {
    /// The connect step itself: nothing was stored yet, so a failure here
    /// leaves nothing to clean up.
    Connect,
    /// The authenticate step, after the handle was stored.
    Authenticate,
    /// The declare step (the channels and bindings).
    Declare,
    /// The consume step (the consumer registration on the exclusive queue).
    Consume,
}

/// A setup failure: which stage failed and a one-line reason — a class
/// name or the tests' injected reason, never a secret or a raw wire dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupError {
    /// The stage that failed.
    pub stage: SetupStage,
    /// One line of context for the log.
    pub reason: String,
}

impl SetupError {
    /// `SetupError::at(SetupStage::Authenticate, "bad credentials")` —
    /// the steps' constructor, the call sites short.
    pub fn at(stage: SetupStage, reason: &str) -> Self {
        SetupError {
            stage,
            reason: reason.to_string(),
        }
    }
}

/// Where the owned setup sequence stands. The state machine the issue's
/// handoff asks for: from [`ScopeState::Idle`] a connect success moves the
/// scope to [`ScopeState::Connected`] — the earliest state at which
/// cleanup is reachable — and each passed step advances one rung until
/// [`ScopeState::Live`]; any failure or close drops the scope back to
/// [`ScopeState::Idle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeState {
    /// `ConnectionScope::new`'s state: no connection owned.
    Idle,
    /// Connect returned; the handle is stored, cleanup is reachable.
    Connected,
    /// The authenticate step passed.
    Authenticated,
    /// The declare step passed.
    Declared,
    /// All steps passed — the scope is live and consuming.
    Live,
}

/// An owned connection handle: anything whose remote resources end when
/// `close` runs. The lifecycle's tests' fake and the future real edge
/// (an AMQP channel, an HTTPS client) speak this one trait, so the
/// cleanup guarantees hold over every connection kind.
pub trait Connection: Send {
    /// Release the handle's remote resources. Called exactly once per
    /// handle — never re-called on a closed handle, never called on a
    /// handle the connect step never returned. Idempotence is the
    /// caller's ([`ConnectionScope::cleanup`]'s) job, not the handle's.
    fn close(&mut self);
}

/// The connection parameters a scope is built with: what the connect
/// step needs, kept on the scope so a retry rebuilds the same connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionParams {
    /// The endpoint as the operator writes it (`amqp://host:5672`, an
    /// https URL). Never logged verbatim: URLs can carry credentials.
    pub endpoint: String,
    /// The queue the consumer claims — the exclusive queue two
    /// reconnection routines would otherwise compete for.
    pub queue: String,
    /// The model discovery provider this connection serves (issue
    /// #352): the cached listing of this name is invalidated the moment
    /// the connection comes up or goes down, so the dashboard never
    /// shows a stale provider state. Empty (the default) for connections
    /// that serve no discovery provider — no invalidation fires.
    pub provider: String,
}

/// The owned setup sequence (issue #135): one struct owns the
/// connection handle from the instant connect returns, tracks how far
/// the sequence ran, and releases the handle on every exit path —
/// explicit [`cleanup`](ConnectionScope::cleanup) on a failed step, and
/// [`Drop`] when the caller forgets.
///
/// Lifetime: `new` → `establish` (or leave `Idle` — a scope that never
/// established owns nothing and cleans up to a no-op) → `close`/drop.
pub struct ConnectionScope<C: Connection> {
    /// The connection parameters the scope was built with (the retry's
    /// template; a reconnect makes a new scope with fresh parameters).
    params: ConnectionParams,
    /// The handle, `Some` from the instant connect returns — stored
    /// **before** any fallible setup step runs, so a failure at any later
    /// step always finds it and the deferred cleanup is reachable.
    handle: Option<C>,
    /// How far the sequence ran ([`ScopeState`]).
    state: ScopeState,
}

impl<C: Connection> ConnectionScope<C> {
    /// A scope that owns nothing yet: the handle is `None` and the state
    /// is [`ScopeState::Idle`] until [`establish`](Self::establish) runs.
    pub fn new(params: ConnectionParams) -> Self {
        ConnectionScope {
            params,
            handle: None,
            state: ScopeState::Idle,
        }
    }

    /// The connection parameters the scope was built with.
    pub fn params(&self) -> &ConnectionParams {
        &self.params
    }

    /// How far the setup sequence ran (the state machine's viewer; the
    /// tests' assertions and the operators' diagnostics read this).
    pub fn state(&self) -> ScopeState {
        self.state
    }

    /// The owned handle, when the sequence is live. `None` before
    /// establish, after a failure, or after an explicit close.
    pub fn handle(&mut self) -> Option<&mut C> {
        self.handle.as_mut()
    }

    /// Whether the scope currently owns an open connection.
    pub fn is_open(&self) -> bool {
        self.handle.is_some()
    }

    /// Run the full setup sequence (issue #135): `connect` first, the
    /// handle stored in `self` the instant it returns — before any other
    /// fallible step — then `authenticate`, `declare` and `consume` in
    /// order. On the first failure after connect, [`cleanup`](Self::cleanup)
    /// runs **before** the error propagates, so a failed sequence leaves
    /// no idle connection on the broker; [`Drop`] backstops a caller that
    /// would otherwise forget.
    ///
    /// A scope is established once: a second call on an established
    /// scope is rejected without touching the owned handle — make a new
    /// scope (or [`cleanup`](Self::cleanup) this one) and reconnect.
    pub fn establish<FC, FA, FD, FK>(
        &mut self,
        connect: FC,
        authenticate: FA,
        declare: FD,
        consume: FK,
    ) -> Result<(), SetupError>
    where
        FC: FnOnce(&ConnectionParams) -> Result<C, SetupError>,
        FA: FnOnce(&mut C) -> Result<(), SetupError>,
        FD: FnOnce(&mut C) -> Result<(), SetupError>,
        FK: FnOnce(&mut C) -> Result<(), SetupError>,
    {
        if self.handle.is_some() {
            // Defensive: never let a re-establish close and lose a live
            // connection under the caller's feet. Nothing stored, no
            // cleanup, the error speaks for itself.
            return Err(SetupError::at(
                SetupStage::Connect,
                "scope already established — clean up or make a new scope",
            ));
        }
        // Step 1 — connect. A failure here stored nothing and closes
        // nothing: the count never moved.
        let opened = connect(&self.params)?;
        // Step 2 — store THE INSTANT connect returns (the pitfall the
        // issue calls out: a later failure must never make the deferred
        // cleanup unreachable). From here on, every exit path finds it.
        self.handle = Some(opened);
        self.state = ScopeState::Connected;
        OPEN_CONNECTIONS.fetch_add(1, Ordering::SeqCst);
        // Issue #352: the connection is up — the cached listing of the
        // provider it serves is stale at once. Invalidate before any
        // later step can fail; an empty provider name (a connection
        // that serves no discovery provider) invalidates nothing.
        if !self.params.provider.is_empty() {
            crate::model_discovery_state::on_connection_established(&self.params.provider);
        }

        // Steps 3–5 — authenticate, declare, consume. Each fallible step
        // resolves to a result first, then the failure path runs cleanup
        // and returns: no `?` between store and cleanup, ever.
        let result = match self.handle.as_mut() {
            Some(handle) => authenticate(handle),
            None => unreachable!("the handle was stored above"),
        };
        if let Err(error) = result {
            self.cleanup();
            return Err(error);
        }
        self.state = ScopeState::Authenticated;

        let result = match self.handle.as_mut() {
            Some(handle) => declare(handle),
            None => unreachable!("cleanup ran only on a returned failure"),
        };
        if let Err(error) = result {
            self.cleanup();
            return Err(error);
        }
        self.state = ScopeState::Declared;

        let result = match self.handle.as_mut() {
            Some(handle) => consume(handle),
            None => unreachable!("cleanup ran only on a returned failure"),
        };
        if let Err(error) = result {
            self.cleanup();
            return Err(error);
        }
        self.state = ScopeState::Live;
        Ok(())
    }

    /// Close the owned connection if the handle is `Some`, then set it
    /// to `None` — every error path's last step before the error
    /// propagates, and the explicit close a live caller uses. Idempotent
    /// and [`Drop`]-backstopped; reports whether it actually closed.
    pub fn cleanup(&mut self) -> bool {
        self.state = ScopeState::Idle;
        match self.handle.take() {
            Some(mut handle) => {
                handle.close();
                OPEN_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
                // Issue #352: the connection is down — the cached
                // listing of the provider it served is stale at once
                // (the event-driven invalidation, not a TTL wait).
                if !self.params.provider.is_empty() {
                    crate::model_discovery_state::on_connection_closed(&self.params.provider);
                }
                true
            }
            None => false,
        }
    }
}

impl<C: Connection> Drop for ConnectionScope<C> {
    fn drop(&mut self) {
        // The caller's safety net (issue #135): even a forgotten explicit
        // close releases the remote resources.
        self.cleanup();
    }
}

/// A held reconnection attempt (issue #135): the proof one routine owns
/// the reconnection path. The lock releases when the guard drops — hold
/// it across the whole reconnect, never just the connect step.
pub struct ReconnectGuard<'a> {
    /// The held lock's guard; `_` fields drop last and release.
    _holder: MutexGuard<'a, ()>,
}

impl<'a> ReconnectGuard<'a> {
    /// The guard is always constructed through [`begin_reconnect`] or
    /// [`try_begin_reconnect`] — no way to fake holding the lock.
    fn from_holder(holder: MutexGuard<'a, ()>) -> Self {
        ReconnectGuard { _holder: holder }
    }
}

/// Take the reconnection lock, **waiting** for the current holder's
/// reconnect to finish — the queued flavor: the second routine's attempt
/// runs after the first's, never alongside it. The lock is process-wide,
/// so the exclusive queue's re-consumption is serialized per process.
///
/// The guard must not be taken re-entrantly (one routine holding it and
/// calling `begin_reconnect` again would queue on itself): acquire it
/// once at the reconnect routine's top and drop it when the new
/// connection is consuming.
pub fn begin_reconnect() -> ReconnectGuard<'static> {
    ReconnectGuard::from_holder(
        reconnect_lock()
            .lock()
            .expect("reconnect lock poisoned by a panicked holder"),
    )
}

/// Try the reconnection lock **without waiting** — the skip flavor:
/// `None` when another routine already holds it, and the caller skips
/// its attempt (the broker connection it guards is being rebuilt by the
/// winner already). `Some(guard)` means this routine owns the path.
pub fn try_begin_reconnect() -> Option<ReconnectGuard<'static>> {
    reconnect_lock()
        .try_lock()
        .ok()
        .map(ReconnectGuard::from_holder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    /// The lifecycle tests' serializer. The tests share this process's
    /// global connection count and reconnection lock, so the count- and
    /// guard-sensitive assertions run one at a time: `cargo test` runs a
    /// crate's tests on parallel threads and a global counter is shared
    /// state. Each test captures the baseline it inherits and asserts
    /// against it, so even a sibling test's transient open cannot
    /// produce a false failure (only the leak it would be showing us).
    static ORDER: Mutex<()> = Mutex::new(());

    /// The tests' fake handle: records every close on the shared
    /// counter, so a test asserts exactly one close per opened handle.
    #[derive(Default)]
    struct FakeConnection {
        closes: Option<Arc<AtomicUsize>>,
    }

    impl FakeConnection {
        fn tracked(closes: Arc<AtomicUsize>) -> Self {
            FakeConnection {
                closes: Some(closes),
            }
        }
    }

    impl Connection for FakeConnection {
        fn close(&mut self) {
            if let Some(closes) = &self.closes {
                closes.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// The order the setup steps ran in, so a test asserts a mid-sequence
    /// failure never skipped the steps before it.
    type StepLog = Arc<Mutex<Vec<&'static str>>>;

    fn log_step(log: &StepLog, name: &'static str) {
        log.lock().unwrap().push(name);
    }

    fn ok_step(
        log: StepLog,
        name: &'static str,
    ) -> impl FnOnce(&mut FakeConnection) -> Result<(), SetupError> {
        move |_handle: &mut FakeConnection| {
            log_step(&log, name);
            Ok(())
        }
    }

    /// The failing step's closure: log which steps ran before the
    /// injected failure, exactly the tests' injection points.
    fn fail_step(
        log: StepLog,
        name: &'static str,
        stage: SetupStage,
    ) -> impl FnOnce(&mut FakeConnection) -> Result<(), SetupError> {
        move |_handle: &mut FakeConnection| {
            log_step(&log, name);
            Err(SetupError::at(stage, &format!("injected {name} failure")))
        }
    }

    /// One step's closure over the fake handle: the boxed form the
    /// round-robin attempt shares across its three steps.
    type BoxedStep = Box<dyn FnOnce(&mut FakeConnection) -> Result<(), SetupError>>;

    /// The loop's per-attempt step: passing steps succeed, the injected
    /// stage's step fails. Boxed, so the three step closures of one
    /// attempt share a type whichever stage was injected at.
    fn box_step(log: &StepLog, name: &'static str, stage: SetupStage, passing: bool) -> BoxedStep {
        if passing {
            Box::new(ok_step(log.clone(), name))
        } else {
            Box::new(fail_step(log.clone(), name, stage))
        }
    }

    fn connect_ok(
        closes: Arc<AtomicUsize>,
    ) -> impl FnOnce(&ConnectionParams) -> Result<FakeConnection, SetupError> {
        move |_params: &ConnectionParams| Ok(FakeConnection::tracked(closes))
    }

    fn connect_fail() -> impl FnOnce(&ConnectionParams) -> Result<FakeConnection, SetupError> {
        |_params: &ConnectionParams| {
            Err(SetupError::at(
                SetupStage::Connect,
                "injected connect failure",
            ))
        }
    }

    fn params() -> ConnectionParams {
        ConnectionParams {
            endpoint: "amqp://127.0.0.1:5672/%2F".to_string(),
            queue: "spiral.intake.exclusive".to_string(),
            provider: String::new(),
        }
    }

    /// The handoff's step 8: failure at the authenticate step — the
    /// connection count is back to the baseline once the error
    /// propagates, and the opened handle was closed exactly once.
    #[test]
    fn authenticate_failure_closes_and_returns_count_to_baseline() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let log: StepLog = Arc::new(Mutex::new(Vec::new()));
        let baseline = connection_count();

        let mut scope = ConnectionScope::new(params());
        let error = scope
            .establish(
                connect_ok(closes.clone()),
                fail_step(log.clone(), "authenticate", SetupStage::Authenticate),
                fail_step(log.clone(), "declare", SetupStage::Declare),
                fail_step(log.clone(), "consume", SetupStage::Consume),
            )
            .expect_err("the authenticate step was injected to fail");
        assert_eq!(error.stage, SetupStage::Authenticate);
        assert_eq!(error.reason, "injected authenticate failure");

        // The error is out; the count must read the baseline again and
        // the handle must have been closed exactly once, before the
        // error left establish.
        assert_eq!(
            connection_count(),
            baseline,
            "a failed authenticate leaked the connection"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(scope.state(), ScopeState::Idle);
        assert!(!scope.is_open());
        assert_eq!(
            *log.lock().unwrap(),
            vec!["authenticate"],
            "declare and consume ran after the authenticate failure"
        );

        // Dropping the already-cleaned scope closes nothing again.
        drop(scope);
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    /// The handoff's step 9: failure at the declare step — same
    /// guarantee, one rung deeper into the sequence.
    #[test]
    fn declare_failure_closes_and_returns_count_to_baseline() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let log: StepLog = Arc::new(Mutex::new(Vec::new()));
        let baseline = connection_count();

        let mut scope = ConnectionScope::new(params());
        let error = scope
            .establish(
                connect_ok(closes.clone()),
                ok_step(log.clone(), "authenticate"),
                fail_step(log.clone(), "declare", SetupStage::Declare),
                fail_step(log.clone(), "consume", SetupStage::Consume),
            )
            .expect_err("the declare step was injected to fail");
        assert_eq!(error.stage, SetupStage::Declare);

        assert_eq!(
            connection_count(),
            baseline,
            "a failed declare leaked the connection"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(scope.state(), ScopeState::Idle);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["authenticate", "declare"],
            "the authenticate step ran, then the declare failure stopped the sequence"
        );
    }

    /// The handoff's step 10: failure at the consume step — the last
    /// fallible step, same cleanup guarantee.
    #[test]
    fn consume_failure_closes_and_returns_count_to_baseline() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let log: StepLog = Arc::new(Mutex::new(Vec::new()));
        let baseline = connection_count();

        let mut scope = ConnectionScope::new(params());
        let error = scope
            .establish(
                connect_ok(closes.clone()),
                ok_step(log.clone(), "authenticate"),
                ok_step(log.clone(), "declare"),
                fail_step(log.clone(), "consume", SetupStage::Consume),
            )
            .expect_err("the consume step was injected to fail");
        assert_eq!(error.stage, SetupStage::Consume);

        assert_eq!(
            connection_count(),
            baseline,
            "a failed consume leaked the connection"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(scope.state(), ScopeState::Idle);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["authenticate", "declare", "consume"]
        );
    }

    /// A connect failure owns nothing: no handle stored, the count never
    /// moved, no close attempt on a handle that never existed.
    #[test]
    fn connect_failure_stores_nothing() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let baseline = connection_count();

        let mut scope = ConnectionScope::new(params());
        let error = scope
            .establish(
                connect_fail(),
                fail_step(
                    Arc::new(Mutex::new(Vec::new())),
                    "authenticate",
                    SetupStage::Authenticate,
                ),
                fail_step(
                    Arc::new(Mutex::new(Vec::new())),
                    "declare",
                    SetupStage::Declare,
                ),
                fail_step(
                    Arc::new(Mutex::new(Vec::new())),
                    "consume",
                    SetupStage::Consume,
                ),
            )
            .expect_err("connect was injected to fail");
        assert_eq!(error.stage, SetupStage::Connect);

        assert_eq!(connection_count(), baseline);
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "nothing was opened, nothing closed"
        );
        drop(scope);
        assert_eq!(closes.load(Ordering::SeqCst), 0);
    }

    /// A full sequence succeeds, the scope is live with a usable handle,
    /// and both the explicit close and the [`Drop`] net release exactly
    /// once — cleanup is idempotent by construction.
    #[test]
    fn establish_success_then_explicit_close_and_drop_close_exactly_once() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let log: StepLog = Arc::new(Mutex::new(Vec::new()));
        let baseline = connection_count();

        let mut scope = ConnectionScope::new(params());
        let endpoint = scope.params().endpoint.clone();
        assert!(
            endpoint.ends_with("%2F"),
            "the parameters survived the scope"
        );
        scope
            .establish(
                connect_ok(closes.clone()),
                ok_step(log.clone(), "authenticate"),
                ok_step(log.clone(), "declare"),
                ok_step(log.clone(), "consume"),
            )
            .expect("every step passes here");
        assert_eq!(scope.state(), ScopeState::Live);
        assert_eq!(
            connection_count(),
            baseline + 1,
            "the live connection is counted"
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec!["authenticate", "declare", "consume"]
        );

        // A re-establish never replaces a live handle under the caller.
        let again = scope.establish(
            connect_ok(closes.clone()),
            ok_step(log.clone(), "authenticate"),
            ok_step(log.clone(), "declare"),
            ok_step(log.clone(), "consume"),
        );
        let rejection = again.expect_err("re-establish is rejected");
        assert!(
            rejection.reason.contains("already established"),
            "the rejection speaks for itself: {}",
            rejection.reason
        );
        assert_eq!(
            scope.state(),
            ScopeState::Live,
            "the rejection left the live connection alone"
        );
        assert_eq!(connection_count(), baseline + 1);

        // The explicit close: count returns to the baseline, one close.
        assert!(scope.cleanup());
        assert_eq!(connection_count(), baseline);
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(scope.state(), ScopeState::Idle);

        // Idempotent: the second cleanup closes nothing again; the drop
        // net on an already-cleaned scope closes nothing either.
        assert!(!scope.cleanup());
        drop(scope);
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(connection_count(), baseline);
    }

    /// The handoff's step 5 verified directly: a scope dropped while
    /// still open — no explicit cleanup call — releases the connection.
    #[test]
    fn drop_of_a_live_scope_closes_its_connection() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let baseline = connection_count();

        {
            let mut scope = ConnectionScope::new(params());
            scope
                .establish(
                    connect_ok(closes.clone()),
                    ok_step(Arc::new(Mutex::new(Vec::new())), "authenticate"),
                    ok_step(Arc::new(Mutex::new(Vec::new())), "declare"),
                    ok_step(Arc::new(Mutex::new(Vec::new())), "consume"),
                )
                .expect("every step passes here");
            assert_eq!(connection_count(), baseline + 1);
            // No cleanup here — the block ends and the scope drops open.
        }
        assert_eq!(
            connection_count(),
            baseline,
            "the Drop net closed the leaked-into scope"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    /// The handoff's step 11, the skip flavor: while one routine holds
    /// the reconnection guard, concurrent reconnection attempts never
    /// take it — they skip instead of competing for the exclusive queue.
    #[test]
    fn concurrent_reconnection_attempts_skip_while_the_guard_is_held() {
        let _order = ORDER.lock().unwrap();

        // The first routine holds the guard from here, before any of the
        // racing routines even starts.
        let guard = try_begin_reconnect().expect("the guard is free for the first holder");
        let acquisitions = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(2));

        let threads: Vec<_> = (0..2)
            .map(|_| {
                let acquisitions = Arc::clone(&acquisitions);
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    let attempt = try_begin_reconnect();
                    if attempt.is_some() {
                        acquisitions.fetch_add(1, Ordering::SeqCst);
                    }
                    // The attempt's guard still lives here when the skip
                    // ran: the main holder owns the lock either way.
                    drop(attempt);
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("the racing reconnection thread ended");
        }

        assert_eq!(
            acquisitions.load(Ordering::SeqCst),
            0,
            "a routine took the guard while another held it"
        );

        // …and after the holder releases, the path is free again.
        drop(guard);
        let post = try_begin_reconnect().expect("the guard is free after the holder dropped it");
        drop(post);
    }

    /// The handoff's step 11, the race itself: every routine starts on a
    /// barrier, the guard is free, and still exactly one attempt holds
    /// the guard while the winner holds it — the rest skip.
    #[test]
    fn a_four_way_reconnection_race_acquires_exactly_once() {
        let _order = ORDER.lock().unwrap();
        let acquisitions = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(4));
        let winner_still_holds = Arc::new(Barrier::new(4));

        let threads: Vec<_> = (0..4)
            .map(|_| {
                let acquisitions = Arc::clone(&acquisitions);
                let start = Arc::clone(&start);
                let winner_still_holds = Arc::clone(&winner_still_holds);
                thread::spawn(move || {
                    start.wait();
                    let attempt = try_begin_reconnect();
                    if attempt.is_some() {
                        acquisitions.fetch_add(1, Ordering::SeqCst);
                    }
                    // Hold through the winners' barrier: by the time it
                    // releases, every sibling's attempt already counted
                    // as the skip it must be — then the guard drops.
                    winner_still_holds.wait();
                    drop(attempt);
                })
            })
            .collect();

        for thread in threads {
            thread.join().expect("the race thread ended");
        }
        // Exactly one acquisition across the whole four-way race: the
        // winner holds through the winners' barrier, so every sibling's
        // attempt in that window skipped.
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert!(
            try_begin_reconnect().is_some(),
            "the guard is free again after the race"
        );
    }

    /// The handoff's step 12: repeated setup failures in a loop — every
    /// failure closes its freshly opened handle, and the count reads the
    /// baseline after every attempt: no accumulation, no leak.
    #[test]
    fn repeated_setup_failures_never_let_the_count_leave_the_baseline() {
        let _order = ORDER.lock().unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let log: StepLog = Arc::new(Mutex::new(Vec::new()));
        let baseline = connection_count();

        for attempt in 0..30 {
            // Round-robin the injected failure across the three
            // post-connect stages: the loop covers every stage. The
            // steps before the injected stage pass; the injected stage
            // fails; the steps after it are never reached.
            let stage = match attempt % 3 {
                0 => SetupStage::Authenticate,
                1 => SetupStage::Declare,
                _ => SetupStage::Consume,
            };
            let running = match attempt % 3 {
                0 => (false, false, false),
                1 => (true, false, false),
                _ => (true, true, false),
            };
            let (auth, decl, cons) = (log.clone(), log.clone(), log.clone());
            let mut scope = ConnectionScope::new(params());
            let error = scope
                .establish(
                    connect_ok(closes.clone()),
                    box_step(&auth, "authenticate", SetupStage::Authenticate, running.0),
                    box_step(&decl, "declare", SetupStage::Declare, running.1),
                    box_step(&cons, "consume", SetupStage::Consume, running.2),
                )
                .expect_err("every attempt ends in an injected failure");
            assert_eq!(
                error.stage, stage,
                "attempt {attempt} failed where injected"
            );

            // Both invariants the issue demands, per attempt: the
            // failure's connection is closed by the time the error
            // propagated, and the count never grew past one open
            // connection (a leaked scope would push the count above the
            // baseline — 30 leaks would read baseline + 30).
            assert_eq!(closes.load(Ordering::SeqCst), (attempt as usize) + 1);
            assert_eq!(
                connection_count(),
                baseline,
                "attempt {attempt}: the count left the baseline — a leaked connection"
            );
            assert_eq!(scope.state(), ScopeState::Idle);
            drop(scope);
            assert_eq!(closes.load(Ordering::SeqCst), (attempt as usize) + 1);
        }
        assert_eq!(connection_count(), baseline);
    }

    /// The skip flavor and the queued flavor agree: a queued attempt
    /// actually waits for the holder, and acquires after the drop.
    #[test]
    fn the_queued_reconnect_flavor_waits_for_the_holder() {
        let _order = ORDER.lock().unwrap();
        let holder = try_begin_reconnect().expect("the guard is free at the test's start");
        let (attempts_tx, attempts_rx) = mpsc::channel::<()>();
        let (acquired_tx, acquired_rx) = mpsc::channel::<bool>();

        let queued = thread::spawn(move || {
            attempts_tx.send(()).expect("announcing the attempt");
            let guard = begin_reconnect();
            acquired_tx.send(true).expect("reporting the acquisition");
            drop(guard);
        });

        // Wait for the queued attempt to arrive… then hold a beat and
        // assert it did NOT acquire while we hold the guard.
        attempts_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the queued attempt started");
        assert!(
            acquired_rx_timeout(&acquired_rx, Duration::from_millis(150)).is_none(),
            "the queued flavor acquired while another holder held the lock"
        );
        drop(holder);

        // Now the queued attempt acquires.
        assert_eq!(
            acquired_rx_timeout(&acquired_rx, Duration::from_secs(3)),
            Some(true),
            "the queued flavor acquired after the holder dropped"
        );
        queued.join().expect("the queued reconnection thread ended");
    }

    /// A recv-with-timeout helper so the queued-flavor test never wedges
    /// the suite: `None` on the timeout, `Some(value)` on delivery.
    fn acquired_rx_timeout(rx: &mpsc::Receiver<bool>, limit: Duration) -> Option<bool> {
        rx.recv_timeout(limit).ok()
    }
}
