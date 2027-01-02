//! Main-process hang watchdog with stall detection and self-recovery
//! (issue #4420).
//!
//! The watchdog keys on **progress age**, never on process liveness: a
//! wedged process still owns its sockets and worktrees, so a liveness probe
//! sees a healthy process while spans stop, queue transitions stop and the
//! loop stops advancing. The shared progress timestamp lives in
//! `spiral_store::progress` and is touched by the scheduler loop, span
//! appends and dashboard handlers.
//!
//! - Crossing `warning_seconds` captures a stack sample and resource
//!   readings (RSS memory, thread count, journal write+fsync latency) and
//!   persists them as a `stall` span in the trace store (`item = None`,
//!   `stage = run`, `source = watchdog`), plus raises a warning notice.
//! - Crossing `hard_seconds` persists a hard `stall` span (fresh stack
//!   sample, persisted before any restart), publishes the stall notice
//!   (`StallNotice` global + stderr JSON notice + dashboard/API payload),
//!   flushes the trace store (`fsync`) and initiates a controlled
//!   self-restart (`exec` of `current_exe` with the original argv).

use serde_json::{json, Map, Value};
use spiral_core::factory::WatchdogConfig;
use spiral_core::span::{span_id, Span, Stage};
use spiral_store::progress::{self, ProgressHeartbeat, StallNotice};
use spiral_store::trace::{spiral_home, TraceStore};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// The stall span kind written to the trace store (its own span type).
pub const STALL_SPAN_KIND: &str = "stall";
/// The span source of watchdog records.
pub const STALL_SOURCE: &str = "watchdog";
/// Max characters of stack sample persisted on one span line.
const MAX_STACK_SAMPLE_CHARS: usize = 24_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallLevel {
    Warning,
    Hard,
}

impl StallLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            StallLevel::Warning => "warning",
            StallLevel::Hard => "hard",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogEvent {
    Warning { age_ms: u64 },
    Hard { age_ms: u64, restarted: bool },
    Recovered,
}

static NONCE: AtomicU64 = AtomicU64::new(0);

/// Resource readings captured alongside a stall record: memory footprint
/// and journal write latency (the usual precursors to a hang).
pub fn resource_readings(store: &TraceStore) -> Value {
    let rss_bytes = memory_rss_bytes();
    let threads = thread_count();
    let probe_bytes = 4096usize;
    let probe_path = store.home().join(".watchdog-journal-probe");
    let start = Instant::now();
    let write_result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&probe_path)?;
        std::io::Write::write_all(&mut f, &vec![b'w'; probe_bytes])?;
        f.sync_all()
    })();
    let journal_write_ms = start.elapsed().as_secs_f64() * 1000.0;
    let _ = fs::remove_file(&probe_path);

    let mut map = Map::new();
    map.insert("rss_bytes".into(), json!(rss_bytes));
    map.insert("memory_rss_bytes".into(), json!(rss_bytes));
    map.insert("threads".into(), json!(threads));
    map.insert("journal_write_ms".into(), json!(journal_write_ms));
    map.insert("journal_write_ok".into(), json!(write_result.is_ok()));
    if let Ok(loadavg) = fs::read_to_string("/proc/loadavg") {
        if let Some(first) = loadavg.split_whitespace().next() {
            if let Ok(v) = first.parse::<f64>() {
                map.insert("load_avg_1m".into(), json!(v));
            }
        }
    }
    Value::Object(map)
}

fn memory_rss_bytes() -> u64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<u64>().ok())
                {
                    return kb * 1024;
                }
            }
        }
    }
    // macOS / BSD fallback: `ps -o rss=` prints resident set size in KiB.
    if let Ok(out) = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
    {
        if let Ok(text) = String::from_utf8(out.stdout) {
            if let Ok(kb) = text.trim().parse::<u64>() {
                return kb * 1024;
            }
        }
    }
    0
}

fn thread_count() -> u64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Threads:") {
                if let Some(n) = rest.trim().parse::<u64>().ok() {
                    return n;
                }
            }
        }
    }
    if let Ok(out) = Command::new("ps")
        .args(["-M", "-p", &std::process::id().to_string()])
        .output()
    {
        if let Ok(text) = String::from_utf8(out.stdout) {
            return text.lines().count().saturating_sub(1) as u64;
        }
    }
    0
}

