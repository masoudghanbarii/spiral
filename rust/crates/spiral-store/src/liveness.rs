//! spiral_store::liveness — the liveness heartbeat tracking for mobile
//! companion sync (issue #1582). Tracks when a desktop workspace was last seen
//! alive (heartbeat timestamp) and marks records as asleep when the heartbeat
//! is stale.
//!
//! The liveness state is derived from heartbeat timestamps: a record is awake if
//! its last heartbeat is within the grace window (default 300 seconds), otherwise
//! it's asleep. This is checked at read time, not stored in the record.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The default grace window in seconds: how long a record can go without a
/// heartbeat before it's considered asleep. 300 seconds = 5 minutes.
pub const DEFAULT_GRACE_WINDOW_SECS: i64 = 300;

/// A liveness snapshot: the heartbeat timestamp for a single item. This is the
/// minimal state needed to determine if an item is awake or asleep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LivenessSnapshot {
    /// The item identifier (owner/repo#issue as a string).
    pub item_key: String,
    /// The timestamp of the last heartbeat (when the desktop was last seen
    /// alive and processing this item).
    pub last_heartbeat: DateTime<Utc>,
}

/// The liveness registry: tracks heartbeat timestamps for all items. This is
/// the source of truth for awake/asleep status.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LivenessRegistry {
    /// The heartbeat snapshots, keyed by item_key.
    pub snapshots: Vec<LivenessSnapshot>,
    /// The schema version of this registry (for forward compatibility).
    pub schema_version: u64,
}

/// Schema version of the liveness registry.
pub const LIVENESS_REGISTRY_SCHEMA_VERSION: u64 = 1;

impl LivenessRegistry {
    /// Create a new empty registry.
    pub fn new() -> Self {
        Self {
            snapshots: Vec::new(),
            schema_version: LIVENESS_REGISTRY_SCHEMA_VERSION,
        }
    }

    /// Record a heartbeat for an item. This updates the last heartbeat
    /// timestamp to `now`. Idempotent: recording the same heartbeat twice yields
    /// the same result.
    pub fn record_heartbeat(&mut self, item_key: String, now: DateTime<Utc>) {
        // Check if we already have a snapshot for this item.
        if let Some(snapshot) = self.snapshots.iter_mut().find(|s| s.item_key == item_key) {
            // Update the timestamp (always move forward).
            if snapshot.last_heartbeat < now {
                snapshot.last_heartbeat = now;
            }
        } else {
            // Create a new snapshot.
            self.snapshots.push(LivenessSnapshot {
                item_key,
                last_heartbeat: now,
            });
        }
    }

    /// Check if an item is awake: its last heartbeat is within the grace window.
    /// Returns `true` if the item is awake, `false` if it's asleep or has no
    /// heartbeat.
    pub fn is_awake(&self, item_key: &str, now: DateTime<Utc>) -> bool {
        self.is_awake_with_grace_window(item_key, now, DEFAULT_GRACE_WINDOW_SECS)
    }

    /// Check if an item is awake with a custom grace window.
    pub fn is_awake_with_grace_window(
        &self,
        item_key: &str,
        now: DateTime<Utc>,
        grace_window_secs: i64,
    ) -> bool {
        if let Some(snapshot) = self.snapshots.iter().find(|s| s.item_key == item_key) {
            let age = now - snapshot.last_heartbeat;
            age.num_seconds() <= grace_window_secs
        } else {
            false // No heartbeat: assume asleep
        }
    }

    /// Check if an item is asleep: its last heartbeat is older than the grace
    /// window (or it has no heartbeat). Returns `true` if the item is asleep.
    pub fn is_asleep(&self, item_key: &str, now: DateTime<Utc>) -> bool {
        !self.is_awake(item_key, now)
    }

    /// Get the last heartbeat timestamp for an item. Returns `None` if the item
    /// has no heartbeat.
    pub fn last_heartbeat(&self, item_key: &str) -> Option<DateTime<Utc>> {
        self.snapshots
            .iter()
            .find(|s| s.item_key == item_key)
            .map(|s| s.last_heartbeat)
    }

