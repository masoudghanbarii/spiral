//! spiral-exec::prompt_delivery — the custom CLI launch wrapper that holds
//! a prompt until process liveness is confirmed (issue #6119).
//!
//! Ties the pure [`PromptGate`] and durable [`PromptHoldingStore`] to the
//! real custom-agent launch path (`spiral_core::harness::Agent` with
//! `Program::Custom`, launched through `harness::command`):
//!
//! - `Mode::On` persists `pending` to disk BEFORE spawning, holds the note
//!   out of the child's stdin during the startup window, confirms liveness
//!   with `Child::try_wait()` on the exact spawned child handle (never from
//!   shell integration marks), and only then writes the note to stdin,
//!   records `delivered` and removes it from the active holding area.
//! - Any pre-spawn failure or exit before the startup window ends restores
//!   the note with a distinct [`RestoreReason`], captures exit status and
//!   stderr (even for self-deleting scripts), and marks the attempt failed.
//! - `(item, attempt)` dedupe runs before spawning: a restored attempt is
//!   never sent a second time under the same attempt number.
//! - `Mode::Shadow` writes the prompt immediately exactly as legacy
//!   delivery does while recording the transitions it *would* have taken
//!   into the separate shadow store and `mode: "shadow"` trace spans.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use spiral_core::factory::Mode;
use spiral_core::failure_cause::select;
use spiral_core::harness::{Agent, May, Program, Said};
use spiral_core::prompt_delivery::{PromptGate, PromptState, RestoreReason};
use spiral_core::redact::redact;
use spiral_core::span::{ItemRef, Span};
use spiral_store::prompt_delivery::PromptHoldingStore;
use spiral_store::trace::TraceStore;

use crate::harness::{command as harness_command, Group, Job};
use crate::mcp::Delivery;

/// Default liveness window a custom launch must survive before delivery.
pub const DEFAULT_STARTUP_WINDOW: Duration = Duration::from_secs(3);
/// Default interval between OS child-liveness probes during the window.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(25);

const MAX_STDERR_BYTES: usize = 64 * 1024;
const STDERR_FLUSH: Duration = Duration::from_millis(500);
const LOOK: Duration = Duration::from_millis(100);
const LAST: Duration = Duration::from_millis(500);
const GRACE: Duration = Duration::from_secs(5);

static WINDOWS_SEQ: AtomicU64 = AtomicU64::new(0);

/// Startup-window and polling configuration for the launch wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateTiming {
    pub startup_window: Duration,
    pub poll_interval: Duration,
}

