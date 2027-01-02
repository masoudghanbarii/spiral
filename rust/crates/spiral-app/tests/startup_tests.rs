//! Regression tests for startup secret-store resilience (issue #5165).
//!
//! One regression test per known pitfall in the issue:
//!   1. A never-responding secret service still yields a painted window
//!      and fleet view (no blank window).
//!   2. Window creation and first paint are never ordered after the probe
//!      (UI bootstrap is not gated on secret-store initialization).
//!   3. A stalled probe produces a diagnostic state AND a pending-step
//!      span in the trace store before the deadline even fires.
//!   4. Stale singleton locks, sockets and session-recovery files are
//!      removed after an unclean exit, and a repeated-launch loop is
//!      broken (no automatic probe storm until Retry).
//!   5. Every secret load path is bounded by a deadline — not just one
//!      call — and every startup phase emits a span into the trace store.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use egui_kittest::kittest::{By, Queryable};
use egui_kittest::Harness;

use spiral_app::startup::{
    self, run_bounded_secret_reads, SecretBackend, StartupConfig, StartupController, TraceSpanSink,
};
use spiral_app::ui;
use spiral_core::app::{update, AppState};
use spiral_core::span::Span;
use spiral_core::startup::{
    PhaseOutcome, SecretProbeOutcome, StartupOrderError, StartupPhase, StartupState,
};
use spiral_store::trace::TraceStore;

static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("spiral-5165-{tag}-{}-{n}", std::process::id()));
    fs::create_dir_all(&path).unwrap();
    path
}

fn keys() -> Vec<String> {
    startup::DEFAULT_SECRET_KEYS
        .iter()
        .map(|k| (*k).to_owned())
        .collect()
}

fn config(deadline_ms: u64) -> StartupConfig {
    StartupConfig {
        probe_deadline: Duration::from_millis(deadline_ms),
    }
}

fn controller(home: &Path, deadline_ms: u64, backend: Arc<dyn SecretBackend>) -> StartupController {
    StartupController::boot(
        home,
        Instant::now(),
        config(deadline_ms),
        backend,
        keys(),
        Arc::new(TraceSpanSink::new(home)),
    )
}

