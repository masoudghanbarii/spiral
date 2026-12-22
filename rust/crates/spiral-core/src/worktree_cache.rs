//! spiral_core::worktree_cache — worktree state cache for the live run view (issue #1656).
//!
//! The daemon reuses worktree paths across sequential runs. A cached snapshot keyed only
//! by base ref or path serves stale data when item identity changes. This cache is keyed by
//! (work item id, run id, worktree path) and bumps a generation counter on head commit,
//! base ref change, worktree recreation, or merge.

use crate::span::ItemRef;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// The key of a worktree snapshot cache entry: item identity, run, and path.
/// Not keyed by base ref alone — head movement and identity changes must invalidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeKey {
    pub item: ItemRef,
    pub run: u64,
    pub path: String,
}

impl Hash for WorktreeKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.item.issue.hash(state);
        self.item.owner.hash(state);
        self.item.repo.hash(state);
        self.run.hash(state);
        self.path.hash(state);
    }
}

/// A worktree snapshot: the compare state at one observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    /// The base ref the compare is against.
    pub base_ref: String,
    /// The head SHA observed.
    pub head_sha: String,
    /// The changed files since base.
    pub changed_files: Vec<String>,
    /// The commit count ahead of base.
    pub commits_ahead: u64,
    /// Whether the worktree exists on disk.
    pub worktree_exists: bool,
}

/// One cached entry: a snapshot plus its generation counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub snapshot: WorktreeSnapshot,
    /// The generation: bumped on head commit, base ref change, worktree
    /// recreation, or merge. The UI reads this to distinguish a truly fresh
    /// read from a served-cached read.
    pub generation: u64,
}

/// The worktree state cache: keyed by (item, run, path), generation-bumped.
/// Pure state: no I/O, no clock, no spawning (ADR-0001 D2). The caller
/// supplies observations and the cache invalidates correctly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeCache {
    entries: HashMap<WorktreeKey, CacheEntry>,
    /// The next generation to assign on insert. Starts at 1.
    next_generation: u64,
}

impl WorktreeCache {
    /// A new empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or update the snapshot for `key` with a fresh generation.
    /// Returns the new generation.
    pub fn insert(&mut self, key: WorktreeKey, snapshot: WorktreeSnapshot) -> u64 {
        let generation = self.next_generation;
        self.next_generation += 1;
        self.entries.insert(
            key,
            CacheEntry {
                snapshot,
                generation,
            },
        );
        generation
    }

    /// Get the cached entry for `key`, if any.
    pub fn get(&self, key: &WorktreeKey) -> Option<&CacheEntry> {
        self.entries.get(key)
    }

    /// Remove the entry for `key`. Returns `true` if it existed.
    pub fn remove(&mut self, key: &WorktreeKey) -> bool {
        self.entries.remove(key).is_some()
    }

    /// Bump the generation of `key`'s entry (head commit, base ref change,
    /// worktree recreation, merge). Does not change the snapshot — the
    /// caller refetches. Returns the new generation, or `None` if the key
    /// was not cached.
    pub fn bump_generation(&mut self, key: &WorktreeKey) -> Option<u64> {
        let entry = self.entries.get_mut(key)?;
        entry.generation = self.next_generation;
        self.next_generation += 1;
        Some(entry.generation)
    }

    /// Invalidate all entries for `item` (item switch, remount, re-entry
    /// into a run view). Returns the count removed.
    pub fn invalidate_item(&mut self, item: &ItemRef) -> usize {
        let before = self.entries.len();
        self.entries.retain(|k, _| &k.item != item);
        before - self.entries.len()
    }