impl Default for GateTiming {
    fn default() -> Self {
        Self {
            startup_window: DEFAULT_STARTUP_WINDOW,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

/// A shell-integration finish mark, kept strictly diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellFinishMark {
    /// PID the mark names (may be an inner or outer shell's PID).
    pub process_id: u32,
    /// Whether shell attach had completed when the mark fired.
    pub attach_complete: bool,
}

/// Scope mark telemetry to the specific launched root process and marks
/// that arrived after attach completed.
pub fn scoped_marks_for_root(marks: &[ShellFinishMark], root_pid: u32) -> Vec<&ShellFinishMark> {
    marks
        .iter()
        .filter(|mark| mark.process_id == root_pid && mark.attach_complete)
        .collect()
}

/// The liveness decision. Shell marks never prove delivery: even a mark
/// scoped to the root PID cannot stand in for process liveness. Only
/// `process_alive` (observed via `Child::try_wait()` on the exact spawned
/// handle) AND `window_elapsed` confirm.
pub fn liveness_confirmed(
    process_alive: bool,
    window_elapsed: bool,
    marks: &[ShellFinishMark],
    root_pid: u32,
) -> bool {
    let _root_scoped_count = scoped_marks_for_root(marks, root_pid).len();
    process_alive && window_elapsed
}

/// Recognize sign-in vs configuration failure text on stderr, if named.
pub fn classify_stderr(stderr: &str) -> Option<RestoreReason> {
    let lower = stderr.to_ascii_lowercase();
    const SIGN_IN: [&str; 12] = [
        "sign in",
        "sign-in",
        "log in",
        "not logged in",
        "login required",
        "unauthorized",
        "authentication failed",
        "authentication required",
        "authentication error",
        "invalid api key",
        "api key is invalid",
        "token expired",
    ];
    if SIGN_IN.iter().any(|needle| lower.contains(needle)) {
        return Some(RestoreReason::SignInFailure);
    }
    const BAD_CONFIG: [&str; 12] = [
        "invalid config",
        "invalid configuration",
        "bad config",
        "configuration error",
        "config error",
        "config parse",
        "failed to parse config",
        "unknown option",
        "unrecognized option",
        "unknown flag",
        "unrecognized argument",
        "unknown argument",
    ];
    if BAD_CONFIG.iter().any(|needle| lower.contains(needle)) {
        return Some(RestoreReason::BadConfig);
    }
    None
}

/// Classify an early process exit (before the startup window closed).
/// Even exit code 0 exiting inside the window is `EarlyExit`: the launch
/// never proved it stayed alive long enough to receive work.
pub fn classify_early_exit(stderr: &str, _exit_code: Option<i64>) -> RestoreReason {
    classify_stderr(stderr).unwrap_or(RestoreReason::EarlyExit)
}

fn classify_command_error(detail: &str) -> RestoreReason {
    if detail.contains("is not installed") {
        RestoreReason::MissingBinary
    } else {
        RestoreReason::BadConfig
    }
}

fn classify_spawn_error(error: &io::Error) -> RestoreReason {
    if error.kind() == io::ErrorKind::NotFound {
        RestoreReason::MissingBinary
    } else {
        RestoreReason::LaunchFailed
    }
}

/// What one custom launch did with the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// `Mode::Off`: note written immediately on spawn, gate inactive.
    Passthrough,
    /// `Mode::On`: liveness confirmed past the startup window and note
    /// released to the agent; removed from the active holding area.
    Delivered { pid: u32 },
    /// `Mode::On`: note restored to the holding store with reason.
    Restored {
        reason: RestoreReason,
        exit_code: Option<i64>,
        stderr: String,
    },
    /// `Mode::Shadow`: prompt written immediately (delivery unchanged);
    /// shadow store and spans recorded what the gate would have done.
    Shadow {
        note_sent_immediately: bool,
        would_restore: Option<RestoreReason>,
    },
    /// Live `(item, attempt)` was already held, delivered or restored: no
    /// process was spawned and the prompt was not written a second time.
    DuplicateSuppressed { state: PromptState },
    /// Durable holding-store write failed before spawn; nothing launched.
    PersistenceFailed { detail: String },
}

/// A custom CLI agent launch to put under the delivery-confirmation gate.
#[derive(Clone, Copy)]
pub struct CustomLaunch<'a> {
    pub item: &'a ItemRef,
    pub attempt: u64,
    pub agent: &'a Agent,
    pub may: May,
    pub dir: &'a Path,
    /// The review note / operator prompt held by the gate.
    pub note: &'a str,
    pub session: Option<&'a str>,
    pub key: Option<&'a str>,
    pub mcp: Option<&'a Delivery>,
    pub run: Option<u64>,
    pub factory_version: &'a str,
}

/// Result of [`launch_custom_confirmed`]: the outcome, the spans this
/// transition emitted (also appended to `TraceStore` when given), and the
/// still-running child when one is alive to keep talking to.
pub struct LaunchResult {
    pub outcome: LaunchOutcome,
    pub spans: Vec<Span>,
    pub child: Option<LaunchedChild>,
}

/// Handle to a spawned custom agent whose stdout/stderr are drained on
/// background threads so a chatty process never blocks on a full pipe.
pub struct LaunchedChild {
    group: Group,
    pub pid: u32,
    stdin: Option<ChildStdin>,
    stdout_rx: Receiver<String>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    stderr_done_rx: Receiver<()>,
    windows: PathBuf,
}

impl LaunchedChild {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Observed OS liveness of the exact spawned process handle.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.group.0.try_wait(), Ok(None))
    }

    pub fn stderr_snapshot(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buf.lock().unwrap_or_else(|e| e.into_inner()))
            .into_owned()
    }

    pub fn stdout_lines(&self) -> Vec<String> {
        self.stdout_rx.try_iter().collect()
    }

    /// Write the prompt to the child's stdin once, then close stdin (EOF).
    fn send_note(&mut self, note: &str) {
        if let Some(mut stdin) = self.stdin.take() {
            let text = note.to_string();
            std::thread::spawn(move || {
                let _ = stdin.write_all(text.as_bytes());
            });
        }
    }
}