/// Pump `poll` without blocking the UI semantics until `pred` holds.
fn pump_until(
    controller: &mut StartupController,
    timeout: Duration,
    pred: impl Fn(&StartupState) -> bool,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        controller.poll();
        if pred(controller.state()) {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    controller.poll();
    pred(controller.state())
}

fn startup_spans(home: &Path) -> Vec<Span> {
    TraceStore::open(home)
        .unwrap()
        .fleet_spans()
        .into_iter()
        .filter(|s| s.kind == "startup_phase")
        .collect()
}

fn phase_of(span: &Span) -> String {
    span.attrs
        .get("phase")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn outcome_of(span: &Span) -> String {
    span.attrs
        .get("outcome")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned()
}

/// A backend that never answers for any key — an unresponsive login
/// keyring. Leaked worker threads park forever on a channel receive and
/// never touch the filesystem or CPU after the test finishes.
struct NeverRespondingBackend;

impl SecretBackend for NeverRespondingBackend {
    fn read_secret(&self, _key: &str) -> Result<(), String> {
        let (never_tx, never_rx) = mpsc::channel::<()>();
        let _ = never_rx.recv();
        drop(never_tx);
        Ok(())
    }
}

/// A backend that hangs while `healthy` is false and succeeds once
/// `healthy` flips to true (operator unlocked / fixed the keyring).
struct KeyringFlagBackend {
    healthy: Arc<std::sync::atomic::AtomicBool>,
    calls: AtomicUsize,
}

impl SecretBackend for KeyringFlagBackend {
    fn read_secret(&self, _key: &str) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.healthy.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (never_tx, never_rx) = mpsc::channel::<()>();
        let _ = never_rx.recv();
        drop(never_tx);
        Ok(())
    }
}

/// Per-key scripted behavior.
#[derive(Clone)]
enum Behavior {
    Ok,
    Fail(String),
    Hang,
}

struct ScriptedBackend {
    behaviors: HashMap<String, Behavior>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl SecretBackend for ScriptedBackend {
    fn read_secret(&self, key: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(key.to_owned());
        match self.behaviors.get(key).cloned().unwrap_or(Behavior::Ok) {
            Behavior::Ok => Ok(()),
            Behavior::Fail(msg) => Err(msg),
            Behavior::Hang => {
                let (never_tx, never_rx) = mpsc::channel::<()>();
                let _ = never_rx.recv();
                drop(never_tx);
                Ok(())
            }
        }
    }
}

struct PaintFixture {
    app: AppState,
    controller: Rc<RefCell<StartupController>>,
}

/// Paint the real window layout: diagnostic banner (when present) plus
/// the fleet view through `ui::paint`, just like `shell::Shell::ui`.
fn window_harness(controller: Rc<RefCell<StartupController>>) -> Harness<'static, PaintFixture> {
    let fixture = PaintFixture {
        app: AppState::default(),
        controller,
    };
    Harness::builder()
        .with_size(egui::vec2(1440.0, 900.0))
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, fixture: &mut PaintFixture| {
                fixture.controller.borrow_mut().poll();
                let diag = fixture.controller.borrow().diagnostic();
                if let Some(diag) = diag {
                    if startup::paint_diagnostic(ui, &diag) {
                        fixture.controller.borrow_mut().retry_probe();
                    }
                }
                for msg in ui::paint(&fixture.app, ui) {
                    let _ = update(&mut fixture.app, msg);
                }
                let first_paint_done = fixture.controller.borrow().state().first_paint_done;
                if !first_paint_done {
                    fixture.controller.borrow_mut().on_first_paint();
                }
            },
            fixture,
        )
}

fn assert_fleet_view_rendered(harness: &mut Harness<'static, PaintFixture>) {
    // Top bar, sidebar and central work-item list all present: the
    // window is alive, not blank (ADR-0001 A1 labels, issue #5165).
    harness.get_by_label("Work items");
    harness.get_by_label("All repos");
    assert!(harness
        .query_all(By::new().label_contains("Stream:"))
        .next()
        .is_some());
}

// Pitfall 1 + acceptance: a never-responding secret service still yields
// a painted window and fleet view, secrets go unavailable, every startup
// phase span lands in the trace store.
#[test]
fn never_responding_secret_service_still_yields_painted_window() {
    let home = temp_home("never-responds");
    let mut ctrl = controller(&home, 250, Arc::new(NeverRespondingBackend));
    ctrl.on_window_created();

    // Window creation completed, first paint has not run: no secret call
    // may be in flight and no secret-store failure can block painting.
    assert!(ctrl.state().window_created);
    assert!(!ctrl.state().first_paint_done);
    assert!(!ctrl.is_probe_in_flight());

    let ctrl_rc = Rc::new(RefCell::new(ctrl));
    // Building and running the harness paints the first frame, at the end
    // of which the probe is released to background workers.
    let mut harness = window_harness(Rc::clone(&ctrl_rc));
    harness.run();
    assert!(ctrl_rc.borrow().state().first_paint_done);
    assert_fleet_view_rendered(&mut harness);

    // Within a bounded time the probe times out and secrets are marked
    // unavailable — the window stays painted the whole time.
    let resolved = pump_until(&mut ctrl_rc.borrow_mut(), Duration::from_secs(3), |s| {
        matches!(s.secrets, SecretProbeOutcome::Unavailable { .. })
    });
    assert!(
        resolved,
        "probe never settled to unavailable within deadline"
    );
    harness.run();
    assert_fleet_view_rendered(&mut harness);

    // Diagnostic is visible on screen with a Retry action.
    let diag = ctrl_rc.borrow().diagnostic().expect("diagnostic visible");
    assert!(!diag.pending);
    assert!(diag.reason.contains("timed out"), "reason: {}", diag.reason);
    harness.get_by_label("Secrets unavailable — secret store could not be read");
    harness.get_by_label("Retry");

    // Every startup phase span landed in the trace store, with duration,
    // outcome and factory version — written via the background span sink.
    assert!(ctrl_rc.borrow().flush_spans());
    let spans = startup_spans(&home);
    let phases: Vec<String> = spans.iter().map(phase_of).collect();
    for expected in [
        "process_start",
        "window_creation",
        "first_paint",
        "secret_store_probe",
        "secret_store_resolved",
    ] {
        assert!(
            phases.iter().any(|p| p == expected),
            "missing span for {expected} in {phases:?}"
        );
    }
    for span in &spans {
        assert!(span.validate().is_ok());
        assert!(!span.attrs["factory_version"].as_str().unwrap().is_empty());
        assert_eq!(
            span.factory,
            span.attrs["factory_version"].as_str().unwrap()
        );
        assert!(span
            .attrs
            .get("duration_ms")
            .and_then(|v| v.as_u64())
            .is_some());
        assert!(span.attrs.get("outcome").and_then(|v| v.as_str()).is_some());
    }
    // In the append-only trace store, window creation and first paint
    // were written before any secret-store probe span.
    let window_idx = spans
        .iter()
        .position(|s| phase_of(s) == "window_creation")
        .unwrap();
    let paint_idx = spans
        .iter()
        .position(|s| phase_of(s) == "first_paint")
        .unwrap();
    let probe_idx = spans
        .iter()
        .position(|s| phase_of(s) == "secret_store_probe")
        .unwrap();
    assert!(window_idx < paint_idx && paint_idx < probe_idx);

    let _ = fs::remove_dir_all(&home);
}

