//! `spiral_app::startup` — startup secret-store resilience (issue #5165).
//!
//! The order is fixed and asserted in code and in tests:
//!
//! 1. Process start, singleton/socket/session-recovery cleanup and the
//!    launch-loop check happen first, all local and bounded.
//! 2. Window creation runs in `eframe` with no secret lookup anywhere on
//!    the path; the pure `StartupState` refuses a probe before both
//!    window creation and first paint.
//! 3. First paint paints the fleet view (or onboarding) immediately.
//! 4. Only after first paint does a worker probe the secret store — every
//!    key's read runs on its own worker with a hard deadline, collected
//!    off the UI thread. Timeout or error marks secrets unavailable and
//!    keeps the app running, with a visible diagnostic and a `Retry`
//!    action that re-probes without restarting.
//! 5. Every phase emits a `startup_phase` span (with duration, outcome
//!    and factory version) into the trace store through a dedicated
//!    background span-writer thread — never on the window thread. While a
//!    probe is still pending, its pending-step span is already in the
//!    store so a stalled launch is distinguishable from a crash.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{Panel, Ui};
use spiral_core::span::Span;
use spiral_core::startup::{
    format_epoch_ms_utc, record_launch, startup_phase_span, LaunchHistory, PhaseRecord,
    SecretProbeOutcome, StartupDiagnostic, StartupOrderError, StartupState,
};
use spiral_store::trace::TraceStore;

/// Default hard deadline for the whole secret-store probe.
pub const DEFAULT_PROBE_DEADLINE: Duration = Duration::from_millis(2_000);

/// Environment variable overriding the probe deadline, in ms.
pub const PROBE_TIMEOUT_ENV: &str = "SPIRAL_SECRET_PROBE_TIMEOUT_MS";

/// The secret entries a startup probe checks. Every one of them is read
/// on a bounded worker — bounding only one would leave the others on
/// the critical path (issue #5165, pitfall 5).
pub const DEFAULT_SECRET_KEYS: [&str; 3] = ["github-token", "daemon-token", "webhook-secret"];

/// Marker written on clean exit; removed as soon as the next run boots.
/// Absence on startup means the previous run did not exit cleanly.
pub const CLEAN_EXIT_FILE: &str = "spiral-app-clean-exit";

const LAUNCH_HISTORY_FILE: &str = "spiral-app-launches";

/// One secret read from the secret store. Returns only whether the read
/// succeeded — secret bytes are never stored, logged or put in spans.
pub trait SecretBackend: Send + Sync + 'static {
    fn read_secret(&self, key: &str) -> Result<(), String>;
}

/// The OS secret service backend: asks the platform's secret CLI with no
/// stdin and null stdout/stderr, polling `try_wait` under its own child
/// deadline and killing a hung child. The outer worker deadline in
/// [`run_bounded_secret_reads`] bounds it again from outside, so even a
/// stuck child cannot hold startup past the deadline.
pub struct SystemSecretBackend {
    child_timeout: Duration,
}

impl SystemSecretBackend {
    pub fn new(child_timeout: Duration) -> Self {
        Self { child_timeout }
    }
}

impl Default for SystemSecretBackend {
    fn default() -> Self {
        Self::new(Duration::from_millis(1_500))
    }
}

impl SecretBackend for SystemSecretBackend {
    fn read_secret(&self, key: &str) -> Result<(), String> {
        let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
            (
                "/usr/bin/security",
                vec!["find-generic-password", "-s", "spiral", "-a", key, "-w"],
            )
        } else if cfg!(target_os = "linux") {
            (
                "secret-tool",
                vec!["lookup", "service", "spiral", "account", key],
            )
        } else {
            return Err("no secret-service backend on this platform".to_owned());
        };

        let mut child = Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("secret service helper {program} unavailable: {e}"))?;

        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    return Err(format!("secret service helper exited with {status}"));
                }
                Ok(None) => {
                    if started.elapsed() >= self.child_timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("secret service helper timed out reading {key}"));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(format!("secret service helper status error: {e}")),
            }
        }
    }
}

