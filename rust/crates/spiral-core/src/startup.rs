//! `spiral_core::startup` — the pure startup sequence and secret-store
//! probe state holder (issue #5165).
//!
//! The desktop window and the fleet view must come up regardless of the
//! secret service's state. This module holds only data and transitions:
//! time and durations arrive as parameters, and filesystem, process and
//! clock work stay in `spiral-app`. Enforced by `tests/purity.rs`.

use std::time::Duration;

/// How many rapid, unclean launches inside [`LAUNCH_LOOP_WINDOW_MS`]
/// count as a launch loop (issue #5165, pitfall 4).
pub const LAUNCH_LOOP_THRESHOLD: u32 = 3;

/// The window a burst of unclean launches is measured over, in ms.
pub const LAUNCH_LOOP_WINDOW_MS: u64 = 60_000;

/// The explicit startup sequence, in the only order it may run.
///
/// `WindowCreation` and `FirstPaint` always precede `SecretStoreProbe`:
/// nothing on the window or renderer bootstrap path may wait on the
/// secret store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPhase {
    ProcessStart,
    WindowCreation,
    FirstPaint,
    SecretStoreProbe,
    SecretStoreResolved,
}

impl StartupPhase {
    pub const ALL: [StartupPhase; 5] = [
        StartupPhase::ProcessStart,
        StartupPhase::WindowCreation,
        StartupPhase::FirstPaint,
        StartupPhase::SecretStoreProbe,
        StartupPhase::SecretStoreResolved,
    ];

    /// Stable machine name, used in trace span attrs and diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            StartupPhase::ProcessStart => "process_start",
            StartupPhase::WindowCreation => "window_creation",
            StartupPhase::FirstPaint => "first_paint",
            StartupPhase::SecretStoreProbe => "secret_store_probe",
            StartupPhase::SecretStoreResolved => "secret_store_resolved",
        }
    }

    /// Operator-facing step label for the diagnostic surface.
    pub const fn label(self) -> &'static str {
        match self {
            StartupPhase::ProcessStart => "Process start",
            StartupPhase::WindowCreation => "Window creation",
            StartupPhase::FirstPaint => "First paint",
            StartupPhase::SecretStoreProbe => "Secret-store probe",
            StartupPhase::SecretStoreResolved => "Secret-store resolved",
        }
    }
}

/// The outcome of a startup phase (carried onto the phase's span).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseOutcome {
    /// The phase started but has not finished — a pending-step record so
    /// a stalled launch is distinguishable from a crash.
    Pending,
    Ok,
    Failed(String),
    Unavailable(String),
    TimedOut,
}

impl PhaseOutcome {
    pub fn label(&self) -> &str {
        match self {
            PhaseOutcome::Pending => "pending",
            PhaseOutcome::Ok => "ok",
            PhaseOutcome::Failed(_) => "failed",
            PhaseOutcome::Unavailable(_) => "unavailable",
            PhaseOutcome::TimedOut => "timeout",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            PhaseOutcome::Failed(reason) | PhaseOutcome::Unavailable(reason) => Some(reason),
            _ => None,
        }
    }
}

/// What the secret-store probe has found so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretProbeOutcome {
    Pending,
    Available,
    Unavailable { reason: String },
}

/// One recorded startup phase transition, with duration and outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseRecord {
    pub phase: StartupPhase,
    pub outcome: PhaseOutcome,
    pub duration_ms: u64,
    pub attempt: u64,
}

/// Why a secret probe could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupOrderError {
    /// Window creation and first paint must both complete first.
    BeforeFirstPaint,
}

impl std::fmt::Display for StartupOrderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartupOrderError::BeforeFirstPaint => write!(
                f,
                "secret-store probe refused before window creation and first paint"
            ),
        }
    }
}

/// What `StartupState::diagnostic` offers the screen: a pure view model
/// painted as-is by `spiral-app` (ADR-0001 D15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupDiagnostic {
    /// Machine name of the phase that is pending or failed.
    pub phase: &'static str,
    /// Human label of that phase.
    pub phase_label: &'static str,
    pub pending: bool,
    pub headline: String,
    pub reason: String,
    pub can_retry: bool,
}

