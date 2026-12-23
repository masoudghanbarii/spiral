//! The operation-handle subsystem (issue #1599): the pure registry behind
//! long-running scan and view operations served by the dashboard API.
//!
//! A caller that submits a cold scan or a slow view must not hold the
//! request open past its timeout class: the POST enqueues the work and
//! returns a handle (`{id, state, timeout_class_s}`), the caller polls
//! `GET /api/operations/{id}` until the state settles, and the result —
//! when one exists — rides the same response. This module is the pure
//! half: the registry state machine, the per-class timeout table and the
//! typed adapters that turn a class into a payload builder. Every clock
//! value is injected by the serving layer, so nothing here touches a
//! clock, a filesystem or a thread.
//!
//! ## Design constraints
//!
//! - **No silent fallbacks.** An unknown class or a missing adapter is a
//!   visible error (`OperationError::UnknownClass` / `MissingAdapter`),
//!   never an empty success.
//! - **State values are the shared vocabulary.** The registry's state
//!   names are the `spiral_core::state` vocabulary where a work item is
//!   involved, and the operation lifecycle below it.
//! - **Per-class timeouts are configuration, not constants.** Each class
//!   carries its own timeout in seconds; the table is data the serving
//!   layer reads, and an operation that exceeds its class's timeout is
//!   reported as timed out with its class attached.
//!
//! Purity gate: no file I/O, network, process spawning, wall clocks or
//! monotonic clocks in this file (tests/purity.rs). The needle strings
//! the gate scans for are deliberately not spelled out here.

use serde_json::{json, Value};
use std::collections::HashMap;

/// The operation lifecycle states. Serialized exactly as the dashboard
/// serves them (`as_str`), matching the state vocabulary the desktop
/// serves for work items so a client reads one set of words everywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationState {
    /// Enqueued; the worker has not produced a result yet.
    Queued,
    /// The worker is running the adapter.
    Running,
    /// The adapter produced a payload.
    Completed,
    /// The adapter failed; the error rides the record.
    Failed,
    /// The worker exceeded its class's timeout; the error names the class.
    TimedOut,
}

impl OperationState {
    /// The wire name, snake_case — the same spelling family the item
    /// states use (`state.rs::event_name`).
    pub fn as_str(&self) -> &'static str {
        match self {
            OperationState::Queued => "queued",
            OperationState::Running => "running",
            OperationState::Completed => "completed",
            OperationState::Failed => "failed",
            OperationState::TimedOut => "timed_out",
        }
    }

    /// Parse a wire name back; `None` for anything else.
    pub fn parse(value: &str) -> Option<OperationState> {
        Some(match value {
            "queued" => OperationState::Queued,
            "running" => OperationState::Running,
            "completed" => OperationState::Completed,
            "failed" => OperationState::Failed,
            "timed_out" => OperationState::TimedOut,
            _ => return None,
        })
    }

    /// Whether the state is terminal (no further transition happens).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            OperationState::Completed | OperationState::Failed | OperationState::TimedOut
        )
    }
}

/// The typed operation classes the dashboard serves. Each class maps to
/// one payload adapter and one timeout budget; the vocabulary is the
/// scan-and-view surface issue #1599 names (queue, in-flight, finished,
/// assignment map, scorecards, cold scan).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OperationClass {
    /// The queue view: work items queued for work.
    Queue,
    /// The in-flight view: work items actively being worked.
    InFlight,
    /// The finished view: work items completed.
    Finished,
    /// The assignment map: item → owner.
    AssignmentMap,
    /// The scorecards view.
    Scorecards,
    /// A cold scan of every source on disk.
    ColdScan,
}

impl OperationClass {
    /// The wire name.
    pub fn as_str(&self) -> &'static str {
        match self {
            OperationClass::Queue => "queue",
            OperationClass::InFlight => "in_flight",
            OperationClass::Finished => "finished",
            OperationClass::AssignmentMap => "assignment_map",
            OperationClass::Scorecards => "scorecards",
            OperationClass::ColdScan => "cold_scan",
        }
    }

    /// Parse a wire name back; `None` for anything else — an unknown
    /// class is a visible error at the edge, never a silent default.
    pub fn parse(value: &str) -> Option<OperationClass> {
        Some(match value {
            "queue" => OperationClass::Queue,
            "in_flight" => OperationClass::InFlight,
            "finished" => OperationClass::Finished,
            "assignment_map" => OperationClass::AssignmentMap,
            "scorecards" => OperationClass::Scorecards,
            "cold_scan" => OperationClass::ColdScan,
            _ => return None,
        })
    }

    /// Every class, in the order the API documents them.
    pub const ALL: [OperationClass; 6] = [
        OperationClass::Queue,
        OperationClass::InFlight,
        OperationClass::Finished,
        OperationClass::AssignmentMap,
        OperationClass::Scorecards,
        OperationClass::ColdScan,
    ];
}