/// Context for [`run_gated`]: which `(item, attempt)` this launch is and
/// where to persist holding state and spans.
pub struct RunGateContext<'a> {
    pub item: &'a ItemRef,
    pub attempt: u64,
    pub factory_version: &'a str,
    pub gate: &'a mut PromptGate,
    pub holding: &'a PromptHoldingStore,
    pub trace: Option<&'a TraceStore>,
    pub marks: &'a [ShellFinishMark],
    pub timing: GateTiming,
}

impl<'a> RunGateContext<'a> {
    pub fn new(
        item: &'a ItemRef,
        attempt: u64,
        factory_version: &'a str,
        gate: &'a mut PromptGate,
        holding: &'a PromptHoldingStore,
    ) -> Self {
        Self {
            item,
            attempt,
            factory_version,
            gate,
            holding,
            trace: None,
            marks: &[],
            timing: GateTiming::default(),
        }
    }

    pub fn with_trace(mut self, trace: &'a TraceStore) -> Self {
        self.trace = Some(trace);
        self
    }

    pub fn with_timing(mut self, timing: GateTiming) -> Self {
        self.timing = timing;
        self
    }

    pub fn with_marks(mut self, marks: &'a [ShellFinishMark]) -> Self {
        self.marks = marks;
        self
    }
}

struct SpawnFailure {
    reason: RestoreReason,
    detail: String,
}