// Pitfall 2: window creation is not ordered after the probe; UI bootstrap
// is not gated on secret-store initialization.
#[test]
fn ui_bootstrap_is_not_gated_on_secret_store_initialization() {
    let home = temp_home("order");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(ScriptedBackend {
        behaviors: HashMap::new(),
        calls: Arc::clone(&calls),
    });
    let mut ctrl = controller(&home, 2_000, backend);

    // Neither window creation nor first paint has happened: probe refused.
    assert_eq!(ctrl.start_probe(), Err(StartupOrderError::BeforeFirstPaint));
    assert!(calls.lock().unwrap().is_empty());

    ctrl.on_window_created();
    assert_eq!(ctrl.start_probe(), Err(StartupOrderError::BeforeFirstPaint));
    assert!(calls.lock().unwrap().is_empty());
    assert!(
        ctrl.diagnostic().is_none(),
        "no scary banner before first paint"
    );

    // First paint happens with zero secret calls having been made.
    ctrl.on_first_paint();
    assert!(ctrl.is_probe_in_flight());
    assert!(pump_until(&mut ctrl, Duration::from_secs(2), |s| {
        matches!(s.secrets, SecretProbeOutcome::Available)
    }));
    assert_eq!(calls.lock().unwrap().len(), keys().len());

    let names: Vec<&'static str> = ctrl
        .state()
        .records
        .iter()
        .map(|r| r.phase.name())
        .collect();
    let pos = |name: &str| names.iter().position(|n| *n == name).unwrap();
    assert!(pos("process_start") < pos("window_creation"));
    assert!(pos("window_creation") < pos("first_paint"));
    assert!(pos("first_paint") < pos("secret_store_probe"));

    // Also pin the real shell wiring in source (like theme_tests pins
    // theme::apply): `ui` paints `ui::paint` before calling `on_first_paint`,
    // and `Shell::new` never calls `start_probe` or `run_bounded_secret_reads`.
    let shell_src =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/shell.rs")).unwrap();
    assert!(!shell_src.contains("start_probe("));
    assert!(!shell_src.contains("run_bounded_secret_reads("));
    let ui_fn_start = shell_src
        .find("fn ui(&mut self")
        .expect("shell paints in ui");
    let paint_at = shell_src[ui_fn_start..]
        .find("ui::paint(&self.state, ui)")
        .map(|i| i + ui_fn_start)
        .expect("shell calls ui::paint");
    let probe_at = shell_src[ui_fn_start..]
        .find("self.startup.on_first_paint()")
        .map(|i| i + ui_fn_start)
        .expect("shell starts probe from ui after paint");
    assert!(
        paint_at < probe_at,
        "ui::paint must run before on_first_paint"
    );

    let _ = fs::remove_dir_all(&home);
}