/// Run every secret read on a worker thread under one hard `deadline`.
///
/// Never blocks the caller for longer than `deadline` (the caller in the
/// app is itself a background thread, never the UI thread). Returns
/// `Available` only when every key read succeeded inside the deadline;
/// otherwise `Unavailable` with a human-readable reason naming either the
/// failing key or the keys still pending at the deadline.
pub fn run_bounded_secret_reads(
    backend: Arc<dyn SecretBackend>,
    keys: &[String],
    deadline: Duration,
) -> SecretProbeOutcome {
    if keys.is_empty() {
        return SecretProbeOutcome::Available;
    }
    let (tx, rx) = mpsc::channel::<(String, Result<(), String>)>();
    for key in keys {
        let worker_key = key.clone();
        let worker_tx = tx.clone();
        let backend = Arc::clone(&backend);
        let spawned = thread::Builder::new()
            .name("spiral-app:secret-read".to_owned())
            .spawn(move || {
                let result = backend.read_secret(&worker_key);
                let _ = worker_tx.send((worker_key, result));
            });
        if let Err(e) = spawned {
            let _ = tx.send((
                key.clone(),
                Err(format!("could not spawn secret reader: {e}")),
            ));
        }
    }
    drop(tx);

    let started = Instant::now();
    let mut pending: Vec<String> = keys.to_vec();
    while !pending.is_empty() {
        let elapsed = started.elapsed();
        if elapsed >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - elapsed) {
            Ok((key, Ok(()))) => pending.retain(|k| k != &key),
            Ok((key, Err(reason))) => {
                return SecretProbeOutcome::Unavailable {
                    reason: format!("secret read for `{key}` failed: {reason}"),
                };
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => {
                return SecretProbeOutcome::Unavailable {
                    reason: "secret reader worker ended without answering".to_owned(),
                };
            }
        }
    }

    if pending.is_empty() {
        SecretProbeOutcome::Available
    } else {
        SecretProbeOutcome::Unavailable {
            reason: format!(
                "timed out after {} ms waiting for secret store (pending: {})",
                deadline.as_millis(),
                pending.join(", ")
            ),
        }
    }
}

/// Where phase spans are written. Runs on the dedicated span-writer
/// thread, never on the window thread.
pub trait SpanSink: Send + Sync + 'static {
    fn write(&self, span: &Span);
}

impl<F: Fn(&Span) + Send + Sync + 'static> SpanSink for F {
    fn write(&self, span: &Span) {
        self(span);
    }
}

/// The default sink: appends fleet-level spans through `TraceStore`.
pub struct TraceSpanSink {
    home: PathBuf,
}

impl TraceSpanSink {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
}

impl SpanSink for TraceSpanSink {
    fn write(&self, span: &Span) {
        if let Ok(store) = TraceStore::open(&self.home) {
            let _ = store.append(span);
        }
    }
}

enum SpanMsg {
    One(Box<Span>),
    Flush(Sender<()>),
}

/// Result of startup cleanup and the launch-loop check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReport {
    pub clean_previous: bool,
    pub removed: Vec<PathBuf>,
    pub loop_detected: bool,
    pub rapid_count: u32,
}

pub fn clean_exit_marker(home: &Path) -> PathBuf {
    home.join(CLEAN_EXIT_FILE)
}

fn launch_history_path(home: &Path) -> PathBuf {
    home.join(LAUNCH_HISTORY_FILE)
}

/// The singleton locks, sockets and session-recovery files cleared when
/// the previous run did not exit cleanly.
pub fn stale_artifact_paths(home: &Path) -> Vec<PathBuf> {
    [
        "spiral-app.lock",
        "app.lock",
        "singleton.lock",
        "spiral-app.sock",
        "app.sock",
        "desktop.sock",
        "session-recovery.json",
        "session-recovery.json.tmp",
        "session.recovery",
    ]
    .iter()
    .map(|name| home.join(name))
    .collect()
}

/// Remove stale lock, socket and session-recovery files left by an
/// unclean previous run. When `clean_previous` is true nothing is
/// touched. Returns the paths actually removed; missing files and
/// removal errors never fail startup.
pub fn cleanup_stale_artifacts(home: &Path, clean_previous: bool) -> Vec<PathBuf> {
    if clean_previous {
        return Vec::new();
    }
    let mut removed = Vec::new();
    for path in stale_artifact_paths(home) {
        if fs::remove_file(&path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

fn read_launch_history(home: &Path) -> LaunchHistory {
    let Ok(text) = fs::read_to_string(launch_history_path(home)) else {
        return LaunchHistory::default();
    };
    let mut parts = text.split_whitespace();
    let rapid_count = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let window_start_ms = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    LaunchHistory {
        rapid_count,
        window_start_ms,
    }
}

fn write_launch_history(home: &Path, history: LaunchHistory) {
    let _ = fs::create_dir_all(home);
    let count = history.rapid_count;
    let start = history.window_start_ms;
    let _ = fs::write(launch_history_path(home), format!("{count} {start}\n"));
}

/// Boot-time cleanup and launch-loop bookkeeping: consumes the previous
/// run's clean-exit marker, clears stale locks/sockets/recovery files on
/// an unclean previous exit, and records the rapid-unclean-launch count.
pub fn cleanup_and_record_launch(home: &Path, now_epoch_ms: u64) -> CleanupReport {
    let _ = fs::create_dir_all(home);
    let marker = clean_exit_marker(home);
    let clean_previous = marker.exists();
    let _ = fs::remove_file(&marker);

    let removed = cleanup_stale_artifacts(home, clean_previous);
    let history = read_launch_history(home);
    let decision = record_launch(now_epoch_ms, clean_previous, history);
    write_launch_history(home, decision.history);

    CleanupReport {
        clean_previous,
        removed,
        loop_detected: decision.loop_detected,
        rapid_count: decision.history.rapid_count,
    }
}

/// Runtime settings for the startup controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupConfig {
    pub probe_deadline: Duration,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            probe_deadline: DEFAULT_PROBE_DEADLINE,
        }
    }
}

