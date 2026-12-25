//! spiral-exec::backend — the agent-backend layer's working half (issue
//! #284). The pure vocabulary ([`spiral_core::backend`]) says what a
//! session and a usage report are; this module is the object-safe seam
//! the runner dispatches through, and the state that survives what the
//! wrapped single-agent path must not carry.
//!
//! The pieces:
//!
//!   - [`AgentBackend`], the object-safe interface: one dispatch (the
//!     same `run_build` attempt the pre-#284 loop made), plus the
//!     session lifecycle (`start`/`resume`/`cancel`/`status`) and the
//!     per-work-item usage report.
//!   - [`SingleShotBackend`], the pre-#284 shape wrapped: every dispatch
//!     is its own invocation, nothing persists, behavior identical.
//!   - [`ResumableBackend`], the session ledger: the item's session id
//!     and its usage live in **spans** (one file, one append each — the
//!     orphan-trap's atomic root), so a crashed process resumes what the
//!     spans still name instead of orphaning sessions, and a usage
//!     report is applied as a delta over the session's last seen total
//!     (the double-count trap's arithmetic: replaying a report adds
//!     zero).
//!   - [`UsageLedger`], the in-memory usage accumulator over **its own
//!     mutex**, and [`DispatchGate`], the budget's slots over another —
//!     two locks, never nested (the deadlock trap: an exhausted budget
//!     refuses immediately and the item parks; nothing waits on
//!     anything).
//!
//! A backend swap mid-flight is a named fact, not a crash: every session
//! span carries its backend's name, and a backend only ever resumes
//! sessions that are its own — a foreign session stays recorded (its
//! usage is already in the spans) while the new backend opens its own.

use crate::agent::{AgentError, AgentExit, AgentRunner, StepTuning};
use serde_json::Value;
use spiral_core::factory::Backend as BackendConfig;
use spiral_core::span::{ItemRef, Span};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

// ------------------------------------------------------------- types

/// One attempt the runner asks a backend to dispatch: exactly what the
/// wrapped [`AgentRunner::run_build`] takes, plus the item and the run
/// the attempt belongs to (the session bookkeeping's routing).
#[derive(Debug, Clone, PartialEq)]
pub struct Attempt {
    /// The item the run works on.
    pub item: ItemRef,
    /// The run's id.
    pub run: u64,
    /// The checkout's work directory.
    pub repo_dir: String,
    /// The run's worktree name.
    pub worktree: String,
    /// The model this attempt invokes (the chain position).
    pub model: String,
    /// The rendered prompt.
    pub prompt: String,
    /// The enforced per-attempt limit, seconds.
    pub timeout_s: u64,
    /// The attempt's resolved effort (issue #213), the level the
    /// invocation sends — the tuning the wrapped runner reads.
    pub effort: Option<String>,
    /// The attempt's resolved advisor (issue #213).
    pub advisor: Option<String>,
}

/// What one dispatch came back as.
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchResult {
    /// The attempt ran; `Ok` is the wrapped runner's exit, `Err` its
    /// spawn failure — the runner loop's own mapping, unchanged.
    Ran(Result<AgentExit, AgentError>),
    /// The dispatch budget said no and **nothing ran**: the caller
    /// parks the item (appends the `parked` note, hands the run back)
    /// and never waits for the budget to free — park, not deadlock.
    BudgetRefused {
        /// Why the budget refused, the human line the span carries.
        reason: String,
    },
}

/// A backend session's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// The session is open (a `session_started` span with no end after).
    Running,
    /// The session ended (cancel, or the owning run's completion).
    Ended,
    /// The spans name no such session.
    Unknown,
}

/// One backend session: the id it carries and the backend that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// The session id (the `session` attr of its spans).
    pub id: String,
    /// The backend that owns the session (its own name).
    pub backend: String,
}

/// A work item's usage so far: the total and, per session of the item,
/// the last cumulative total each one reported (the resume bookkeeping).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageReport {
    /// The item's total accumulated delta, tokens.
    pub total_tokens: u64,
    /// `(session, last cumulative)` pairs the totals are built from.
    pub sessions: Vec<(String, u64)>,
}

