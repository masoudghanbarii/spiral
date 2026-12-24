//! spiral_store::device_pairing — the device pairing record for mobile
//! companion sync (issue #1582). A device pairing record tracks a mobile
//! companion device that has paired with the desktop, its last sync position,
//! and its generation (incremented on re-pair to deduplicate and avoid
//! resurrecting stale assignments).
//!
//! Pairing is idempotent: pairing the same device twice (same device_id) does
//! not create a duplicate record; re-pairing increments the generation and
//! updates the device's sync position.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A device pairing record: one mobile companion device paired with the
/// desktop. The `device_id` is a stable identifier (e.g., a UUID generated on
/// first launch). The `generation` increments on each re-pair to deduplicate
/// and mark stale assignments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DevicePairing {
    /// The stable device identifier (UUID or similar).
    pub device_id: String,
    /// A human-readable label (e.g., "iPhone 14 Pro", "iPad Air").
    pub label: String,
    /// The generation: incremented on each re-pair. Used to deduplicate and
    /// avoid resurrecting stale assignments.
    pub generation: u64,
    /// The last sync cursor: a monotonic position in the runtime record stream.
    /// `None` if the device has never synced.
    pub last_sync_cursor: Option<String>,
    /// The timestamp of the last sync (when the device last fetched records).
    pub last_sync_at: Option<String>,
    /// The schema version of this pairing record (for forward compatibility).
    pub schema_version: u64,
}

/// Schema version of the device pairing record. Increment when the record shape
/// changes in a backwards-incompatible way.
pub const DEVICE_PAIRING_SCHEMA_VERSION: u64 = 1;

impl DevicePairing {
    /// Create a new pairing record for a device. The generation starts at 1.
    pub fn new(device_id: String, label: String, now: DateTime<Utc>) -> Self {
        Self {
            device_id,
            label,
            generation: 1,
            last_sync_cursor: None,
            last_sync_at: Some(now.to_rfc3339()),
            schema_version: DEVICE_PAIRING_SCHEMA_VERSION,
        }
    }

    /// Re-pair this device: increment the generation and update the sync
    /// timestamp. This marks any prior assignments as stale.
    pub fn re_pair(&mut self, now: DateTime<Utc>) {
        self.generation += 1;
        self.last_sync_at = Some(now.to_rfc3339());
    }

    /// Update the sync position after a successful sync.
    pub fn update_sync(&mut self, cursor: String, now: DateTime<Utc>) {
        self.last_sync_cursor = Some(cursor);
        self.last_sync_at = Some(now.to_rfc3339());
    }

    /// Check if this pairing is stale (hasn't synced within a grace window).
    /// Returns `true` if the last sync is older than `grace_window_secs` before
    /// `now`.
    pub fn is_stale(&self, now: DateTime<Utc>, grace_window_secs: i64) -> bool {
        match &self.last_sync_at {
            None => true, // Never synced: stale
            Some(ts) => {
                if let Ok(sync_time) = DateTime::parse_from_rfc3339(ts) {
                    let age = now - sync_time.with_timezone(&Utc);
                    age.num_seconds() > grace_window_secs
                } else {
                    true // Parse failure: assume stale
                }
            }
        }
    }
}

/// The device pairing registry: a list of paired devices. This is the durable
/// store that tracks which devices are allowed to sync and their positions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DevicePairingRegistry {
    /// The paired devices, keyed by device_id.
    pub devices: Vec<DevicePairing>,
    /// The schema version of this registry (for forward compatibility).
    pub schema_version: u64,
}

/// Schema version of the device pairing registry.
pub const DEVICE_PAIRING_REGISTRY_SCHEMA_VERSION: u64 = 1;

impl DevicePairingRegistry {
    /// Create a new empty registry.
    pub fn new() -> Self {
        Self {
            devices: Vec::new(),
            schema_version: DEVICE_PAIRING_REGISTRY_SCHEMA_VERSION,
        }
    }

    /// Pair a device. If the device is already paired (same device_id), this is
    /// idempotent: the existing record is returned unchanged. Otherwise, a new
    /// record is created with generation 1.
    pub fn pair(&mut self, device_id: String, label: String, now: DateTime<Utc>) -> DevicePairing {
        // Check if already paired.
        if let Some(existing) = self.devices.iter_mut().find(|d| d.device_id == device_id) {
            // Idempotent: return the existing record unchanged.
            return existing.clone();
        }

        // Create a new pairing record.
        let pairing = DevicePairing::new(device_id, label, now);
        self.devices.push(pairing.clone());
        pairing
    }

