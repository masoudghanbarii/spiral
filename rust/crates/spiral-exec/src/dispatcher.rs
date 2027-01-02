//! spiral_exec::dispatcher — slot-claiming run dispatcher and stale-run
//! recovery (issue #3370).
//!
//! The dispatch entry point claims the work item's run slot in
//! [`RunRegistry`] synchronously and atomically (compare-and-swap on the
//! work-item key) BEFORE spawning any worker thread or awaiting any
//! future. Two concurrent dispatches for the same work item therefore
//! cannot both pass the check: the loser gets `DispatchStart::Blocked`
//! carrying the existing run's status.
//!
//! Startup recovery scans persisted entries left over from a prior daemon
//! process: entries whose process is no longer alive are marked `stale`
//! and keep blocking their work item until an operator calls
//! `confirm_stop` (exposed over the JSON API). Unacknowledged stops stay
//! visible with `stop_pending` until acknowledged.

use crate::approval_gate::epoch_now;
use serde_json::{json, Value};
use spiral_store::run_registry::{RunEntry, RunRegistry};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::thread::JoinHandle;

/// Check whether a PID is currently alive on this host. Process queries
/// live in `spiral-exec` (ADR-0001 D2), never in `spiral-store`.
pub fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Summary returned by a finished run worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub work_item: String,
    pub run_id: String,
    pub ok: bool,
    pub detail: Option<String>,
}

/// Outcome of a dispatch attempt. Slot-claim rejection returns the
/// existing run entry's status so callers can surface why no second run
/// started.
#[derive(Debug)]
pub enum DispatchStart {
    Started {
        work_item: String,
        run_id: String,
        handle: JoinHandle<RunSummary>,
    },
    Blocked {
        existing: RunEntry,
    },
}

impl DispatchStart {
    pub fn started(&self) -> bool {
        matches!(self, DispatchStart::Started { .. })
    }

    pub fn existing_status(&self) -> Option<Value> {
        match self {
            DispatchStart::Started { .. } => None,
            DispatchStart::Blocked { existing } => Some(existing.to_json()),
        }
    }

    /// Join a started run's worker thread (tests and synchronous callers).
    pub fn join(self) -> Option<RunSummary> {
        match self {
            DispatchStart::Started { handle, .. } => handle.join().ok(),
            DispatchStart::Blocked { .. } => None,
        }
    }
}

/// Dispatcher owning the shared run registry for one Spiral home.
pub struct RunDispatcher {
    home: PathBuf,
    registry: Arc<RunRegistry>,
}

impl RunDispatcher {
    pub fn new(home: impl Into<PathBuf>, registry: Arc<RunRegistry>) -> Self {
        Self {
            home: home.into(),
            registry,
        }
    }

    pub fn for_home(home: impl Into<PathBuf>) -> io::Result<Self> {
        let home = home.into();
        let registry = RunRegistry::shared(&home)?;
        Ok(Self::new(home, registry))
    }

    pub fn registry(&self) -> &Arc<RunRegistry> {
        &self.registry
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Synchronous slot claim on its own — callers running their own task
    /// runtime can claim here before their first `.await`, then spawn.
    pub fn claim_slot(
        &self,
        work_item: &str,
        run_id: &str,
        pid: Option<u32>,
    ) -> Result<RunEntry, RunEntry> {
        self.registry
            .claim(work_item, run_id, pid, epoch_now())
            .unwrap_or_else(|e| {
                Err(RunEntry {
                    work_item: work_item.to_string(),
                    run_id: format!("registry-error-{e}"),
                    pid: None,
                    state: spiral_store::run_registry::RunState::Failed,
                    stop_requested: false,
                    stop_pending: false,
                    stale: false,
                    detail: Some(e.to_string()),
                    started_epoch: 0.0,
                    updated_epoch: 0.0,
                })
            })
    }

    /// Dispatch `body` on a worker thread after claiming the slot
    /// synchronously. If the work item already has an active, stale or
    /// stop-pending entry, no thread is spawned and the existing status
    /// is returned.
    pub fn dispatch<F>(&self, work_item: &str, run_id: &str, body: F) -> io::Result<DispatchStart>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        self.dispatch_with_pid(work_item, run_id, None, body)
    }

    pub fn dispatch_with_pid<F>(
        &self,
        work_item: &str,
        run_id: &str,
        pid: Option<u32>,
        body: F,
    ) -> io::Result<DispatchStart>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        // ---- synchronous atomic slot claim BEFORE any spawn or await ----
        let claim = self.registry.claim(work_item, run_id, pid, epoch_now())?;
        let _entry = match claim {
            Ok(entry) => entry,
            Err(existing) => return Ok(DispatchStart::Blocked { existing }),
        };
        // ---------------------------------------------------------------