impl StartupConfig {
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Ok(raw) = std::env::var(PROBE_TIMEOUT_ENV) {
            if let Ok(ms) = raw.trim().parse::<u64>() {
                if ms > 0 {
                    config.probe_deadline = Duration::from_millis(ms);
                }
            }
        }
        config
    }
}

type ProbeResult = (u64, SecretProbeOutcome, Duration);

/// The non-UI-thread owner of the startup state machine and its worker
/// channels. `Shell` calls `poll` from `eframe::App::logic` (non-blocking)
/// and paints `diagnostic()` from `eframe::App::ui`.
pub struct StartupController {
    state: StartupState,
    process_started: Instant,
    home: PathBuf,
    probe_deadline: Duration,
    backend: Arc<dyn SecretBackend>,
    keys: Vec<String>,
    factory_version: String,
    id_seed: String,
    seq: u64,
    span_tx: Sender<SpanMsg>,
    result_tx: Sender<ProbeResult>,
    result_rx: Receiver<ProbeResult>,
    in_flight: bool,
}

impl StartupController {
    /// Boot startup: clean stale artifacts, check for a launch loop,
    /// record `ProcessStart` and start the background span writer.
    /// Starts **no** secret work — that waits for first paint.
    pub fn boot(
        home: &Path,
        process_started: Instant,
        config: StartupConfig,
        backend: Arc<dyn SecretBackend>,
        keys: Vec<String>,
        sink: Arc<dyn SpanSink>,
    ) -> Self {
        let now_ms = epoch_ms_now();
        let (span_tx, span_rx) = mpsc::channel::<SpanMsg>();
        let _ = thread::Builder::new()
            .name("spiral-app:startup-spans".to_owned())
            .spawn(move || {
                while let Ok(msg) = span_rx.recv() {
                    match msg {
                        SpanMsg::One(span) => sink.write(&span),
                        SpanMsg::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });

        let cleanup = cleanup_and_record_launch(home, now_ms);
        let (result_tx, result_rx) = mpsc::channel::<ProbeResult>();
        let factory_version = std::env::var("SPIRAL_FACTORY_VERSION")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                spiral_core::factory::factory_version(&[(
                    "spiral-app".to_owned(),
                    env!("CARGO_PKG_VERSION").to_owned(),
                )])
            });

        let mut controller = Self {
            state: StartupState::new(),
            process_started,
            home: home.to_path_buf(),
            probe_deadline: config.probe_deadline,
            backend,
            keys,
            factory_version,
            id_seed: format!("{now_ms}-{}", std::process::id()),
            seq: 0,
            span_tx,
            result_tx,
            result_rx,
            in_flight: false,
        };
        controller.state.loop_detected = cleanup.loop_detected;
        controller.state.last_cleanup = cleanup
            .removed
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let before = controller.state.records.len();
        controller
            .state
            .mark_process_started(process_started.elapsed());
        controller.emit_records_from(before);
        controller
    }

    pub fn state(&self) -> &StartupState {
        &self.state
    }

    pub fn diagnostic(&self) -> Option<StartupDiagnostic> {
        self.state.diagnostic()
    }

    pub fn is_probe_in_flight(&self) -> bool {
        self.in_flight
    }

    /// Called once the native window exists and `eframe` begins its
    /// first pass. Still no secret access.
    pub fn on_window_created(&mut self) {
        let before = self.state.records.len();
        self.state
            .mark_window_created(self.process_started.elapsed());
        self.emit_records_from(before);
    }

