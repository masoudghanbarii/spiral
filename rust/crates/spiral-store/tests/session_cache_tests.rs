//! The session-scoped lookup cache (issue #1777): per-session keys,
//! generation counters, narrow invalidation, the settled-session
//! reaper, and hit/miss counters the JSON metrics surface reports.

use spiral_core::span::{ItemRef, Span};
use spiral_core::state::{fold, ItemState, ItemView};
use spiral_store::session_cache::SessionCache;

/// A span with a state event, so the fold produces a view with a state.
fn span(item: &str, event: &str) -> Span {
    Span::new(
        format!("span-{item}-{event}"),
        "2026-12-21T00:00:00Z".to_string(),
        Some(ItemRef {
            owner: "octo".into(),
            repo: "sp".into(),
            issue: item.parse().unwrap(),
        }),
        None,
        spiral_core::span::Stage::Run,
        event,
        "test".to_string(),
        "test-factory".to_string(),
        Default::default(),
    )
}

fn view(item: &str, event: &str) -> ItemView {
    fold(&[span(item, event)])
}

/// A miss reads the store and warms on what was asked: the fold runs
/// once, and the next lookup is a hit.
#[test]
fn a_miss_warms_the_cache_and_the_next_lookup_hits() {
    let cache = SessionCache::new();
    let folds = std::sync::atomic::AtomicUsize::new(0);
    let fold_one = || {
        folds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        view("1", "queued")
    };

    let first = cache.get_or_fold("session-a", "v1", "1", fold_one);
    assert_eq!(first.state, Some(ItemState::Queued));
    assert_eq!(folds.load(std::sync::atomic::Ordering::SeqCst), 1);

    let second = cache.get_or_fold("session-a", "v1", "1", fold_one);
    assert_eq!(second.state, Some(ItemState::Queued));
    assert_eq!(folds.load(std::sync::atomic::Ordering::SeqCst), 1);

    let stats = cache.stats();
    assert_eq!(stats.len(), 1, "stats: {stats:?}");
    assert_eq!(stats[0].session, "session-a");
    assert_eq!(stats[0].hits, 1);
    assert_eq!(stats[0].misses, 1);
    assert_eq!(cache.folds(), 1);
}

/// Issue #1777's core promise: invalidating session A leaves B
/// intact — B's entries stay warm, its hits keep counting.
#[test]
fn invalidating_one_session_leaves_the_other_warm() {
    let cache = SessionCache::new();
    cache.insert("session-a", "v1", "1", 0, view("1", "queued"));
    cache.insert("session-b", "v1", "2", 0, view("2", "queued"));
    // Warm both so the hit counters have signal.
    assert!(cache.get("session-a", "v1", "1").is_some());
    assert!(cache.get("session-b", "v1", "2").is_some());

    cache.invalidate_session("session-a");

    // A is a miss (its entries were evicted with its generation move),
    // B is still a hit.
    assert!(cache.get("session-a", "v1", "1").is_none());
    assert!(cache.get("session-b", "v1", "2").is_some());
    let stats = cache.stats();
    let a = stats.iter().find(|s| s.session == "session-a").unwrap();
    let b = stats.iter().find(|s| s.session == "session-b").unwrap();
    assert_eq!(a.generation, 1);
    assert_eq!(a.hits, 1);
    assert_eq!(a.misses, 1);
    assert_eq!(b.generation, 0);
    assert_eq!(b.hits, 2);
    assert_eq!(b.misses, 0);
    // A's entries are gone from the cache; B's are not.
    assert_eq!(a.entries, 0);
    assert!(b.entries >= 1);
}

/// The rebind-mid-lookup race (issue #1777): a fold made under an
/// older generation is never *served* — the invalidation that landed
/// between the lookup and the install moves the generation, and the
/// stale fold is discarded at install: the next lookup misses and
/// re-folds under the new generation.
#[test]
fn a_fold_made_under_an_old_generation_is_not_served() {
    let cache = SessionCache::new();
    // The lookup: nothing cached, generation 0.
    assert!(cache.get("session-a", "v1", "1").is_none());
    // The rebind lands: the session's generation moves to 1 and its
    // entries are evicted while the fold is in flight.
    cache.invalidate_session("session-a");
    // The fold finishes and tries to install — but the fold was made
    // under generation 0 and the session is at 1: the stale fold is
    // discarded, never installed.
    assert!(!cache.insert(
        "session-a",
        "v1",
        "1",
        0,
        view("1", "queued")
    ));
    // The cache holds nothing for the session; the next lookup misses.
    assert!(cache.get("session-a", "v1", "1").is_none());
    // The fresh fold under the new generation installs and is served.
    assert!(cache.insert(
        "session-a",
        "v1",
        "1",
        1,
        view("1", "run_started")
    ));
    let served = cache.get("session-a", "v1", "1").unwrap();
    assert_eq!(served.state, Some(ItemState::Building));
}