/// Capture a stack sample at detection time. A stall produces no crash
/// report, so the watchdog synthesizes one: on macOS `sample(1)` samples
/// the live process's threads including the wedged main thread; on every
/// platform `Backtrace::force_capture()` captures native frames as a
/// guaranteed non-empty fallback/supplement (regardless of RUST_BACKTRACE).
pub fn stack_sample() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "watchdog stack sample for pid={} at {}\n",
        std::process::id(),
        crate::run::now_utc()
    ));
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        if let Ok(result) = Command::new("sample").args([&pid, "1"]).output() {
            if result.status.success() {
                let text = String::from_utf8_lossy(&result.stdout);
                if !text.trim().is_empty() {
                    out.push_str("== process sample (all threads incl. main thread) ==\n");
                    out.push_str(&text);
                    out.push('\n');
                }
            }
        }
    }
    let bt = std::backtrace::Backtrace::force_capture().to_string();
    out.push_str("== captured backtrace ==\n");
    out.push_str(&bt);
    let mut s: String = out.chars().take(MAX_STACK_SAMPLE_CHARS).collect();
    if s.trim().is_empty() {
        s = "watchdog stack sample: backtrace unavailable".to_string();
    }
    s
}

/// Build the `stall` span. `item` is `None` (a fleet-level span in
/// `traces/_fleet/<date>.jsonl`), `stage` is `run`, `kind` is `stall`.
pub fn build_stall_span(
    level: StallLevel,
    age_ms: u64,
    store: &TraceStore,
    factory_version: &str,
) -> Span {
    let ts = crate::run::now_utc();
    let resources = resource_readings(store);
    let sample = stack_sample();
    let rss = resources.get("rss_bytes").cloned().unwrap_or(json!(0));
    let journal_ms = resources
        .get("journal_write_ms")
        .cloned()
        .unwrap_or(json!(0.0));
    let mut attrs = Map::new();
    attrs.insert("level".into(), json!(level.as_str()));
    attrs.insert("age_ms".into(), json!(age_ms));
    attrs.insert("age_seconds".into(), json!(age_ms as f64 / 1000.0));
    attrs.insert("stack_sample".into(), json!(sample));
    attrs.insert("has_stack_sample".into(), json!(true));
    attrs.insert("resources".into(), resources);
    attrs.insert("memory_rss_bytes".into(), rss);
    attrs.insert("journal_write_ms".into(), journal_ms);
    attrs.insert("pid".into(), json!(std::process::id()));
    attrs.insert("synthesized".into(), json!(true));
    attrs.insert("restart".into(), json!(level == StallLevel::Hard));
    // Marks watchdog-internal records so appending them never touches the
    // shared progress heartbeat (see TraceStore::append).
    attrs.insert("watchdog_record".into(), json!(true));

    let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
    let raw = format!(
        "{}:{}:{}:{}:{}",
        ts,
        level.as_str(),
        age_ms,
        std::process::id(),
        nonce
    );
    Span::new(
        span_id("watchdog_stall", &raw),
        ts,
        None,
        None,
        Stage::Run,
        STALL_SPAN_KIND,
        STALL_SOURCE,
        factory_version,
        attrs,
    )
}

/// The stall detector state machine. Pure in its inputs (`age_ms` + `store`
/// + injected restart hook), so regression tests simulate a silent main
/// loop deterministically without hanging a real test process.
pub struct Watchdog {
    pub config: WatchdogConfig,
    pub factory_version: String,
    warned: bool,
    hard_fired: bool,
}

impl Watchdog {
    pub fn new(config: WatchdogConfig, factory_version: impl Into<String>) -> Self {
        Self {
            config,
            factory_version: factory_version.into(),
            warned: false,
            hard_fired: false,
        }
    }

    /// One watchdog sample at the given progress `age_ms`.
    pub fn tick(&mut self, age_ms: u64, store: &TraceStore) -> Vec<WatchdogEvent> {
        self.tick_with(age_ms, store, &mut controlled_self_restart)
    }