/// A backend error: a typed refusal, never a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// The dispatch-level budget refused.
    Budget(String),
    /// The trace store could not record what the lifecycle does.
    Store(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::Budget(reason) => write!(f, "budget refused: {reason}"),
            BackendError::Store(reason) => write!(f, "the trace store refused: {reason}"),
        }
    }
}

impl std::error::Error for BackendError {}

// ------------------------------------------------------------- shared

/// The dispatch gate (mutex #1): the budget's in-flight slots. Its
/// methods take and give back a slot under one short lock and never call
/// into anything else that locks — the usage ledger is a **separate**
/// mutex and no dispatch path holds both.
#[derive(Debug, Default)]
pub struct DispatchGate {
    inner: Mutex<GateInner>,
}

#[derive(Debug, Default, Clone, Copy)]
struct GateInner {
    /// The slot cap; `0` caps nothing (the gate always opens).
    cap: u64,
    /// The dispatches in flight right now.
    in_flight: u64,
}

impl DispatchGate {
    /// A gate with `cap` slots; `0` caps nothing.
    pub fn new(cap: u64) -> Self {
        Self {
            inner: Mutex::new(GateInner { cap, in_flight: 0 }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Try to take one slot: `Some(())` on a taken slot, `None` —
    /// immediately, never a wait — when the cap is met.
    pub fn try_acquire(&self) -> Option<()> {
        let mut inner = self.lock();
        if inner.cap == 0 || inner.in_flight < inner.cap {
            inner.in_flight += 1;
            Some(())
        } else {
            None
        }
    }

    /// Give a taken slot back.
    pub fn release(&self) {
        let mut inner = self.lock();
        inner.in_flight = inner.in_flight.saturating_sub(1);
    }
}

/// The usage accumulator (mutex #2): the item totals and the per-session
/// last seen totals, separate from the gate's lock by design. The spans
/// are the durable truth (a restarted process rebuilds from the item's
/// trace — [`UsageLedger::rebuild`] is a pure span replay, exact by the
/// spans' own idempotence); this ledger is the working counter the
/// dispatch budget consults and the deltas land in.
#[derive(Debug, Default)]
pub struct UsageLedger {
    inner: Mutex<LedgerInner>,
}

#[derive(Debug, Default, Clone)]
struct SessionTotal {
    /// The item the session's reports are accounted at.
    item: Option<ItemRef>,
    /// The session's last seen cumulative total.
    last_total: u64,
}

#[derive(Debug, Default, Clone)]
struct LedgerInner {
    /// Per-item total (the sum of the accepted deltas).
    totals: BTreeMap<ItemRef, u64>,
    /// Per-session last seen cumulative total.
    sessions: BTreeMap<String, SessionTotal>,
}

impl UsageLedger {
    /// An empty ledger.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Apply one cumulative report under the ledger's lock: the delta is
    /// what the total grew over the session's last seen figure, and the
    /// seen figure only ever moves **forward** (a stale replay leaves
    /// the ceiling where the newest report set it). Returns the delta.
    fn apply(&self, item: Option<&ItemRef>, session: &str, cumulative: u64) -> u64 {
        let mut inner = self.lock();
        let last = inner.sessions.get(session).map(|total| total.last_total);
        let delta = spiral_core::backend::usage_delta(cumulative, last);
        let entry = inner.sessions.entry(session.to_string()).or_default();
        entry.item = item.cloned();
        entry.last_total = entry.last_total.max(cumulative);
        if delta > 0 {
            if let Some(item) = item {
                *inner.totals.entry(item.clone()).or_default() += delta;
            }
        }
        delta
    }

    /// Seed the ledger from spans (the restart's rebuild): every
    /// `session_usage` span's `(session, cumulative)` replayed — the
    /// spans' append-once rule makes the replay exact, whatever order
    /// the reports arrived in.
    pub fn rebuild(&self, spans: &[Span]) {
        for span in spans {
            if span.kind != "session_usage" {
                continue;
            }
            let session = span
                .attrs
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_string);
            let cumulative = span.attrs.get("cumulative").and_then(Value::as_u64);
            if let (Some(session), Some(cumulative)) = (session, cumulative) {
                self.apply(span.item.as_ref(), &session, cumulative);
            }
        }
    }

    /// Apply one report as its delta (the pure arithmetic). The caller
    /// guards the freshness (a span-backed report appends first and only
    /// forwards a **fresh** append, so the same figure cannot add twice).
    pub fn record(&self, item: &ItemRef, session: &str, cumulative: u64) -> u64 {
        self.apply(Some(item), session, cumulative)
    }

    /// The delta a report of `cumulative` would add over the session's
    /// seen total — the same arithmetic [`UsageLedger::record`] applies,
    /// without touching the ledger (the caller writes the span first).
    pub fn peek_delta(&self, session: &str, cumulative: u64) -> u64 {
        let inner = self.lock();
        let last = inner.sessions.get(session).map(|total| total.last_total);
        spiral_core::backend::usage_delta(cumulative, last)
    }

    /// The item's usage so far. A fresh ledger reads zero — callers
    /// rebuild from spans first ([[`UsageLedger::rebuild`]]).
    pub fn report(&self, item: &ItemRef) -> UsageReport {
        let inner = self.lock();
        UsageReport {
            total_tokens: inner.totals.get(item).copied().unwrap_or(0),
            sessions: inner
                .sessions
                .iter()
                .filter(|(_, total)| total.item.as_ref() == Some(item))
                .map(|(session, total)| (session.clone(), total.last_total))
                .collect(),
        }
    }
}

// ------------------------------------------------------------- config

/// The wired backend options (issue #284): the factory's `[backend]`
/// selection built on the process's shared handles. The gate and the
/// ledger are behavioral handles, not definition — `PartialEq` compares
/// the **configuration**.
#[derive(Debug, Clone)]
pub struct BackendOptions {
    /// The factory's `[backend]` table.
    pub config: BackendConfig,
    /// The dispatch gate (mutex #1).
    pub gate: Arc<DispatchGate>,
    /// The usage ledger (mutex #2).
    pub ledger: Arc<UsageLedger>,
}

impl PartialEq for BackendOptions {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config
    }
}

impl BackendOptions {
    /// The factory wiring ([`crate::ingest_github`]'s fail-soft house
    /// style): `None` is the plain pre-#284 shape. An unparseable name
    /// unwires with a stderr note (the factory validate already refused
    /// it, so the note is only the belt-and-braces path).
    pub fn from_factory(config: &BackendConfig) -> Option<Self> {
        if config.is_absent() {
            return None;
        }
        let name = config
            .name
            .as_deref()
            .unwrap_or(spiral_core::backend::BACKEND_SINGLE);
        if spiral_core::backend::parse_backend_name(name).is_none() {
            eprintln!(
                "spiral backend: backend.name {name:?} is not single or resumable — \
                 running the plain single backend"
            );
            return None;
        }
        Some(Self {
            config: config.clone(),
            gate: Arc::new(DispatchGate::new(config.max_parallel_sessions)),
            ledger: Arc::new(UsageLedger::new()),
        })
    }
}

// -------------------------------------------------------------- trait

/// The agent backend (issue #284): what the factory selects, what the
/// runner dispatches through. Object-safe (dyn-dispatched); every
/// method carries its time in as a parameter (ADR-0001 D2).
pub trait AgentBackend: std::fmt::Debug {
    /// The backend's registered name (`single` or `resumable`).
    fn name(&self) -> &str;