// Pitfall 3: a stalled probe produces a diagnostic state and a pending-step
// span into the trace store while it is still stalled — before timeout.
#[test]
fn stalled_probe_produces_diagnostic_state_and_pending_span() {
    let home = temp_home("stalled");
    // Deadline long enough that we can observe the in-flight stall first.
    let mut ctrl = controller(&home, 2_500, Arc::new(NeverRespondingBackend));
    ctrl.on_window_created();
    ctrl.on_first_paint();

    assert!(ctrl.is_probe_in_flight());
    let pending_diag = ctrl.diagnostic().expect("pending diagnostic during stall");
    assert!(pending_diag.pending);
    assert_eq!(pending_diag.phase, StartupPhase::SecretStoreProbe.name());

    // Flush the span writer: the pending-step span is already in the
    // trace store while the secret service still has not answered.
    assert!(ctrl.flush_spans());
    let spans = startup_spans(&home);
    assert!(
        spans.iter().any(|s| {
            phase_of(s) == "secret_store_probe"
                && outcome_of(s) == "pending"
                && s.attrs["pending"].as_bool() == Some(true)
        }),
        "pending-step span missing from trace store during stall: {spans:?}"
    );

    // Let the deadline fire: outcome resolves to timeout/unavailable,
    // resolution span lands, and Retry re-probes without a restart.
    assert!(pump_until(&mut ctrl, Duration::from_secs(4), |s| {
        matches!(s.secrets, SecretProbeOutcome::Unavailable { .. })
    }));
    assert!(!ctrl.diagnostic().unwrap().pending);
    assert!(ctrl.flush_spans());
    let spans = startup_spans(&home);
    assert!(spans
        .iter()
        .any(|s| { phase_of(s) == "secret_store_resolved" && outcome_of(s) == "timeout" }));
    assert!(spans
        .iter()
        .any(|s| { phase_of(s) == "secret_store_probe" && outcome_of(s) == "timeout" }));

    let attempt_before = ctrl.state().probe_attempt;
    ctrl.retry_probe();
    assert_eq!(ctrl.state().probe_attempt, attempt_before + 1);
    assert!(ctrl.state().diagnostic().unwrap().pending);

    let _ = fs::remove_dir_all(&home);
}