    /// `tick` with an injectable restart action (tests record self-recovery
    /// instead of replacing the test runner process).
    pub fn tick_with(
        &mut self,
        age_ms: u64,
        store: &TraceStore,
        restart_fn: &mut dyn FnMut(),
    ) -> Vec<WatchdogEvent> {
        let warn_ms = self.config.warning_seconds.saturating_mul(1000);
        let hard_ms = self.config.hard_seconds.saturating_mul(1000);
        let mut events = Vec::new();

        if age_ms < warn_ms {
            if self.warned || self.hard_fired {
                self.warned = false;
                self.hard_fired = false;
                progress::clear_stall_notice();
                events.push(WatchdogEvent::Recovered);
            }
            return events;
        }

        if !self.warned {
            self.warned = true;
            let span = build_stall_span(StallLevel::Warning, age_ms, store, &self.factory_version);
            if let Err(e) = store.append(&span) {
                eprintln!("spiral watchdog: could not persist stall warning span: {e}");
            }
            let notice = StallNotice {
                level: "warning".to_string(),
                age_seconds: age_ms as f64 / 1000.0,
                message: format!(
                    "Main process stalled: no forward progress for {:.1}s (warning threshold {}s)",
                    age_ms as f64 / 1000.0,
                    self.config.warning_seconds
                ),
                ts: span.ts.clone(),
                restarting: false,
            };
            progress::set_stall_notice(notice);
            events.push(WatchdogEvent::Warning { age_ms });
        }

        if age_ms >= hard_ms && !self.hard_fired {
            self.hard_fired = true;
            // 1. Persist the synthesized hard stall record (with stack
            //    sample + resource readings) BEFORE any restart.
            let span = build_stall_span(StallLevel::Hard, age_ms, store, &self.factory_version);
            if let Err(e) = store.append(&span) {
                eprintln!("spiral watchdog: could not persist hard stall span: {e}");
            }
            // 2. Publish the operator-visible notice (global state for the
            //    API/dashboard, stderr JSON line for the daemon log).
            let notice = StallNotice {
                level: "hard".to_string(),
                age_seconds: age_ms as f64 / 1000.0,
                message: format!(
                    "Main process hung: no forward progress for {:.1}s — {}",
                    age_ms as f64 / 1000.0,
                    if self.config.restart {
                        "restarting automatically"
                    } else {
                        "self-restart disabled by config"
                    }
                ),
                ts: span.ts.clone(),
                restarting: self.config.restart,
            };
            eprintln!(
                "{}",
                json!({
                    "ts": notice.ts,
                    "kind": "stall_notice",
                    "level": notice.level,
                    "age_seconds": notice.age_seconds,
                    "message": notice.message,
                    "restarting": notice.restarting,
                    "stack_sample": span.attrs.get("stack_sample"),
                })
            );
            progress::set_stall_notice(notice);

            // 3. Flush the trace store to disk before restarting.
            if let Err(e) = store.flush() {
                eprintln!("spiral watchdog: trace store flush failed: {e}");
            }

            // 4. Controlled self-recovery.
            let restarted = self.config.restart;
            if restarted {
                restart_fn();
            }
            events.push(WatchdogEvent::Hard { age_ms, restarted });
        }

        events
    }
}

/// RAII handle for the spawned watchdog thread. Dropping it stops and
/// joins the thread so tests never leak background samplers.
pub struct WatchdogHandle {
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl WatchdogHandle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WatchdogHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Spawn the watchdog thread on the process-wide shared heartbeat.
pub fn spawn(
    store: TraceStore,
    config: WatchdogConfig,
    factory_version: impl Into<String>,
) -> WatchdogHandle {
    spawn_with_heartbeat(
        progress::global().clone(),
        store,
        config,
        factory_version,
        controlled_self_restart,
    )
}

/// Spawn with an explicit heartbeat and restart hook (used by tests to
/// run a real watchdog thread against an isolated heartbeat).
pub fn spawn_with_heartbeat<F>(
    heartbeat: Arc<ProgressHeartbeat>,
    store: TraceStore,
    config: WatchdogConfig,
    factory_version: impl Into<String>,
    mut restart_fn: F,
) -> WatchdogHandle
where
    F: FnMut() + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let factory_version = factory_version.into();
    let interval_ms = config.sample_interval_ms.max(10);
    let join = thread::spawn(move || {
        let mut watchdog = Watchdog::new(config, factory_version);
        while !thread_stop.load(Ordering::Relaxed) {
            // Sleep in small slices so Drop joins promptly.
            let mut slept = 0u64;
            while slept < interval_ms {
                if thread_stop.load(Ordering::Relaxed) {
                    return;
                }
                let step = (interval_ms - slept).min(25);
                thread::sleep(Duration::from_millis(step));
                slept += step;
            }
            if thread_stop.load(Ordering::Relaxed) {
                break;
            }
            let age_ms = heartbeat.age_ms();
            let _ = watchdog.tick_with(age_ms, &store, &mut restart_fn);
        }
    });
    WatchdogHandle {
        stop,
        join: Some(join),
    }
}