    /// List all items with a heartbeat. Returns a vector of (item_key,
    /// last_heartbeat) pairs.
    pub fn list_items(&self) -> Vec<(String, DateTime<Utc>)> {
        self.snapshots
            .iter()
            .map(|s| (s.item_key.clone(), s.last_heartbeat))
            .collect()
    }

    /// Remove stale heartbeats: items whose last heartbeat is older than the
    /// grace window. Returns the number of removed items.
    pub fn prune_stale(&mut self, now: DateTime<Utc>, grace_window_secs: i64) -> usize {
        let before_len = self.snapshots.len();
        self.snapshots
            .retain(|s| (now - s.last_heartbeat).num_seconds() <= grace_window_secs);
        before_len - self.snapshots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_liveness_registry_new() {
        let registry = LivenessRegistry::new();
        assert_eq!(registry.snapshots.len(), 0);
        assert_eq!(registry.schema_version, LIVENESS_REGISTRY_SCHEMA_VERSION);
    }

    #[test]
    fn test_record_heartbeat() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        registry.record_heartbeat("test/repo#1".to_string(), now);
        assert_eq!(registry.snapshots.len(), 1);
        assert_eq!(registry.last_heartbeat("test/repo#1"), Some(now));
    }

    #[test]
    fn test_record_heartbeat_idempotent() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        registry.record_heartbeat("test/repo#1".to_string(), now);
        registry.record_heartbeat("test/repo#1".to_string(), now);
        assert_eq!(registry.snapshots.len(), 1); // No duplicate
    }

    #[test]
    fn test_record_heartbeat_moves_forward() {
        let now = Utc::now();
        let later = now + chrono::Duration::seconds(60);
        let mut registry = LivenessRegistry::new();

        registry.record_heartbeat("test/repo#1".to_string(), later);
        registry.record_heartbeat("test/repo#1".to_string(), now); // Older timestamp
        assert_eq!(registry.last_heartbeat("test/repo#1"), Some(later)); // Still the newer one
    }

    #[test]
    fn test_is_awake() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        // No heartbeat: asleep.
        assert!(!registry.is_awake("test/repo#1", now));

        // Recent heartbeat: awake.
        registry.record_heartbeat("test/repo#1".to_string(), now);
        assert!(registry.is_awake("test/repo#1", now));

        // Old heartbeat: asleep.
        let old_time = now - chrono::Duration::seconds(600);
        registry.record_heartbeat("test/repo#2".to_string(), old_time);
        assert!(!registry.is_awake("test/repo#2", now));
    }

    #[test]
    fn test_is_awake_with_custom_grace_window() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        let old_time = now - chrono::Duration::seconds(600);
        registry.record_heartbeat("test/repo#1".to_string(), old_time);

        // Default grace window (300s): asleep.
        assert!(!registry.is_awake("test/repo#1", now));

        // Custom grace window (900s): awake.
        assert!(registry.is_awake_with_grace_window("test/repo#1", now, 900));
    }

    #[test]
    fn test_is_asleep() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        // No heartbeat: asleep.
        assert!(registry.is_asleep("test/repo#1", now));

        // Recent heartbeat: not asleep.
        registry.record_heartbeat("test/repo#1".to_string(), now);
        assert!(!registry.is_asleep("test/repo#1", now));
    }

    #[test]
    fn test_list_items() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        registry.record_heartbeat("test/repo#1".to_string(), now);
        registry.record_heartbeat(
            "test/repo#2".to_string(),
            now + chrono::Duration::seconds(30),
        );

        let items = registry.list_items();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn test_prune_stale() {
        let now = Utc::now();
        let mut registry = LivenessRegistry::new();

        let fresh_time = now;
        let stale_time = now - chrono::Duration::seconds(600);

        registry.record_heartbeat("test/repo#1".to_string(), fresh_time);
        registry.record_heartbeat("test/repo#2".to_string(), stale_time);

        let pruned = registry.prune_stale(now, 300);
        assert_eq!(pruned, 1); // One pruned
        assert_eq!(registry.snapshots.len(), 1); // One remaining
        assert_eq!(registry.snapshots[0].item_key, "test/repo#1");
    }
}