    /// Dispatch one attempt. The runner loop maps [`DispatchResult
    /// ::Ran`] into the pre-#284 exit mapping; a budget refusal never
    /// runs the agent.
    fn dispatch_attempt(&self, attempt: &Attempt) -> DispatchResult;

    /// Start a session for the item on this run. A store-backed backend
    /// appends the `session_started` span (one write: the identity and
    /// its item land together).
    fn start_session(&self, item: &ItemRef, run: u64, ts: &str) -> Result<Session, BackendError>;

    /// Resume the item's open session, if the spans name one that is
    /// **this backend's** own and still running — the crash-recovery
    /// step: the session a lost process left open is picked up, not
    /// orphaned. `Ok(None)` — nothing to resume; the caller starts one.
    fn resume_session(
        &self,
        item: &ItemRef,
        run: u64,
        ts: &str,
    ) -> Result<Option<Session>, BackendError>;

    /// Cancel (end) the session — idempotent: ending an ended session
    /// ends it again under the same span id (the store drops the
    /// duplicate) and answers the same status.
    fn cancel_session(
        &self,
        item: &ItemRef,
        session_id: &str,
        ts: &str,
    ) -> Result<SessionStatus, BackendError>;

    /// The session's status, read from the spans where a backend
    /// persists them (its own memory otherwise).
    fn session_status(&self, item: &ItemRef, session_id: &str) -> SessionStatus;