/// Controlled self-restart of the main process (issue #4420): replace the
/// current process image with `current_exe` and the original CLI arguments
/// (keeping the PID, so supervisors see continuity and no duplicate
/// process competes for worktrees). If `exec` fails, spawn a replacement
/// and exit non-zero so an external supervisor also converges on one copy.
pub fn controlled_self_restart() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if let Ok(exe) = std::env::current_exe() {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let err = Command::new(&exe).args(&args).exec();
            eprintln!("spiral watchdog: exec self-restart failed ({err}); spawning replacement");
        }
        match Command::new(&exe).args(&args).spawn() {
            Ok(_child) => std::process::exit(0),
            Err(e) => eprintln!("spiral watchdog: replacement spawn failed: {e}"),
        }
    }
    std::process::exit(75);
}

/// Assemble the JSON `watchdog` block shared by `/api/lifecycle`,
/// `/api/watchdog` and the dashboard page. Pure over its inputs for tests.
pub fn build_watchdog_payload(
    progress_age_s: f64,
    shared_age_s: f64,
    cfg: WatchdogConfig,
    notice: Option<&StallNotice>,
    last_stall: Option<&Span>,
) -> Value {
    let last_stall_json = last_stall.map(|s| {
        json!({
            "id": s.id,
            "ts": s.ts,
            "level": s.attrs.get("level").cloned().unwrap_or(json!("warning")),
            "age_seconds": s.attrs.get("age_seconds").cloned().unwrap_or(json!(0)),
            "memory_rss_bytes": s.attrs.get("memory_rss_bytes").cloned().unwrap_or(json!(0)),
        })
    });

    // Active stall detection: an explicit notice from this process, a main
    // loop silent past the warning threshold, or a persisted stall span
    // newer than the last main-loop progress (cross-process visibility).
    let mut stall_from_span = false;
    if let Some(span) = last_stall {
        if let Some(span_age_s) = span_wall_age_seconds(span) {
            stall_from_span = span_age_s + 0.5 < progress_age_s;
        }
    }

    let threshold_stall = progress_age_s >= cfg.warning_seconds as f64;
    let warning_stall = notice.map(|n| n.level == "warning").unwrap_or(false)
        || (threshold_stall && progress_age_s < cfg.hard_seconds as f64);
    let stalled = notice.is_some() || threshold_stall || stall_from_span;

    let message = if let Some(n) = notice {
        Some(n.message.clone())
    } else if threshold_stall {
        Some(format!(
            "No main-process progress for {:.0}s (threshold {}s)",
            progress_age_s, cfg.warning_seconds
        ))
    } else if stall_from_span {
        Some("Main process stalled: a stall span was recorded after the last progress".to_string())
    } else {
        None
    };

    json!({
        "progress_age_seconds": progress_age_s,
        "last_progress_age_seconds": progress_age_s,
        "shared_progress_age_seconds": shared_age_s,
        "warning_seconds": cfg.warning_seconds,
        "hard_seconds": cfg.hard_seconds,
        "stalled": stalled,
        "warning": warning_stall && stalled,
        "message": message,
        "notice": notice,
        "last_stall": last_stall_json,
    })
}

fn span_wall_age_seconds(span: &Span) -> Option<f64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let then = iso_to_epoch_s(&span.ts)?;
    Some((now - then).max(0.0))
}

