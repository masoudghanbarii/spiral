//! spiral_store::sync_api — the mobile companion sync API for incremental
//! record sync (issue #1582). Provides cursor-based pagination over runtime
//! records so mobile devices can sync efficiently without re-fetching the full
//! list.
//!
//! The sync API is pure: it takes data and returns data — no I/O, no clock, no
//! spawning. The actual persistence and HTTP layer will use these primitives.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::device_pairing::DevicePairingRegistry;
use crate::liveness::LivenessRegistry;
use crate::runtime_record::{Liveness, RuntimeRecord};

/// A sync cursor: a monotonic position in the runtime record stream. Cursors are
/// opaque strings that the mobile client passes back to fetch the next batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncCursor {
    /// The cursor value (opaque to the client).
    pub value: String,
    /// The timestamp when this cursor was issued.
    pub issued_at: DateTime<Utc>,
}

/// A sync response: a batch of runtime records and the next cursor (if more
/// records are available).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncResponse {
    /// The batch of runtime records.
    pub records: Vec<RuntimeRecord>,
    /// The next cursor to fetch the next batch. `None` if this is the last batch.
    pub next_cursor: Option<SyncCursor>,
    /// The total number of records available (for progress tracking).
    pub total_count: usize,
    /// The timestamp when this response was generated.
    pub generated_at: DateTime<Utc>,
}

/// The sync engine: manages incremental sync for mobile devices.
#[derive(Debug, Clone)]
pub struct SyncEngine {
    /// The runtime records (the source of truth).
    records: Vec<RuntimeRecord>,
    /// The device pairing registry (tracks which devices are paired).
    pairing_registry: DevicePairingRegistry,
    /// The liveness registry (tracks heartbeat timestamps).
    liveness_registry: LivenessRegistry,
}

impl SyncEngine {
    /// Create a new sync engine with the given records and registries.
    pub fn new(
        records: Vec<RuntimeRecord>,
        pairing_registry: DevicePairingRegistry,
        liveness_registry: LivenessRegistry,
    ) -> Self {
        Self {
            records,
            pairing_registry,
            liveness_registry,
        }
    }

    /// Fetch a batch of records starting from a cursor. If `cursor` is `None`,
    /// starts from the beginning. Returns a [`SyncResponse`] with the batch and
    /// the next cursor.
    pub fn fetch_batch(
        &self,
        cursor: Option<&SyncCursor>,
        limit: usize,
        now: DateTime<Utc>,
    ) -> SyncResponse {
        let start_index = if let Some(cursor) = cursor {
            // Parse the cursor to find the starting index. For simplicity, we
            // use the cursor value as the index (a future optimization could
            // use a more sophisticated scheme).
            cursor.value.parse::<usize>().unwrap_or(0)
        } else {
            0
        };

        let end_index = std::cmp::min(start_index + limit, self.records.len());
        let batch: Vec<RuntimeRecord> = self.records[start_index..end_index].to_vec();

        let next_cursor = if end_index < self.records.len() {
            Some(SyncCursor {
                value: end_index.to_string(),
                issued_at: now,
            })
        } else {
            None
        };

        SyncResponse {
            records: batch,
            next_cursor,
            total_count: self.records.len(),
            generated_at: now,
        }
    }

    /// Fetch all records (for initial sync). Returns a [`SyncResponse`] with all
    /// records and no next cursor.
    pub fn fetch_all(&self, now: DateTime<Utc>) -> SyncResponse {
        SyncResponse {
            records: self.records.clone(),
            next_cursor: None,
            total_count: self.records.len(),
            generated_at: now,
        }
    }

    /// Update a device's sync cursor after a successful sync. This marks the
    /// device's position in the record stream.
    pub fn update_device_cursor(&mut self, device_id: &str, cursor: String, now: DateTime<Utc>) {
        if let Some(pairing) = self.pairing_registry.find_mut(device_id) {
            pairing.update_sync(cursor, now);
        }
    }

    /// Get the last sync cursor for a device. Returns `None` if the device has
    /// never synced.
    pub fn get_device_cursor(&self, device_id: &str) -> Option<String> {
        self.pairing_registry
            .find(device_id)
            .and_then(|p| p.last_sync_cursor.clone())
    }

    /// List all paired devices. Returns a vector of (device_id, label,
    /// last_sync_at) tuples.
    pub fn list_devices(&self) -> Vec<(String, String, Option<String>)> {
        self.pairing_registry
            .list()
            .iter()
            .map(|p| (p.device_id.clone(), p.label.clone(), p.last_sync_at.clone()))
            .collect()
    }

    /// Check if a device is paired and allowed to sync.
    pub fn is_device_paired(&self, device_id: &str) -> bool {
        self.pairing_registry.find(device_id).is_some()
    }

    /// Pair a device. Returns the pairing record.
    pub fn pair_device(&mut self, device_id: String, label: String, now: DateTime<Utc>) {
        self.pairing_registry.pair(device_id, label, now);
    }

    /// Unpair a device. Returns `true` if the device was found and removed.
    pub fn unpair_device(&mut self, device_id: &str) -> bool {
        self.pairing_registry.unpair(device_id)
    }

    /// Record a heartbeat for an item (called when the desktop processes an
    /// item).
    pub fn record_heartbeat(&mut self, item_key: String, now: DateTime<Utc>) {
        self.liveness_registry.record_heartbeat(item_key, now);
    }