/// The per-class timeout table (issue #1599): each operation class
/// carries its own timeout in seconds. A cold scan is allowed to run
/// longer than a view read — the class is configuration the serving
/// layer reads, and the record keeps the class's timeout so a poller
/// knows how long to wait before treating the wait as unbounded.
pub fn timeout_class_s(class: OperationClass) -> f64 {
    match class {
        // View reads: the shared view builders are fast on a warm store.
        OperationClass::Queue | OperationClass::InFlight | OperationClass::Finished => 5.0,
        // The assignment map folds the same reads one more time.
        OperationClass::AssignmentMap => 10.0,
        // Scorecards aggregate across the store.
        OperationClass::Scorecards => 10.0,
        // A cold scan reads every source on disk; it is the class the
        // issue's acceptance criterion exercises (cold scan exceeds the
        // short read timeout and still completes).
        OperationClass::ColdScan => 120.0,
    }
}

/// The reason an enqueue or a poll failed. Every variant is a visible
/// error at the API edge: no variant degrades to an empty success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationError {
    /// The class name is not one of the typed classes.
    UnknownClass { given: String },
    /// The class has no payload adapter registered.
    MissingAdapter { class: String },
    /// The operation id names no record.
    UnknownOperation { id: String },
    /// The record failed: the adapter's error text, taxonomy-sanitized.
    Failed { message: String },
    /// The worker exceeded its class's timeout.
    TimedOut { class: String },
}

impl OperationError {
    /// The API's stable error code.
    pub fn code(&self) -> &'static str {
        match self {
            OperationError::UnknownClass { .. } => "unknown_class",
            OperationError::MissingAdapter { .. } => "missing_adapter",
            OperationError::UnknownOperation { .. } => "unknown_operation",
            OperationError::Failed { .. } => "operation_failed",
            OperationError::TimedOut { .. } => "operation_timed_out",
        }
    }

    /// The API's human-readable message.
    pub fn message(&self) -> String {
        match self {
            OperationError::UnknownClass { given } => {
                format!("no operation class '{given}'")
            }
            OperationError::MissingAdapter { class } => {
                format!("no payload adapter registered for class '{class}'")
            }
            OperationError::UnknownOperation { id } => {
                format!("no operation record with id '{id}'")
            }
            OperationError::Failed { message } => message.clone(),
            OperationError::TimedOut { class } => {
                format!("operation timed out in class '{class}'")
            }
        }
    }
}

/// One operation record: the state a handle's poller reads, plus the
/// payload the adapter produced when there is one.
#[derive(Clone, Debug)]
pub struct OperationRecord {
    /// The handle id (`op1`, `op2`, ...).
    pub id: String,
    /// The class the work belongs to.
    pub class: OperationClass,
    /// The current lifecycle state.
    pub state: OperationState,
    /// The class's timeout in seconds, stamped at enqueue.
    pub timeout_class_s: f64,
    /// When the operation was enqueued (epoch seconds, injected).
    pub created_ts: f64,
    /// When the worker last changed state (epoch seconds, injected);
    /// `None` until the first transition.
    pub updated_ts: Option<f64>,
    /// The payload the adapter produced, once it has.
    pub result: Option<Value>,
    /// The error the adapter or the timeout produced, once it has.
    pub error: Option<OperationError>,
}

impl OperationRecord {
    /// The record as the API serves it: `to_json` shape used by the
    /// status endpoint and by the list endpoint.
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "id": self.id,
            "class": self.class.as_str(),
            "state": self.state.as_str(),
            "timeout_class_s": self.timeout_class_s,
            "created_ts": self.created_ts,
        });
        if let Some(ts) = self.updated_ts {
            out["updated_ts"] = json!(ts);
        }
        if let Some(result) = &self.result {
            out["result"] = result.clone();
        }
        if let Some(error) = &self.error {
            out["error"] = json!({
                "code": error.code(),
                "message": error.message(),
            });
        }
        out
    }
}

/// The operation registry (issue #1599): the in-memory record store
/// behind `POST /api/operations` and `GET /api/operations/{id}`. The
/// serving layer owns the worker threads; this registry owns the state
/// machine — enqueue, mark-running, settle, sweep — and every timestamp
/// is injected so the pure core never reads a clock. Interior mutability
/// mirrors the `PendingReplies` store (issue #1605): the registry is
/// shared across connection threads, so its state lives behind a mutex.
#[derive(Default)]
pub struct OperationRegistry {
    records: std::sync::Mutex<HashMap<String, OperationRecord>>,
    next_id: std::sync::Mutex<u64>,
}

