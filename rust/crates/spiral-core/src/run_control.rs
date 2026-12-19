//! spiral_core::run_control — Agent run lifecycle commands: pause, resume, cancel.
//!
//! Issue #339: Builds lifecycle control surface with ownership leases,
//! subprocess cancellation, session versioning, and workspace cleanup.
//!
//! Purity constraint (ADR-0001 D2): no I/O, no clock, no process spawning.
//! Time is passed as a parameter (Unix timestamp in seconds).

use serde::{Deserialize, Serialize};

/// Lifecycle commands for controlling agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunCommand {
    /// Pause an in-flight run at the next turn boundary.
    Pause,
    /// Resume a paused run from its last clean boundary.
    Resume,
    /// Cancel a run and clean up workspace.
    Cancel,
}

/// Ownership lease with TTL-based stale detection.
/// `now_unix` is passed in for purity (no system clock access).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnershipLease {
    pub lease_id: String,
    pub run_id: String,
    pub holder_id: String,
    pub acquired_at: u64,
    pub expires_at: u64,
    pub ttl_secs: u64,
}

impl OwnershipLease {
    /// Create a new lease. Caller must provide `now_unix` for purity.
    pub fn new(
        lease_id: String,
        run_id: String,
        holder_id: String,
        ttl_secs: u64,
        now_unix: u64,
    ) -> Self {
        Self {
            lease_id,
            run_id,
            holder_id,
            acquired_at: now_unix,
            expires_at: now_unix + ttl_secs,
            ttl_secs,
        }
    }

    /// Check if lease is stale. `now_unix` passed for purity.
    pub fn is_stale(&self, now_unix: u64) -> bool {
        now_unix > self.expires_at
    }

    /// Check if lease is held by specific holder. `now_unix` passed for purity.
    pub fn is_held_by(&self, holder_id: &str, now_unix: u64) -> bool {
        !self.is_stale(now_unix) && self.holder_id == holder_id
    }
}

/// Lease registry managing multiple run leases.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRegistry {
    leases: Vec<OwnershipLease>,
}

impl LeaseRegistry {
    pub fn new() -> Self {
        Self { leases: Vec::new() }
    }
}

impl Default for LeaseRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaseRegistry {
    /// Acquire or reclaim a lease for a run.
    /// Returns error if held by another active holder.
    /// `now_unix` passed for purity.
    pub fn acquire(
        &mut self,
        lease_id: String,
        run_id: String,
        holder_id: String,
        ttl_secs: u64,
        now_unix: u64,
    ) -> Result<OwnershipLease, String> {
        // Check for existing lease
        if let Some(pos) = self.leases.iter().position(|l| l.run_id == run_id) {
            let existing = &self.leases[pos];
            if !existing.is_stale(now_unix) {
                return Err(format!(
                    "Run {} already has active lease held by {}",
                    run_id, existing.holder_id
                ));
            }
            // Stale: reclaim
            let lease = OwnershipLease::new(lease_id, run_id, holder_id, ttl_secs, now_unix);
            self.leases[pos] = lease.clone();
            return Ok(lease);
        }

        let lease = OwnershipLease::new(lease_id, run_id, holder_id, ttl_secs, now_unix);
        self.leases.push(lease.clone());
        Ok(lease)
    }

    /// Release a lease explicitly.
    pub fn release(&mut self, run_id: &str, holder_id: &str) -> bool {
        if let Some(pos) = self
            .leases
            .iter()
            .position(|l| l.run_id == run_id && l.holder_id == holder_id)
        {
            self.leases.remove(pos);
            true
        } else {
            false
        }
    }

    /// Check if a run has an active lease. `now_unix` passed for purity.
    pub fn has_active_lease(&self, run_id: &str, now_unix: u64) -> bool {
        self.leases
            .iter()
            .any(|l| l.run_id == run_id && !l.is_stale(now_unix))
    }

    /// Get lease for a run (active or stale).
    pub fn get_lease(&self, run_id: &str) -> Option<&OwnershipLease> {
        self.leases.iter().find(|l| l.run_id == run_id)
    }

    /// Remove stale leases (cleanup). `now_unix` passed for purity.
    pub fn cleanup_stale(&mut self, now_unix: u64) -> usize {
        let before = self.leases.len();
        self.leases.retain(|l| !l.is_stale(now_unix));
        before - self.leases.len()
    }
}

/// Lifecycle event for trace store recording.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LifecycleEvent {
    pub run_id: String,
    pub command: RunCommand,
    pub actor: String,
    pub timestamp: u64,
    pub reason: Option<String>,
    pub lease_id: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

impl LifecycleEvent {
    /// Create a new lifecycle event. `now_unix` passed for purity.
    pub fn new(
        run_id: String,
        command: RunCommand,
        actor: String,
        reason: Option<String>,
        lease_id: Option<String>,
        now_unix: u64,
    ) -> Self {
        Self {
            run_id,
            command,
            actor,
            timestamp: now_unix,
            reason,
            lease_id,
            metadata: None,
        }
    }
}

/// Session state with schema versioning for resume compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub schema_version: u32,
    pub run_id: String,
    pub data: serde_json::Value,
}

impl SessionState {
    pub fn new(schema_version: u32, run_id: String, data: serde_json::Value) -> Self {
        Self {
            schema_version,
            run_id,
            data,
        }
    }