    /// Re-pair a device: increment its generation and update the sync timestamp.
    /// Returns `true` if the device was found and re-paired, `false` otherwise.
    pub fn re_pair(&mut self, device_id: String, now: DateTime<Utc>) -> bool {
        if let Some(pairing) = self.devices.iter_mut().find(|d| d.device_id == device_id) {
            pairing.re_pair(now);
            true
        } else {
            false
        }
    }

    /// Unpair a device: remove it from the registry. Returns `true` if the
    /// device was found and removed, `false` otherwise.
    pub fn unpair(&mut self, device_id: &str) -> bool {
        let before_len = self.devices.len();
        self.devices.retain(|d| d.device_id != device_id);
        self.devices.len() < before_len
    }

    /// Find a device by ID.
    pub fn find(&self, device_id: &str) -> Option<&DevicePairing> {
        self.devices.iter().find(|d| d.device_id == device_id)
    }

    /// Find a device by ID (mutable).
    pub fn find_mut(&mut self, device_id: &str) -> Option<&mut DevicePairing> {
        self.devices.iter_mut().find(|d| d.device_id == device_id)
    }

    /// List all paired devices.
    pub fn list(&self) -> &[DevicePairing] {
        &self.devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_device_pairing_new() {
        let now = Utc::now();
        let pairing = DevicePairing::new(
            "device-123".to_string(),
            "iPhone 14".to_string(),
            now,
        );

        assert_eq!(pairing.device_id, "device-123");
        assert_eq!(pairing.label, "iPhone 14");
        assert_eq!(pairing.generation, 1);
        assert_eq!(pairing.last_sync_cursor, None);
        assert_eq!(pairing.schema_version, DEVICE_PAIRING_SCHEMA_VERSION);
    }

    #[test]
    fn test_device_pairing_re_pair() {
        let now = Utc::now();
        let mut pairing = DevicePairing::new(
            "device-456".to_string(),
            "iPad".to_string(),
            now,
        );

        assert_eq!(pairing.generation, 1);
        pairing.re_pair(now + chrono::Duration::seconds(60));
        assert_eq!(pairing.generation, 2);
    }

    #[test]
    fn test_device_pairing_update_sync() {
        let now = Utc::now();
        let mut pairing = DevicePairing::new(
            "device-789".to_string(),
            "Mac".to_string(),
            now,
        );

        assert_eq!(pairing.last_sync_cursor, None);
        pairing.update_sync("cursor-abc".to_string(), now + chrono::Duration::seconds(30));
        assert_eq!(pairing.last_sync_cursor, Some("cursor-abc".to_string()));
    }

    #[test]
    fn test_registry_pair_idempotent() {
        let now = Utc::now();
        let mut registry = DevicePairingRegistry::new();

        let pairing1 = registry.pair("device-1".to_string(), "Phone".to_string(), now);
        let pairing2 = registry.pair("device-1".to_string(), "Phone".to_string(), now);

        assert_eq!(pairing1.device_id, pairing2.device_id);
        assert_eq!(pairing1.generation, pairing2.generation);
        assert_eq!(registry.devices.len(), 1); // No duplicate
    }

    #[test]
    fn test_registry_re_pair() {
        let now = Utc::now();
        let mut registry = DevicePairingRegistry::new();

        registry.pair("device-2".to_string(), "Tablet".to_string(), now);
        assert_eq!(registry.find("device-2").unwrap().generation, 1);

        let re_paired = registry.re_pair("device-2".to_string(), now + chrono::Duration::seconds(60));
        assert!(re_paired);
        assert_eq!(registry.find("device-2").unwrap().generation, 2);
    }

    #[test]
    fn test_registry_unpair() {
        let now = Utc::now();
        let mut registry = DevicePairingRegistry::new();

        registry.pair("device-3".to_string(), "Watch".to_string(), now);
        assert_eq!(registry.devices.len(), 1);

        let removed = registry.unpair("device-3");
        assert!(removed);
        assert_eq!(registry.devices.len(), 0);

        // Unpair again: no change.
        let removed_again = registry.unpair("device-3");
        assert!(!removed_again);
    }

    #[test]
    fn test_device_pairing_is_stale() {
        let now = Utc::now();
        let old_time = now - chrono::Duration::seconds(600);

        let mut pairing = DevicePairing::new(
            "device-4".to_string(),
            "Laptop".to_string(),
            old_time,
        );

        assert!(pairing.is_stale(now, 300)); // 600s old > 300s grace window
        pairing.update_sync("cursor".to_string(), now);
        assert!(!pairing.is_stale(now, 300)); // Just updated
    }
}