fn spawn_process(spec: &CustomLaunch<'_>) -> Result<LaunchedChild, SpawnFailure> {
    if spec.agent.program == Program::Custom && spec.agent.command.is_empty() {
        return Err(SpawnFailure {
            reason: RestoreReason::BadConfig,
            detail: "the custom agent has an empty launch command".into(),
        });
    }
    let mut cmd = harness_command(
        spec.agent,
        spec.may,
        spec.session,
        spec.dir,
        spec.key,
        spec.mcp,
    )
    .map_err(|detail| {
        let reason = classify_command_error(&detail);
        SpawnFailure { reason, detail }
    })?;
    cmd.current_dir(spec.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let windows = std::env::temp_dir().join(format!(
        "spiral-windows-{}-{}",
        std::process::id(),
        WINDOWS_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let home = spiral_store::trace::spiral_home();
    crate::headless::apply(&mut cmd, &home, Some(&windows));
    let mut group = Group::start(&mut cmd).map_err(|error| {
        let _ = crate::headless::take(&windows);
        SpawnFailure {
            reason: classify_spawn_error(&error),
            detail: error.to_string(),
        }
    })?;
    let pid = group.0.id();
    let stdin = group.0.stdin.take();
    let stdout = group.0.stdout.take();
    let stderr = group.0.stderr.take();

    let (tell, stdout_rx) = channel();
    std::thread::spawn(move || {
        if let Some(out) = stdout {
            for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
                if tell
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    let stderr_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let thread_buf = Arc::clone(&stderr_buf);
    let (stderr_done_tx, stderr_done_rx) = channel();
    std::thread::spawn(move || {
        if let Some(mut err) = stderr {
            let mut buf = [0u8; 8192];
            loop {
                match err.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut held = thread_buf.lock().unwrap_or_else(|e| e.into_inner());
                        if held.len() < MAX_STDERR_BYTES {
                            let room = MAX_STDERR_BYTES - held.len();
                            held.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            }
        }
        let _ = stderr_done_tx.send(());
    });

    Ok(LaunchedChild {
        group,
        pid,
        stdin,
        stdout_rx,
        stderr_buf,
        stderr_done_rx,
        windows,
    })
}

/// Launch a custom CLI command under the prompt delivery gate.
pub fn launch_custom_confirmed(
    spec: &CustomLaunch<'_>,
    gate: &mut PromptGate,
    holding: &PromptHoldingStore,
    trace: Option<&TraceStore>,
    marks: &[ShellFinishMark],
    timing: GateTiming,
) -> io::Result<LaunchResult> {
    // Dedupe before any side effect in live `On` mode: a restored (or
    // pending, or delivered) attempt never sends the same note twice.
    if gate.mode == Mode::On {
        if let Some(existing) = gate.live.record(spec.item, spec.attempt) {
            return Ok(LaunchResult {
                outcome: LaunchOutcome::DuplicateSuppressed {
                    state: existing.state,
                },
                spans: Vec::new(),
                child: None,
            });
        }
    }

    if gate.mode == Mode::Off {
        let mut child = spawn_process(spec).map_err(|failure| io::Error::other(failure.detail))?;
        child.send_note(spec.note);
        return Ok(LaunchResult {
            outcome: LaunchOutcome::Passthrough,
            spans: Vec::new(),
            child: Some(child),
        });
    }

    let live_on = gate.mode == Mode::On;
    let ts = now_ts();
    let mut emitted = gate.hold(
        spec.item,
        spec.attempt,
        spec.note,
        spec.run,
        &ts,
        spec.factory_version,
    );
    if live_on {
        if let Err(error) = holding.save(&gate.live) {
            let detail = format!("could not persist prompt holding store: {error}");
            emitted.clear();
            return Ok(LaunchResult {
                outcome: LaunchOutcome::PersistenceFailed { detail },
                spans: Vec::new(),
                child: None,
            });
        }
    }
    append_spans(trace, &emitted)?;

    let mut child = match spawn_process(spec) {
        Ok(child) => child,
        Err(failure) => {
            let ts = now_ts();
            let safe = scrub(&failure.detail, spec.key);
            let restore_spans = gate.restore(
                spec.item,
                spec.attempt,
                failure.reason,
                &safe,
                None,
                spec.run,
                &ts,
                spec.factory_version,
            );
            if live_on {
                holding.save(&gate.live)?;
            }
            append_spans(trace, &restore_spans)?;
            emitted.extend(restore_spans);
            return Ok(LaunchResult {
                outcome: if live_on {
                    LaunchOutcome::Restored {
                        reason: failure.reason,
                        exit_code: None,
                        stderr: safe,
                    }
                } else {
                    LaunchOutcome::Shadow {
                        note_sent_immediately: false,
                        would_restore: Some(failure.reason),
                    }
                },
                spans: emitted,
                child: None,
            });
        }
    };

    if !live_on {
        // Shadow keeps legacy delivery: prompt goes to stdin right now.
        child.send_note(spec.note);
    }

    enum Probe {
        Confirmed,
        Exited(ExitStatus),
        WaitError(String),
    }
    let start = Instant::now();
    let probe = loop {
        match child.group.0.try_wait() {
            Ok(Some(status)) => break Probe::Exited(status),
            Err(error) => break Probe::WaitError(error.to_string()),
            Ok(None) => {}
        }
        let window_elapsed = start.elapsed() >= timing.startup_window;
        if liveness_confirmed(true, window_elapsed, marks, child.pid) {
            break Probe::Confirmed;
        }
        std::thread::sleep(timing.poll_interval.max(Duration::from_millis(1)));
    };

    let ts = now_ts();
    match probe {
        Probe::Confirmed => {
            if live_on {
                // Release the note ONLY now, after liveness is proven.
                child.send_note(spec.note);
            }
            let deliver_spans = gate.deliver(
                spec.item,
                spec.attempt,
                child.pid,
                spec.run,
                &ts,
                spec.factory_version,
            );
            if live_on {
                holding.save(&gate.live)?;
            }
            append_spans(trace, &deliver_spans)?;
            emitted.extend(deliver_spans);
            Ok(LaunchResult {
                outcome: if live_on {
                    LaunchOutcome::Delivered { pid: child.pid }
                } else {
                    LaunchOutcome::Shadow {
                        note_sent_immediately: true,
                        would_restore: None,
                    }
                },
                spans: emitted,
                child: Some(child),
            })
        }
        Probe::Exited(status) => {
            let _ = child.stderr_done_rx.recv_timeout(STDERR_FLUSH);
            let exit_code = status.code().map(i64::from);
            let raw_stderr = child.stderr_snapshot();
            let reason = classify_early_exit(&raw_stderr, exit_code);
            restore_after_failure(
                spec,
                gate,
                holding,
                trace,
                live_on,
                reason,
                &raw_stderr,
                exit_code,
                Some(child),
                emitted,
            )
        }
        Probe::WaitError(message) => restore_after_failure(
            spec,
            gate,
            holding,
            trace,
            live_on,
            RestoreReason::LaunchFailed,
            &message,
            None,
            Some(child),
            emitted,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn restore_after_failure(
    spec: &CustomLaunch<'_>,
    gate: &mut PromptGate,
    holding: &PromptHoldingStore,
    trace: Option<&TraceStore>,
    live_on: bool,
    reason: RestoreReason,
    raw_detail: &str,
    exit_code: Option<i64>,
    child: Option<LaunchedChild>,
    mut emitted: Vec<Span>,
) -> io::Result<LaunchResult> {
    let safe = scrub(raw_detail, spec.key);
    let detail = if safe.trim().is_empty() {
        format!("exited before startup window completed (exit code {exit_code:?})")
    } else {
        safe.clone()
    };
    let ts = now_ts();
    let restore_spans = gate.restore(
        spec.item,
        spec.attempt,
        reason,
        &detail,
        exit_code,
        spec.run,
        &ts,
        spec.factory_version,
    );
    if live_on {
        holding.save(&gate.live)?;
    }
    append_spans(trace, &restore_spans)?;
    emitted.extend(restore_spans);
    // Status and stderr are already captured; dropping `Group` cleans up
    // any nested shell / background members still holding the group.
    drop(child);
    Ok(LaunchResult {
        outcome: if live_on {
            LaunchOutcome::Restored {
                reason,
                exit_code,
                stderr: detail,
            }
        } else {
            LaunchOutcome::Shadow {
                note_sent_immediately: true,
                would_restore: Some(reason),
            }
        },
        spans: emitted,
        child: None,
    })
}

/// Run a custom job to completion through the confirmation gate, returning
/// [`Said`] on success exactly like `harness::run`. Restored prompts fail
/// the run with their reason while the note stays safe in the holding
/// store. Non-custom agents and `Mode::Off` use `harness::run` verbatim.
pub fn run_gated(job: Job<'_>, ctx: &mut RunGateContext<'_>) -> Result<Said, String> {
    if job.agent.program != Program::Custom || ctx.gate.mode == Mode::Off {
        return crate::harness::run(job);
    }
    let title = job.agent.program.title();
    let run_id = job
        .run_id
        .or_else(spiral_core::filled_values::ambient_run_id);
    let _secrets_guard = SecretsGuard(run_id);
    if let Some(id) = run_id {
        if let Some(key) = job.key {
            let _ = spiral_core::filled_values::inject_live(id, key);
        }
        if let Some(given) = job.mcp {
            for (_, value) in &given.env {
                let _ = spiral_core::filled_values::inject_live(id, value.as_str());
            }
        }
    }

    let spec = CustomLaunch {
        item: ctx.item,
        attempt: ctx.attempt,
        agent: job.agent,
        may: job.may,
        dir: job.dir,
        note: job.prompt,
        session: job.session,
        key: job.key,
        mcp: job.mcp,
        run: job.run_id,
        factory_version: ctx.factory_version,
    };
    let result = launch_custom_confirmed(
        &spec,
        ctx.gate,
        ctx.holding,
        ctx.trace,
        ctx.marks,
        ctx.timing,
    )
    .map_err(|error| format!("prompt delivery gate error: {error}"))?;

    let child = match (result.outcome, result.child) {
        (LaunchOutcome::Delivered { .. }, Some(child))
        | (LaunchOutcome::Shadow { .. }, Some(child))
        | (LaunchOutcome::Passthrough, Some(child)) => child,
        (
            LaunchOutcome::Restored {
                reason,
                exit_code,
                stderr,
            },
            _,
        ) => {
            return Err(format!(
                "{title} prompt delivery failed ({reason}, exit {exit_code:?}); note held in prompt store. {stderr}"
            ));
        }
        (LaunchOutcome::DuplicateSuppressed { state }, _) => {
            return Err(format!(
                "prompt attempt {} already recorded ({state}); refusing duplicate send",
                ctx.attempt
            ));
        }
        (LaunchOutcome::PersistenceFailed { detail }, _) => {
            return Err(format!("prompt holding store write failed: {detail}"));
        }
        _ => return Err(format!("{title} did not start.")),
    };

    finish_run(job, child, title)
}

/// Keep filled-values registry entries alive only while `run_gated` runs,
/// purging on every exit path (issue #1641 parity with `harness::run`).
struct SecretsGuard(Option<u64>);

impl Drop for SecretsGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            spiral_core::filled_values::purge_live_run(id);
        }
    }
}

fn finish_run(job: Job<'_>, child: LaunchedChild, title: &str) -> Result<Said, String> {
    let LaunchedChild {
        mut group,
        stdout_rx,
        stderr_buf,
        stderr_done_rx,
        windows,
        ..
    } = child;
    let none = Delivery::default();
    let mcp = job.mcp.unwrap_or(&none);
    let keys = mcp.env.iter().map(|(_, key)| key.as_str());
    let keys: Vec<&str> = keys.chain(job.key).filter(|key| !key.is_empty()).collect();
    let unkeyed = |text: &str| {
        keys.iter()
            .fold(text.to_string(), |text, key| text.replace(key, "[key]"))
    };
    let run_id = job
        .run_id
        .or_else(spiral_core::filled_values::ambient_run_id);
    let stream_scrubber = run_id.and_then(spiral_core::filled_values::live_run_scrubber_if_live);
    let struck = |text: &str| {
        let base = redact(&unkeyed(text));
        match &stream_scrubber {
            Some(scrubber) => scrubber.scrub(&base),
            None => base,
        }
    };
    let mut said = Said {
        mcp: mcp.names.clone(),
        ..Said::default()
    };
    if !said.mcp.is_empty() {
        let _ = writeln!(job.log, "MCP servers given: {}", said.mcp.join(", "));
    }
    let program = job.agent.program;
    let log = &mut *job.log;
    let mut hear = |line: String| {
        let clean = unkeyed(&line);
        said.hear(program, &clean);
        let _ = writeln!(log, "{}", struck(&clean));
    };

    let end = Instant::now() + job.limit;
    let status = loop {
        match stdout_rx.recv_timeout(LOOK) {
            Ok(line) => hear(line),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(LOOK),
        }
        match group.0.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => break Err(error.to_string()),
        }
        if (job.stop)() {
            break Err("It was stopped.".into());
        }
        if Instant::now() >= end {
            let minutes = job.limit.as_secs() / 60;
            break Err(format!("{title} was not done after {minutes} minutes."));
        }
    };
    drop(group);
    let refused = crate::headless::take(&windows);
    let last = Instant::now() + GRACE;
    while Instant::now() < last {
        match stdout_rx.recv_timeout(LAST) {
            Ok(line) => hear(line),
            Err(_) => break,
        }
    }
    for tried in refused {
        let line = struck(&tried.command);
        let _ = writeln!(job.log, "blocked window ({}): {line}", struck(tried.reason));
    }
    let status: ExitStatus = status?;
    let _ = stderr_done_rx.recv_timeout(LAST);
    let stderr_text =
        String::from_utf8_lossy(&stderr_buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    if let Some(why) = &said.error {
        return Err(format!("{title}: {}", struck(why)));
    }
    if !status.success() {
        let errors = stderr_text;
        let stdout = match program {
            Program::Custom => said.text.as_str(),
            _ => "",
        };
        let last = select(&errors)
            .or_else(|| select(stdout))
            .or_else(|| errors.lines().rev().find(|line| !line.trim().is_empty()));
        let last = last.map_or("It said nothing.".to_string(), struck);
        return Err(format!("{title} ended with an error. {last}"));
    }
    said.text = struck(&said.text);
    Ok(said)
}

fn append_spans(trace: Option<&TraceStore>, spans: &[Span]) -> io::Result<()> {
    if let Some(trace) = trace {
        for span in spans {
            trace.append(span)?;
        }
    }
    Ok(())
}

fn now_ts() -> String {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => {
            let base = spiral_core::filled_values::format_rfc3339_utc(elapsed.as_secs());
            let trimmed = base.strip_suffix('Z').unwrap_or(&base);
            format!("{trimmed}.{:09}Z", elapsed.subsec_nanos())
        }
        Err(_) => spiral_core::filled_values::format_rfc3339_utc(0),
    }
}

fn scrub(text: &str, key: Option<&str>) -> String {
    let unkeyed = match key.filter(|key| !key.is_empty()) {
        Some(key) => text.replace(key, "[key]"),
        None => text.to_string(),
    };
    let clean = redact(&unkeyed);
    let char_count = clean.chars().count();
    if char_count <= 2000 {
        clean
    } else {
        clean.chars().skip(char_count - 2000).collect()
    }
}