    /// The item's accumulated usage so far (tokens, the deltas' sum).
    fn usage_report(&self, item: &ItemRef) -> UsageReport;

    /// Apply one usage report: `cumulative` is what the agent says the
    /// session has spent so far. The backend adds only the delta over
    /// the session's last seen total — the resumed session's re-report
    /// adds zero (the double-count trap's arithmetic). Returns the
    /// delta the report added.
    fn record_usage(&self, item: &ItemRef, session: &str, cumulative: u64, ts: &str) -> u64;
}

/// The backend a run dispatches through: the factory's selection built
/// on the shared handles. `None` is the plain single backend — no gate,
/// no spans, the pre-#284 shape exactly.
pub fn open_backend<'a>(
    agent: &'a dyn AgentRunner,
    store: &'a TraceStore,
    factory_version: &str,
    options: Option<&'a BackendOptions>,
) -> Box<dyn AgentBackend + 'a> {
    match options {
        Some(options)
            if options
                .config
                .name
                .as_deref()
                .unwrap_or(spiral_core::backend::BACKEND_SINGLE)
                == spiral_core::backend::BACKEND_RESUMABLE =>
        {
            Box::new(ResumableBackend::new(
                agent,
                store,
                factory_version,
                options,
            ))
        }
        Some(options) => Box::new(SingleShotBackend::new(agent, Some(options.gate.as_ref()))),
        None => Box::new(SingleShotBackend::new(agent, None)),
    }
}

/// The run's session: resume the item's open one when the backend keeps
/// sessions, else start one; `None` is a backend that keeps none (the
/// single backend's dispatch is its own session). This is the one entry
/// the runner loop takes before its chain walk.
pub fn ensure_session(
    backend: &dyn AgentBackend,
    item: &ItemRef,
    run: u64,
    ts: &str,
) -> Option<Session> {
    if backend.name() == spiral_core::backend::BACKEND_SINGLE {
        return None;
    }
    let resumed = backend.resume_session(item, run, ts).ok().flatten();
    match resumed {
        Some(session) => Some(session),
        None => backend.start_session(item, run, ts).ok(),
    }
}

/// The run's end, session-wise: a **success** run's session ends (the
/// agent's work landed and the item moved on); a failed, interrupted or
/// empty run leaves it open for the next run to resume. `None` — the
/// run kept no session.
pub fn close_run_session(
    backend: &dyn AgentBackend,
    item: &ItemRef,
    session: Option<&Session>,
    status: &str,
    ts: &str,
) {
    let Some(session) = session else { return };
    if backend.name() == spiral_core::backend::BACKEND_SINGLE {
        return;
    }
    if status == "success" {
        let _ = backend.cancel_session(item, &session.id, ts);
    }
}

// -------------------------------------------------------- single shot

/// The pre-#284 shape wrapped (issue #284): the single-agent path behind
/// the trait. Every dispatch is exactly the one [`AgentRunner::run_build`]
/// call the runner loop made before — plus, when a factory configures a
/// dispatch-level gate on the single shape, the same slot check the
/// resumable backend runs. No session persists, no usage lands; the
/// usage ceiling is the resumable backend's word (it has the usage
/// accumulator).
impl std::fmt::Debug for SingleShotBackend<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleShotBackend")
            .field("gate", &self.gate.is_some())
            .finish()
    }
}