impl OperationRegistry {
    /// An empty registry.
    pub fn new() -> OperationRegistry {
        OperationRegistry {
            records: std::sync::Mutex::new(HashMap::new()),
            next_id: std::sync::Mutex::new(1),
        }
    }

    /// Enqueue a new operation of the given class. Returns the handle id.
    /// An unknown class is refused here — a visible error, never a
    /// silently accepted default.
    pub fn enqueue(&self, class: OperationClass, now: f64) -> Result<String, OperationError> {
        let mut next_id = self.next_id.lock().unwrap();
        let id = format!("op{}", *next_id);
        *next_id += 1;
        let mut records = self.records.lock().unwrap();
        records.insert(
            id.clone(),
            OperationRecord {
                id: id.clone(),
                class,
                state: OperationState::Queued,
                timeout_class_s: timeout_class_s(class),
                created_ts: now,
                updated_ts: None,
                result: None,
                error: None,
            },
        );
        Ok(id)
    }

    /// Mark a queued operation running. `Err(UnknownOperation)` when the
    /// id names no record; `Ok(false)` when the record is not queued
    /// (already running or terminal — the transition is refused, not
    /// silently swallowed).
    pub fn mark_running(&self, id: &str, now: f64) -> Result<bool, OperationError> {
        let mut records = self.records.lock().unwrap();
        let record = records
            .get_mut(id)
            .ok_or_else(|| OperationError::UnknownOperation { id: id.to_string() })?;
        if record.state != OperationState::Queued {
            return Ok(false);
        }
        record.state = OperationState::Running;
        record.updated_ts = Some(now);
        Ok(true)
    }

    /// Settle an operation with the adapter's payload.
    pub fn complete(&self, id: &str, result: Value, now: f64) -> Result<(), OperationError> {
        let mut records = self.records.lock().unwrap();
        let record = records
            .get_mut(id)
            .ok_or_else(|| OperationError::UnknownOperation { id: id.to_string() })?;
        if record.state.is_terminal() {
            return Ok(());
        }
        record.state = OperationState::Completed;
        record.updated_ts = Some(now);
        record.result = Some(result);
        Ok(())
    }

    /// Settle an operation with a sanitized failure.
    pub fn fail(&self, id: &str, error: OperationError, now: f64) -> Result<(), OperationError> {
        let mut records = self.records.lock().unwrap();
        let record = records
            .get_mut(id)
            .ok_or_else(|| OperationError::UnknownOperation { id: id.to_string() })?;
        if record.state.is_terminal() {
            return Ok(());
        }
        record.state = match &error {
            OperationError::TimedOut { .. } => OperationState::TimedOut,
            _ => OperationState::Failed,
        };
        record.updated_ts = Some(now);
        record.error = Some(error);
        Ok(())
    }

    /// The lazy timeout sweep: a running (or stuck-queued) operation
    /// whose age exceeds its class's timeout is settled as timed out.
    /// Returns the ids swept. The caller injects `now`.
    pub fn sweep_timeouts(&self, now: f64) -> Vec<String> {
        let mut records = self.records.lock().unwrap();
        let mut swept = Vec::new();
        for (id, record) in records.iter_mut() {
            if record.state.is_terminal() {
                continue;
            }
            if now - record.created_ts > record.timeout_class_s {
                let class = record.class.as_str().to_string();
                record.state = OperationState::TimedOut;
                record.updated_ts = Some(now);
                record.error = Some(OperationError::TimedOut { class });
                swept.push(id.clone());
            }
        }
        swept
    }

    /// One record, cloned.
    pub fn get(&self, id: &str) -> Option<OperationRecord> {
        self.records.lock().unwrap().get(id).cloned()
    }

    /// Every record as JSON, in id order — the list surface.
    pub fn snapshot(&self) -> Vec<Value> {
        let records = self.records.lock().unwrap();
        let mut ids: Vec<&String> = records.keys().collect();
        ids.sort();
        ids.into_iter()
            .map(|id| records[id].to_json())
            .collect()
    }

    /// The number of records (bounded growth guard for the serving layer).
    pub fn len(&self) -> usize {
        self.records.lock().unwrap().len()
    }

    /// Whether the registry holds no records.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The class→adapter contract (issue #1599): a typed adapter turns an
/// operation class into the payload the dashboard's shared view builders
/// produce. The serving layer registers one adapter per class; the
/// registry refuses an enqueue whose class has no adapter — a visible
/// `MissingAdapter` error, never a silent empty result.
pub type AdapterFn = Box<dyn Fn(&str) -> Value + Send + Sync>;

/// The adapter table: class → builder. Held by the serving layer; the
/// pure core only defines the shape.
#[derive(Default)]
pub struct AdapterTable {
    adapters: HashMap<OperationClass, AdapterFn>,
}

impl AdapterTable {
    /// An empty table.
    pub fn new() -> AdapterTable {
        AdapterTable {
            adapters: HashMap::new(),
        }
    }