    /// Called at the end of the first paint pass — after the fleet view
    /// (or onboarding) has painted. Only now may secret access begin.
    pub fn on_first_paint(&mut self) {
        if self.state.first_paint_done {
            return;
        }
        let before = self.state.records.len();
        self.state.mark_first_paint(self.process_started.elapsed());
        self.emit_records_from(before);
        // A broken launch loop holds automatic probes until Retry.
        if !self.state.loop_detected {
            let _ = self.start_probe();
        }
    }

    /// Start one bounded probe attempt on background workers. Refuses
    /// (`Err(BeforeFirstPaint)`) unless window creation and first paint
    /// both completed — asserted in `StartupState::begin_secret_probe`.
    pub fn start_probe(&mut self) -> Result<u64, StartupOrderError> {
        let before = self.state.records.len();
        let attempt = self.state.begin_secret_probe()?;
        self.in_flight = true;
        self.emit_records_from(before); // pending-step span, written before the probe can stall

        let backend = Arc::clone(&self.backend);
        let keys = self.keys.clone();
        let deadline = self.probe_deadline;
        let tx = self.result_tx.clone();
        let spawned = thread::Builder::new()
            .name(format!("spiral-app:secret-probe-{attempt}"))
            .spawn(move || {
                let started = Instant::now();
                let outcome = run_bounded_secret_reads(backend, &keys, deadline);
                let _ = tx.send((attempt, outcome, started.elapsed()));
            });
        if let Err(e) = spawned {
            self.resolve_now(
                attempt,
                SecretProbeOutcome::Unavailable {
                    reason: format!("could not spawn secret-store worker: {e}"),
                },
                Duration::ZERO,
            );
        }
        Ok(attempt)
    }

    /// Retry from the diagnostic surface without restarting. Clears a
    /// launch-loop hold; safe no-op before first paint.
    pub fn retry_probe(&mut self) {
        self.state.loop_detected = false;
        let _ = self.start_probe();
    }

    /// Non-blocking drain of finished probe answers. Called on the
    /// window thread's bookkeeping pass; never waits on a worker.
    pub fn poll(&mut self) {
        while let Ok((attempt, outcome, duration)) = self.result_rx.try_recv() {
            self.resolve_now(attempt, outcome, duration);
        }
    }

    fn resolve_now(&mut self, attempt: u64, outcome: SecretProbeOutcome, duration: Duration) {
        if attempt != self.state.probe_attempt {
            return;
        }
        self.in_flight = false;
        let before = self.state.records.len();
        self.state.resolve_secret_probe(attempt, outcome, duration);
        self.emit_records_from(before);
    }

    fn emit_records_from(&mut self, start: usize) {
        let records: Vec<PhaseRecord> =
            self.state.records[start.min(self.state.records.len())..].to_vec();
        for record in records {
            self.seq += 1;
            let ts = format_epoch_ms_utc(epoch_ms_now());
            let mut seeded = self.id_seed.clone();
            seeded.push_str(&format!("-{}", self.seq));
            let span = startup_phase_span(&seeded, ts, &self.factory_version, &record);
            let _ = self.span_tx.send(SpanMsg::One(Box::new(span)));
        }
    }

    /// Test/shutdown barrier: returns once every span queued so far has
    /// been handed to the sink. Never used on the window's paint path.
    pub fn flush_spans(&self) -> bool {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.span_tx.send(SpanMsg::Flush(ack_tx)).is_err() {
            return false;
        }
        ack_rx.recv_timeout(Duration::from_secs(3)).is_ok()
    }

    /// Record that this run is exiting cleanly so the next launch knows
    /// not to treat its leftovers as crash artifacts.
    pub fn mark_clean_exit(&self) {
        let _ = fs::create_dir_all(&self.home);
        let _ = fs::write(clean_exit_marker(&self.home), b"clean\n");
    }
}

/// Paint the startup diagnostic banner above the app content. Pure paint:
/// returns `true` when the operator pressed `Retry`. Uses only theme/default
/// widget styling (no hand-set colors) and never touches state itself.
pub fn paint_diagnostic(ui: &mut Ui, diagnostic: &StartupDiagnostic) -> bool {
    let mut retry = false;
    Panel::top("startup_diagnostic").show(ui, |ui| {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.strong(diagnostic.headline.as_str());
                    let status = if diagnostic.pending {
                        "pending"
                    } else {
                        "unavailable / held"
                    };
                    ui.label(format!(
                        "Status: {status} · Step: {} ({})",
                        diagnostic.phase_label, diagnostic.phase
                    ));
                    ui.label(diagnostic.reason.as_str());
                });
                if diagnostic.can_retry && ui.button("Retry").clicked() {
                    retry = true;
                }
            });
        });
    });
    retry
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
