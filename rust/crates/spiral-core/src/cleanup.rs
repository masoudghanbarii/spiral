//! spiral_core::cleanup - the run's teardown runner (issue #3916).
//!
//! A run accumulates transient state around itself: the queue's
//! in-flight slot, the item's in-flight label and assignee, the fleet
//! sandbox lease, the credential proxy's lease and the token rotation's
//! scheduler. Releasing all of it matters, but no single step of that
//! release is allowed to abort the others - a teardown sequence that
//! stops at its first failure is how runs park (and retry) with debris
//! from the attempt before: live leases, occupied slots and stale
//! entries the next attempt trips over.
//!
//! This module is the one entry point for every release site: the
//! caller registers each teardown operation as a *named step* with a
//! *phase*, then [`CleanupRunner::run`] walks the steps and hands back
//! one [`StepResult`] per step. The contract:
//!
//!   * every registered step is attempted, whatever the earlier steps
//!     did - a synchronous failure (an `Err`, or a panic the step's
//!     implementation lets escape) is caught at the call site here,
//!     never allowed to unwind into the caller's control flow;
//!   * the execution order is the runner's canonical phase order -
//!     [`CleanupPhase::Stream`] first, then [`CleanupPhase::Cache`],
//!     then [`CleanupPhase::Transport`] - explicit in
//!     [`CleanupRunner::run`] and never implied by the position the
//!     steps happened to be registered in (issue #3916: the transport
//!     release executes even when the stream and cache steps both fail
//!     before it);
//!   * one log record per failed step: the caller passes the log sink
//!     to [`CleanupRunner::run`]; the module emits nothing on its own
//!     so a record never prints twice;
//!   * the runner never panics and never returns an error: the result
//!     is advisory, callers log it and move on - a step that failed is
//!     a line in the log, never a failure the run turns into.
//!
//! The daemon-era names map onto the actual teardown surface: the run's
//! observability state (labels, assignee, the queue's in-flight slot)
//! is the stream keys; pooled, reusable resources (the fleet sandbox
//! lease) are the cache entries; live per-run handles (the credential
//! lease, the token scheduler) are the transport releases.
//!
//! Pure glue: takes closures and returns data - no I/O of its own, no
//! clock, no spawning (ADR-0001 D2).

/// The canonical phase a registered teardown step belongs to. The
/// phase - not the registration order - decides when a step runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CleanupPhase {
    /// The run's observability keys: labels, assignee, the queue's
    /// in-flight slot. Fails soft, never holds a handle.
    Stream,
    /// Pooled, reusable state: the fleet sandbox lease going back to
    /// its pool.
    Cache,
    /// Live per-run handles: the credential lease, the token scheduler.
    /// Always the last phase - release even when everything before it
    /// failed.
    Transport,
}

impl CleanupPhase {
    /// The canonical order rank: smaller runs earlier.
    pub fn rank(self) -> u8 {
        match self {
            Self::Stream => 0,
            Self::Cache => 1,
            Self::Transport => 2,
        }
    }
}

/// One step's outcome: the step either succeeded or failed with its
/// error text (the synchronous failure's message, or the panic payload
/// rendered to a string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// The step's closure returned and reported success.
    Succeeded,
    /// The step's closure returned an error, or panicked; the text is
    /// the error message or the panic payload rendered to a string.
    Failed(String),
}

impl StepOutcome {
    /// Whether the step failed.
    pub fn failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    /// The failed step's error text; `None` when it succeeded.
    pub fn error_text(&self) -> Option<&str> {
        match self {
            Self::Succeeded => None,
            Self::Failed(text) => Some(text),
        }
    }
}

/// One named step's result, as [`CleanupRunner::run`] hands it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    /// The step's registered name.
    pub name: String,
    /// The phase the step was registered under.
    pub phase: CleanupPhase,
    /// How the step went.
    pub outcome: StepOutcome,
}

/// One teardown step: the closure does the releasing, `Ok(())` means
/// the release happened, `Err(text)` that it failed.
type Step<'a> = Box<dyn FnOnce() -> Result<(), String> + 'a>;

/// The named-step teardown runner (issue #3916). Steps are registered
/// with [`CleanupRunner::named`], walked with [`CleanupRunner::run`];
/// after `run` the runner is spent.
#[derive(Default)]
pub struct CleanupRunner<'a> {
    steps: Vec<(CleanupPhase, String, Step<'a>)>,
}

impl<'a> CleanupRunner<'a> {
    /// An empty runner.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one named step under a phase. The name identifies the
    /// step in its result and its log record; registration order is
    /// free - `run` executes by phase.
    pub fn named<F>(&mut self, phase: CleanupPhase, name: &str, step: F)
    where
        F: FnOnce() -> Result<(), String> + 'a,
    {
        self.steps.push((phase, name.to_string(), Box::new(step)));
    }

    /// Walk every registered step, in the canonical phase order
    /// (`Stream`, then `Cache`, then `Transport`; registration order
    /// breaks ties inside one phase), and hand back one result per
    /// step. A step's failure - its `Err`, or a panic escaping it - is
    /// caught here and reported exactly twice: once in its result, once
    /// through `log(name, text)`. The remaining steps still run, the
    /// walk itself never panics, and no error goes to the caller.
    ///
    /// `AssertUnwindSafe` is deliberate (the fail-soft posture, issue
    /// #3916): each step owns only its own best-effort release, holds
    /// no state across steps, and the walk's invariant - every step
    /// visited exactly once - is established before the closures run.
    pub fn run<L>(self, log: &mut L) -> Vec<StepResult>
    where
        L: FnMut(&str, &str),
    {
        // The canonical order, explicit here and nowhere else (issue
        // #3916): stream keys first, then cache entries, the transport
        // release last - never "whatever the array position was".
        let Self { steps } = self;
        let mut steps: Vec<(CleanupPhase, String, Step<'_>)> = steps.into_iter().collect();
        steps.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        steps
            .into_iter()
            .map(|(phase, name, step)| {
                let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)) {
                    Ok(Ok(())) => StepOutcome::Succeeded,
                    Ok(Err(text)) => StepOutcome::Failed(text),
                    Err(payload) => StepOutcome::Failed(panic_text(payload)),
                };
                if let StepOutcome::Failed(ref text) = outcome {
                    log(&name, text);
                }
                StepResult {
                    name,
                    phase,
                    outcome,
                }
            })
            .collect()
    }
}

/// A caught panic's payload, rendered to a string for the log record.
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    if let Some(text) = payload.downcast_ref::<&'static str>() {
        return (*text).to_string();
    }
    "the step panicked with an unstringable payload".to_string()
}