/// The pure state holder for startup progress and the secret-store
/// probe outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupState {
    pub current: StartupPhase,
    pub window_created: bool,
    pub first_paint_done: bool,
    pub secrets: SecretProbeOutcome,
    pub probe_attempt: u64,
    /// Set when a burst of unclean launches looks like a launch loop;
    /// automatic session recovery is held back until the operator
    /// retries or exits cleanly.
    pub loop_detected: bool,
    pub last_cleanup: Vec<String>,
    pub records: Vec<PhaseRecord>,
}

impl Default for StartupState {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupState {
    pub fn new() -> Self {
        Self {
            current: StartupPhase::ProcessStart,
            window_created: false,
            first_paint_done: false,
            secrets: SecretProbeOutcome::Pending,
            probe_attempt: 0,
            loop_detected: false,
            last_cleanup: Vec::new(),
            records: Vec::new(),
        }
    }

    pub fn record(&mut self, phase: StartupPhase, outcome: PhaseOutcome, duration: Duration) {
        self.current = phase;
        self.records.push(PhaseRecord {
            phase,
            outcome,
            duration_ms: duration.as_millis().min(u128::from(u64::MAX)) as u64,
            attempt: self.probe_attempt,
        });
    }

    /// Mark the process start phase finished (before window creation).
    pub fn mark_process_started(&mut self, duration: Duration) {
        self.record(StartupPhase::ProcessStart, PhaseOutcome::Ok, duration);
    }

    /// Mark window creation finished. No secret work has begun yet.
    pub fn mark_window_created(&mut self, duration: Duration) {
        self.window_created = true;
        self.record(StartupPhase::WindowCreation, PhaseOutcome::Ok, duration);
    }

    /// Mark the first paint finished. Only after this point may a
    /// secret-store lookup begin.
    pub fn mark_first_paint(&mut self, duration: Duration) {
        self.first_paint_done = true;
        self.record(StartupPhase::FirstPaint, PhaseOutcome::Ok, duration);
    }

    /// Start a secret-store probe. Refuses outright unless window
    /// creation and first paint have both completed — the invariant that
    /// keeps a missing or hung secret service from bricking the window.
    ///
    /// Also records a `Pending` record immediately, so a probe that never
    /// answers still leaves a pending-step trace event behind.
    pub fn begin_secret_probe(&mut self) -> Result<u64, StartupOrderError> {
        if !self.window_created || !self.first_paint_done {
            return Err(StartupOrderError::BeforeFirstPaint);
        }
        self.probe_attempt += 1;
        self.secrets = SecretProbeOutcome::Pending;
        self.record(
            StartupPhase::SecretStoreProbe,
            PhaseOutcome::Pending,
            Duration::ZERO,
        );
        Ok(self.probe_attempt)
    }

    /// Settle a probe attempt started by `begin_secret_probe`.
    /// Late answers from superseded attempts (an earlier retry still
    /// finishing on its worker) are ignored.
    pub fn resolve_secret_probe(
        &mut self,
        attempt: u64,
        outcome: SecretProbeOutcome,
        duration: Duration,
    ) {
        if attempt != self.probe_attempt {
            return;
        }
        self.secrets = outcome.clone();
        let phase_outcome = match &outcome {
            SecretProbeOutcome::Available => PhaseOutcome::Ok,
            SecretProbeOutcome::Unavailable { reason } => {
                if reason.starts_with("timed out") {
                    PhaseOutcome::TimedOut
                } else {
                    PhaseOutcome::Unavailable(reason.clone())
                }
            }
            SecretProbeOutcome::Pending => PhaseOutcome::Pending,
        };
        self.record(
            StartupPhase::SecretStoreProbe,
            phase_outcome.clone(),
            duration,
        );
        self.record(
            StartupPhase::SecretStoreResolved,
            match self.secrets {
                SecretProbeOutcome::Available => PhaseOutcome::Ok,
                SecretProbeOutcome::Unavailable { .. } => phase_outcome.clone(),
                SecretProbeOutcome::Pending => PhaseOutcome::Pending,
            },
            duration,
        );
        self.current = StartupPhase::SecretStoreResolved;
    }

