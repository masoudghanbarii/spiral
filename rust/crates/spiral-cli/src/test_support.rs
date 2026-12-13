//! spiral_cli::test_support — the test-isolation helpers (issue #143).
//!
//! The suite's process-global state — the connection lifecycle's
//! process-wide open-connection counter among them — leaks across tests
//! when a test leaves one behind. The pieces here make the suite
//! order-independent:
//!
//!   - [`GlobalGuard`], a Drop guard: on drop (including unwind on a
//!     panicking test) it restores every process-global this crate's
//!     tests know about — the open-connection counter in particular —
//!     to its pristine value;
//!   - [`fresh_store`], the JSONL "truncate-all-in-order" equivalent: a
//!     fresh trace store in a unique temp home IS an empty store (every
//!     "table") for the test's scope, removed on drop;
//!   - [`assert_no_leaked_connections`], the end-of-test assertion.
//!
//! Test plumbing only: the resets act through the lifecycle's own public
//! hooks (no new production behavior).

use spiral_store::trace::TraceStore;
use std::path::PathBuf;

/// Resets every process-global the test support knows about (issue #143,
/// handoff step 4): the lifecycle's open-connection counter. Idempotent.
pub fn reset_globals() {
    spi_reset_connection_count();
}

// The counter reset needs access to the private static — a pub hook on
// the lifecycle module is the single seam (no import cycle: same crate).
fn spi_reset_connection_count() {
    crate::connection_lifecycle::reset_connection_count_for_tests();
}

/// True when no connection leaked (the counter back at 0).
pub fn assert_no_leaked_connections() {
    assert_eq!(
        crate::connection_lifecycle::connection_count(),
        0,
        "a test leaked an open connection — wrap it in GlobalGuard"
    );
}

/// A Drop guard: on drop (including unwind on a panicking test — Rust
/// unwinds Drop) it restores the globals to pristine (issue #143,
/// handoff step 5: the cleanup hook, registered by construction).
pub struct GlobalGuard;

impl GlobalGuard {
    /// Installs the pristine-globals contract for the scope.
    pub fn new() -> Self {
        GlobalGuard
    }
}

impl Default for GlobalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for GlobalGuard {
    fn drop(&mut self) {
        reset_globals();
    }
}

/// A fresh trace store in a unique temp home, removed on drop — the
/// "truncate every table in dependency order" helper (a new home is an
/// empty store for every JSONL artifact; no ordering left to get wrong).
pub struct FreshStore {
    path: PathBuf,
    store: TraceStore,
}

impl FreshStore {
    /// A new empty store in `format!("{home}/test-support/{label}")` under
    /// the system temp dir, unique per call (pid + counter).
    pub fn new(label: &str) -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-test-support-{}-{label}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp home creates");
        let store = TraceStore::open(path.clone()).expect("temp store opens");
        FreshStore { path, store }
    }

    /// The underlying store.
    pub fn store(&self) -> &TraceStore {
        &self.store
    }

    /// The temp home path (for tests that read the JSONL directly).
    pub fn home(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for FreshStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
