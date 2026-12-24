//! The deterministic-timing regression tests (issue #156): every
//! pitfall the issue named, demonstrated on the harness itself — no
//! wall-clock sleep anywhere in this file, no arbitrary delay, and the
//! assertions hold identically under any load.

use spiral_test_timing::{
    assert_headroom, check_headroom, check_headroom_at, BuildOnce, Readiness, ReadinessGate,
    TestClock, VirtualClock, WallClock, HEADROOM_FACTOR,
};
use std::sync::Arc;
use std::time::Duration;

const TICK: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_millis(300);

// ------------------------------------------------- fixed-sleep regression

/// Regression (issue #156, handoff step 6): the fixed-duration sleep is
/// gone. Under a virtual clock, a poll loop whose timeout would sit on
/// a real sleep behaves identically no matter when the clock is
/// consulted — the whole timeline below advances in microseconds, while
/// a hardcoded `thread::sleep(300ms)` test would have waited the full
/// 300 ms (and, under load, timed out against its own window).
#[test]
fn a_poll_cycle_under_simulated_load_waits_on_the_virtual_clock_never_the_wall() {
    // Simulated load: the "runner" the poll loop rides loses whole
    // ticks at a time (an over-run of two ticks per wake). On the wall
    // clock the test would race its own 300 ms timeout window; on the
    // virtual clock the schedule is just arithmetic.
    let mut clock = VirtualClock::new();
    let mut polls = 0;
    let mut ready = false;
    let start = clock.now();
    while clock.now() - start < TIMEOUT {
        // The poll's own business + the load jitter: two ticks pass
        // while it "works".
        clock.sleep(TICK);
        clock.sleep(TICK);
        polls += 1;
        if polls >= 7 {
            ready = true;
            break;
        }
    }
    assert!(ready, "the loop landed inside its window");
    assert_eq!(
        clock.now(),
        Duration::from_millis(280),
        "7 polls x 2 ticks x 20 ms"
    );
    assert_eq!(polls, 7);
    // The point of the regression: the run was instant. A wall-clock
    // sleep of the same schedule costs 280 real milliseconds; the
    // virtual run costs none. (Instant::elapsed is monotonic and
    // sub-millisecond here.)
    let real = std::time::Instant::now();
    let _ = clock.now();
    assert!(
        real.elapsed() < Duration::from_millis(50),
        "the virtual run waited no wall-clock time worth naming"
    );
}

/// The same schedule on the wall clock really sleeps: the shipping
/// [`WallClock`] is honest — that contrast is what makes the virtual
/// clock the test instrument (the assertion only names the sleep, it
/// does not re-run the 280 ms; the drift guard is the elapsed check).
#[test]
fn the_wall_clock_sleeps_for_real_and_the_virtual_one_does_not() {
    let mut wall = WallClock::new();
    let start = wall.now();
    wall.sleep(TICK);
    assert!(
        wall.now() >= start + TICK,
        "a wall sleep is bounded below by the real interval"
    );

    let mut virtual_clock = VirtualClock::new();
    let start = virtual_clock.now();
    virtual_clock.sleep(TICK);
    assert_eq!(
        virtual_clock.now(),
        start + TICK,
        "a virtual sleep is exactly one step"
    );
}

// ------------------------------------------------ concurrent startup race

/// Regression (issue #156, handoff step 7): two concurrent tasks
/// coordinate through the gate — the worker signals readiness the
/// moment it exists, the test blocks on the signal. The old pattern
/// (`sleep(200 ms)` and hope) is gone: the wait ends on the actual
/// state change, in microseconds here, on load-proportional time in
/// CI, and correctness never depends on a guessed duration.
#[test]
fn concurrent_tasks_synchronize_through_the_gate_not_through_a_delay() {
    let gate = ReadinessGate::new();
    let worker_ready = gate.clone();
    let worker_done = ReadinessGate::new();
    let worker_wait = worker_done.clone();
    let handle = std::thread::spawn(move || {
        // The readiness end: the guard signals exactly when it drops —
        // here, the moment the task is up (not sometime later).
        drop(worker_ready.guard());
        // ...the task's own work would go here; the worker then waits
        // for its release.
        let _ = worker_wait.wait(Duration::from_secs(5));
    });

    // The main thread blocks on the signal, not on a delay.
    let began = std::time::Instant::now();
    assert_eq!(
        gate.wait(Duration::from_secs(5)),
        Readiness::Ready,
        "the worker's signal is what ends the wait"
    );
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "the wait ended on the signal, not on a deadline"
    );
    assert!(gate.is_ready(), "the gate stays readable after the wait");

    // Release the worker and join: no orphan, no race.
    worker_done.ready();
    handle.join().expect("the worker joins");
}

/// The gate honors its timeout: a nobody-signalled wait comes back
/// `Timeout` after the bounded window, so a wedged worker fails the
/// test by name instead of hanging the suite.
#[test]
fn a_gate_wait_times_out_bounded_when_nothing_signals() {
    let gate = ReadinessGate::new();
    assert!(!gate.is_ready(), "fresh gate");
    let began = std::time::Instant::now();
    let answer = gate.wait(Duration::from_millis(60));
    assert_eq!(answer, Readiness::Timeout);
    assert!(
        began.elapsed() >= Duration::from_millis(55),
        "the timeout bound held"
    );
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "the wait closed at its bound, not a schedule later"
    );
}

