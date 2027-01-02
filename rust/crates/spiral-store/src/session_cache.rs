//! spiral_store::session_cache - the session-scoped lookup cache
//! (issue #1777).
//!
//! The fleet's lookup caches fold spans to decide what a fleet member
//! may do next. They are shared across sessions, so a fold made for one
//! session answers another's - and a stale fold, made under one factory
//! version, keeps answering after the version that made it stale. This
//! module makes the fold cache session-safe:
//!
//!   - every entry is keyed by `(session id, factory version)` - a
//!     session's view of the world never answers another session, and a
//!     version's view never outlives it;
//!   - a session carries a generation counter that bumps when its
//!     invalidation lands; a lookup attaches the generation, and a
//!     fold made under an older generation is never installed;
//!   - invalidation is narrow: one session's bump evicts only that
//!     session's entries - every other session's cache stays warm;
//!   - the reaper evicts settled sessions' entries (Closed, Parked,
//!     RolledBack, Failed) so their footprint does not grow the
//!     process's for the life of the daemon;
//!   - hit/miss counters ride the JSON metrics surface
//!     (`/api/metrics` -> `cache`), per session, so a cache storm is
//!     visible instead of inferred.
//!
//! The spans stay the source of truth; this is a cache. A miss reads
//! the store and warms on what was asked (the [`crate::provenance`]
//! pattern), and an entry is a pure function of `(session, factory
//! version, spans)` - a fold recomputed after a bump is the bump's
//! whole effect.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use spiral_core::state::ItemView;

/// What the cache holds for one `(session, factory version)` pair: the
/// folded view, keyed by the work item, with the session generation it
/// was folded under.
#[derive(Debug)]
struct Entry {
    view: ItemView,
    generation: u64,
}

/// What one [`SessionCache::get`] found: the cached view, or the miss.
/// The view is boxed: [`ItemView`] is a 900-plus-byte struct and the
/// clippy `large_enum_variant` lint pins the whole enum at that size
/// otherwise.
enum Found {
    Hit(Box<ItemView>),
    Miss,
}

/// The cache's one interior state. `Arc`-shared so clones of a cache -
/// the serve threads, the daemon's ingest thread - share one state, the
/// way the provenance index is shared.
#[derive(Default)]
struct Inner {
    /// `(session, factory version)` -> work item -> entry.
    entries: HashMap<(String, String), HashMap<String, Entry>>,
    /// Per-session generation counters: the generation a lookup
    /// attaches, and the generation an install must match.
    generations: HashMap<String, u64>,
    /// Per-session hit/miss counters, for the JSON metrics surface.
    hits: HashMap<String, u64>,
    misses: HashMap<String, u64>,
    /// The reaper's budget: the settled sessions it may evict per pass
    /// before it stops (an unbounded pass would be its own storm).
    evicted: u64,
}

/// The session-scoped fold cache (issue #1777). Cheap to clone; every
/// clone is one shared cache.
///
/// ```
/// use spiral_core::state::ItemView;
/// use spiral_store::session_cache::SessionCache;
///
/// let cache = SessionCache::new();
/// // A miss reads the store and warms on what was asked.
/// let view = cache.get_or_fold("session-a", "v1", "1", ItemView::default);
/// assert_eq!(cache.get("session-a", "v1", "1"), Some(view));
/// // One session's invalidation evicts only that session.
/// cache.invalidate_session("session-a");
/// assert!(cache.get("session-a", "v1", "1").is_none());
/// ```
#[derive(Clone, Default)]
pub struct SessionCache {
    inner: Arc<Mutex<Inner>>,
    /// The global fold counter, for the metrics' fingerprint.
    folds: Arc<AtomicU64>,
}