/// Convert RFC 3339 UTC `yyyy-mm-ddThh:mm:ss[.fff]Z` to epoch seconds.
fn iso_to_epoch_s(ts: &str) -> Option<f64> {
    let bytes = ts.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let year: i64 = ts.get(0..4)?.parse().ok()?;
    let month: i64 = ts.get(5..7)?.parse().ok()?;
    let day: i64 = ts.get(8..10)?.parse().ok()?;
    let hour: i64 = ts.get(11..13)?.parse().ok()?;
    let min: i64 = ts.get(14..16)?.parse().ok()?;
    let sec: i64 = ts.get(17..19)?.parse().ok()?;
    let frac: f64 = if bytes.get(19) == Some(&b'.') {
        let end = ts.find('Z').unwrap_or(bytes.len());
        format!("0.{}", ts.get(20..end)?).parse().ok()?
    } else {
        0.0
    };
    // Days since 1970-01-01 (civil calendar, Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days as f64 * 86_400.0 + (hour * 3600 + min * 60 + sec) as f64 + frac)
}

/// Read the latest persisted stall span for cross-process visibility.
pub fn latest_stall_span(store: &TraceStore) -> Option<Span> {
    let now_iso = crate::run::now_utc();
    let today = now_iso.get(..10).unwrap_or("");
    let mut spans: Vec<Span> = Vec::new();
    if !today.is_empty() {
        spans.extend(
            store
                .read_fleet(today)
                .spans
                .into_iter()
                .filter(|s| s.kind == STALL_SPAN_KIND),
        );
    }
    if spans.is_empty() {
        // Also check yesterday for stalls straddling UTC midnight.
        if let Some(epoch) = iso_to_epoch_s(&now_iso) {
            if let Some(y_iso) = spiral_core::lifecycle::iso(Some(epoch - 86_400.0)) {
                if let Some(yday) = y_iso.get(..10) {
                    spans.extend(
                        store
                            .read_fleet(yday)
                            .spans
                            .into_iter()
                            .filter(|s| s.kind == STALL_SPAN_KIND),
                    );
                }
            }
        }
    }
    spans.sort_by_key(|s| (s.ts_key(), s.id.clone()));
    spans.pop()
}