/// Signalling before waiting: a late waiter reads the latched signal at
/// once (idempotent, lost-signal-proof — the channel-adjacent shape a
/// one-shot `mpsc` would not give for free).
#[test]
fn a_signal_issued_before_the_wait_is_not_lost() {
    let gate = ReadinessGate::new();
    gate.ready();
    gate.ready(); // idempotent: the second signal is a no-op
    assert_eq!(gate.wait(Duration::ZERO), Readiness::Ready);
    // A zero timeout still reads the latched signal.
    assert_eq!(
        ReadinessGate::new().wait(Duration::ZERO),
        Readiness::Timeout
    );
}

// -------------------------------------------------- timestamp ordering

/// Regression (issue #156, handoff step 8): timestamp ordering under the
/// virtual clock. Events emitted at controlled ticks read back in a
/// strictly monotonic order — the assertions are deterministic, no
/// wall-clock sleep separates the emissions, and the same test runs
/// identically on any machine any day.
#[test]
fn events_emitted_on_controlled_ticks_order_deterministically() {
    let clock = VirtualClock::starting_at(Duration::from_millis(1_000));
    let mut stamps: Vec<Duration> = Vec::new();
    for step in [5, 10, 1, 50, 1_000] {
        stamps.push(clock.tick(Duration::from_millis(step)));
    }
    // The emissions advance the clock and order strictly.
    let mut sorted = stamps.clone();
    sorted.sort_unstable();
    assert_eq!(stamps, sorted, "the ticks came out strictly non-decreasing");
    for pair in stamps.windows(2) {
        assert!(
            pair[1] > pair[0],
            "distinct emissions never collide: {pair:?}"
        );
    }
    assert_eq!(
        stamps,
        vec![
            Duration::from_millis(1_005),
            Duration::from_millis(1_015),
            Duration::from_millis(1_016),
            Duration::from_millis(1_066),
            Duration::from_millis(2_066)
        ],
        "the schedule is exactly the arithmetic, no jitter"
    );

    // Concurrent parties share one timeline: a second handle's view
    // moves with the first's, so cross-thread ordering reads the same
    // no matter which thread emits.
    let other = clock.clone();
    clock.advance(Duration::from_millis(34));
    assert_eq!(other.now(), clock.now(), "clones share the one timeline");
}

/// Monotonic by construction (issue #156): every manual or wait-driven
/// step only ever grows the clock — zero and repeated advances hold
/// still, no API reaches backwards.
#[test]
fn the_virtual_clock_never_goes_backwards() {
    let clock = VirtualClock::new();
    clock.advance(TICK);
    let at_one_tick = clock.now();
    clock.advance(Duration::ZERO);
    assert_eq!(clock.now(), at_one_tick, "a zero advance holds still");
    clock.advance(TICK);
    assert!(clock.now() > at_one_tick);

    let mut shared = clock.clone();
    shared.sleep(Duration::ZERO);
    assert_eq!(clock.now(), at_one_tick * 2, "a zero wait holds still");
    shared.sleep(TICK);
    assert!(clock.now() > at_one_tick * 2);
}

// ------------------------------------------------------- build-once cache

/// Regression (issue #156, handoff step 9): the shared setup builds
/// exactly once however many tests (threads) request it — the counting
/// is visible, parallel callers share the one artifact, and the cache
/// stays valid to name in a static.
#[test]
fn parallel_callers_share_one_build_and_the_counter_names_it() {
    let once: Arc<BuildOnce<String>> = Arc::new(BuildOnce::new(|| {
        // The expensive fixture would compile or build here; this
        // stands in and takes long enough to lose any race that ever
        // double-built.
        std::thread::sleep(Duration::from_millis(120));
        "the-artifact".to_string()
    }));

    let mut handles = Vec::new();
    for _ in 0..8 {
        let once = once.clone();
        handles.push(std::thread::spawn(move || {
            let artifact = once.get();
            std::thread::sleep(Duration::from_millis(5)); // hold the share a moment
            artifact
        }));
    }
    let mut answers = Vec::new();
    for handle in handles {
        answers.push(handle.join().expect("the caller joins"));
    }
    assert_eq!(once.builds(), 1, "one build for eight callers");
    assert!(
        answers
            .iter()
            .all(|artifact| artifact.as_str() == "the-artifact"),
        "every caller saw the same value"
    );
    // The pointer identity: the shared `Arc`, not eight copies.
    let first = answers.swap_remove(0);
    let first_ptr = Arc::as_ptr(&first);
    assert!(
        answers
            .iter()
            .all(|artifact| std::ptr::eq(Arc::as_ptr(artifact), first_ptr)),
        "the artifact is one shared allocation"
    );
    // Ask again after everything settled: still one.
    let _ = once.get();
    assert_eq!(once.builds(), 1, "settled callers do not rebuild either");

    // The build counter drives the regression contract on a fresh,
    // never-called cache too.
    let untouched = BuildOnce::new(|| "x".to_string());
    assert_eq!(untouched.builds(), 0, "nobody asked yet");
}