    /// The diagnostic surface's view model: `Some` while secrets are
    /// unavailable, while a probe is in flight (pending step), or when a
    /// launch loop was broken; `None` once secrets are healthy and no
    /// loop is active.
    pub fn diagnostic(&self) -> Option<StartupDiagnostic> {
        if self.loop_detected {
            return Some(StartupDiagnostic {
                phase: self.current.name(),
                phase_label: self.current.label(),
                pending: false,
                headline: "Repeated launch loop broken — stale state cleared".to_owned(),
                reason: "Several unclean launches happened in a row. Session recovery and secret loading were held back; retry when ready.".to_owned(),
                can_retry: true,
            });
        }
        match &self.secrets {
            SecretProbeOutcome::Available => None,
            SecretProbeOutcome::Pending => {
                if !self.first_paint_done {
                    return None;
                }
                Some(StartupDiagnostic {
                    phase: StartupPhase::SecretStoreProbe.name(),
                    phase_label: StartupPhase::SecretStoreProbe.label(),
                    pending: true,
                    headline: "Secret-store probe in progress".to_owned(),
                    reason: "Window and fleet view are live; waiting on the secret store in the background with a deadline.".to_owned(),
                    can_retry: true,
                })
            }
            SecretProbeOutcome::Unavailable { reason } => Some(StartupDiagnostic {
                phase: StartupPhase::SecretStoreResolved.name(),
                phase_label: StartupPhase::SecretStoreResolved.label(),
                pending: false,
                headline: "Secrets unavailable — secret store could not be read".to_owned(),
                reason: reason.clone(),
                can_retry: true,
            }),
        }
    }

    /// Which phase is currently pending or failed, for diagnostics.
    pub fn pending_or_failed_phase(&self) -> Option<&PhaseRecord> {
        self.records.iter().rev().find(|record| {
            !matches!(record.outcome, PhaseOutcome::Ok) && record.attempt == self.probe_attempt
                || matches!(record.outcome, PhaseOutcome::Pending)
        })
    }
}

/// Persistent record of rapid unclean launches, serialised by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LaunchHistory {
    pub rapid_count: u32,
    pub window_start_ms: u64,
}

/// The decision after recording one launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchDecision {
    pub history: LaunchHistory,
    pub clean_previous: bool,
    pub loop_detected: bool,
}

/// Record a launch at `now_ms`. `clean_previous` is true only when the
/// previous run wrote its clean-exit marker. Rapid unclean launches
/// inside [`LAUNCH_LOOP_WINDOW_MS`] trip [`LAUNCH_LOOP_THRESHOLD`].
pub fn record_launch(now_ms: u64, clean_previous: bool, history: LaunchHistory) -> LaunchDecision {
    let in_window = now_ms.saturating_sub(history.window_start_ms) <= LAUNCH_LOOP_WINDOW_MS;
    let (rapid_count, window_start_ms) = if clean_previous || !in_window {
        (1, now_ms)
    } else {
        (
            history.rapid_count.saturating_add(1),
            history.window_start_ms,
        )
    };
    let loop_detected = !clean_previous && rapid_count >= LAUNCH_LOOP_THRESHOLD;
    LaunchDecision {
        history: LaunchHistory {
            rapid_count,
            window_start_ms,
        },
        clean_previous,
        loop_detected,
    }
}

