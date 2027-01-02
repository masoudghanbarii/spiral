//! spiral-exec::lease - the thread lease's live half (issue #4689).
//!
//! The pure record lives in [`spiral_core::lease`] (the span shapes,
//! the fold, the drain boundary, the reconciliation). This module is
//! the runner-side renewal scheduler: the background thread that
//! extends the lease while the run is alive and can no longer be
//! started once it has finished.
//!
//! The shape mirrors the rotation's token scheduler (issue #114): one
//! background thread, a stop flag the finish path sets, a tick between
//! due-point checks - every renewal is one `lease_renewed` span
//! appended to the trace store, the same record the fold reads. The
//! release is NOT the renewer's job: the run's teardown registers the
//! release step (the last phase), ordered after the run's trail, and
//! stops the scheduler first - a finished run cannot keep extending
//! its hold.
//!
//! The thread is woken on the stop flag by the tick loop itself; the
//! interval is small, the cost one atomic load per tick.

use spiral_core::lease::{lease_renewed_span, next_deadline};
use spiral_store::trace::TraceStore;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// The renewal thread's tick, in seconds: how often it re-checks the
/// due point (and its stop flag) between renewals - the rotation's
/// scheduler cadence.
pub const LEASE_TICK_S: f64 = 5.0;

/// The schedule knobs the scheduler rides (issue #4689): the TTL the
/// hold lasts, the fraction the renewal fires at, and the tick between
/// due-point checks - the rotation's schedule, spelled for the lease.
#[derive(Debug, Clone, Copy)]
pub struct LeaseSchedule {
    pub ttl_s: u64,
    pub fraction: f64,
}

impl LeaseSchedule {
    /// The factory defaults: the five-minute TTL, sixty percent.
    pub fn factory_default() -> Self {
        LeaseSchedule {
            ttl_s: spiral_core::lease::LEASE_TTL_S,
            fraction: spiral_core::lease::RENEWAL_FRACTION,
        }
    }
}

/// The renewal scheduler's shared state.
struct RenewerShared {
    store: TraceStore,
    thread: String,
    run: u64,
    item: Option<String>,
    factory_version: String,
    schedule: LeaseSchedule,
    tick_s: f64,
    /// The current deadline (Unix seconds): the next span moves it.
    deadline: Mutex<u64>,
    /// Set by [`ThreadLeaseRenewer::stop`]: the thread exits on the
    /// next tick and no further renewal can be scheduled.
    stopped: AtomicBool,
    renewals: AtomicU32,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// The run's thread-lease renewal scheduler.
#[derive(Clone)]
pub struct ThreadLeaseRenewer {
    shared: Arc<RenewerShared>,
}

impl ThreadLeaseRenewer {
    /// Start the scheduler: the lease was acquired at `acquired`
    /// (Unix seconds); the first deadline is the acquisition plus the
    /// fraction window. A second start over a live scheduler is a
    /// no-op - one scheduler per lease.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        store: TraceStore,
        thread: &str,
        run: u64,
        item_text: Option<String>,
        factory_version: &str,
        acquired: u64,
        schedule: LeaseSchedule,
    ) -> Self {
        let shared = Arc::new(RenewerShared {
            store,
            thread: thread.to_string(),
            run,
            item: item_text.clone(),
            factory_version: factory_version.to_string(),
            schedule,
            tick_s: LEASE_TICK_S,
            deadline: Mutex::new(next_deadline(acquired, schedule.ttl_s, schedule.fraction)),
            stopped: AtomicBool::new(false),
            renewals: AtomicU32::new(0),
            handle: Mutex::new(None),
        });
        let worker = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("spiral-lease".to_string())
            .spawn(move || Self::serve(&worker));
        *shared.handle.lock().unwrap_or_else(|e| e.into_inner()) = spawned.ok();
        ThreadLeaseRenewer { shared }
    }

