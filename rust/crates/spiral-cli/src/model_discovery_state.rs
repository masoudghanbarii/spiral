//! `spiral-cli::model_discovery_state` — the process-wide view of the
//! model discovery cache (issue #352), shared by the API surface
//! ([`crate::serve::api_providers`]) and the connection lifecycle: a
//! connection that comes up or goes down invalidates the cached
//! listings at once, so the dashboard never shows a stale provider
//! state for a connection the daemon no longer holds.
//!
//! The cache itself is [`spiral_core::model_discovery::ModelDiscoveryCache`]
//! — pure, no I/O, no clock (all time arrives as `now_secs`). This
//! module only owns the singleton and the two lifecycle hooks that
//! move its generation:
//!
//!   - [`on_connection_established`] — a connection came up: its
//!     provider's cached listing is dropped and the generation moves
//!     on, so the next read re-probes instead of serving the pre-
//!     connection answer.
//!   - [`on_connection_closed`] — the same on the way down: a dropped
//!     connection is exactly the event-driven invalidation issue #352
//!     calls out (not a TTL wait).
//!
//! The invalidation is by provider name: the cache is keyed by the
//! provider's name, and a connection carries the provider it serves,
//! so one name per hook call.

use spiral_core::model_discovery::ModelDiscoveryCache;
use std::sync::{Mutex, OnceLock};

/// The process-wide cache. Built on first use; every reader takes it
/// through [`cache`].
static CACHE: OnceLock<Mutex<ModelDiscoveryCache>> = OnceLock::new();

/// The cache, built on first call.
fn cache() -> &'static Mutex<ModelDiscoveryCache> {
    CACHE.get_or_init(|| Mutex::new(ModelDiscoveryCache::new()))
}

/// The connection-lifecycle hook: a connection for `provider` came up.
/// The cached listing is dropped at once — the next read re-probes.
pub fn on_connection_established(provider: &str) {
    if let Ok(mut cache) = cache().lock() {
        cache.invalidate_provider(provider);
    }
}

/// The connection-lifecycle hook: the connection for `provider` is
/// gone. The cached listing is dropped at once — the dashboard's
/// provider status reflects the drop within seconds, never a TTL wait
/// (issue #352's event-driven invalidation).
pub fn on_connection_closed(provider: &str) {
    if let Ok(mut cache) = cache().lock() {
        cache.invalidate_provider(provider);
    }
}

/// The cache's current length (the providers with a live entry).
pub fn cached_provider_count() -> usize {
    cache()
        .lock()
        .map(|cache| cache.len())
        .unwrap_or(0)
}

/// The API surface's write hook (issue #352): one probe's answer into
/// the process-wide cache, so the dashboard's provider status and the
/// fallback chain's liveness view read the same listings. A poisoned
/// lock serves the fresh answer anyway — a probe that ran is worth
/// more than the lock's hygiene.
pub fn record_probe(
    provider: &spiral_core::model_discovery::Provider,
    listing: spiral_core::model_discovery::ProviderListing,
) {
    if let Ok(mut cache) = cache().lock() {
        cache.set(provider, listing);
    }
}

/// Issue #352 (test support): the cache back to pristine — a stale
/// entry a test left behind must not poison the next test's assertions.
/// `doc(hidden)` test plumbing.
#[doc(hidden)]
pub fn reset_for_tests() {
    if let Ok(mut cache) = cache().lock() {
        cache.invalidate_all();
    }
}