// Pitfall 4: stale locks, sockets and session-recovery files are removed
// after an unclean exit, and a repeated-launch pattern breaks out of a loop.
#[test]
fn stale_artifacts_are_cleared_and_launch_loop_is_broken() {
    let home = temp_home("stale-cleanup");

    // Three consecutive unclean launches (no clean-exit marker written),
    // each leaving fresh lock, socket and recovery artifacts behind.
    let mut report = None;
    for launch in 0..3 {
        for path in startup::stale_artifact_paths(&home) {
            fs::write(&path, b"stale from crashed run").unwrap();
            assert!(path.exists());
        }
        let r = startup::cleanup_and_record_launch(&home, 10_000 + launch * 1_000);
        assert!(!r.clean_previous);
        for path in startup::stale_artifact_paths(&home) {
            assert!(!path.exists(), "stale artifact not removed: {path:?}");
        }
        assert_eq!(r.removed.len(), startup::stale_artifact_paths(&home).len());
        report = Some(r);
    }
    let third = report.unwrap();
    assert!(
        third.loop_detected,
        "third rapid unclean launch must detect loop"
    );
    assert_eq!(third.rapid_count, 3);

    // A fourth boot through the controller enters with loop_detected and
    // breaks the loop: first paint happens, stale artifacts are cleaned,
    // but no automatic secret probe fires until the operator retries.
    for path in startup::stale_artifact_paths(&home) {
        fs::write(&path, b"left again").unwrap();
    }
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct CountingBackend(Arc<std::sync::atomic::AtomicUsize>);
    impl SecretBackend for CountingBackend {
        fn read_secret(&self, _key: &str) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    let backend = Arc::new(CountingBackend(Arc::clone(&calls)));
    let mut ctrl = StartupController::boot(
        &home,
        Instant::now(),
        config(500),
        backend,
        keys(),
        Arc::new(TraceSpanSink::new(&home)),
    );
    assert!(ctrl.state().loop_detected);
    for path in startup::stale_artifact_paths(&home) {
        assert!(!path.exists());
    }
    let loop_diag = ctrl.diagnostic().expect("loop diagnostic shown");
    assert!(loop_diag.headline.contains("launch loop"));

    ctrl.on_window_created();
    ctrl.on_first_paint();
    thread::sleep(Duration::from_millis(100));
    ctrl.poll();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "loop hold must prevent probe storm"
    );
    assert!(matches!(ctrl.state().secrets, SecretProbeOutcome::Pending));

    // Retry from the diagnostic breaks the hold without restarting.
    ctrl.retry_probe();
    assert!(!ctrl.state().loop_detected);
    assert!(pump_until(&mut ctrl, Duration::from_secs(2), |s| {
        matches!(s.secrets, SecretProbeOutcome::Available)
    }));
    assert!(calls.load(Ordering::SeqCst) >= 3);

    // Clean exit writes the marker; next boot sees a clean previous run,
    // resets the burst count and leaves existing files untouched.
    ctrl.mark_clean_exit();
    assert!(startup::clean_exit_marker(&home).exists());
    let sentinel = home.join("spiral-app.lock");
    fs::write(&sentinel, b"live lock").unwrap();
    let clean_boot = startup::cleanup_and_record_launch(&home, 13_000);
    assert!(clean_boot.clean_previous);
    assert!(!clean_boot.loop_detected);
    assert_eq!(clean_boot.rapid_count, 1);
    assert!(
        sentinel.exists(),
        "clean previous exit must not sweep files"
    );

    // Also unit-check pure path-scoped cleanup behavior.
    assert!(startup::cleanup_stale_artifacts(&home, true).is_empty());
    assert!(startup::cleanup_stale_artifacts(&home, false).contains(&sentinel));
    assert!(!sentinel.exists());

    let _ = fs::remove_dir_all(&home);
}

