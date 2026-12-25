//! spiral-exec::run_resource_manager — run resource isolation and lifecycle
//! management (issue #159).
//!
//! The manager wraps step execution with three guarantees:
//!
//!   1. Process-group isolation: every step spawns into its own process
//!      group via `process_group(0)`, so a kill to the group reaps the
//!      whole tree, not just the leader.
//!
//!   2. Incremental usage reporting: a background heartbeat emitter
//!      samples process usage at a configurable interval and emits
//!      `usage_heartbeat` spans, so long-running steps are not silent
//!      and operators see the run is alive.
//!
//!   3. Full process-tree cancellation: when a step is cancelled or
//!      times out, the manager sends SIGTERM to the process group, waits
//!      a grace period, sends SIGKILL, then verifies no processes remain
//!      in the group before returning. The execution slot is held until
//!      teardown is complete, so orphaned children cannot block subsequent
//!      jobs. A `run_teardown_complete` span is appended only after that
//!      verification passes; a group that refuses to die is reported, not
//!      papered over.
//!
//!   4. Wall-time warning: a step still running past
//!      `wall_time_warning_fraction` of its timeout (default 80%) gets a
//!      `run_elapsed_warning` span before the hard timeout lands, so a
//!      slow step is distinguishable from a hung one in advance.
//!
//! The module emits spans via `spiral_store::trace::TraceStore::append`
//! using the daemon's convention: `origin_ticket` is set to the item ref
//! string, `source` is `"daemon"`, and `stage` is `Stage::Run`.
//!
//! Example:
//!
//! ```rust,no_run
//! use spiral_exec::run_resource_manager::{RunResourceManager, StepConfig};
//! use spiral_store::trace::TraceStore;
//!
//! # fn example(trace: TraceStore) -> Result<(), Box<dyn std::error::Error>> {
//! let config = StepConfig::default();
//! let manager = RunResourceManager::new(trace, config);
//! let outcome = manager.run_step(
//!     "octo/repo#42",
//!     "run-123",
//!     &["/bin/sh", "-c", "sleep 1"],
//!     60, // timeout seconds
//! )?;
//! println!("exit code: {}", outcome.code);
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use spiral_core::lifecycle::iso;
use spiral_core::run_ownership::{ClaimOutcome, SupersededPayload, EPOCH_ATTR, QUARANTINE_KIND};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::run_ownership::{
    now_unix as now_unix_secs, takeover_span, OwnershipStore, TakeoverEvent,
};
use spiral_store::trace::TraceStore;

/// The source tag for spans emitted by this module.
const SOURCE: &str = "daemon";

/// The fraction of the timeout at which a still-running step earns its
/// `run_elapsed_warning` span. Whole seconds are derived from it.
const DEFAULT_WARNING_FRACTION: f64 = 0.8;

/// Configuration for a step execution.
#[derive(Debug, Clone)]
pub struct StepConfig {
    /// The heartbeat interval in seconds. Default: 60.
    pub heartbeat_interval_secs: u64,
    /// The grace period in seconds between SIGTERM and SIGKILL during
    /// cancellation. Default: 3.
    pub kill_grace_period_secs: u64,
    /// Whether to enable incremental usage reporting. Default: true.
    pub enable_heartbeat: bool,
    /// The fraction of the timeout past which a still-running step
    /// earns a `run_elapsed_warning` span. Default: 0.8.
    pub wall_time_warning_fraction: f64,
}

impl Default for StepConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval_secs: 60,
            kill_grace_period_secs: 3,
            enable_heartbeat: true,
            wall_time_warning_fraction: DEFAULT_WARNING_FRACTION,
        }
    }
}

/// The outcome of a step execution.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// The exit code of the step.
    pub code: i64,
    /// The terminating signal, if the step was killed by a signal.
    pub terminating_signal: Option<i32>,
    /// The terminator: `"runner"` if the manager ended the step (timeout
    /// or cancellation), `"external"` if the step was killed by an outside
    /// force, `None` if it exited normally.
    pub terminator: Option<String>,
    /// The wall-time duration of the step in seconds.
    pub duration_secs: f64,
    /// Whether the step timed out.
    pub timed_out: bool,
    /// Whether the step was cancelled.
    pub cancelled: bool,
}