    /// Check if an item is awake (last heartbeat within grace window).
    pub fn is_item_awake(&self, item_key: &str, now: DateTime<Utc>) -> bool {
        self.liveness_registry.is_awake(item_key, now)
    }

    /// Get the liveness status for a record: awake if its last heartbeat is
    /// within the grace window, otherwise asleep.
    pub fn get_record_liveness(&self, record: &RuntimeRecord, now: DateTime<Utc>) -> Liveness {
        let item_key = format!(
            "{}-{}-{}",
            record.item.owner, record.item.repo, record.item.issue
        );
        if self.is_item_awake(&item_key, now) {
            Liveness::Awake
        } else {
            Liveness::Asleep
        }
    }

    /// Get all records with their current liveness status. This is the main
    /// read API for mobile clients.
    pub fn get_records_with_liveness(&self, now: DateTime<Utc>) -> Vec<(RuntimeRecord, Liveness)> {
        self.records
            .iter()
            .map(|record| {
                let liveness = self.get_record_liveness(record, now);
                (record.clone(), liveness)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::span::ItemRef;

    fn make_record(owner: &str, repo: &str, issue: u64) -> RuntimeRecord {
        RuntimeRecord {
            item: ItemRef {
                owner: owner.to_string(),
                repo: repo.to_string(),
                issue,
            },
            state: None,
            liveness: Liveness::Awake,
            last_transition: None,
            runs: vec![],
            assignment: None,
            factory_version: None,
            cost_usd: None,
            verdict: None,
            pr: None,
            head_sha: None,
            last_heartbeat: None,
            pair_generation: 0,
            schema_version: 1,
        }
    }

    #[test]
    fn test_sync_engine_new() {
        let records = vec![make_record("test", "repo", 1)];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        assert_eq!(engine.records.len(), 1);
    }

    #[test]
    fn test_fetch_all() {
        let records = vec![
            make_record("test", "repo", 1),
            make_record("test", "repo", 2),
        ];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();
        let response = engine.fetch_all(now);

        assert_eq!(response.records.len(), 2);
        assert_eq!(response.total_count, 2);
        assert!(response.next_cursor.is_none());
    }

    #[test]
    fn test_fetch_batch_from_beginning() {
        let records = vec![
            make_record("test", "repo", 1),
            make_record("test", "repo", 2),
            make_record("test", "repo", 3),
        ];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();
        let response = engine.fetch_batch(None, 2, now);

        assert_eq!(response.records.len(), 2);
        assert!(response.next_cursor.is_some());
        assert_eq!(response.next_cursor.as_ref().unwrap().value, "2");
    }

    #[test]
    fn test_fetch_batch_with_cursor() {
        let records = vec![
            make_record("test", "repo", 1),
            make_record("test", "repo", 2),
            make_record("test", "repo", 3),
        ];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();
        let cursor = SyncCursor {
            value: "2".to_string(),
            issued_at: now,
        };
        let response = engine.fetch_batch(Some(&cursor), 2, now);

        assert_eq!(response.records.len(), 1); // Only one record left
        assert!(response.next_cursor.is_none());
    }

    #[test]
    fn test_device_pairing() {
        let records = vec![];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let mut engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();

        // Pair a device.
        engine.pair_device("device-1".to_string(), "iPhone".to_string(), now);
        assert!(engine.is_device_paired("device-1"));

        // List devices.
        let devices = engine.list_devices();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].0, "device-1");
        assert_eq!(devices[0].1, "iPhone");

        // Unpair.
        let removed = engine.unpair_device("device-1");
        assert!(removed);
        assert!(!engine.is_device_paired("device-1"));
    }

    #[test]
    fn test_device_cursor_tracking() {
        let records = vec![];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let mut engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();

        // Pair a device.
        engine.pair_device("device-1".to_string(), "iPhone".to_string(), now);

        // Update cursor.
        engine.update_device_cursor("device-1", "5".to_string(), now);
        assert_eq!(engine.get_device_cursor("device-1"), Some("5".to_string()));
    }

    #[test]
    fn test_heartbeat_tracking() {
        let records = vec![];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let mut engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();

        // Record a heartbeat.
        engine.record_heartbeat("test-repo-1".to_string(), now);
        assert!(engine.is_item_awake("test-repo-1", now));

        // Old heartbeat: asleep.
        let old_time = now - chrono::Duration::seconds(600);
        engine.record_heartbeat("test-repo-2".to_string(), old_time);
        assert!(!engine.is_item_awake("test-repo-2", now));
    }

    #[test]
    fn test_get_records_with_liveness() {
        let records = vec![make_record("test", "repo", 1)];
        let pairing_registry = DevicePairingRegistry::new();
        let liveness_registry = LivenessRegistry::new();

        let mut engine = SyncEngine::new(records, pairing_registry, liveness_registry);
        let now = Utc::now();

        // No heartbeat: asleep.
        let results = engine.get_records_with_liveness(now);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, Liveness::Asleep);

        // Record heartbeat: awake.
        let item_key = "test-repo-1".to_string();
        engine.record_heartbeat(item_key, now);
        let results = engine.get_records_with_liveness(now);
        assert_eq!(results[0].1, Liveness::Awake);
    }
}
