//! spiral_core::run_control — Agent run lifecycle commands: pause, resume, cancel.
//!
//! Issue #339: Builds lifecycle control surface with ownership leases,
//! subprocess cancellation, session versioning, and workspace cleanup.
//!
//! Purity constraint (ADR-0001 D2): no I/O, no clock, no process spawning.
//! Time is passed as a parameter (Unix timestamp in seconds).
//!
//! The plan layer (the API's gate) and the span builder (the trail's
//! record) live here too — pure, taking the item's spans and a
//! timestamp, so the edge layers (serve, runner) stay thin and the
//! rules are testable in one place.

use crate::lifecycle;
use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{fold, ItemState};
use serde::{Deserialize, Serialize};

/// The span kinds the server appends on accepted lifecycle commands.
/// The kinds are open (ADR-0001 D4); the fold currently reads none of
/// them as state-setting — the commands steer the runner, and the
/// runner's own `run_finished` closes the item's state.
pub const PAUSE_KIND: &str = "run_paused";
pub const RESUME_KIND: &str = "run_resumed";
pub const CANCEL_KIND: &str = "run_cancelled";

/// The `attrs` key carrying the command the span records.
pub const COMMAND_ATTR: &str = "command";
/// The `attrs` key carrying the actor who issued the command.
pub const ACTOR_ATTR: &str = "actor";
/// The `attrs` key carrying the operator's reason.
pub const REASON_ATTR: &str = "reason";
/// The `attrs` key carrying the lease the command was admitted under.
pub const LEASE_ID_ATTR: &str = "lease_id";

/// Why a lifecycle command was refused. The codes are the API's
/// `reason` spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The item has no runs to steer — pause, resume or cancel of
    /// nothing is a conflict, not a silent no-op.
    NoRun,
    /// The item's latest run already finished (success or failure):
    /// the run the command would steer is over.
    RunFinished { state: Option<ItemState> },
    /// A pause was requested while the run is not in flight — nothing
    /// to pause (a paused run's resume is the way back).
    NotInFlight,
}

impl Rejection {
    /// The snake_case spelling the API response carries as `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Rejection::NoRun => "no_run",
            Rejection::RunFinished { .. } => "run_finished",
            Rejection::NotInFlight => "not_in_flight",
        }
    }

    /// The human sentence the API response carries as `message`.
    pub fn message(&self) -> String {
        match self {
            Rejection::NoRun => {
                "the work item has no run to steer — pause, resume and cancel apply to \
                 an in-flight run"
                    .to_string()
            }
            Rejection::RunFinished { state: Some(state) } => format!(
                "the work item's latest run is over (state {}) — lifecycle commands \
                 apply to an in-flight run",
                state.as_name()
            ),
            Rejection::RunFinished { state: None } => {
                "the work item's latest run is over — lifecycle commands apply to an \
                 in-flight run"
                    .to_string()
            }
            Rejection::NotInFlight => {
                "the run is not in flight — pause applies to a building run, resume to \
                 a paused one, cancel to any live state"
                    .to_string()
            }
        }
    }
}

/// The pure lifecycle check (issue #339): may this work item's run be
/// steered by this command, given exactly the spans the store holds?
///
/// The `spans` slice is one item's trace in store order (`ts`, then
/// `id`). The checks:
///
///   1. an empty trace means no run ever started — the command would
///      steer nothing ([`Rejection::NoRun`]);
///   2. the item's state must not be one the run is over in
///      ([`Rejection::RunFinished`]) — merged, closed, live, failed,
///      parked, rolled back, answered or archived items hold no live
///      run;
///   3. a pause (only) additionally needs the run in flight
///      ([`Rejection::NotInFlight`]) — the states a run lives in.
///
/// Resume and cancel accept every state check 2 leaves standing; the
/// runner is what turns the recorded command into the effect.
pub fn plan(spans: &[Span], command: RunCommand) -> Result<(), Rejection> {
    if spans.is_empty() {
        return Err(Rejection::NoRun);
    }
    let view = fold(spans);
    let over = matches!(
        view.state,
        Some(
            ItemState::Merged
                | ItemState::Released
                | ItemState::Live
                | ItemState::Closed
                | ItemState::Failed
                | ItemState::Parked
                | ItemState::RolledBack
                | ItemState::Answered
                | ItemState::Archived
        )
    );
    if over {
        return Err(Rejection::RunFinished { state: view.state });
    }
    if command == RunCommand::Pause {
        let in_flight = matches!(
            view.state,
            Some(ItemState::Queued | ItemState::Building | ItemState::Verifying)
        );
        if !in_flight {
            return Err(Rejection::NotInFlight);
        }
    }
    Ok(())
}

/// The latest run number the spans carry, when any do — the run a
/// lifecycle command steers. Pure; the API echoes it into the span's
/// attrs so the trail names what the command addressed.
#[must_use]
pub fn latest_run(spans: &[Span]) -> Option<u64> {
    fold(spans).runs.last().copied()
}