pub struct SingleShotBackend<'a> {
    runner: &'a dyn AgentRunner,
    /// The dispatch gate, when one is configured (the `[backend]` gate
    /// fields apply to every backend's dispatch — the budget is the
    /// dispatch's, not a backend's private one).
    gate: Option<&'a DispatchGate>,
}

impl<'a> SingleShotBackend<'a> {
    /// Wrap a runner as a backend: `gate: None` is the unwired shape.
    pub fn new(runner: &'a dyn AgentRunner, gate: Option<&'a DispatchGate>) -> Self {
        Self { runner, gate }
    }
}

impl AgentBackend for SingleShotBackend<'_> {
    fn name(&self) -> &str {
        spiral_core::backend::BACKEND_SINGLE
    }

    fn dispatch_attempt(&self, attempt: &Attempt) -> DispatchResult {
        // The gate's slot, when one is configured: taken under its own
        // lock, held only over the invocation, given back after — never
        // held with anything else.
        let slot = match self.gate {
            Some(gate) => gate.try_acquire(),
            None => Some(()),
        };
        let Some(()) = slot else {
            return DispatchResult::BudgetRefused {
                reason: "the backend.max_parallel_sessions cap is met".to_string(),
            };
        };
        let exit = self.runner.run_build(
            Path::new(&attempt.repo_dir),
            &attempt.worktree,
            &attempt.model,
            &attempt.prompt,
            attempt.timeout_s,
            StepTuning {
                effort: attempt.effort.as_deref(),
                advisor: attempt.advisor.as_deref(),
            },
        );
        if let Some(gate) = self.gate {
            gate.release();
        }
        DispatchResult::Ran(exit)
    }

    fn start_session(
        &self,
        _item: &ItemRef,
        _run: u64,
        _ts: &str,
    ) -> Result<Session, BackendError> {
        // The single backend keeps no session: the dispatch is its own,
        // the id its empty stand-in (never written anywhere).
        Ok(Session {
            id: String::new(),
            backend: self.name().to_string(),
        })
    }

    fn resume_session(
        &self,
        _item: &ItemRef,
        _run: u64,
        _ts: &str,
    ) -> Result<Option<Session>, BackendError> {
        Ok(None)
    }

    fn cancel_session(
        &self,
        _item: &ItemRef,
        _session_id: &str,
        _ts: &str,
    ) -> Result<SessionStatus, BackendError> {
        Ok(SessionStatus::Unknown)
    }

    fn session_status(&self, _item: &ItemRef, _session_id: &str) -> SessionStatus {
        SessionStatus::Unknown
    }

    fn usage_report(&self, _item: &ItemRef) -> UsageReport {
        UsageReport::default()
    }

    fn record_usage(&self, _item: &ItemRef, _session: &str, _cumulative: u64, _ts: &str) -> u64 {
        0
    }
}

// ---------------------------------------------------------- resumable

/// The resumable-session backend (issue #284): the wrapped single-agent
/// invocation, plus the item's session and usage kept in the item's
/// spans. The lifecycle's every write is one append of one idempotent
/// span, so:
///
///   - the session id and its item land atomically (one line, one
///     file) — a crash after the append is a resumable session, not an
///     orphan;
///   - a usage report lands as its delta under a `(session, cumulative)`
///     id — the same report replayed is the store's duplicate;
///   - a backend swap is honest: spans name their backend, and only a
///     matching backend resumes (the foreign session stays recorded).
///
/// The dispatch-level budget runs before the agent is invoked: the
/// parallel slot cap first, then the item's usage ceiling — the slot is
/// given back on a ceiling refusal, and nothing in either path ever
/// waits on a lock (the gate and the ledger are two mutexes, never held
/// together).
impl std::fmt::Debug for ResumableBackend<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResumableBackend")
            .field("factory_version", &self.factory_version)
            .field("open", &self.session_of())
            .finish()
    }
}