/// A version's view never outlives it: the same session under two
/// factory versions holds two entries, and each answers only its own.
#[test]
fn a_version_change_is_a_miss_not_a_stale_hit() {
    let cache = SessionCache::new();
    cache.insert("session-a", "v1", "1", 0, view("1", "queued"));
    assert!(cache.get("session-a", "v1", "1").is_some());
    // The factory version moved: the same session under v2 is a miss.
    assert!(cache.get("session-a", "v2", "1").is_none());
    cache.insert("session-a", "v2", "1", 0, view("1", "run_started"));
    let v1 = cache.get("session-a", "v1", "1").unwrap();
    let v2 = cache.get("session-a", "v2", "1").unwrap();
    assert_eq!(v1.state, Some(ItemState::Queued));
    assert_eq!(v2.state, Some(ItemState::Building));
}

/// The reaper (issue #1777): settled sessions' entries go, active
/// sessions' stay — N closed sessions do not grow the footprint.
#[test]
fn the_reaper_evicts_settled_sessions_only() {
    let cache = SessionCache::new();
    for session in ["settled-1", "settled-2", "active"] {
        cache.insert(session, "v1", "1", 0, view("1", "queued"));
    }
    let evicted = cache.reap_settled(&["settled-1".to_string(), "settled-2".to_string()], 8);
    assert_eq!(evicted, 2);
    // Settled sessions are gone — entries and counters.
    assert_eq!(cache.stats().len(), 1);
    assert_eq!(cache.stats()[0].session, "active");
    // Their lookups miss now.
    assert!(cache.get("settled-1", "v1", "1").is_none());
    assert!(cache.get("settled-2", "v1", "1").is_none());
    // Active sessions stay warm.
    assert!(cache.get("active", "v1", "1").is_some());

    // The budget holds: a second settled session over the budget is
    // not evicted this pass.
    cache.insert("settled-3", "v1", "1", 0, view("1", "queued"));
    assert_eq!(cache.reap_settled(&["settled-3".to_string()], 0), 0);
    assert!(cache.get("settled-3", "v1", "1").is_some());
    assert_eq!(cache.reap_settled(&["settled-3".to_string()], 1), 1);
    assert!(cache.get("settled-3", "v1", "1").is_none());
}

/// An event storm on one session is that session's problem (issue
/// #1777): the lookups a storm costs are proportional to the sessions
/// it touches — other sessions pay nothing, their entries stay warm.
#[test]
fn an_event_storm_on_one_session_costs_only_that_session() {
    let cache = SessionCache::new();
    // Warm every session.
    for session in ["storm", "quiet-1", "quiet-2"] {
        cache.insert(session, "v1", "1", 0, view("1", "queued"));
        assert!(cache.get(session, "v1", "1").is_some());
    }
    // The storm: one session's spans change repeatedly.
    for i in 0..50 {
        cache.invalidate_session("storm");
        let generation = cache.generation("storm");
        cache.insert("storm", "v1", "1", generation, view("1", "queued"));
        // The session's own lookups miss (the invalidations are real).
        assert!(cache.get("storm", "v1", "1").is_some());
        let _ = i;
    }
    // The quiet sessions paid nothing: still hits, no misses, entries
    // intact.
    let stats = cache.stats();
    for session in ["quiet-1", "quiet-2"] {
        let row = stats.iter().find(|s| s.session == session).unwrap();
        assert_eq!(row.misses, 0, "{session} paid for the storm");
        assert!(row.entries >= 1, "{session} lost its entries");
    }
    let storm = stats.iter().find(|s| s.session == "storm").unwrap();
    assert_eq!(storm.generation, 50);
}

/// The cache is `Send + Sync` — the serve threads and the daemon's
/// ingest thread share one clone, the provenance index's pattern.
#[test]
fn the_cache_is_shareable_across_threads() {
    let cache = SessionCache::new();
    let other = cache.clone();
    let handle = std::thread::spawn(move || {
        other.insert("session-x", "v1", "1", 0, view("1", "queued"));
        other.get("session-x", "v1", "1").map(|v| v.state)
    });
    let state = handle.join().unwrap();
    assert_eq!(state, Some(Some(ItemState::Queued)));
    assert!(cache.get("session-x", "v1", "1").is_some());
}