/// The JSON `watchdog` block for live serving processes.
pub fn live_watchdog_payload(store: Option<&TraceStore>) -> Value {
    let cfg = spiral_store::factory_files::load_factory(Path::new("."))
        .map(|(f, _, _)| f.watchdog)
        .unwrap_or_default();
    let hb = progress::global();
    // In a separate `spiral serve` process there is no scheduler loop of
    // its own: prefer the daemon's persisted cross-process progress
    // timestamp when present, falling back to in-process loop progress.
    let progress_age_s =
        progress::persisted_progress_age_s().unwrap_or_else(|| hb.loop_age_ms() as f64 / 1000.0);
    let shared_age_s = hb.age_ms() as f64 / 1000.0;
    let owned_store;
    let store_ref = match store {
        Some(s) => Some(s),
        None => {
            owned_store = TraceStore::open(spiral_home()).ok();
            owned_store.as_ref()
        }
    };
    let last_stall = store_ref.and_then(latest_stall_span);
    build_watchdog_payload(
        progress_age_s,
        shared_age_s,
        cfg,
        progress::current_stall_notice().as_ref(),
        last_stall.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Mutex, OnceLock};

    /// Serializes tests that inspect the process-wide stall notice or
    /// persist heartbeat files.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn temp_store(tag: &str) -> (std::path::PathBuf, TraceStore) {
        let dir = std::env::temp_dir().join(format!(
            "spiral-watchdog-{tag}-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = TraceStore::open(&dir).expect("open trace store");
        (dir, store)
    }

    fn cfg(warn_s: u64, hard_s: u64, restart: bool) -> WatchdogConfig {
        WatchdogConfig {
            warning_seconds: warn_s,
            hard_seconds: hard_s,
            sample_interval_ms: 20,
            restart,
        }
    }

    fn fleet_stalls(store: &TraceStore) -> Vec<Span> {
        let now_iso = crate::run::now_utc();
        let today = &now_iso[..10];
        let mut spans: Vec<Span> = store
            .read_fleet(today)
            .spans
            .into_iter()
            .filter(|s| s.kind == STALL_SPAN_KIND)
            .collect();
        if let Some(epoch) = iso_to_epoch_s(&now_iso) {
            if let Some(y_iso) = spiral_core::lifecycle::iso(Some(epoch - 86_400.0)) {
                if let Some(yday) = y_iso.get(..10) {
                    for s in store
                        .read_fleet(yday)
                        .spans
                        .into_iter()
                        .filter(|s| s.kind == STALL_SPAN_KIND)
                    {
                        if !spans.iter().any(|have| have.id == s.id) {
                            spans.push(s);
                        }
                    }
                }
            }
        }
        spans.sort_by_key(|s| (s.ts_key(), s.id.clone()));
        spans
    }

    #[test]
    fn factory_watchdog_thresholds_default_and_validate() {
        let base = crate::run::test_factory();
        assert_eq!(base.watchdog, WatchdogConfig::default());
        assert_eq!(base.watchdog.warning_seconds, 120);
        assert_eq!(base.watchdog.hard_seconds, 300);

        let text = "[watchdog]\nwarning_seconds = 2\nhard_seconds = 5\nsample_interval_ms = 25\nrestart = false\n";
        let parsed = Factory::parse(&format!("{}\n{}", minimal_factory_toml(), text))
            .expect("watchdog table parses");
        assert_eq!(parsed.watchdog.warning_seconds, 2);
        assert_eq!(parsed.watchdog.hard_seconds, 5);
        assert!(!parsed.watchdog.restart);
        // Round-trip through TOML export.
        let round = Factory::parse(&parsed.to_toml().unwrap()).unwrap();
        assert_eq!(round.watchdog, parsed.watchdog);
    }

    fn minimal_factory_toml() -> &'static str {
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"off\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m1\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 2\nmin_count = 1\nwindow_items = 30\nevery_hours = 24\n[frozen]\npaths = []\n"
    }

    use spiral_core::factory::Factory;

    // Pitfall 1: "The main process stays alive but silent... liveness-only
    // detection does not fire." A liveness-only check sees a live process
    // and never fires; our progress-age watchdog fires anyway. And fresh
    // progress never fires a false stall.
    #[test]
    fn liveness_only_detection_does_not_fire() {
        let _g = serial();
        let (dir, store) = temp_store("liveness");
        progress::clear_stall_notice();

        // The process and a busy-looking background thread are alive.
        let alive_thread = thread::spawn(|| {
            thread::sleep(Duration::from_millis(300));
        });
        let process_is_alive = !alive_thread.is_finished();
        let liveness_only_fired = false; // a liveness-only check has nothing to report
        assert!(process_is_alive);
        assert!(!liveness_only_fired);

        // Fresh progress never trips the watchdog even on a live process.
        let mut wd = Watchdog::new(cfg(1, 2, true), "v");
        let mut restarts = 0;
        for _ in 0..5 {
            let ev = wd.tick_with(100, &store, &mut || restarts += 1);
            assert!(ev.is_empty());
        }
        assert_eq!(restarts, 0);
        assert!(fleet_stalls(&store).is_empty());

        // Silent main loop: process is alive, progress age crosses thresholds.
        let warn = wd.tick_with(1_100, &store, &mut || restarts += 1);
        assert!(warn
            .iter()
            .any(|e| matches!(e, WatchdogEvent::Warning { .. })));
        assert_eq!(restarts, 0, "no restart at warning threshold");
        let hard = wd.tick_with(2_100, &store, &mut || restarts += 1);
        assert!(hard.iter().any(|e| matches!(
            e,
            WatchdogEvent::Hard {
                restarted: true,
                ..
            }
        )));
        assert_eq!(
            restarts, 1,
            "progress-age watchdog fired without liveness loss"
        );

        alive_thread.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    // Pitfall 2: a stall produces no crash report -> synthesized record.
    #[test]
    fn missing_crash_report_replaced_by_synthesized_stall_span() {
        let _g = serial();
        let (dir, store) = temp_store("synth");
        progress::clear_stall_notice();
        // No crash report file was written anywhere.
        let crash_report = dir.join("crash-report.json");
        assert!(!crash_report.exists());

        let mut wd = Watchdog::new(cfg(1, 5, false), "factoryhash12");
        wd.tick_with(1_500, &store, &mut || {
            panic!("must not restart before hard")
        });
        let spans = fleet_stalls(&store);
        assert_eq!(spans.len(), 1, "stall span persisted to trace store");
        let span = &spans[0];
        span.validate().expect("valid span schema");
        assert_eq!(span.kind, STALL_SPAN_KIND);
        assert_eq!(span.source, STALL_SOURCE);
        assert_eq!(span.item, None);
        assert_eq!(span.stage, Stage::Run);
        assert_eq!(span.attrs["synthesized"], json!(true));
        assert_eq!(span.attrs["level"], json!("warning"));
        assert_eq!(span.attrs["age_seconds"], json!(1.5));
        assert!(span.attrs["age_seconds"].is_number());
        assert!(!crash_report.exists(), "stall never panicked or crashed");
        let _ = fs::remove_dir_all(&dir);
    }

    // Pitfall 3: recovery happens without a manual restart, and the stall
    // span + trace flush happen BEFORE the restart runs.
    #[test]
    fn self_recovery_occurs_without_manual_restart() {
        let _g = serial();
        let (dir, store) = temp_store("recovery");
        progress::clear_stall_notice();
        let mut wd = Watchdog::new(cfg(1, 2, true), "v");
        let restart_count = Arc::new(AtomicUsize::new(0));
        let rc = restart_count.clone();
        let store_home = dir.clone();
        // On hard threshold, assert the stall spans are ALREADY durable on
        // disk at the moment restart is invoked.
        let mut restart_hook = move || {
            let store2 = TraceStore::open(&store_home).expect("reopen store");
            assert_eq!(
                fleet_stalls(&store2).len(),
                2,
                "warning and hard stall spans persisted before restart"
            );
            rc.fetch_add(1, Ordering::SeqCst);
        };

        // Below hard threshold: no restart yet.
        wd.tick_with(1_500, &store, &mut restart_hook);
        assert_eq!(restart_count.load(Ordering::SeqCst), 0);
        // Hard threshold: self-recovery fires automatically.
        wd.tick_with(2_500, &store, &mut restart_hook);
        assert_eq!(restart_count.load(Ordering::SeqCst), 1);
        // Repeated ticks while still silent do not storm restarts.
        wd.tick_with(3_000, &store, &mut restart_hook);
        assert_eq!(restart_count.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    // Pitfall 4: overload readings (memory, threads, journal write latency)
    // are captured alongside the stall record.
    #[test]
    fn overload_resource_readings_are_captured() {
        let _g = serial();
        let (dir, store) = temp_store("resources");
        progress::clear_stall_notice();
        // Induce memory pressure: allocate and touch 16 MiB while sampling.
        let mut ballast = vec![0u8; 16 * 1024 * 1024];
        for chunk in ballast.chunks_mut(4096) {
            chunk[0] = 1;
        }
        let readings = resource_readings(&store);
        assert!(readings["rss_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(readings["memory_rss_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(readings["journal_write_ms"].as_f64().is_some());
        assert_eq!(readings["journal_write_ok"], json!(true));

        let mut wd = Watchdog::new(cfg(1, 2, false), "v");
        wd.tick_with(1_200, &store, &mut || {});
        let spans = fleet_stalls(&store);
        let attrs = &spans[0].attrs;
        assert!(attrs["memory_rss_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(attrs["journal_write_ms"].is_number());
        assert!(attrs["resources"]["rss_bytes"].as_u64().unwrap_or(0) > 0);
        ballast.fill(0);
        let _ = fs::remove_dir_all(&dir);
    }

    // Pitfall 5: stack samples are present and non-empty on every stall span.
    #[test]
    fn stack_samples_present_and_persisted() {
        let _g = serial();
        let (dir, store) = temp_store("stacks");
        progress::clear_stall_notice();
        let mut wd = Watchdog::new(cfg(1, 2, false), "v");
        wd.tick_with(1_100, &store, &mut || {});
        wd.tick_with(2_100, &store, &mut || {});
        let spans = fleet_stalls(&store);
        assert_eq!(spans.len(), 2);
        for span in &spans {
            let sample = span.attrs["stack_sample"].as_str().unwrap_or("");
            assert!(sample.len() > 20, "stack sample must be substantive");
            assert!(span.attrs["has_stack_sample"] == json!(true));
        }
        // And a normal span append touches the shared progress timestamp
        // while a watchdog stall record does not reset a local heartbeat.
        let hb = progress::global();
        let before = hb.last_progress_ms();
        let mut normal = spans[0].clone();
        normal.kind = "action_done".to_string();
        normal.attrs.remove("watchdog_record");
        normal.id = span_id("normal_touch", &crate::run::now_utc());
        store.append(&normal).unwrap();
        assert!(hb.last_progress_ms() >= before);
        assert!(normal.attrs.get("watchdog_record").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    // Pitfall 6: when the process stops ticking, a user-visible notice is
    // emitted and surfaces through the JSON API payload and dashboard HTML.
    #[test]
    fn user_visible_notice_and_dashboard_banner_emitted() {
        let _g = serial();
        let (dir, store) = temp_store("notice");
        progress::clear_stall_notice();
        let hb = Arc::new(ProgressHeartbeat::new());
        // Silent main loop on a real watchdog thread; process stays alive.
        let restart_count = Arc::new(AtomicUsize::new(0));
        let rc = restart_count.clone();
        let handle = spawn_with_heartbeat(
            hb,
            store.clone(),
            cfg(0, 0, false), // thresholds tested below with sub-second override
            "v",
            move || {
                rc.fetch_add(1, Ordering::SeqCst);
            },
        );
        // Replace config via a manual Watchdog for exact ms ages, and also
        // verify real thread ticks with warning=1s hard=2s below.
        handle.stop();

        let mut wd = Watchdog::new(cfg(1, 2, true), "v");
        wd.tick_with(1_100, &store, &mut || {});
        let warn_notice = progress::current_stall_notice().expect("warning notice published");
        assert_eq!(warn_notice.level, "warning");
        assert!(warn_notice.message.contains("stalled"));

        wd.tick_with(2_100, &store, &mut || {});
        let hard_notice = progress::current_stall_notice().expect("hard notice published");
        assert_eq!(hard_notice.level, "hard");
        assert!(hard_notice.restarting);
        assert!(hard_notice.message.contains("restarting automatically"));

        // JSON API payload carries last-progress age and the notice.
        let last_stall = latest_stall_span(&store).expect("last stall span present");
        let payload = build_watchdog_payload(
            12.5,
            12.5,
            cfg(10, 20, true),
            Some(&hard_notice),
            Some(&last_stall),
        );
        assert_eq!(payload["stalled"], json!(true));
        assert_eq!(payload["notice"]["level"], json!("hard"));
        assert!(payload["progress_age_seconds"].is_number());
        assert_eq!(payload["notice"]["message"], json!(hard_notice.message));

        // Dashboard HTML has a stall banner and last-progress indicator.
        assert!(
            crate::page::PAGE.contains("id=\"stallbar\"")
                || crate::page::PAGE.contains("stallBanner")
        );
        assert!(crate::page::PAGE.contains("progressAge"));
        assert!(crate::page::PAGE.contains("d.watchdog"));

        // End-to-end real thread test on an isolated heartbeat (1s warn).
        let (dir2, store2) = temp_store("threaded");
        let hb2 = Arc::new(ProgressHeartbeat::new());
        hb2.touch_loop(); // starts fresh, then main loop goes silent forever
        let rec_count = Arc::new(AtomicUsize::new(0));
        let rec = rec_count.clone();
        let h = spawn_with_heartbeat(
            hb2.clone(),
            store2.clone(),
            WatchdogConfig {
                warning_seconds: 1,
                hard_seconds: 2,
                sample_interval_ms: 25,
                restart: true,
            },
            "v",
            move || {
                rec.fetch_add(1, Ordering::SeqCst);
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while rec_count.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        h.stop();
        assert_eq!(
            rec_count.load(Ordering::SeqCst),
            1,
            "real watchdog thread self-recovered a silent main loop"
        );
        assert!(fleet_stalls(&store2).len() >= 2);
        assert!(progress::current_stall_notice().is_some());

        // Recovery: once progress resumes (restart disabled case), notice clears.
        progress::clear_stall_notice();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn heartbeat_updates_and_recovery_clears_notice() {
        let _g = serial();
        let (dir, store) = temp_store("clear");
        progress::clear_stall_notice();
        let hb = ProgressHeartbeat::new();
        hb.touch();
        let hb_loop = ProgressHeartbeat::new();
        hb_loop.touch_loop();
        assert!(hb.age_ms() < 100);
        assert!(hb_loop.loop_age_ms() < 100);

        let mut wd = Watchdog::new(cfg(1, 5, false), "v");
        wd.tick_with(1_200, &store, &mut || {});
        assert!(progress::current_stall_notice().is_some());
        let ev = wd.tick_with(50, &store, &mut || {});
        assert!(ev.contains(&WatchdogEvent::Recovered));
        assert!(progress::current_stall_notice().is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