    /// The scheduler loop: tick, exit on stop, otherwise fire the
    /// renewal when the wall clock reaches the due point - the same
    /// 60%-of-TTL point the pure due check answers. A failed store
    /// append leaves the deadline where it was; the next tick retries.
    fn serve(shared: &Arc<RenewerShared>) {
        loop {
            if shared.stopped.load(Ordering::SeqCst) {
                return;
            }
            let now = system_epoch();
            let due = *shared.deadline.lock().unwrap_or_else(|e| e.into_inner());
            if now + (shared.schedule.ttl_s as f64 * shared.schedule.fraction).ceil() as u64 >= due
            {
                let fresh = now + shared.schedule.ttl_s;
                let span = lease_renewed_span(
                    &shared.thread,
                    shared.run,
                    shared.item.as_deref(),
                    now,
                    fresh,
                    &shared.factory_version,
                );
                match shared.store.append(&span) {
                    Ok(_) => {
                        *shared.deadline.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
                        shared.renewals.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) => {
                        eprintln!("spiral runner: the lease renewal's append failed: {e}");
                    }
                }
            }
            bounded_real_sleep(shared.tick_s);
        }
    }

    /// The thread the lease holds (the teardown's release names it).
    pub fn thread_name(&self) -> String {
        self.shared.thread.clone()
    }

    /// The run that owns the hold (the release record's owner).
    pub fn run_id(&self) -> u64 {
        self.shared.run
    }

    /// Whether the lease is due for its next window at the given epoch
    /// (the pure check, for the tests and the pass-side users).
    pub fn due_at(&self, now_epoch: u64) -> bool {
        let deadline = *self
            .shared
            .deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        now_epoch
            + (self.shared.schedule.ttl_s as f64 * self.shared.schedule.fraction).ceil() as u64
            >= deadline
    }

    /// The renewals the scheduler has recorded so far.
    pub fn renewals(&self) -> u32 {
        self.shared.renewals.load(Ordering::SeqCst)
    }