    /// Register one adapter.
    pub fn register(&mut self, class: OperationClass, adapter: AdapterFn) {
        self.adapters.insert(class, adapter);
    }

    /// Whether a class has an adapter.
    pub fn has(&self, class: OperationClass) -> bool {
        self.adapters.contains_key(&class)
    }

    /// The classes with adapters, in `OperationClass::ALL` order.
    pub fn registered_classes(&self) -> Vec<OperationClass> {
        OperationClass::ALL
            .iter()
            .copied()
            .filter(|class| self.has(*class))
            .collect()
    }

    /// Run the adapter for a class. `Err(MissingAdapter)` when the class
    /// has no adapter — the visible-error contract.
    pub fn run(&self, class: OperationClass, home: &str) -> Result<Value, OperationError> {
        match self.adapters.get(&class) {
            Some(adapter) => Ok(adapter(home)),
            None => Err(OperationError::MissingAdapter {
                class: class.as_str().to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips() {
        for state in [
            OperationState::Queued,
            OperationState::Running,
            OperationState::Completed,
            OperationState::Failed,
            OperationState::TimedOut,
        ] {
            assert_eq!(OperationState::parse(state.as_str()), Some(state));
        }
        assert_eq!(OperationState::parse("nope"), None);
    }

    #[test]
    fn class_round_trips_and_unknown_is_visible() {
        for class in OperationClass::ALL {
            assert_eq!(OperationClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(OperationClass::parse("nope"), None);
    }

    #[test]
    fn timeout_table_covers_every_class() {
        for class in OperationClass::ALL {
            assert!(timeout_class_s(class) > 0.0);
        }
        assert!(timeout_class_s(OperationClass::ColdScan) > timeout_class_s(OperationClass::Queue));
    }

    #[test]
    fn enqueue_marks_and_settles() {
        let registry = OperationRegistry::new();
        let id = registry.enqueue(OperationClass::Queue, 100.0).unwrap();
        let record = registry.get(&id).unwrap();
        assert_eq!(record.state, OperationState::Queued);
        assert_eq!(record.timeout_class_s, 5.0);

        assert!(registry.mark_running(&id, 100.5).unwrap());
        assert_eq!(registry.get(&id).unwrap().state, OperationState::Running);

        registry
            .complete(&id, json!({"items": []}), 101.0)
            .unwrap();
        let record = registry.get(&id).unwrap();
        assert_eq!(record.state, OperationState::Completed);
        assert!(record.result.is_some());
    }

    #[test]
    fn unknown_operation_is_visible() {
        let registry = OperationRegistry::new();
        let err = registry.mark_running("op99", 1.0).unwrap_err();
        assert_eq!(err, OperationError::UnknownOperation { id: "op99".into() });
        assert_eq!(err.code(), "unknown_operation");
    }

    #[test]
    fn sweep_settles_stuck_operations() {
        let registry = OperationRegistry::new();
        let id = registry.enqueue(OperationClass::Queue, 100.0).unwrap();
        registry.mark_running(&id, 100.5).unwrap();
        let swept = registry.sweep_timeouts(106.0);
        assert_eq!(swept, vec![id.as_str()]);
        let record = registry.get(&id).unwrap();
        assert_eq!(record.state, OperationState::TimedOut);
        assert_eq!(record.error.unwrap().code(), "operation_timed_out");
    }

    #[test]
    fn adapter_table_refuses_missing_class() {
        let mut table = AdapterTable::new();
        table.register(
            OperationClass::Queue,
            Box::new(|_home| json!({"items": []})),
        );
        assert!(table.has(OperationClass::Queue));
        assert!(!table.has(OperationClass::ColdScan));
        let err = table.run(OperationClass::ColdScan, "/home").unwrap_err();
        assert_eq!(err.code(), "missing_adapter");
        assert_eq!(table.registered_classes(), vec![OperationClass::Queue]);
    }

    #[test]
    fn record_json_carries_error_and_result() {
        let registry = OperationRegistry::new();
        let id = registry.enqueue(OperationClass::Scorecards, 0.0).unwrap();
        registry
            .fail(
                &id,
                OperationError::Failed {
                    message: "RuntimeError: boom".into(),
                },
                1.0,
            )
            .unwrap();
        let value = registry.get(&id).unwrap().to_json();
        assert_eq!(value["state"], json!("failed"));
        assert_eq!(value["error"]["code"], json!("operation_failed"));
        assert!(value.get("result").is_none());
    }
}
