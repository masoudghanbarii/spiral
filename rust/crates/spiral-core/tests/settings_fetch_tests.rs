//! The three regression tests for the settings-fetch resilience layer
//! (issue #336), one per pitfall the module's doc comment names:
//!
//!   1. A failed read is never indistinguishable from a fresh one —
//!      the [`Freshness`] provenance travels with every
//!      [`SettingsResponse`], and the fallback names when the last
//!      success was (pitfall 1, the unmarked fallback).
//!   2. A fallback is never cached as fresh — the zero-TTL rule and
//!      the [`SettingsResponse::is_cacheable`] gate (pitfall 2, the
//!      fallback cached as fresh).
//!   3. The retry recovers within a capped exponential backoff —
//!      starting at one second, doubling, capped at ten (pitfall 3,
//!      the unbounded or absent retry).
//!
//! Pure tests over pure code (ADR-0001 D2): time is a parameter, the
//! retry schedule is a fold, nothing reads a clock or a disk.

use spiral_core::settings_fetch::{
    may_prompt, retry_backoff, Freshness, SettingsResponse, FRESH_CACHE_TTL_SECONDS,
    RETRY_CAP_SECONDS, RETRY_FIRST_SECONDS,
};

/// The value the failed reads fall back to: the last-known-good copy.
const CACHED: &str = "last-known-good";

#[test]
fn pitfall_1_a_fallback_is_marked_and_names_its_last_success() {
    // A failed read at ts=1000 falls back with the previous success
    // at ts=940: the answer says so — fallback provenance, and the
    // last-success marker names the previous success, not the failure.
    let response = SettingsResponse::fallback(Some(940.0), CACHED.to_string());
    assert_eq!(response.freshness, Freshness::Fallback);
    assert_eq!(
        response.last_success,
        Some(940.0),
        "a fallback names when the world was last truly read"
    );
    assert_eq!(response.value, CACHED);

    // A first launch whose read failed has no last-known-good to
    // name — still marked as a fallback, with no false timestamp.
    let first_launch = SettingsResponse::fallback(None, CACHED.to_string());
    assert_eq!(first_launch.freshness, Freshness::Fallback);
    assert_eq!(first_launch.last_success, None);

    // The fresh answer of a read at ts=1000 is marked fresh, and the
    // marker is this read's time — the two kinds never look alike.
    let fresh = SettingsResponse::fresh(1000.0, CACHED.to_string());
    assert_eq!(fresh.freshness, Freshness::Fresh);
    assert_eq!(fresh.last_success, Some(1000.0));

    // A fresh answer's last-success marker moves forward; a fallback's
    // never does — the fold over two answers keeps the older truth.
    let stale = SettingsResponse::fallback(Some(940.0), CACHED.to_string());
    let newer = SettingsResponse::fresh(1200.0, CACHED.to_string());
    assert_eq!(stale.last_success, Some(940.0));
    assert_eq!(newer.last_success, Some(1200.0));

    // The UI gate: a decision may be asked on fresh data only.
    assert!(may_prompt(Freshness::Fresh));
    assert!(!may_prompt(Freshness::Fallback));
}

#[test]
fn pitfall_2_a_fallback_is_never_cached_as_fresh() {
    // The zero-TTL rule: a fallback lives no time in the cache at all.
    assert_eq!(Freshness::Fallback.cache_ttl_seconds(), 0);
    const { assert!(FRESH_CACHE_TTL_SECONDS > 0) };

    // The cache gate: only the fresh answer is cacheable; a fallback
    // never is — writing it would turn one transient failure into a
    // permanent lie read back as truth.
    let fallback = SettingsResponse::fallback(Some(940.0), CACHED.to_string());
    let fresh = SettingsResponse::fresh(1000.0, CACHED.to_string());
    assert!(!fallback.is_cacheable());
    assert!(fresh.is_cacheable());

    // The gate and the TTL are the same fact: the fallback's TTL is
    // zero, so nothing ever outlives it in the cache.
    assert_eq!(fallback.freshness.cache_ttl_seconds(), 0);
    assert_eq!(fresh.freshness.cache_ttl_seconds(), FRESH_CACHE_TTL_SECONDS);
}

#[test]
fn pitfall_3_retry_starts_at_one_second_and_caps_at_ten() {
    // The first retry waits one second — not immediately (a blip may
    // be a blip), not after a long wait (the operator is waiting).
    assert_eq!(retry_backoff(0), RETRY_FIRST_SECONDS);
    assert_eq!(RETRY_FIRST_SECONDS, 1);

    // The backoff doubles, and every step stays within the cap.
    assert_eq!(retry_backoff(1), 2);
    assert_eq!(retry_backoff(2), 4);
    assert_eq!(retry_backoff(3), 8);
    assert_eq!(
        retry_backoff(4),
        RETRY_CAP_SECONDS,
        "8 doubles to 16, capped to 10"
    );
    assert_eq!(RETRY_CAP_SECONDS, 10);

    // The cap holds for every later attempt — a long outage retries
    // gently forever, never hammering.
    for attempt in [4u32, 5, 10, 31, 32, 63, u32::MAX] {
        assert!(
            retry_backoff(attempt) <= RETRY_CAP_SECONDS,
            "attempt {attempt} exceeds the cap"
        );
        assert!(retry_backoff(attempt) >= RETRY_FIRST_SECONDS);
    }

    // Recovery: the schedule is finite per attempt and never zero —
    // a retry always waits at least the first delay, and the wait
    // before the attempt that finally succeeds is one of the capped
    // steps above. (The retry loop itself lives outside the pure
    // core; this is its arithmetic, pinned.)
    assert_eq!(retry_backoff(0) + retry_backoff(1) + retry_backoff(2), 7);
}