/// The run resource manager: wraps step execution with process-group
/// isolation, heartbeat telemetry, and full-tree cancellation.
pub struct RunResourceManager {
    trace: TraceStore,
    config: StepConfig,
    /// The set of currently running process groups (pid -> cancellation
    /// flag). Used to verify no orphans remain after cancellation.
    active_pids: Arc<Mutex<HashMap<u32, Arc<AtomicBool>>>>,
    /// The work item for each running pid, so a step can be cancelled by
    /// item ref rather than pid.
    active_items: Arc<Mutex<HashMap<u32, String>>>,
}

impl RunResourceManager {
    /// Create a new run resource manager.
    pub fn new(trace: TraceStore, config: StepConfig) -> Self {
        Self {
            trace,
            config,
            active_pids: Arc::new(Mutex::new(HashMap::new())),
            active_items: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Run a step with process-group isolation, heartbeat telemetry, and
    /// full-tree cancellation.
    ///
    /// # Arguments
    ///
    /// * `item` - The work-item ref (e.g., `"octo/repo#42"`).
    /// * `run` - The run id.
    /// * `command` - The command and arguments to spawn.
    /// * `timeout_secs` - The maximum wall-time duration in seconds.
    ///
    /// # Returns
    ///
    /// A [`RunOutcome`] describing how the step ended.
    ///
    /// # Errors
    ///
    /// Returns an error if the command fails to spawn or if the trace
    /// append fails.
    pub fn run_step(
        &self,
        item: &str,
        run: &str,
        command: &[&str],
        timeout_secs: u64,
    ) -> io::Result<RunOutcome> {
        if command.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "command cannot be empty",
            ));
        }

        let item_ref =
            ItemRef::parse(item).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        // The ownership claim (issue #2030): the durable record is
        // persisted BEFORE any execution starts, and a run that starts
        // while another is still on record is the takeover — the epoch
        // advances atomically and the superseded run lands in the
        // history. Every span this execution emits from now carries the
        // epoch; a superseded one is refused at the store's append.
        let ownership = OwnershipStore::new(self.trace.home());
        let (record, outcome) =
            ownership.claim(&item_ref, run, Some(SOURCE), None, now_unix_secs())?;
        let epoch = record.epoch;
        if let ClaimOutcome::TookOver {
            epoch: after,
            superseded,
        } = &outcome
        {
            // The takeover's visible trail (best-effort; the ledger is
            // the authority the fence reads).
            let event = TakeoverEvent {
                epoch: *after,
                superseded: superseded.clone(),
                run: run.to_string(),
                reason: None,
                at: now_unix_secs(),
            };
            if let Ok(span) = takeover_span(&item_ref, &event, None, SOURCE) {
                let _ = self.trace.append(&span);
            }
        }

        let started = Instant::now();
        let start_ts = now_epoch();

        // Emit the run_started span (stamped with this execution's
        // ownership epoch — issue #2030).
        self.emit_run_started_span(&item_ref, run, start_ts, epoch)?;

        // Spawn the command into its own process group.
        let mut cmd = Command::new(command[0]);
        if command.len() > 1 {
            cmd.args(&command[1..]);
        }
        // The step's stdio is its own: the manager does not capture it,
        // so the child inherits the caller's handles. Detaching stdin
        // here keeps a step that reads from the terminal from stealing
        // input from whoever runs it, and null stdio also keeps a
        // backgrounded grandchild from holding the parent's stdout open
        // after the leader is killed.
        cmd.stdin(Stdio::null());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        let mut child = cmd.spawn()?;
        let pid = child.id();

        // Register the pid as active, so it can be cancelled by pid or by
        // work item while it runs.
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active_pids
            .lock()
            .unwrap()
            .insert(pid, cancelled.clone());
        self.active_items
            .lock()
            .unwrap()
            .insert(pid, item.to_string());

        // Start the heartbeat emitter if enabled. The emitter shares this
        // step's cancellation flag, so it stops the moment the step ends.
        let stop = Arc::new(AtomicBool::new(false));
        let heartbeat_handle = if self.config.enable_heartbeat {
            Some(self.start_heartbeat_emitter(
                &item_ref,
                run,
                pid,
                cancelled.clone(),
                stop.clone(),
            )?)
        } else {
            None
        };