/// The per-session counters the metrics surface carries (issue #1777):
/// one row per session that has touched the cache, in the JSON `cache`
/// key of `/api/metrics`.
#[derive(Debug, serde::Serialize, Clone)]
pub struct SessionCacheStats {
    /// The session's id.
    pub session: String,
    /// The session's generation: every invalidation of it bumped this.
    pub generation: u64,
    /// Folds this session's lookups served from the cache.
    pub hits: u64,
    /// Folds this session's lookups read the store for (cold or
    /// invalidated).
    pub misses: u64,
    /// The session's entries still held: `0` after the reaper evicted
    /// it, more while it is active.
    pub entries: u64,
    /// The sessions whose entries the reaper evicted, fleet-wide.
    pub evicted_sessions: u64,
}

impl SessionCache {
    /// A fresh, empty cache.
    pub fn new() -> SessionCache {
        SessionCache {
            inner: Arc::new(Mutex::new(Inner::default())),
            folds: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The session's generation: the counter every invalidation of it
    /// bumps. A session never seen starts at `0`.
    pub fn generation(&self, session: &str) -> u64 {
        let inner = self.lock();
        *inner.generations.get(session).unwrap_or(&0)
    }

    /// The cache's hit/miss rows for the metrics surface (issue #1777):
    /// one [`SessionCacheStats`] per session that has touched it, plus
    /// the fleet-wide reaper total, sorted by session for a stable JSON
    /// surface.
    pub fn stats(&self) -> Vec<SessionCacheStats> {
        let inner = self.lock();
        // Every session that has touched the cache: one that has been
        // invalidated, or one whose lookups have been counted. A
        // session with neither is not in the stats - it never asked.
        let mut sessions: Vec<&String> = inner
            .generations
            .keys()
            .chain(inner.hits.keys())
            .chain(inner.misses.keys())
            .chain(inner.entries.keys().map(|(s, _)| s))
            .collect();
        sessions.sort();
        sessions.dedup();
        sessions
            .into_iter()
            .map(|session| SessionCacheStats {
                session: session.clone(),
                generation: inner.generations.get(session).copied().unwrap_or(0),
                hits: *inner.hits.get(session).unwrap_or(&0),
                misses: *inner.misses.get(session).unwrap_or(&0),
                entries: inner
                    .entries
                    .iter()
                    .filter(|((s, _), _)| s == session)
                    .map(|(_, map)| map.len() as u64)
                    .sum(),
                evicted_sessions: inner.evicted,
            })
            .collect()
    }

    /// Bump the session's generation and evict only its entries
    /// (issue #1777's narrow invalidation): every other session's cache
    /// stays warm. The spans stay the source of truth - the bump makes
    /// the next lookup of this session re-read and re-fold.
    pub fn invalidate_session(&self, session: &str) {
        let mut inner = self.lock();
        *inner.generations.entry(session.to_string()).or_default() += 1;
        inner.entries.retain(|(s, _), _| s != session);
    }

    /// The reaper (issue #1777): evict the entries of sessions the
    /// store has settled - `closed`, `parked`, `rolled_back`, `failed`
    /// up to `budget` sessions per pass, so a fleet of closed
    /// sessions cannot grow the process's footprint for the life of the
    /// daemon. Returns the number of sessions evicted.
    ///
    /// The caller decides what "settled" means (the state fold of each
    /// session's items is the store's answer); the reaper only holds
    /// the budget.
    pub fn reap_settled(&self, settled: &[String], budget: usize) -> usize {
        self.reap_settled_exempt(settled, budget, &std::collections::BTreeSet::new())
    }

    /// The hold-aware reaper (issue #5965): identical to [`Self::reap_settled`],
    /// but never evicts a session (or work item) named in `exempt` - the
    /// active operator holds (`parked` or `snoozed`). Exempt entries do
    /// not consume `budget`: the budget counts only non-exempt evictions,
    /// and held entries survive even when `budget` is smaller than the
    /// settled list.
    pub fn reap_settled_exempt(
        &self,
        settled: &[String],
        budget: usize,
        exempt: &std::collections::BTreeSet<String>,
    ) -> usize {
        let mut inner = self.lock();
        let mut evicted = 0usize;
        for session in settled
            .iter()
            .filter(|session| !exempt.contains(*session))
            .take(budget)
        {
            let had = inner.entries.keys().any(|(s, _)| s == session);
            inner.entries.retain(|(s, _), _| s != session);
            if had {
                // The settled session's whole footprint goes: its
                // entries and its counter rows - the fleet-wide
                // `evicted_sessions` total is what remembers it.
                inner.hits.remove(session);
                inner.misses.remove(session);
                inner.generations.remove(session);
                evicted += 1;
            }
        }
        inner.evicted += evicted as u64;
        evicted
    }

    /// The cached view of one work item under one session and factory
    /// version, when it is there and was folded under the session's
    /// current generation. `None` is the miss: the caller reads the
    /// store and installs with [`SessionCache::insert`] (or uses
    /// [`SessionCache::get_or_fold`], which does both). Hits and misses
    /// are counted here: every answer is a lookup that reads (or does
    /// not read) the store.
    pub fn get(&self, session: &str, factory_version: &str, item: &str) -> Option<ItemView> {
        let found = {
            let mut inner = self.lock();
            let generation = *inner.generations.get(session).unwrap_or(&0);
            let entry = inner
                .entries
                .get(&(session.to_string(), factory_version.to_string()))
                .and_then(|map| map.get(item));
            match entry {
                None => Found::Miss,
                Some(entry) if entry.generation != generation => {
                    // Installed under an older generation: the world
                    // moved. Drop the dead entry so the next lookup does
                    // not re-check it, and answer the miss.
                    if let Some(map) = inner
                        .entries
                        .get_mut(&(session.to_string(), factory_version.to_string()))
                    {
                        map.remove(item);
                    }
                    Found::Miss
                }
                Some(entry) => Found::Hit(Box::new(entry.view.clone())),
            }
        };
        let mut inner = self.lock();
        match found {
            Found::Hit(view) => {
                *inner.hits.entry(session.to_string()).or_default() += 1;
                Some(*view)
            }
            Found::Miss => {
                *inner.misses.entry(session.to_string()).or_default() += 1;
                None
            }
        }
    }

    /// Install a fold under `generation` - the generation the session's
    /// lookup ran under. If the session's generation has moved since
    /// (the rebind-mid-lookup race, issue #1777: the invalidation
    /// landed between the lookup and this install), the fold was made
    /// under a world that has moved on: it is discarded, never
    /// installed. Returns whether it installed.
    pub fn insert(
        &self,
        session: &str,
        factory_version: &str,
        item: &str,
        generation: u64,
        view: ItemView,
    ) -> bool {
        let mut inner = self.lock();
        let current = *inner.generations.get(session).unwrap_or(&0);
        if current != generation {
            return false;
        }
        inner
            .entries
            .entry((session.to_string(), factory_version.to_string()))
            .or_default()
            .insert(item.to_string(), Entry { view, generation });
        true
    }

    /// The miss path (the [`crate::provenance`] pattern): the cached
    /// view when the session's current generation holds it, else the
    /// `fold` closure's answer, installed and counted as a miss. The
    /// generation is read *before* the fold, so an invalidation that
    /// lands while the fold runs leaves the fold's result uninstalled -
    /// a fold of a world that has moved on. The fold's result is still
    /// returned: the caller asked for a view, and a discarded install
    /// never serves a wrong one.
    pub fn get_or_fold(
        &self,
        session: &str,
        factory_version: &str,
        item: &str,
        fold: impl FnOnce() -> ItemView,
    ) -> ItemView {
        // The generation the lookup runs under; `get` below counts the
        // hit or the miss.
        let generation = self.generation(session);
        if let Some(view) = self.get(session, factory_version, item) {
            return view;
        }
        let view = fold();
        self.folds.fetch_add(1, Ordering::Relaxed);
        self.insert(session, factory_version, item, generation, view.clone());
        view
    }

    /// The fleet-wide fold counter: how many folds this cache has
    /// computed (misses that ran the closure). The metrics surface's
    /// fingerprint of cache work.
    pub fn folds(&self) -> u64 {
        self.folds.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}