// Pitfall 5: bounding one secret call is not enough — every load path is
// bounded, including a mix of fast, failing and hanging loads.
#[test]
fn every_secret_read_path_is_bounded_not_just_one() {
    let home = temp_home("all-bounded");
    let mut behaviors = HashMap::new();
    // First key succeeds instantly (a naive "wrap the first read in a
    // timeout" implementation would pass on this one and hang on the rest).
    behaviors.insert("github-token".to_owned(), Behavior::Ok);
    behaviors.insert("daemon-token".to_owned(), Behavior::Hang);
    behaviors.insert("webhook-secret".to_owned(), Behavior::Hang);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(ScriptedBackend {
        behaviors,
        calls: Arc::clone(&calls),
    });

    let started = Instant::now();
    let outcome = run_bounded_secret_reads(backend, &keys(), Duration::from_millis(250));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "unbounded reads took {elapsed:?}"
    );
    let SecretProbeOutcome::Unavailable { reason } = &outcome else {
        panic!("expected unavailable from hanging keys, got {outcome:?}");
    };
    assert!(reason.contains("timed out"), "reason: {reason}");
    assert!(reason.contains("daemon-token") && reason.contains("webhook-secret"));
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "every key must be read, on workers"
    );

    // Through the controller: fast error on one key also resolves to a
    // diagnostic quickly (not stuck behind other loads).
    let mut fail_behaviors = HashMap::new();
    fail_behaviors.insert("github-token".to_owned(), Behavior::Ok);
    fail_behaviors.insert(
        "daemon-token".to_owned(),
        Behavior::Fail("org.freedesktop.secrets: service unknown".to_owned()),
    );
    fail_behaviors.insert("webhook-secret".to_owned(), Behavior::Hang);
    let mut ctrl = controller(
        &home,
        10_000,
        Arc::new(ScriptedBackend {
            behaviors: fail_behaviors,
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
    );
    ctrl.on_window_created();
    ctrl.on_first_paint();
    assert!(pump_until(&mut ctrl, Duration::from_secs(2), |s| {
        matches!(s.secrets, SecretProbeOutcome::Unavailable { .. })
    }));
    let diag = ctrl.diagnostic().unwrap();
    assert!(
        diag.reason.contains("freedesktop.secrets"),
        "{}",
        diag.reason
    );

    // And the full startup through a hanging-all service is bounded too.
    let mut ctrl = controller(&home, 300, Arc::new(NeverRespondingBackend));
    ctrl.on_window_created();
    ctrl.on_first_paint();
    let started = Instant::now();
    assert!(pump_until(&mut ctrl, Duration::from_secs(2), |s| {
        matches!(s.secrets, SecretProbeOutcome::Unavailable { .. })
    }));
    assert!(started.elapsed() < Duration::from_secs(2));

    let _ = fs::remove_dir_all(&home);
}

// End-to-end headless UI: with secrets unavailable, the fleet view renders,
// the diagnostic is visible, and clicking Retry re-probes and recovers once
// the secret service becomes healthy — no restart.
#[test]
fn diagnostic_retry_button_recovers_without_restart_in_ui() {
    let home = temp_home("ui-retry");
    let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let backend = Arc::new(KeyringFlagBackend {
        healthy: Arc::clone(&healthy),
        calls: AtomicUsize::new(0),
    });
    let mut ctrl = controller(&home, 300, backend);
    ctrl.on_window_created();
    let ctrl_rc = Rc::new(RefCell::new(ctrl));
    let mut harness = window_harness(Rc::clone(&ctrl_rc));
    harness.run();

    assert!(pump_until(
        &mut ctrl_rc.borrow_mut(),
        Duration::from_secs(3),
        |s| { matches!(s.secrets, SecretProbeOutcome::Unavailable { .. }) }
    ));
    harness.run();
    assert_fleet_view_rendered(&mut harness);
    harness.get_by_label("Secrets unavailable — secret store could not be read");

    let attempt_before = ctrl_rc.borrow().state().probe_attempt;
    // Operator fixes the keyring, then clicks Retry in the window.
    healthy.store(true, Ordering::SeqCst);
    harness.get_by_label("Retry").click();
    harness.run();

    assert_eq!(ctrl_rc.borrow().state().probe_attempt, attempt_before + 1);
    assert!(pump_until(
        &mut ctrl_rc.borrow_mut(),
        Duration::from_secs(2),
        |s| { matches!(s.secrets, SecretProbeOutcome::Available) }
    ));
    harness.run();
    assert!(ctrl_rc.borrow().diagnostic().is_none());
    assert_fleet_view_rendered(&mut harness);
    // Diagnostic gone once secrets are healthy.
    assert!(harness
        .query_all(By::new().label("Secrets unavailable — secret store could not be read"))
        .next()
        .is_none());

    let _ = fs::remove_dir_all(&home);
}

// The pure outcome type maps TimedOut vs Unavailable cleanly for spans.
#[test]
fn phase_outcome_reasons_and_labels() {
    assert_eq!(PhaseOutcome::Pending.label(), "pending");
    assert_eq!(PhaseOutcome::Ok.label(), "ok");
    assert_eq!(PhaseOutcome::TimedOut.label(), "timeout");
    assert_eq!(
        PhaseOutcome::Unavailable("x".to_owned()).reason(),
        Some("x")
    );
}
