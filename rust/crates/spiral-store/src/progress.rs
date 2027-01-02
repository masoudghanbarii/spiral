//! Main-process progress heartbeat and stall notice state (issue #4420).
//!
//! Liveness ("the process exists") cannot distinguish a quiet period from a
//! wedged main loop. The heartbeat records a monotonic timestamp touched by:
//! - every iteration of the scheduler loop (`touch_loop`),
//! - every span append (`TraceStore::append` -> `touch_loop`), and
//! - every dashboard request handler (`touch`).
//!
//! Two views are kept on the same shared heartbeat:
//! - `last_progress_ms` / `age_ms`: the shared progress timestamp, sampled
//!   by the watchdog thread;
//! - `last_loop_progress_ms` / `loop_age_ms`: main-loop progress only, so a
//!   dashboard request touching the shared timestamp can never mask a
//!   wedged scheduler on the dashboard's own last-progress indicator.
//!
//! The watchdog's own internal stall spans carry `watchdog_record = true`
//! and are excluded from `TraceStore::append`'s touch so recording a stall
//! never fakes forward progress.

use serde::{Deserialize, Serialize};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Monotonic progress clock backed by an `Instant` epoch. Safe to share
/// across threads via `&` (interior mutability through atomics).
#[derive(Debug)]
pub struct ProgressHeartbeat {
    epoch: Instant,
    last_progress_ms: AtomicU64,
    last_loop_progress_ms: AtomicU64,
}

impl ProgressHeartbeat {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            last_progress_ms: AtomicU64::new(0),
            last_loop_progress_ms: AtomicU64::new(0),
        }
    }

    /// Milliseconds since this heartbeat's monotonic epoch.
    pub fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Touch the shared progress timestamp (scheduler, span append and
    /// dashboard request handlers).
    pub fn touch(&self) {
        let now = self.now_ms();
        self.last_progress_ms.store(now, Ordering::Relaxed);
    }

    /// Touch both the shared timestamp and the main-loop progress
    /// timestamp (scheduler iterations and span appends).
    pub fn touch_loop(&self) {
        let now = self.now_ms();
        self.last_progress_ms.store(now, Ordering::Relaxed);
        self.last_loop_progress_ms.store(now, Ordering::Relaxed);
    }

    pub fn last_progress_ms(&self) -> u64 {
        self.last_progress_ms.load(Ordering::Relaxed)
    }

    /// Age of the shared progress timestamp in milliseconds.
    pub fn age_ms(&self) -> u64 {
        self.now_ms().saturating_sub(self.last_progress_ms())
    }

    /// Age of main-loop work progress (scheduler + span appends) in ms.
    pub fn loop_age_ms(&self) -> u64 {
        self.now_ms()
            .saturating_sub(self.last_loop_progress_ms.load(Ordering::Relaxed))
    }
}

impl Default for ProgressHeartbeat {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_HEARTBEAT: OnceLock<Arc<ProgressHeartbeat>> = OnceLock::new();
static LAST_FILE_WRITE_MS: AtomicU64 = AtomicU64::new(0);

/// The process-wide shared progress heartbeat.
pub fn global() -> &'static Arc<ProgressHeartbeat> {
    GLOBAL_HEARTBEAT.get_or_init(|| Arc::new(ProgressHeartbeat::new()))
}

fn epoch_secs_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn progress_file_path() -> std::path::PathBuf {
    crate::trace::spiral_home().join("watchdog_progress.json")
}

/// Persist the global main-loop progress timestamp to a cross-process
/// file (throttled to once per second) so a separate `spiral serve`
/// process can display the daemon's real last-progress age.
///
/// Called only by the main scheduler loop (`spiral run`) — never by the
/// watchdog thread itself — so a wedged main loop stops updating the file.
pub fn persist_global_progress() {
    let now = epoch_secs_now();
    let now_ms = (now * 1000.0) as u64;
    let prev = LAST_FILE_WRITE_MS.load(Ordering::Relaxed);
    if prev != 0 && now_ms < prev.saturating_add(1000) {
        return;
    }
    LAST_FILE_WRITE_MS.store(now_ms, Ordering::Relaxed);
    let path = progress_file_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body = serde_json::json!({
        "ts_epoch": now,
        "pid": std::process::id(),
    });
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, body.to_string()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

/// Age in seconds of the persisted cross-process main-loop progress
/// timestamp (`None` when no daemon has recorded one yet or it is stale
/// beyond a sanity window).
pub fn persisted_progress_age_s() -> Option<f64> {
    let raw = fs::read_to_string(progress_file_path()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let ts = value.get("ts_epoch")?.as_f64()?;
    let age = epoch_secs_now() - ts;
    if age < -5.0 || age > 86_400.0 {
        return None;
    }
    Some(age.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::TraceStore;
    use serde_json::Map;
    use spiral_core::span::{span_id, Span, Stage};

    #[test]
    fn span_append_touches_shared_progress_except_watchdog_records() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "spiral-progress-test-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = TraceStore::open(&dir).unwrap();
        let hb = global();

        // Move last progress far enough back that any touch is observable.
        let old = hb.now_ms().saturating_sub(50_000);
        hb.last_progress_ms.store(old, Ordering::Relaxed);
        hb.last_loop_progress_ms.store(old, Ordering::Relaxed);

        let mut attrs = Map::new();
        attrs.insert("watchdog_record".into(), serde_json::json!(true));
        let mut stall = Span::new(
            span_id("wd", "1"),
            "2027-01-02T00:00:00Z".to_string(),
            None,
            None,
            Stage::Run,
            "stall",
            "watchdog",
            "v",
            attrs,
        );
        // A watchdog stall record never fakes main-process progress.
        store.append(&stall).unwrap();
        assert_eq!(hb.last_progress_ms(), old);
        assert_eq!(hb.loop_age_ms(), hb.now_ms().saturating_sub(old));

        // A normal span append touches both shared and loop timestamps.
        stall.id = span_id("normal", "2");
        stall.kind = "action_done".to_string();
        stall.attrs.remove("watchdog_record");
        store.append(&stall).unwrap();
        assert!(hb.last_progress_ms() > old);
        assert!(hb.loop_age_ms() < 1_000);

        // TraceStore::flush syncs written span files without error.
        store.flush().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}

/// The operator-visible stall notice surfaced by the JSON API and the
/// dashboard banner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StallNotice {
    /// `"warning"` or `"hard"`.
    pub level: String,
    pub age_seconds: f64,
    pub message: String,
    /// RFC 3339 UTC timestamp the notice was raised.
    pub ts: String,
    /// Whether a controlled self-restart is being initiated for it.
    pub restarting: bool,
}

static STALL_NOTICE: OnceLock<Mutex<Option<StallNotice>>> = OnceLock::new();

fn notice_slot() -> &'static Mutex<Option<StallNotice>> {
    STALL_NOTICE.get_or_init(|| Mutex::new(None))
}

pub fn set_stall_notice(notice: StallNotice) {
    if let Ok(mut slot) = notice_slot().lock() {
        *slot = Some(notice);
    }
}

pub fn current_stall_notice() -> Option<StallNotice> {
    notice_slot().lock().ok().and_then(|slot| slot.clone())
}

pub fn clear_stall_notice() {
    if let Ok(mut slot) = notice_slot().lock() {
        *slot = None;
    }
}