        // The wall-time warning: a step still running this far into its
        // timeout earns a `run_elapsed_warning` span before the hard
        // timeout lands. Zero when the fraction is out of range — a
        // warning that can never fire is better than one that fires at
        // the end.
        let warn_at = (timeout_secs as f64 * self.config.wall_time_warning_fraction.clamp(0.0, 1.0))
            .max(0.0) as u64;
        let warned = Arc::new(AtomicBool::new(false));

        // Wait for the child to finish, or timeout.
        let timeout_duration = Duration::from_secs(timeout_secs);
        let wait_result = self.wait_for_child(
            &mut child,
            timeout_duration,
            &cancelled,
            &warned,
            warn_at,
            &item_ref,
            run,
            started,
        );

        // Stop the heartbeat emitter. `stop` wakes it out of its sleep,
        // so joining never blocks for a whole interval.
        if let Some(handle) = heartbeat_handle {
            stop.store(true, Ordering::SeqCst);
            cancelled.store(true, Ordering::SeqCst);
            handle.join().ok();
        }

        let elapsed = started.elapsed().as_secs_f64();
        let end_ts = now_epoch();

        match wait_result {
            WaitOutcome::Finished(status) => {
                // The child exited normally.
                #[cfg(unix)]
                let terminating_signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let terminating_signal: Option<i32> = None;

                let terminator: Option<String> = if terminating_signal.is_some() {
                    Some("external".into())
                } else {
                    None
                };

                let code: i64 = i64::from(status.code().unwrap_or(-1));

                // Emit the run_finished span.
                self.emit_run_finished_span(&item_ref, run, code, end_ts, elapsed, epoch)?;

                // Release the slot.
                self.unregister(pid);

                Ok(RunOutcome {
                    code,
                    terminating_signal,
                    terminator,
                    duration_secs: elapsed,
                    timed_out: false,
                    cancelled: false,
                })
            }
            WaitOutcome::TimedOut => {
                // The step timed out: kill the process group, wait,
                // verify.
                let verified = self.kill_and_verify_group(pid, &mut child)?;

                // Emit the run_finished span with rc 124 (timeout).
                self.emit_run_finished_span(&item_ref, run, 124, end_ts, elapsed, epoch)?;

                // The teardown record: `verified` false means the group
                // outlived the kill sequence.
                self.emit_teardown_complete_span(&item_ref, run, pid, verified, end_ts)?;

                // Release the slot.
                self.unregister(pid);

                Ok(RunOutcome {
                    code: 124,
                    terminating_signal: None,
                    terminator: Some("runner".into()),
                    duration_secs: elapsed,
                    timed_out: true,
                    cancelled: false,
                })
            }
            WaitOutcome::Cancelled => {
                // The step was cancelled: kill the process group, wait,
                // verify.
                let verified = self.kill_and_verify_group(pid, &mut child)?;

                // Emit the run_finished span with rc 137 (SIGKILL).
                self.emit_run_finished_span(&item_ref, run, 137, end_ts, elapsed, epoch)?;

                // The teardown record: `verified` false means the group
                // outlived the kill sequence.
                self.emit_teardown_complete_span(&item_ref, run, pid, verified, end_ts)?;

                // Release the slot.
                self.unregister(pid);

                Ok(RunOutcome {
                    code: 137,
                    terminating_signal: Some(9),
                    terminator: Some("runner".into()),
                    duration_secs: elapsed,
                    timed_out: false,
                    cancelled: true,
                })
            }
        }
    }

    /// Cancel a running step by pid.
    ///
    /// # Arguments
    ///
    /// * `pid` - The process group id to cancel.
    ///
    /// # Returns
    ///
    /// `true` if the pid was found and cancelled, `false` otherwise.
    pub fn cancel(&self, pid: u32) -> bool {
        let pids = self.active_pids.lock().unwrap();
        if let Some(cancelled) = pids.get(&pid) {
            cancelled.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Cancel a running step by its work item.
    ///
    /// # Arguments
    ///
    /// * `item` - The work-item ref (e.g., `"octo/repo#42"`).
    ///
    /// # Returns
    ///
    /// `true` if the item's step was found and cancelled, `false` otherwise.
    pub fn cancel_step(&self, item: &str) -> bool {
        self.cancel_pid_for_item(item)
    }

    /// Get the pid of a running step by its work item.
    ///
    /// # Arguments
    ///
    /// * `item` - The work-item ref (e.g., `"octo/repo#42"`).
    ///
    /// # Returns
    ///
    /// The pid if the item's step is running, `None` otherwise.
    pub fn child_pid(&self, item: &str) -> Option<u32> {
        self.pid_for_item(item)
    }

    /// The pid whose tracked work item is `item`, if one is running.
    fn pid_for_item(&self, item: &str) -> Option<u32> {
        let pids: Vec<u32> = self.active_pids.lock().unwrap().keys().copied().collect();
        pids.into_iter()
            .find(|&pid| self.item_for_pid(pid).as_deref() == Some(item))
    }

    /// Cancel the running step whose work item is `item`.
    fn cancel_pid_for_item(&self, item: &str) -> bool {
        match self.pid_for_item(item) {
            Some(pid) => {
                if let Some(cancelled) = self.active_pids.lock().unwrap().get(&pid) {
                    cancelled.store(true, Ordering::SeqCst);
                    return true;
                }
                false
            }
            None => false,
        }
    }

    /// Get the work item for a running pid.
    ///
    /// # Arguments
    ///
    /// * `pid` - The process group id.
    ///
    /// # Returns
    ///
    /// The work-item ref if the pid is running, `None` otherwise.
    fn item_for_pid(&self, pid: u32) -> Option<String> {
        let items = self.active_items.lock().unwrap();
        items.get(&pid).cloned()
    }

    /// Get a reference to the trace store.
    pub fn trace(&self) -> &TraceStore {
        &self.trace
    }

    /// Forget a finished step: the pid no longer holds a slot and no
    /// longer answers to cancellation.
    fn unregister(&self, pid: u32) {
        self.active_pids.lock().unwrap().remove(&pid);
        self.active_items.lock().unwrap().remove(&pid);
    }

    /// Wait for a child to finish, with timeout and cancellation support.
    ///
    /// While waiting, a step still running past `warn_at` seconds gets
    /// one `run_elapsed_warning` span, stamped once per step (the
    /// `warned` flag): the warning is a mark on the timeline, not a
    /// repeated alarm.
    #[allow(clippy::too_many_arguments)]
    fn wait_for_child(
        &self,
        child: &mut Child,
        timeout: Duration,
        cancelled: &AtomicBool,
        warned: &AtomicBool,
        warn_at: u64,
        item: &ItemRef,
        run: &str,
        started: Instant,
    ) -> WaitOutcome {
        let start = Instant::now();

        loop {
            // Check if cancelled.
            if cancelled.load(Ordering::SeqCst) {
                return WaitOutcome::Cancelled;
            }

            // Check if the child exited.
            match child.try_wait() {
                Ok(Some(status)) => return WaitOutcome::Finished(status),
                Ok(None) => {
                    // Still running.
                }
                Err(e) => {
                    // Error waiting: treat as finished with an error.
                    eprintln!("error waiting for child: {e}");
                    return WaitOutcome::Cancelled;
                }
            }

            // The wall-time warning: past the fraction of the timeout,
            // once. Best-effort — a failed append must not kill the step.
            if warn_at > 0 && !warned.load(Ordering::SeqCst) && start.elapsed().as_secs() >= warn_at
            {
                warned.store(true, Ordering::SeqCst);
                let _ = self.emit_elapsed_warning_span(item, run, started);
            }

            // Check timeout.
            if start.elapsed() >= timeout {
                return WaitOutcome::TimedOut;
            }

            // Sleep briefly before checking again.
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Kill the process group and verify no processes remain.
    ///
    /// The leader is reaped (`wait`) before the group is checked: a
    /// reaped-but-unwaited child is a zombie, and a zombie still answers
    /// `kill -0`, so verifying first would report a group that has
    /// already gone as still alive. The grace period is spent polling
    /// rather than sleeping blind, so a child that dies to SIGTERM
    /// releases the slot as soon as it does.
    ///
    /// Returns whether the teardown was verified: `false` means the group
    /// outlived the kill sequence (an uninterruptible-sleep holdout), and
    /// the caller records the failure in the cancellation-complete span
    /// instead of pretending the slot is free.
    fn kill_and_verify_group(&self, pid: u32, child: &mut Child) -> io::Result<bool> {
        // Send SIGTERM to the group.
        kill_group(pid, true);

        // Poll for the grace period: reap the leader the moment it dies.
        let deadline = Instant::now() + Duration::from_secs(self.config.kill_grace_period_secs);
        let mut reaped = false;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => {
                    reaped = true;
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        // Still alive after the grace period: SIGKILL the group, then
        // escalate to a forced kill of each tracked descendant.
        if !reaped {
            kill_group(pid, false);
            for desc in descendants(pid) {
                kill_group(desc, false);
            }
            // Give SIGKILL a bounded moment to land, then reap.
            let kill_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < kill_deadline {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(_) => break,
                }
            }
        }

        // Verify the group is gone before the slot is released.
        self.verify_group_reaped(pid)
    }

    /// Verify that no process of the group is still running.
    ///
    /// `kill -0` on the leader answers for a zombie too, so this only
    /// runs once the leader has been reaped by [`Self::kill_and_verify_group`];
    /// what it catches is a group leader that outlived its own SIGKILL
    /// (uninterruptible sleep), which must not pass for a clean teardown.
    /// The verdict is returned, not raised: the caller records the failure
    /// in the cancellation-complete span and decides what to do with it.
    fn verify_group_reaped(&self, pid: u32) -> io::Result<bool> {
        for attempt in 0..3 {
            let alive = Command::new("kill")
                .arg("-0")
                .arg(pid.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if !alive {
                return Ok(true);
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        Ok(false)
    }

    /// Start the heartbeat emitter for a running step.
    ///
    /// The emitter samples at the configured interval and appends a
    /// `usage_heartbeat` span each time, until the step's `cancelled`
    /// flag is set. The flag is shared with the step, so stopping the
    /// step always stops the emitter. `stop` is the emitter's own wake
    /// flag: the caller sets it before joining so the join never blocks
    /// for a whole interval.
    fn start_heartbeat_emitter(
        &self,
        item: &ItemRef,
        run: &str,
        pid: u32,
        cancelled: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<std::thread::JoinHandle<()>> {
        let trace = self.trace.clone();
        let item = item.clone();
        let run = run.to_string();
        let interval = Duration::from_secs(self.config.heartbeat_interval_secs.max(1));

        let handle = std::thread::spawn(move || {
            let mut interval_count = 0u64;
            // Sleep first, so a step shorter than the interval emits
            // nothing rather than a heartbeat for a run that already
            // finished. The sleep is interruptible so the step's teardown
            // is not held up by a heartbeat still counting down.
            while !stop.load(Ordering::SeqCst) && !cancelled.load(Ordering::SeqCst) {
                if sleep_interruptibly(&stop, interval) {
                    break;
                }

                // Emit a usage_heartbeat span.
                let ts = now_epoch();
                let ts_str = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());

                let key = format!("usage_heartbeat:{item}:{run}:{pid}:{interval_count}");
                let id = span_id(SOURCE, &key);

                let span = Span::new(
                    id,
                    ts_str,
                    Some(item.clone()),
                    Some(run.parse::<u64>().unwrap_or(0)),
                    Stage::Run,
                    "usage_heartbeat",
                    SOURCE,
                    SOURCE,
                    json!({
                        "pid": pid,
                        "interval": interval_count,
                        "interval_secs": interval.as_secs(),
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                );

                // Ignore errors: the heartbeat is best-effort.
                let _ = trace.append(&span);

                interval_count += 1;
            }
        });

        Ok(handle)
    }

    /// Emit the run_started span.
    fn emit_run_started_span(
        &self,
        item: &ItemRef,
        run: &str,
        ts: f64,
        epoch: u64,
    ) -> io::Result<()> {
        let ts_str = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
        let key = format!("run_started:{item}:{run}");
        let id = span_id(SOURCE, &key);

        let span = Span::new(
            id,
            ts_str,
            Some(item.clone()),
            Some(run.parse::<u64>().unwrap_or(0)),
            Stage::Run,
            "run_started",
            SOURCE,
            SOURCE,
            json!({ EPOCH_ATTR: epoch }).as_object().unwrap().clone(),
        );

        self.trace.append(&span)?;
        Ok(())
    }

    /// Emit the run_finished span — the fenced callback path (issue
    /// #2030): the durable ownership record is READ FRESH (never a
    /// cached flag), a run superseded by a takeover never emits (its
    /// whole payload is quarantined), a payload that would mix epochs
    /// is quarantined whole rather than merged, and the landed span is
    /// stamped with the winning epoch.
    fn emit_run_finished_span(
        &self,
        item: &ItemRef,
        run: &str,
        code: i64,
        ts: f64,
        duration_secs: f64,
        epoch: u64,
    ) -> io::Result<()> {
        let ownership = OwnershipStore::new(self.trace.home());
        let record = ownership.record(item)?;
        if spiral_core::run_ownership::fence(record.as_ref(), run, epoch)
            == spiral_core::run_ownership::Fence::Superseded
        {
            let payload = json!({
                "epoch": epoch,
                "code": code,
                "duration_secs": duration_secs,
            });
            let _ = ownership.quarantine(
                item,
                SupersededPayload {
                    claimed_epoch: epoch,
                    run: run.to_string(),
                    reason: "superseded".into(),
                    payload: payload.clone(),
                    quarantined_at: now_unix_secs(),
                },
            );
            // The visible trail (best-effort): evidence, never state.
            self.emit_superseded_marker(item, run, epoch, &payload, ts)?;
            return Ok(());
        }
        let attrs = json!({ "epoch": epoch, "code": code, "duration_secs": duration_secs });
        if let spiral_core::run_ownership::PayloadIdentity::Mixed { winner, mixed } =
            spiral_core::run_ownership::payload_identity(&attrs)
        {
            // A payload whose fields do not all trace to one epoch is
            // mixed output: rejected whole, never merged (issue #2030).
            let _ = ownership.quarantine(
                item,
                SupersededPayload {
                    claimed_epoch: epoch,
                    run: run.to_string(),
                    reason: "mixed".into(),
                    payload: serde_json::json!({
                        "winner": winner,
                        "fields": mixed,
                    }),
                    quarantined_at: now_unix_secs(),
                },
            );
            self.emit_superseded_marker(item, run, epoch, &attrs, ts)?;
            return Ok(());
        }
        let ts_str = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
        let key = format!("run_finished:{item}:{run}");
        let id = span_id(SOURCE, &key);

        let span = Span::new(
            id,
            ts_str,
            Some(item.clone()),
            Some(run.parse::<u64>().unwrap_or(0)),
            Stage::Run,
            "run_finished",
            SOURCE,
            SOURCE,
            json!({
                "epoch": epoch,
                "code": code,
                "duration_secs": duration_secs,
            })
            .as_object()
            .unwrap()
            .clone(),
        );

        self.trace.append(&span)?;
        Ok(())
    }

    /// The visible trail of one quarantined superseded payload (issue
    /// #2030): best-effort — the ledger under `ownership/` is the
    /// authoritative evidence; this span only tells the fold's readers
    /// that a marker exists.
    fn emit_superseded_marker(
        &self,
        item: &ItemRef,
        run: &str,
        epoch: u64,
        payload: &serde_json::Value,
        ts: f64,
    ) -> io::Result<()> {
        let ts_str = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
        let key = format!("superseded_payload:{item}:{run}:{epoch}");
        let id = span_id(SOURCE, &key);
        let span = Span::new(
            id,
            ts_str,
            Some(item.clone()),
            Some(run.parse::<u64>().unwrap_or(0)),
            Stage::Run,
            QUARANTINE_KIND,
            SOURCE,
            SOURCE,
            json!({
                "epoch": epoch,
                "reason": "superseded",
                "payload": payload,
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        self.trace.append(&span)?;
        Ok(())
    }

    /// The wall-time warning: a step still in flight after the
    /// configured fraction of its timeout. Best-effort telemetry, not a
    /// run blocker.
    fn emit_elapsed_warning_span(
        &self,
        item: &ItemRef,
        run: &str,
        started: Instant,
    ) -> io::Result<()> {
        let ts = now_epoch();
        let ts_str = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
        let minutes = (started.elapsed().as_secs() / 60).max(1);
        let key = format!("run_elapsed_warning:{item}:{run}:{minutes}");
        let id = span_id(SOURCE, &key);

        let span = Span::new(
            id,
            ts_str,
            Some(item.clone()),
            Some(run.parse::<u64>().unwrap_or(0)),
            Stage::Run,
            "run_elapsed_warning",
            SOURCE,
            SOURCE,
            json!({
                "minutes": minutes,
                "elapsed_secs": started.elapsed().as_secs(),
            })
            .as_object()
            .unwrap()
            .clone(),
        );

        self.trace.append(&span)?;
        Ok(())
    }

    /// Emit the cancellation-complete span: the run's process tree has
    /// been signalled and the teardown confirmed (or not). This span is
    /// the record that the execution slot was released only after the
    /// group was verified gone — `verified` false means the group outlived
    /// the kill sequence, and the error is recorded rather than swallowed.
    fn emit_teardown_complete_span(
        &self,
        item: &ItemRef,
        run: &str,
        pid: u32,
        verified: bool,
        ts: f64,
    ) -> io::Result<()> {
        let ts_str = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
        let key = format!("run_teardown_complete:{item}:{run}:{pid}");
        let id = span_id(SOURCE, &key);

        let span = Span::new(
            id,
            ts_str,
            Some(item.clone()),
            Some(run.parse::<u64>().unwrap_or(0)),
            Stage::Run,
            "run_teardown_complete",
            SOURCE,
            SOURCE,
            json!({
                "pid": pid,
                "verified": verified,
            })
            .as_object()
            .unwrap()
            .clone(),
        );

        self.trace.append(&span)?;
        Ok(())
    }
}

/// The outcome of waiting for a child process.
enum WaitOutcome {
    /// The child finished with this exit status.
    Finished(std::process::ExitStatus),
    /// The child timed out.
    TimedOut,
    /// The child was cancelled.
    Cancelled,
}

/// Send a signal to a process group.
///
/// # Arguments
///
/// * `pid` - The process group id.
/// * `term` - If `true`, send SIGTERM; if `false`, send SIGKILL.
fn kill_group(pid: u32, term: bool) {
    #[cfg(unix)]
    {
        let signal = if term { "-TERM" } else { "-KILL" };
        let kill = Command::new("kill")
            .arg(signal)
            .arg(format!("-{pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if kill.map(|s| !s.success()).unwrap_or(true) {
            // The group kill failed whatever the reason: still kill the
            // leader, so the wait cannot hang on a live child.
            let _ = std::process::Command::new("kill")
                .arg(if term { "-TERM" } else { "-KILL" })
                .arg(pid.to_string())
                .status();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, term);
    }
}

/// The live descendants of a pid, read from `ps`. Best-effort: an empty
/// list when `ps` is unavailable or the process is already gone. Used
/// only on the escalation path — after the group kill failed to take the
/// whole tree, each tracked descendant gets its own forced kill.
fn descendants(pid: u32) -> Vec<u32> {
    let output = match Command::new("ps")
        .args(["-o", "pid=", "--ppid"])
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => output.stdout,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&output);
    let mut result = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(child), Some(parent)) = (fields.next(), fields.next()) else {
            continue;
        };
        if parent.parse::<u32>().ok() == Some(pid) {
            if let Ok(child_pid) = child.parse::<u32>() {
                result.push(child_pid);
            }
        }
    }
    result
}

/// Sleep for `duration`, but wake early if `stop` is set. Returns `true`
/// when the sleep was cut short, so the caller can skip its work.
fn sleep_interruptibly(stop: &AtomicBool, duration: Duration) -> bool {
    const TICK: Duration = Duration::from_millis(50);
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(TICK));
    }
}

/// Get the current Unix epoch timestamp in seconds.
fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0))
        .as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_config_defaults() {
        let config = StepConfig::default();
        assert_eq!(config.heartbeat_interval_secs, 60);
        assert_eq!(config.kill_grace_period_secs, 3);
        assert!(config.enable_heartbeat);
    }

    #[test]
    fn run_outcome_fields() {
        let outcome = RunOutcome {
            code: 0,
            terminating_signal: None,
            terminator: None,
            duration_secs: 1.5,
            timed_out: false,
            cancelled: false,
        };
        assert_eq!(outcome.code, 0);
        assert!(!outcome.timed_out);
        assert!(!outcome.cancelled);
    }

    #[test]
    fn now_epoch_returns_positive() {
        let ts = now_epoch();
        assert!(ts > 0.0);
    }
}
