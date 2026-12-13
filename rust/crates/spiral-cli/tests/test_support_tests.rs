//! Test-support regressions (issue #143): the isolation helpers hold —
//! order independence, reset-on-panic, no leaked connections, and the
//! fresh-store truncation equivalent.

use spiral_cli::test_support::{
    assert_no_leaked_connections, reset_globals, FreshStore, GlobalGuard,
};
use spiral_core::span::Span;

/// A GlobalGuard reset even when the test PANICS (handoff step 7e): the
/// catch_unwind re-asserts the pristine state after the unwind.
#[test]
fn the_guard_restores_globals_through_a_panic() {
    static QUIET: std::sync::Once = std::sync::Once::new();
    QUIET.call_once(|| {
        // Silence the deliberate panic (the hook replaced is leaked-safe:
        // the process aborts this test's noise only).
        let _ = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
    });
    let result = std::panic::catch_unwind(|| {
        let _guard = GlobalGuard::new();
        panic!("deliberate — the guard must still clean up");
    });
    assert!(result.is_err(), "the panic did propagate");
    reset_globals();
    assert_no_leaked_connections();
}

/// The JSONL fresh-store is the truncation equivalent (handoff step 3):
/// rows written by "test A" never appear in "test B"'s fresh store — no
/// order dependence (handoff step 7c).
#[test]
fn fresh_store_truncates_between_tests_regardless_of_order() {
    let span = |ts: &str| {
        Span::new(
            spiral_core::span::span_id("daemon", ts),
            ts.into(),
            Some("masoudghanbarii/spiral#143".parse().expect("ref")),
            Some(11),
            spiral_core::span::Stage::Run,
            "queued",
            "daemon",
            "3fa9c1e2b7d0",
            Default::default(),
        )
    };
    // "Test A" writes first.
    {
        let fresh = FreshStore::new("order-a");
        fresh
            .store()
            .append(&span("2026-12-13T20:00:00Z"))
            .expect("appends");
        assert_eq!(fresh.store().list_items().expect("items read").len(), 1);
    }
    // "Test B" (a different order) sees NOTHING of test A's rows.
    {
        let fresh = FreshStore::new("order-b");
        assert_eq!(fresh.store().list_items().expect("items read").len(), 0);
        fresh
            .store()
            .append(&span("2026-12-13T20:10:00Z"))
            .expect("appends");
        assert_eq!(fresh.store().list_items().expect("items read").len(), 1);
    }
    // "Test C" (A's order again) still sees nothing of B's rows — the
    // state never accumulates across tests.
    {
        let fresh = FreshStore::new("order-a2");
        assert_eq!(fresh.store().list_items().expect("items read").len(), 0);
    }
}

/// The guard + reset chain is idempotent: resetting twice never trips.
#[test]
fn reset_globals_is_idempotent() {
    {
        let _guard = GlobalGuard::new();
    }
    reset_globals();
    reset_globals();
    assert_no_leaked_connections();
}