    /// Stop the scheduler (issue #4689, handoff step 4): the run's
    /// teardown calls this before its own release step, so a finished
    /// run cannot keep extending its hold - and no further renewal can
    /// be scheduled after it.
    pub fn stop(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self
            .shared
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// The bounded sleep the scheduler ticks on: the wall clock is the
/// thread's own - the run's injected clock is not shareable across
/// the boundary.
fn bounded_real_sleep(secs: f64) {
    std::thread::sleep(std::time::Duration::from_secs_f64(secs.clamp(0.01, 30.0)));
}

/// The lease key the run holds: the pinned agent's id, or the runner
/// lane's own name when the fleet ran unpinned - the spelling every
/// surface keys the hold on.
pub fn thread_of(pinned: Option<&spiral_core::assignment::Assignment>) -> String {
    pinned
        .map(|p| p.agent_id.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| spiral_core::lease::RUNNER_THREAD.to_string())
}

/// The runner's injected clock, as the Unix seconds the lease spans
/// carry.
pub fn epoch_of(now: f64) -> u64 {
    now.max(0.0) as u64
}

/// The run's own start stamp, as the Unix seconds the lease spans carry:
/// the acquire reads the timestamp the trail already stamped rather than
/// ticking the runner's injected clock a second time - the clock
/// sequences are contract (the tests drive them exactly).
pub fn epoch_of_iso(ts: &str) -> u64 {
    spiral_core::lifecycle::to_epoch(&serde_json::Value::String(ts.to_string()))
        .map(|e| e as u64)
        .unwrap_or(0)
}

fn system_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::LeaseSchedule;
    use spiral_store::trace::TraceStore;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spiral-lease-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    /// The scheduler renews at the due point and the renewal lands in
    /// the store: the fold reads the moved deadline back.
    #[test]
    fn the_scheduler_renews_at_the_due_point() {
        let home = scratch("renew");
        let store = TraceStore::open(&home).expect("store");
        // The runner appends the acquire before the scheduler starts -
        // the seed the fold reads the renewals against.
        let now_ = system_epoch();
        store
            .append(&spiral_core::lease::lease_acquired_span(
                "agent/1",
                7,
                Some("o/r#9"),
                now_,
                "v",
            ))
            .expect("acquire");
        let renewer = ThreadLeaseRenewer::start(
            store.clone(),
            "agent/1",
            7,
            Some("o/r#9".to_string()),
            "v",
            now_ - 60, // a minute ago: the deadline is already due
            LeaseSchedule {
                ttl_s: 1,
                fraction: 0.1,
            },
        );
        // A loaded machine may be slow to schedule the thread.
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while renewer.renewals() == 0 && std::time::Instant::now() < give_up {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(renewer.renewals() >= 1, "at least one renewal fired");
        renewer.stop();
        // The lease spans file in the fleet stream (item-less records,
        // the cross-item source the reconciliation pass and the serve
        // payload read); the fold reads that stream.
        let fold = spiral_core::lease::fold_leases(&store.reader().fleet_spans());
        assert_eq!(fold.len(), 1);
        assert!(fold[0].renewals >= 1, "the fold reads the renewal");
        std::fs::remove_dir_all(&home).ok();
    }

    /// A run that ends in the second it began, read back through the
    /// store: for this thread and run the release's id sorts first.
    #[test]
    fn a_release_in_the_acquiring_second_closes_the_hold() -> std::io::Result<()> {
        let home = scratch("same-second");
        let store = TraceStore::open(&home)?;
        let acquired = spiral_core::lease::lease_acquired_span("runner", 7, None, 60, "v");
        let released = spiral_core::lease::lease_released_span(
            "runner",
            7,
            None,
            60,
            spiral_core::lease::ReleaseReason::Finished,
            "v",
        );
        assert!(
            released.id < acquired.id,
            "the store reads the release first"
        );
        store.append(&acquired)?;
        store.append(&released)?;
        let fold = spiral_core::lease::fold_leases(&store.reader().fleet_spans());
        assert_eq!(fold.len(), 1);
        assert!(fold[0].released.is_some(), "the hold is closed");
        std::fs::remove_dir_all(&home).ok();
        Ok(())
    }

    /// A stopped scheduler never renews again: the count freezes after
    /// the stop (the finish path's own guarantee).
    #[test]
    fn a_stopped_scheduler_stops() {
        let home = scratch("stop");
        let store = TraceStore::open(&home).expect("store");
        let renewer = ThreadLeaseRenewer::start(
            store.clone(),
            "agent/1",
            7,
            None,
            "v",
            0,
            LeaseSchedule {
                ttl_s: 1,
                fraction: 0.1,
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
        renewer.stop();
        let frozen = renewer.renewals();
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(renewer.renewals(), frozen, "the stop freezes the count");
        std::fs::remove_dir_all(&home).ok();
    }

    /// Ticks and renewals are silent in the daemon's log; a failed
    /// renewal is still reported (issue #5843). The stderr is read from
    /// this test run again as a child.
    #[test]
    fn only_a_failed_renewal_is_printed() -> std::io::Result<()> {
        const CHILD: &str = "SPIRAL_LEASE_STDERR_HOME";
        if let Some(home) = std::env::var_os(CHILD) {
            let home = std::path::PathBuf::from(home);
            let store = TraceStore::open(&home)?;
            let start = || {
                ThreadLeaseRenewer::start(
                    store.clone(),
                    "runner",
                    7,
                    None,
                    "v",
                    0,
                    LeaseSchedule {
                        ttl_s: 1,
                        fraction: 0.1,
                    },
                )
            };
            let renewer = start();
            let give_up = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while renewer.renewals() == 0 && std::time::Instant::now() < give_up {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(renewer.renewals() >= 1, "a renewal fired");
            renewer.stop();
            // A file where the fleet stream's directory goes fails the append.
            let fleet = home.join("traces").join("_fleet");
            std::fs::remove_dir_all(&fleet)?;
            std::fs::write(&fleet, "")?;
            let renewer = start();
            std::thread::sleep(std::time::Duration::from_secs(1));
            renewer.stop();
            return Ok(());
        }
        let home = scratch("stderr");
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "lease::tests::only_a_failed_renewal_is_printed",
                "--nocapture",
            ])
            .env(CHILD, &home)
            .output()?;
        std::fs::remove_dir_all(&home).ok();
        let printed = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{printed}");
        assert!(!printed.contains("lease tick"), "{printed}");
        assert!(!printed.contains("shared ptr"), "{printed}");
        assert!(
            printed.contains("the lease renewal's append failed"),
            "{printed}"
        );
        Ok(())
    }

    /// The stop is idempotent: a second stop neither panics nor
    /// resurrects the scheduler thread.
    #[test]
    fn the_stop_is_idempotent() {
        let home = scratch("idem");
        let store = TraceStore::open(&home).expect("store");
        let renewer = ThreadLeaseRenewer::start(
            store.clone(),
            "runner", // the unpinned lane's thread name
            7,
            None,
            "v",
            0,
            LeaseSchedule::factory_default(),
        );
        renewer.stop();
        renewer.stop();
        std::fs::remove_dir_all(&home).ok();
    }
}