    /// Migrate state from current version to target version.
    /// Returns error if migration is not possible.
    pub fn migrate(&mut self, target_version: u32) -> Result<(), String> {
        if self.schema_version == target_version {
            return Ok(());
        }

        if self.schema_version < target_version {
            // Forward migration: transform data (placeholder)
            // In real implementation, apply version-specific transformations
            self.schema_version = target_version;
            return Ok(());
        }

        Err(format!(
            "Session state version {} is newer than target version {}",
            self.schema_version, target_version
        ))
    }
}

/// Cache TTL tracking for cost-aware resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheTracker {
    pub cache_ttl_secs: u64,
    pub last_warm: Option<u64>,
}

impl CacheTracker {
    pub fn new(cache_ttl_secs: u64) -> Self {
        Self {
            cache_ttl_secs,
            last_warm: None,
        }
    }

    /// Check if cache expired. `now_unix` passed for purity.
    pub fn is_expired(&self, now_unix: u64) -> bool {
        match self.last_warm {
            Some(t) => now_unix > t + self.cache_ttl_secs,
            None => true,
        }
    }

    /// Mark cache as warm. `now_unix` passed for purity.
    pub fn mark_warm(&mut self, now_unix: u64) {
        self.last_warm = Some(now_unix);
    }
}

/// Workspace cleanup tracker for terminal state transitions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceCleanup {
    pub run_id: String,
    pub workspace_path: String,
    pub cleaned: bool,
    pub cleaned_at: Option<u64>,
}

impl WorkspaceCleanup {
    pub fn new(run_id: String, workspace_path: String) -> Self {
        Self {
            run_id,
            workspace_path,
            cleaned: false,
            cleaned_at: None,
        }
    }

    /// Mark workspace as cleaned. `now_unix` passed for purity.
    pub fn mark_cleaned(&mut self, now_unix: u64) {
        self.cleaned = true;
        self.cleaned_at = Some(now_unix);
    }
}

/// Mid-turn detection for clean cancel boundaries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnBoundary {
    pub run_id: String,
    pub last_clean_turn: u32,
    pub mid_turn: bool,
    pub snapshot_data: Option<serde_json::Value>,
}

impl TurnBoundary {
    pub fn new(run_id: String) -> Self {
        Self {
            run_id,
            last_clean_turn: 0,
            mid_turn: false,
            snapshot_data: None,
        }
    }

    pub fn snapshot_turn(&mut self, turn: u32, data: serde_json::Value) {
        self.last_clean_turn = turn;
        self.snapshot_data = Some(data);
        self.mid_turn = false;
    }

    pub fn enter_turn(&mut self) {
        self.mid_turn = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stale_lease_recovery() {
        let mut registry = LeaseRegistry::new();
        let short_ttl = 1u64;
        let now = 1000u64;

        // First holder acquires
        let lease1 = registry
            .acquire(
                "lease-1".to_string(),
                "run-1".to_string(),
                "holder-A".to_string(),
                short_ttl,
                now,
            )
            .unwrap();
        assert!(!lease1.is_stale(now));

        // Simulate time passing (lease becomes stale)
        let later = now + 2;
        let lease = registry.get_lease("run-1").unwrap();
        assert!(lease.is_stale(later));

        // New holder can reclaim
        let lease2 = registry
            .acquire(
                "lease-2".to_string(),
                "run-1".to_string(),
                "holder-B".to_string(),
                short_ttl,
                later,
            )
            .unwrap();
        assert_eq!(lease2.holder_id, "holder-B");
        assert!(!lease2.is_stale(later));
    }

    #[test]
    fn test_session_migration() {
        let mut state =
            SessionState::new(1, "run-1".to_string(), serde_json::json!({"v1": "data"}));
        assert!(state.migrate(2).is_ok());
        assert_eq!(state.schema_version, 2);

        let mut state_v3 = SessionState::new(3, "run-2".to_string(), serde_json::json!({}));
        let mut state_v1 = SessionState::new(1, "run-3".to_string(), serde_json::json!({}));
        assert!(state_v1.migrate(3).is_ok());
        assert!(state_v3.migrate(2).is_err());
    }

    #[test]
    fn test_cache_expiry() {
        let mut tracker = CacheTracker::new(60);
        let now = 1000u64;
        assert!(tracker.is_expired(now));

        tracker.mark_warm(now);
        assert!(!tracker.is_expired(now));

        let later = now + 120;
        assert!(tracker.is_expired(later));
    }

    #[test]
    fn test_lease_registry_cleanup() {
        let mut registry = LeaseRegistry::new();
        let short_ttl = 5u64;
        let now = 1000u64;

        registry
            .acquire(
                "l1".to_string(),
                "r1".to_string(),
                "h1".to_string(),
                short_ttl,
                now,
            )
            .unwrap();

        let later = now + 10;
        let removed = registry.cleanup_stale(later);
        assert_eq!(removed, 1);
        assert!(!registry.has_active_lease("r1", later));
    }

    #[test]
    fn test_turn_boundary_snapshot() {
        let mut boundary = TurnBoundary::new("run-1".to_string());

        boundary.enter_turn();
        assert!(boundary.mid_turn);

        boundary.snapshot_turn(5, serde_json::json!({"turn": 5}));
        assert!(!boundary.mid_turn);
        assert_eq!(boundary.last_clean_turn, 5);
        assert!(boundary.snapshot_data.is_some());
    }
}