pub struct ResumableBackend<'a> {
    runner: &'a dyn AgentRunner,
    store: &'a TraceStore,
    factory_version: String,
    options: &'a BackendOptions,
    /// The session this backend instance has open — the in-memory
    /// pointer of the spans' truth, written on start or resume.
    open: Mutex<Option<Session>>,
}

impl<'a> ResumableBackend<'a> {
    /// Build the resumable backend over a runner, a trace store and the
    /// factory's wired options.
    pub fn new(
        runner: &'a dyn AgentRunner,
        store: &'a TraceStore,
        factory_version: &str,
        options: &'a BackendOptions,
    ) -> Self {
        Self {
            runner,
            store,
            factory_version: factory_version.to_string(),
            options,
            open: Mutex::new(None),
        }
    }

    fn session_of(&self) -> Option<Session> {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_session(&self, session: Option<Session>) {
        *self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = session;
    }

    fn append(&self, span: &Span) -> Result<AppendStatus, BackendError> {
        self.store
            .append(span)
            .map_err(|e| BackendError::Store(e.to_string()))
    }

    /// The item's still-open session of **this** backend, as the spans
    /// hold it: the newest `session_started` whose id carries no
    /// `session_ended` after it. (A session of another backend is not
    /// this one's to resume — the swap keeps it recorded, untouched.)
    fn spans_open_session(&self, item: &ItemRef) -> Option<Session> {
        let trace = self.store.read_item(item);
        let mut started: Vec<Session> = Vec::new();
        let mut ended: Vec<String> = Vec::new();
        for span in &trace.spans {
            let session = span
                .attrs
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_string);
            match (span.kind.as_str(), session) {
                ("session_started", Some(session)) => {
                    let backend = span
                        .attrs
                        .get("backend")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    started.push(Session {
                        id: session,
                        backend: backend.to_string(),
                    });
                }
                ("session_ended", Some(session)) => ended.push(session),
                _ => {}
            }
        }
        started.into_iter().rfind(|session| {
            session.backend == self.name() && !ended.iter().any(|end| end == &session.id)
        })
    }

    /// Seed the shared ledger from the item's spans (the span replay is
    /// exact and idempotent — calling it again re-derives the same truth).
    fn seed_ledger(&self, item: &ItemRef) {
        let trace = self.store.read_item(item);
        self.options.ledger.rebuild(&trace.spans);
    }

    /// The usage a dispatch would stand on — span truth, seeded fresh.
    fn spent(&self, item: &ItemRef) -> u64 {
        self.seed_ledger(item);
        self.options.ledger.report(item).total_tokens
    }
}