/// The lifecycle span (issue #339): one new record linked to the work
/// item, appended on an accepted pause, resume or cancel. The same
/// house shape the retry and archive spans use (`spiral`-sourced, run
/// stage, ISO timestamp) — append-only, the item's history is never
/// rewritten.
#[must_use]
pub fn control_span(
    item: &ItemRef,
    ts: f64,
    command: RunCommand,
    run: Option<u64>,
    actor: Option<&str>,
    reason: Option<&str>,
    lease_id: Option<&str>,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        COMMAND_ATTR.into(),
        serde_json::json!(command_name(command)),
    );
    if let Some(run) = run {
        attrs.insert("run".into(), serde_json::json!(run));
    }
    if let Some(actor) = actor.map(str::trim).filter(|name| !name.is_empty()) {
        attrs.insert(
            ACTOR_ATTR.into(),
            serde_json::json!(actor.chars().take(200).collect::<String>()),
        );
    }
    if let Some(reason) = reason.map(str::trim).filter(|text| !text.is_empty()) {
        attrs.insert(
            REASON_ATTR.into(),
            serde_json::json!(reason.chars().take(500).collect::<String>()),
        );
    }
    if let Some(lease_id) = lease_id.map(str::trim).filter(|id| !id.is_empty()) {
        attrs.insert(
            LEASE_ID_ATTR.into(),
            serde_json::json!(lease_id.chars().take(200).collect::<String>()),
        );
    }
    Span::new(
        span_id(
            "spiral",
            &format!("run-control:{item}:{}:{ts}", command_name(command)),
        ),
        lifecycle::iso(Some(ts)).unwrap_or_else(|| format!("{ts}")),
        Some(item.clone()),
        None,
        Stage::Run,
        command_kind(command).to_string(),
        "spiral",
        "unknown",
        attrs,
    )
}

/// The command's span-kind spelling — the trail's open vocabulary
/// (ADR-0001 D4): `run_paused`, `run_resumed`, `run_cancelled`.
#[must_use]
pub fn command_kind(command: RunCommand) -> &'static str {
    match command {
        RunCommand::Pause => PAUSE_KIND,
        RunCommand::Resume => RESUME_KIND,
        RunCommand::Cancel => CANCEL_KIND,
    }
}

/// The command's wire name — the snake_case spelling the API body and
/// the span's `command` attr carry.
#[must_use]
pub fn command_name(command: RunCommand) -> &'static str {
    match command {
        RunCommand::Pause => "pause",
        RunCommand::Resume => "resume",
        RunCommand::Cancel => "cancel",
    }
}

/// The command a wire name names — the inverse of [`command_name`].
#[must_use]
pub fn parse_command(name: &str) -> Option<RunCommand> {
    match name {
        "pause" => Some(RunCommand::Pause),
        "resume" => Some(RunCommand::Resume),
        "cancel" => Some(RunCommand::Cancel),
        _ => None,
    }
}

/// The newest lifecycle command on the item's trail (issue #339): the
/// last `run_paused`, `run_resumed` or `run_cancelled` span in store
/// order, mapped to its command. `None` when the trail carries no
/// lifecycle span yet — nothing recorded to steer. The runner reads
/// this per action, fresh from the store, so a pause or cancel takes
/// effect at the next boundary; the dashboard's [`status`] reads it to
/// decide which button shows.
#[must_use]
pub fn latest_command(spans: &[Span]) -> Option<RunCommand> {
    spans
        .iter()
        .rev()
        .find_map(|span| match span.kind.as_str() {
            PAUSE_KIND => Some(RunCommand::Pause),
            RESUME_KIND => Some(RunCommand::Resume),
            CANCEL_KIND => Some(RunCommand::Cancel),
            _ => None,
        })
}

/// The dashboard's lifecycle-button state (issue #339): the pure fold
/// of one item's spans — whether a pause is on record (the latest
/// lifecycle span is a pause, with no later resume or cancel after
/// it), and what each command would be refused with right now (the
/// [`plan`] verdict per command, `None` when it would be accepted).
/// The same shape [`crate::retry::status`] serves the retry button:
/// the button renders from this, never infers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LifecycleStatus {
    /// A pause is on record: the item's latest lifecycle span is a
    /// pause with no later resume or cancel after it.
    pub paused: bool,
    /// What `pause` would be refused with right now (`None` = allowed).
    pub pause_reason: Option<String>,
    /// What `resume` would be refused with right now.
    pub resume_reason: Option<String>,
    /// What `cancel` would be refused with right now.
    pub cancel_reason: Option<String>,
}

/// The pure lifecycle-button state (issue #339). `spans` is one item's
/// trace in store order.
#[must_use]
pub fn status(spans: &[Span]) -> LifecycleStatus {
    let reason = |command: RunCommand| {
        plan(spans, command)
            .err()
            .map(|rejection| rejection.code().to_string())
    };
    LifecycleStatus {
        paused: latest_command(spans) == Some(RunCommand::Pause),
        pause_reason: reason(RunCommand::Pause),
        resume_reason: reason(RunCommand::Resume),
        cancel_reason: reason(RunCommand::Cancel),
    }
}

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