/// Format epoch milliseconds as RFC 3339 UTC with millisecond precision
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`), pure date math.
pub fn format_epoch_ms_utc(epoch_ms: u64) -> String {
    let secs = (epoch_ms / 1000) as i64;
    let millis = epoch_ms % 1000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Build the fleet-level `startup_phase` span for one phase record
/// (issue #5165). `item` is `None`, so the span lands in the fleet trace
/// file and never alters any work item's fold. `factory` carries the
/// factory version (and is mirrored into `attrs.factory_version`).
pub fn startup_phase_span(
    id_seed: &str,
    ts: String,
    factory: &str,
    record: &PhaseRecord,
) -> crate::span::Span {
    use crate::span::{span_id, Span, Stage};
    use serde_json::{json, Map, Value};

    let mut attrs = Map::new();
    attrs.insert(
        "phase".into(),
        Value::String(record.phase.name().to_owned()),
    );
    attrs.insert("outcome".into(), json!(record.outcome.label()));
    attrs.insert("duration_ms".into(), json!(record.duration_ms));
    attrs.insert("attempt".into(), json!(record.attempt));
    attrs.insert(
        "pending".into(),
        json!(matches!(record.outcome, PhaseOutcome::Pending)),
    );
    attrs.insert("factory_version".into(), json!(factory));
    if let Some(reason) = record.outcome.reason() {
        attrs.insert("reason".into(), json!(reason));
    }
    let raw_id = format!(
        "{id_seed}:{}:{}:{}:{}",
        record.attempt,
        record.phase.name(),
        record.outcome.label(),
        record.duration_ms
    );
    Span::new(
        span_id("spiral.startup", &raw_id),
        ts,
        None,
        None,
        Stage::Run,
        "startup_phase",
        "spiral",
        factory,
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_is_refused_before_window_and_first_paint() {
        let mut state = StartupState::new();
        assert_eq!(
            state.begin_secret_probe(),
            Err(StartupOrderError::BeforeFirstPaint)
        );
        state.mark_process_started(Duration::from_millis(1));
        state.mark_window_created(Duration::from_millis(5));
        // Window exists, but no first paint yet: still refused.
        assert_eq!(
            state.begin_secret_probe(),
            Err(StartupOrderError::BeforeFirstPaint)
        );
        state.mark_first_paint(Duration::from_millis(8));
        assert_eq!(state.begin_secret_probe(), Ok(1));
    }

    #[test]
    fn unavailable_probe_yields_diagnostic_and_pending_then_resolved_records() {
        let mut state = StartupState::new();
        state.mark_window_created(Duration::from_millis(2));
        state.mark_first_paint(Duration::from_millis(3));
        let attempt = state.begin_secret_probe().unwrap();
        assert!(state.records.iter().any(
            |r| r.phase == StartupPhase::SecretStoreProbe && r.outcome == PhaseOutcome::Pending
        ));
        assert_eq!(
            state.diagnostic().unwrap().phase,
            StartupPhase::SecretStoreProbe.name()
        );

        state.resolve_secret_probe(
            attempt,
            SecretProbeOutcome::Unavailable {
                reason: "timed out after 300 ms".into(),
            },
            Duration::from_millis(300),
        );
        let diag = state.diagnostic().unwrap();
        assert!(!diag.pending);
        assert!(diag.can_retry);
        assert_eq!(diag.reason, "timed out after 300 ms");
        assert!(state
            .records
            .iter()
            .any(|r| r.phase == StartupPhase::SecretStoreResolved
                && r.outcome == PhaseOutcome::TimedOut));
        // Retry moves back to Pending and can then succeed.
        let retry = state.begin_secret_probe().unwrap();
        assert_ne!(retry, attempt);
        state.resolve_secret_probe(
            retry,
            SecretProbeOutcome::Available,
            Duration::from_millis(4),
        );
        assert!(state.diagnostic().is_none());
    }

    #[test]
    fn repeated_unclean_launches_break_loop_and_clean_exit_resets() {
        let history = LaunchHistory::default();
        let first = record_launch(1_000, false, history);
        assert!(!first.loop_detected);
        let second = record_launch(2_000, false, first.history);
        assert!(!second.loop_detected);
        let third = record_launch(3_000, false, second.history);
        assert!(third.loop_detected);
        // A clean exit resets the burst.
        let clean = record_launch(4_000, true, third.history);
        assert!(!clean.loop_detected && clean.history.rapid_count == 1);
        // Outside the window also resets.
        let later = record_launch(3_000 + LAUNCH_LOOP_WINDOW_MS + 1, false, third.history);
        assert!(!later.loop_detected);
    }

    #[test]
    fn phase_spans_are_schema_valid_and_tagged() {
        assert_eq!(
            format_epoch_ms_utc(1_796_119_200_000),
            "2026-12-01T10:00:00.000Z"
        );
        let record = PhaseRecord {
            phase: StartupPhase::SecretStoreProbe,
            outcome: PhaseOutcome::Pending,
            duration_ms: 0,
            attempt: 1,
        };
        let span = startup_phase_span(
            "seed",
            format_epoch_ms_utc(1_796_119_200_000),
            "abcdef012345",
            &record,
        );
        assert!(span.validate().is_ok());
        assert!(span.item.is_none());
        assert_eq!(span.factory, "abcdef012345");
        assert_eq!(span.attrs["pending"], serde_json::json!(true));
        assert_eq!(span.attrs["phase"], serde_json::json!("secret_store_probe"));
    }
}