        let registry = Arc::clone(&self.registry);
        let item_key = work_item.to_string();
        let run_key = run_id.to_string();
        let handle = std::thread::Builder::new()
            .name(format!("spiral-run-{run_key}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body))
                    .unwrap_or_else(|_| Err("run worker panicked".to_string()));
                match &result {
                    Ok(()) => {
                        let _ = registry.release(&item_key);
                    }
                    Err(reason) => {
                        // Failed runs release their slot for retry, but only
                        // after recording failure status; never release a
                        // stale or stop-pending entry implicitly.
                        let _ = registry.set_state(
                            &item_key,
                            spiral_store::run_registry::RunState::Failed,
                            Some(reason.clone()),
                            epoch_now(),
                        );
                        let _ = registry.release(&item_key);
                    }
                }
                RunSummary {
                    work_item: item_key,
                    run_id: run_key,
                    ok: result.is_ok(),
                    detail: result.err(),
                }
            })?;
        Ok(DispatchStart::Started {
            work_item: work_item.to_string(),
            run_id: run_id.to_string(),
            handle,
        })
    }

    /// Async-style entry point: slot claim happens synchronously before
    /// the supplied future is first polled (before its first `.await`).
    pub async fn dispatch_future<F, Fut>(
        &self,
        work_item: &str,
        run_id: &str,
        fut: F,
    ) -> Result<RunSummary, RunEntry>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        self.registry
            .claim(work_item, run_id, None, epoch_now())
            .map_err(|e| RunEntry {
                work_item: work_item.to_string(),
                run_id: format!("registry-error-{e}"),
                pid: None,
                state: spiral_store::run_registry::RunState::Failed,
                stop_requested: false,
                stop_pending: false,
                stale: false,
                detail: Some(e.to_string()),
                started_epoch: 0.0,
                updated_epoch: 0.0,
            })??;
        match fut().await {
            Ok(()) => {
                let _ = self.registry.release(work_item);
                Ok(RunSummary {
                    work_item: work_item.to_string(),
                    run_id: run_id.to_string(),
                    ok: true,
                    detail: None,
                })
            }
            Err(e) => {
                let _ = self.registry.release(work_item);
                Err(RunEntry {
                    work_item: work_item.to_string(),
                    run_id: run_id.to_string(),
                    pid: None,
                    state: spiral_store::run_registry::RunState::Failed,
                    stop_requested: false,
                    stop_pending: false,
                    stale: false,
                    detail: Some(e),
                    started_epoch: epoch_now(),
                    updated_epoch: epoch_now(),
                })
            }
        }
    }

    /// Startup stale-run scan: marks persisted entries whose process is
    /// gone as `stale` and returns them (they block `dispatch` until
    /// `confirm_stop`).
    pub fn recover_stale_on_startup(&self) -> Vec<RunEntry> {
        self.registry.recover_stale(process_is_alive, epoch_now())
    }

    /// Same with an injected liveness predicate (deterministic tests).
    pub fn recover_stale_with<F>(&self, is_alive: F) -> Vec<RunEntry>
    where
        F: Fn(u32) -> bool,
    {
        self.registry.recover_stale(is_alive, epoch_now())
    }

    pub fn request_stop(&self, work_item: &str) -> io::Result<Option<RunEntry>> {
        self.registry.request_stop(work_item, epoch_now())
    }

    pub fn acknowledge_stop(&self, work_item: &str) -> io::Result<Option<RunEntry>> {
        self.registry.acknowledge_stop(work_item, epoch_now())
    }

    pub fn confirm_stop(&self, work_item: &str) -> io::Result<bool> {
        self.registry.confirm_stop(work_item)
    }

    /// Fleet-facing JSON view of the run registry: every non-stopped run
    /// (including `stale` and `stop-pending`), plus a stop-pending list for
    /// dashboard banners.
    pub fn fleet_view(&self) -> Value {
        let entries = self.registry.list_fresh();
        let runs: Vec<Value> = entries
            .iter()
            .filter(|e| e.state != spiral_store::run_registry::RunState::Stopped)
            .map(RunEntry::to_json)
            .collect();
        let stop_pending: Vec<Value> = entries
            .iter()
            .filter(|e| e.stop_pending)
            .map(RunEntry::to_json)
            .collect();
        let stale: Vec<Value> = entries
            .iter()
            .filter(|e| e.stale)
            .map(RunEntry::to_json)
            .collect();
        json!({
            "runs": runs,
            "stop_pending": stop_pending,
            "stale": stale,
        })
    }
}