impl AgentBackend for ResumableBackend<'_> {
    fn name(&self) -> &str {
        self.options
            .config
            .name
            .as_deref()
            .unwrap_or(spiral_core::backend::BACKEND_RESUMABLE)
    }

    fn dispatch_attempt(&self, attempt: &Attempt) -> DispatchResult {
        // The budget's two words, each under its own short lock and
        // never nested: a slot first, then the item's ceiling.
        if self.options.gate.try_acquire().is_none() {
            return DispatchResult::BudgetRefused {
                reason: "the backend.max_parallel_sessions cap is met".to_string(),
            };
        }
        let ceiling = self.options.config.max_item_tokens;
        if let Some(ceiling) = ceiling {
            let spent = self.spent(&attempt.item);
            if spent >= ceiling {
                self.options.gate.release();
                return DispatchResult::BudgetRefused {
                    reason: format!(
                        "the item's token usage ({spent}) met the \
                         backend.max_item_tokens ceiling ({ceiling})"
                    ),
                };
            }
        }
        // The attempt — the wrapped invocation, exactly the pre-#284
        // call (the session bookkeeping rides around it, never in it).
        let exit = self.runner.run_build(
            Path::new(&attempt.repo_dir),
            &attempt.worktree,
            &attempt.model,
            &attempt.prompt,
            attempt.timeout_s,
            StepTuning {
                effort: attempt.effort.as_deref(),
                advisor: attempt.advisor.as_deref(),
            },
        );
        self.options.gate.release();
        DispatchResult::Ran(exit)
    }

    fn start_session(&self, item: &ItemRef, run: u64, ts: &str) -> Result<Session, BackendError> {
        // The id is deterministic: the item's `session_started` count is
        // the ordinal, so two processes never mint the same id for two
        // different sessions (and a restarted process continues the
        // count, not the collision).
        let ordinal = self
            .store
            .read_item(item)
            .spans
            .iter()
            .filter(|span| span.kind == "session_started")
            .count();
        let session = Session {
            id: format!("bses-{ordinal}"),
            backend: self.name().to_string(),
        };
        let span = spiral_core::backend::session_started_span(
            item,
            run,
            &session.id,
            &session.backend,
            ts,
            &self.factory_version,
        );
        self.append(&span)?;
        self.set_session(Some(session.clone()));
        Ok(session)
    }

    fn resume_session(
        &self,
        item: &ItemRef,
        run: u64,
        ts: &str,
    ) -> Result<Option<Session>, BackendError> {
        if let Some(session) = self.session_of() {
            return Ok(Some(session));
        }
        match self.spans_open_session(item) {
            None => Ok(None),
            Some(session) => {
                let span = spiral_core::backend::session_resumed_span(
                    item,
                    run,
                    &session.id,
                    &session.backend,
                    ts,
                    &self.factory_version,
                );
                self.append(&span)?;
                self.set_session(Some(session.clone()));
                Ok(Some(session))
            }
        }
    }

    fn cancel_session(
        &self,
        item: &ItemRef,
        session_id: &str,
        ts: &str,
    ) -> Result<SessionStatus, BackendError> {
        let span = spiral_core::backend::session_ended_span(
            item,
            session_id,
            "cancelled",
            ts,
            &self.factory_version,
        );
        // Fresh or duplicate, the session is ended — the store's
        // append-once rule is the idempotence.
        self.append(&span)?;
        if self.session_of().map(|s| s.id == session_id) == Some(true) {
            self.set_session(None);
        }
        Ok(SessionStatus::Ended)
    }

    fn session_status(&self, item: &ItemRef, session_id: &str) -> SessionStatus {
        // The spans' word, whatever backend owns the session: open is
        // started without an end — a status read the swap's operator
        // facts stay honest to (a foreign session is not ours to
        // resume, but its state is not ours to lie about either).
        let mut started = false;
        let mut ended = false;
        for span in &self.store.read_item(item).spans {
            let session = span
                .attrs
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_string);
            if session.as_deref() != Some(session_id) {
                continue;
            }
            match span.kind.as_str() {
                "session_started" => started = true,
                "session_ended" => ended = true,
                _ => {}
            }
        }
        match (started, ended) {
            (true, false) => SessionStatus::Running,
            (true, true) => SessionStatus::Ended,
            (false, _) => SessionStatus::Unknown,
        }
    }

    fn usage_report(&self, item: &ItemRef) -> UsageReport {
        self.seed_ledger(item);
        self.options.ledger.report(item)
    }

    fn record_usage(&self, item: &ItemRef, session: &str, cumulative: u64, ts: &str) -> u64 {
        self.seed_ledger(item);
        // The delta the report stands to add (the ledger consults
        // without mutating), the span first — the durable truth whose
        // id rides on `(session, cumulative)`, so the same report
        // replayed is the store's duplicate — and the cache after: a
        // crash between the two leaves the usage exact either way.
        let delta = self.options.ledger.peek_delta(session, cumulative);
        let span = spiral_core::backend::session_usage_span(
            item,
            session,
            delta,
            cumulative,
            ts,
            &self.factory_version,
        );
        match self.append(&span) {
            Ok(AppendStatus::Appended) => {}
            // The same report replayed: the span is already there,
            // nothing adds, nothing lands.
            Ok(AppendStatus::Duplicate) => return 0,
            // The ownership fence (issue #2030): superseded spans write nothing.
            Ok(AppendStatus::Superseded) => return 0,
            Err(_) => return 0,
        }
        self.options.ledger.record(item, session, cumulative)
    }
}