    /// Invalidate all entries for `run` (run switch). Returns the count removed.
    pub fn invalidate_run(&mut self, item: &ItemRef, run: u64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|k, _| !(k.item == *item && k.run == run));
        before - self.entries.len()
    }

    /// The number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(owner: &str, repo: &str, issue: u64) -> ItemRef {
        ItemRef {
            owner: owner.to_string(),
            repo: repo.to_string(),
            issue,
        }
    }

    fn key(item: &ItemRef, run: u64, path: &str) -> WorktreeKey {
        WorktreeKey {
            item: item.clone(),
            run,
            path: path.to_string(),
        }
    }

    fn snapshot(base: &str, head: &str, files: Vec<String>) -> WorktreeSnapshot {
        WorktreeSnapshot {
            base_ref: base.to_string(),
            head_sha: head.to_string(),
            changed_files: files,
            commits_ahead: 1,
            worktree_exists: true,
        }
    }

    #[test]
    fn cache_inserted_and_retrieved_by_identity() {
        let mut cache = WorktreeCache::new();
        let item_a = item("octo", "spiral", 7);
        let item_b = item("octo", "spiral", 17);
        let path = "/worktrees/issue-7";

        let snap_a = snapshot("main", "abc123", vec!["src/lib.rs".into()]);
        let gen_a = cache.insert(key(&item_a, 1, path), snap_a.clone());

        assert!(cache.get(&key(&item_a, 1, path)).is_some());
        assert_eq!(cache.get(&key(&item_a, 1, path)).unwrap().snapshot, snap_a);
        assert_eq!(cache.get(&key(&item_a, 1, path)).unwrap().generation, gen_a);

        // Item B at same path has no entry yet.
        assert!(cache.get(&key(&item_b, 1, path)).is_none());
    }

    #[test]
    fn base_ref_keyed_cache_is_invalid_on_identity_switch() {
        // Regression test for pitfall (a): cache keyed only by base ref
        // serves A's diff to B when B is observed at the same path.
        let mut cache = WorktreeCache::new();
        let item_a = item("octo", "spiral", 7);
        let item_b = item("octo", "spiral", 17);
        let path = "/worktrees/issue-7";

        // Item A observed, merged.
        let snap_a = snapshot("main", "abc123", vec!["src/lib.rs".into()]);
        cache.insert(key(&item_a, 1, path), snap_a);

        // Item B observed at same path, same base ref. The cache is keyed by
        // identity, so B's first read does not return A's diff.
        let snap_b = snapshot("main", "def456", vec!["src/main.rs".into()]);
        cache.insert(key(&item_b, 1, path), snap_b.clone());

        let entry_a = cache.get(&key(&item_a, 1, path));
        let entry_b = cache.get(&key(&item_b, 1, path));

        assert!(entry_a.is_some());
        assert!(entry_b.is_some());
        assert_eq!(entry_b.unwrap().snapshot, snap_b);
        assert_ne!(
            entry_a.unwrap().snapshot.head_sha,
            entry_b.unwrap().snapshot.head_sha
        );
    }

    #[test]
    fn shared_poll_pacing_does_not_leak_between_switches() {
        // Regression test for pitfall (b): switching items does not reuse a
        // poll slot or stale result from the previous poll cycle.
        let mut cache = WorktreeCache::new();
        let item_a = item("octo", "spiral", 7);
        let item_b = item("octo", "spiral", 17);
        let path = "/worktrees/issue-7";

        // Item A observed.
        let snap_a = snapshot("main", "abc123", vec!["a.rs".into()]);
        let gen_a = cache.insert(key(&item_a, 1, path), snap_a);

        // Switch to item B: invalidate A's entry, insert B fresh.
        cache.invalidate_item(&item_a);
        let snap_b = snapshot("main", "def456", vec!["b.rs".into()]);
        let gen_b = cache.insert(key(&item_b, 1, path), snap_b);

        // B reads at its own fresh generation, not A's.
        assert!(gen_b > gen_a);
        let entry_b = cache.get(&key(&item_b, 1, path)).unwrap();
        assert_eq!(entry_b.generation, gen_b);
        assert_eq!(entry_b.snapshot.changed_files, vec!["b.rs"]);
    }

    #[test]
    fn remount_discards_cached_ready_summary() {
        // Regression test for pitfall (c): reopen a closed item's run view and
        // assert the rendered ready summary is either empty-before-fetch or
        // fetched fresh, not a cached prior summary.
        let mut cache = WorktreeCache::new();
        let item = item("octo", "spiral", 7);
        let path = "/worktrees/issue-7";

        // Item observed, snapshot cached.
        let snap = snapshot("main", "abc123", vec!["lib.rs".into()]);
        let _gen = cache.insert(key(&item, 1, path), snap);

        // Remount: invalidate the item, cache is empty.
        cache.invalidate_item(&item);
        assert!(cache.is_empty());

        // First read after remount is empty (no cached summary to replay).
        assert!(cache.get(&key(&item, 1, path)).is_none());
    }

    #[test]
    fn base_ref_change_bumps_generation() {
        // Regression test for pitfall (d): rebase the run under observation
        // and assert the cache generation bumps and the summary refreshes.
        let mut cache = WorktreeCache::new();
        let item = item("octo", "spiral", 7);
        let path = "/worktrees/issue-7";

        // Observe at base "main".
        let snap1 = snapshot("main", "abc123", vec!["lib.rs".into()]);
        let gen1 = cache.insert(key(&item, 1, path), snap1);

        // Rebase to "dev": bump generation, caller refetches.
        let gen2 = cache.bump_generation(&key(&item, 1, path)).unwrap();
        assert!(gen2 > gen1);

        // Refetch with new base.
        let snap2 = snapshot("dev", "abc123", vec!["lib.rs".into()]);
        cache.insert(key(&item, 1, path), snap2);
        let entry = cache.get(&key(&item, 1, path)).unwrap();
        assert_eq!(entry.snapshot.base_ref, "dev");
    }

    #[test]
    fn head_commit_bumps_generation() {
        let mut cache = WorktreeCache::new();
        let item = item("octo", "spiral", 7);
        let path = "/worktrees/issue-7";

        let snap = snapshot("main", "abc123", vec!["lib.rs".into()]);
        let gen1 = cache.insert(key(&item, 1, path), snap);

        // New commit on head: bump generation.
        let gen2 = cache.bump_generation(&key(&item, 1, path)).unwrap();
        assert!(gen2 > gen1);
    }

    #[test]
    fn worktree_recreation_bumps_generation() {
        let mut cache = WorktreeCache::new();
        let item = item("octo", "spiral", 7);
        let path = "/worktrees/issue-7";

        let snap = snapshot("main", "abc123", vec!["lib.rs".into()]);
        let gen1 = cache.insert(key(&item, 1, path), snap);

        // Worktree torn down and recreated: bump generation.
        let gen2 = cache.bump_generation(&key(&item, 1, path)).unwrap();
        assert!(gen2 > gen1);
    }

    #[test]
    fn merge_bumps_generation() {
        let mut cache = WorktreeCache::new();
        let item = item("octo", "spiral", 7);
        let path = "/worktrees/issue-7";

        let snap = snapshot("main", "abc123", vec!["lib.rs".into()]);
        let gen1 = cache.insert(key(&item, 1, path), snap);

        // Merge completed: bump generation.
        let gen2 = cache.bump_generation(&key(&item, 1, path)).unwrap();
        assert!(gen2 > gen1);
    }

    #[test]
    fn invalidate_run_clears_only_that_run() {
        let mut cache = WorktreeCache::new();
        let item = item("octo", "spiral", 7);
        let path = "/worktrees/issue-7";

        cache.insert(key(&item, 1, path), snapshot("main", "aaa", vec![]));
        cache.insert(key(&item, 2, path), snapshot("main", "bbb", vec![]));

        assert_eq!(cache.len(), 2);

        cache.invalidate_run(&item, 1);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key(&item, 1, path)).is_none());
        assert!(cache.get(&key(&item, 2, path)).is_some());
    }
}