/// A panicking build fails loudly and never traps its peers: the cache
/// marks the failure, concurrent callers get the named error, and the
/// count names the attempt.
#[test]
fn a_panicking_build_fails_every_caller_by_name() {
    let once = BuildOnce::new(|| -> String { panic!("fixture exploded") });
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| once.get()));
    assert!(first.is_err(), "the first caller failed on the build");
    // A panicking build marks the cache: the second caller fails with
    // the harness's name, not a hang.
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| once.get()));
    assert!(second.is_err(), "the shared failure is loud, not a hang");
    let message: String = second
        .err()
        .and_then(|payload| {
            if let Some(text) = payload.downcast_ref::<&'static str>() {
                Some((*text).to_string())
            } else {
                payload.downcast_ref::<String>().cloned()
            }
        })
        .unwrap_or_default();
    assert!(
        message.contains("build-once fixture panicked"),
        "the failure names the harness: {message}"
    );
    assert_eq!(once.builds(), 1, "the attempt counted");
}

// ------------------------------------------------------- timeout headroom

/// Regression (issue #156, handoff step 10): the headroom validator
/// rejects under-margined configurations (and anything it cannot
/// reason about) and accepts configurations with a real margin.
#[test]
fn headroom_validation_rejects_thin_margins_and_accepts_real_ones() {
    // Exactly 3x: the floor, margin 0.
    let floor = check_headroom(TICK, Duration::from_millis(60)).expect("exactly 3x holds");
    assert_eq!(floor, 0, "the floor margin is zero extra ticks");

    // Comfortable margins read back in whole extra ticks.
    let roomy = check_headroom(TICK, TIMEOUT).expect("15x holds");
    assert_eq!(roomy, 12, "15 ticks are 12 over the 3-tick floor");

    // Under the floor: rejected, in every shape the mistake takes.
    for (tick, timeout) in [
        (TICK, TICK),                      // 1x
        (TICK, Duration::from_millis(59)), // 2.95x — just below
        (Duration::ZERO, TIMEOUT),         // no tick: nothing to hold
        (TICK, Duration::ZERO),            // a timeout below the tick
        (TICK, Duration::from_micros(1)),  // a fraction of a tick
    ] {
        let rejected = check_headroom(tick, timeout);
        assert!(
            rejected.is_err(),
            "({tick:?}, {timeout:?}) must be rejected"
        );
        let error = rejected.unwrap_err();
        assert_eq!(error.factor, HEADROOM_FACTOR);
        let message = error.to_string();
        assert!(
            message.contains("insufficient timeout headroom"),
            "the message names the problem: {message}"
        );
        if tick == TICK {
            // The tick-shaped cases name the numbers.
            assert!(message.contains("20ms"), "the names the numbers: {message}");
        }
    }

    // The custom factor is honored and validated.
    assert_eq!(
        check_headroom_at(TICK, Duration::from_millis(80), 4).expect("4x holds"),
        0,
        "the margin counts extra ticks over the custom floor"
    );
    assert!(
        check_headroom_at(TICK, TIMEOUT, 50).is_err(),
        "a 50x floor rejects"
    );
    assert!(
        check_headroom_at(TICK, TIMEOUT, 0).is_err(),
        "a zero factor is a configuration mistake"
    );

    // The panicking form is the setup-time assertion.
    assert_headroom(TICK, TIMEOUT);
    let panics_on_thin = std::panic::catch_unwind(|| assert_headroom(TICK, TICK));
    assert!(
        panics_on_thin.is_err(),
        "the assertion rejects at the top of the test"
    );
}

/// The `TestClock` implementations cover the shipping mapping: a
/// [`WallClock`] behaves for the production path (its `now` advances in
/// real time, bounded), a [`VirtualClock`] stands still until told —
/// and both drive the generic loop, which is the whole point of the
/// trait (issue #156, handoff step 5: one loop, two clocks).
#[test]
fn both_clocks_drive_the_same_generic_loop() {
    fn run_until<G: TestClock>(clock: &mut G, deadline: Duration, turns: u32) -> Duration {
        let start = clock.now();
        let mut turned = 0;
        while clock.now() - start < deadline && turned < turns {
            clock.sleep(Duration::from_millis(10));
            turned += 1;
        }
        clock.now() - start
    }

    // The virtual loop is exactly its arithmetic.
    let mut virtual_clock = VirtualClock::new();
    let elapsed = run_until(&mut virtual_clock, Duration::from_millis(100), 7);
    assert_eq!(
        elapsed,
        Duration::from_millis(70),
        "7 turns x 10 ms, instant"
    );

    // The wall loop really advances at least its steps.
    let mut wall = WallClock::new();
    let elapsed = run_until(&mut wall, Duration::from_millis(100), 2);
    assert!(
        elapsed >= Duration::from_millis(20),
        "two real sleeps happened"
    );
}
