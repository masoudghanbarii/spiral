//! spiral_store::stage_actions - the stage-action executor (issue #188).
//!
//! The write path of the stage-action catalog: pure [`spiral_core::
//! stage_action::plan`] decides, this module performs. One work item's
//! move is:
//!
//!   1. resolve the item's trace and fold, and with them its **active
//!      run** (the newest run number; never the run history),
//!   2. acquire the **per-item, per-active-run state lock** - one
//!      advisory `flock` per
//!      `traces-state/<item>+<run>.lock` file, one non-blocking
//!      [`std::fs::File::try_lock`], exactly the assignment store's
//!      NOWAIT row-lock discipline - a held lock is a typed conflict
//!      (the HTTP layer answers 409), never a wait, and the lock is
//!      keyed by the item's active run only: no move ever contends on
//!      the full history of associated runs, which is the lock-growth
//!      degradation the issue names,
//!   3. re-read under the lock (the resolution race a queued move
//!      could win twice), re-resolve the active run and refuse a
//!      `superseded` conflict when it moved - the stale caller's
//!      double-advance dies here,
//!   4. apply [`stage_action::plan`], the pure verdict (authority,
//!      capability mode, optimistic from-stage, the guarded merge gate,
//!      admission),
//!   5. append the move span under the lock - one span, one
//!      `write_all`, no partial sequence a fold could misread; every
//!      admission failure before it leaves item and spans exactly as
//!      they were (the clean rollback is trivial by construction: the
//!      move is one atomic line),
//!   6. release the lock (its fd drops) and report.
//!
//! The caller's cancellation is a parameter, a closure checked at
//! every step boundary - the request's deadline and cancel survive
//! through to the underlying work rather than a detached background
//! continuation. The log sink is an `Option`: the paths that run
//! without instrumentation complete, never panic on a nil logger.
//!
//! The raw merge - appending a `pr_merged` fact - deliberately stays
//! out of this module's API: internal-only, not in the catalog, not
//! callable by the MCP surface or the CLI. The guarded merge goes
//! through [`plan`]'s `merged` target and its gate.
//!
//! Pure: the decision is (`spiral-core`); this is the file-I/O half
//! (ADR-0001 D2). Flock availability of the toolchain is the
//! assignment store's contract (`std 1.100` file locks).

use crate::lock_holder;
use crate::trace::{spiral_home, AppendStatus, TraceStore};
use spiral_core::factory::Mode;
use spiral_core::span::{ItemRef, Span};
use spiral_core::stage_action::{self as sa, MoveRequest, Plan};
use spiral_core::state::{fold, ItemView};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The lock artifact directory under the store home.
const LOCK_DIR: &str = "state-locks";

/// How the actor answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    /// The move landed: the item is on its new stage.
    Moved {
        item: String,
        from: Option<String>,
        to: String,
        span_id: String,
        run: u64,
        /// The enter/leave hooks the move fired (names, in order).
        hooks: Vec<String>,
    },
    /// A shadow decision recorded without folding (ADR-0001 D10):
    /// the trail carries it, the fold ignores it.
    Recorded {
        item: String,
        to: String,
        span_id: String,
        run: u64,
    },
    /// The store already carried this span id: a repeat of the same
    /// request deduped, nothing new appended.
    Duplicate { item: String, to: String },
}

/// Why the move refused, every variant mapped by the API layer (the
/// conflict is the 409, the rest of the refusals their own codes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageActionError {
    /// Another caller holds the item's state lock: fail fast, never
    /// wait (the NOWAIT policy). Retryable.
    Conflict(String),
    /// The item moved under the caller between resolve and lock: its
    /// active run changed. Re-read and try again.
    Superseded,
    /// The pure plan refused, with its own typed reason.
    Plan(sa::Refusal),
    /// The append failed; the move cleanly rolled back - the store is
    /// untouched, the original execution intact.
    Io(String),
    /// The caller cancelled the request: no append happened.
    Cancelled,
}

impl StageActionError {
    /// The HTTP status the JSON API answers with.
    pub fn status(&self) -> u16 {
        match self {
            StageActionError::Conflict(_) | StageActionError::Superseded => 409,
            StageActionError::Plan(_) => 400,
            StageActionError::Io(_) => 500,
            StageActionError::Cancelled => 499,
        }
    }
}

/// The actor's configuration, as the edge caller resolves it (an
/// absent factory definition in the caller's world is the edge's
/// business - the default mode here is off, the safe one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagePolicy {
    pub capability: Mode,
    pub cooldown_seconds: u64,
}

impl StagePolicy {
    /// The off policy: every move refused at the mode gate.
    pub fn off() -> StagePolicy {
        StagePolicy {
            capability: Mode::Off,
            cooldown_seconds: 0,
        }
    }
}

/// The optional log sink (issue #188's nil-logger pitfall): paths that
/// run without one complete, never panic.
pub type LogSink<'a> = Option<&'a dyn Fn(&str)>;

/// The owned, boxable form of a log sink (what a [`StageActor`] holds
/// when the sink outlives the call).
pub type OwnedLogSink = Option<Box<dyn Fn(&str) + Send + Sync>>;

/// The cancellation probe (issue #188's context pitfall): the caller's
/// in-flight request cancels through this, checked at every step
/// boundary; a `true` aborts with [`StageActionError::Cancelled`] and
/// nothing written.
pub type CancelProbe<'a> = Option<&'a dyn Fn() -> bool>;

/// The stage-action record's factory name (the span's `factory`
/// field; a stage move is not a factory-version fact).
const FACTORY: &str = "none";

/// The lock file's name for one item's active run: the item ref's
/// separators escaped, one flat file in the lock dir (never a path the
/// item text could smuggle).
fn lock_name(item: &ItemRef, run: u64) -> String {
    format!("{item}+{run}.lock")
        .replace('/', "%2F")
        .replace('#', "%23")
}

/// The per-item, per-active-run lock: one advisory flock on one open
/// fd. Released on drop (or on the writer's crash - the kernel owns
/// the lifetime, exactly the assignment store's contract).
struct ItemRunLock {
    file: File,
}

impl ItemRunLock {
    /// Try to take the lock: created-once file, non-blocking flock; a
    /// held lock is the typed [`StageActionError::Conflict`], never a
    /// wait (the NOWAIT policy of issue #188).
    fn acquire(home: &Path, item: &ItemRef, run: u64) -> io::Result<ItemRunLock> {
        let dir = home.join(LOCK_DIR);
        if let Err(e) = fs::create_dir(&dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        set_dir_mode_0700(&dir);
        let path = dir.join(lock_name(item, run));
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {
                lock_holder::record(&file);
                Ok(ItemRunLock { file })
            }
            Err(TryLockError::WouldBlock) => Err(io::Error::other(format!(
                "the state lock of {item} (run {run}) is held by another mover{}",
                lock_holder::words(&path)
            ))),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// Release: the flock drops with the fd's last handle.
    fn release(self) {
        let _ = self.file.unlock();
    }
}

/// The stage-action executor over a trace store home.
pub struct StageActor {
    home: PathBuf,
    /// The optional log sink (`None` in every path that runs without
    /// instrumentation - never a nil dereference, issue #188's
    /// instrument-optional pitfall).
    pub log: OwnedLogSink,
}

impl StageActor {
    pub fn open(home: impl Into<PathBuf>) -> io::Result<StageActor> {
        let home = home.into();
        fs::create_dir_all(&home)?;
        Ok(StageActor { home, log: None })
    }

    /// The store home (the same layout `TraceStore::open` reads).
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The actor over the process default store home.
    pub fn default_home() -> io::Result<StageActor> {
        StageActor::open(spiral_home())
    }

    /// One move, exactly the issue's handoff step 2 shape. `item` and
    /// `run` and `scopes` are the caller's identity; `cancels` and
    /// `log` are optional and never assumed.
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        store: &TraceStore,
        item: &ItemRef,
        run: u64,
        scopes: &[String],
        request: &MoveRequest,
        policy: StagePolicy,
        now_s: f64,
        cancels: CancelProbe,
        log: LogSink,
    ) -> Result<StageOutcome, StageActionError> {
        let announce = |message: &str| {
            if let Some(log) = log {
                log(message);
            }
        };
        let cancelled = || cancels.map(|probe| probe()).unwrap_or(false);
        announce(&format!("stage: moving {item} to {}", request.to.as_str()));
        if cancelled() {
            return Err(StageActionError::Cancelled);
        }

        // Resolve: the item's trace and fold - the active run is the
        // newest run number, never the run history.
        let trace = store.read_item(item);
        let lock_run = sa::active_run(&fold(&trace.spans));
        // No run yet and the caller's identity says otherwise: the
        // pure plan refuses with its own typed reason; no lock to take
        // on an item with no runs (nothing to serialize against).
        let Some(lock_run) = lock_run else {
            return self.finish_without_lock(store, item, run, scopes, request, policy, now_s);
        };

        // The NOWAIT per-item lock, keyed to the active run only.
        let lock = ItemRunLock::acquire(&self.home, item, lock_run).map_err(|e| {
            if e.kind() == io::ErrorKind::Other && e.to_string().contains("is held") {
                StageActionError::Conflict(e.to_string())
            } else {
                StageActionError::Io(e.to_string())
            }
        })?;
        announce(&format!("stage: lock on {item} run {lock_run} acquired"));

        // Re-read under the lock: the resolution race a queued move
        // could win twice dies here - the folded active run must still
        // be the locked one, else the item moved underneath.
        let under_lock = store.read_item(item);
        let view: ItemView = fold(&under_lock.spans);
        if cancelled() {
            lock.release();
            return Err(StageActionError::Cancelled);
        }
        if sa::active_run(&view) != Some(lock_run) {
            lock.release();
            return Err(StageActionError::Superseded);
        }

        let result = self.apply_locked(
            &under_lock.spans,
            store,
            item,
            run,
            scopes,
            request,
            policy,
            now_s,
        );
        lock.release();
        result
    }

    /// The plan on an item whose fold shows no run yet: no lock exists
    /// to hold, so the pure plan runs unlocked-but-single-append; its
    /// no-run authority refusal answers first.
    #[allow(clippy::too_many_arguments)]
    fn finish_without_lock(
        &self,
        _store: &TraceStore,
        _item: &ItemRef,
        _run: u64,
        _scopes: &[String],
        _request: &MoveRequest,
        _policy: StagePolicy,
        _now_s: f64,
    ) -> Result<StageOutcome, StageActionError> {
        Err(StageActionError::Plan(sa::Refusal::Authority(
            sa::AuthorityRefusal::NoRun,
        )))
    }

    /// The append under the held lock: the pure plan, then one span -
    /// and then the declared automations fire (the trigger pass
    /// evaluates every enabled rule keyed on the move; the artifact's
    /// absence is a no-op, `PassOutcome::Absent`).
    #[allow(clippy::too_many_arguments)]
    fn apply_locked(
        &self,
        spans: &[Span],
        store: &TraceStore,
        item: &ItemRef,
        run: u64,
        scopes: &[String],
        request: &MoveRequest,
        policy: StagePolicy,
        now_s: f64,
    ) -> Result<StageOutcome, StageActionError> {
        let plan: Plan = sa::plan(
            spans,
            run,
            scopes,
            request,
            policy.capability,
            now_s,
            policy.cooldown_seconds,
        )
        .map_err(StageActionError::Plan)?;
        let from = spans_view_state(spans).map(sa::state_spelling);
        let ts = spiral_core::lifecycle::iso(Some(now_s))
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
        let span = sa::span_of(&plan, item, run, FACTORY, ts);
        let item_text = item.to_string();
        match store.append(&span) {
            Ok(AppendStatus::Appended) => {
                let outcome = if plan.shadow {
                    StageOutcome::Recorded {
                        item: item_text,
                        to: plan.to.as_str().to_string(),
                        span_id: span.id,
                        run,
                    }
                } else {
                    let current = spans_view_state(spans);
                    let hooks: Vec<String> = sa::hook_firing(plan.to, current)
                        .into_iter()
                        .map(|hook| {
                            if hook.leave {
                                format!("leave:{}", hook.name)
                            } else {
                                format!("enter:{}", hook.name)
                            }
                        })
                        .collect();
                    StageOutcome::Moved {
                        item: item_text,
                        from,
                        to: plan.to.as_str().to_string(),
                        span_id: span.id,
                        run,
                        hooks,
                    }
                };
                // The declared automations of the move (issue #188,
                // handoff step 1): the move span is the trigger event,
                // and the enabled rules keyed on it fire now - the
                // store pass evaluates them; a store without the
                // triggers artifact is a no-op.
                if let Err(e) = crate::trigger_state::evaluate_pass(store) {
                    // The move itself landed and stays; a pass failure
                    // never rolls the move back - announce, don't lie.
                    if let Some(log) = self.log.as_ref() {
                        log(&format!("stage: trigger pass after the move failed: {e}"));
                    }
                }
                Ok(outcome)
            }
            Ok(AppendStatus::Duplicate) => Ok(StageOutcome::Duplicate {
                item: item_text,
                to: plan.to.as_str().to_string(),
            }),
            // The ownership fence (issue #2030): the work item moved on
            // under another execution's epoch; the stage pass reports
            // the fence, never a fake move.
            Ok(AppendStatus::Superseded) => Ok(StageOutcome::Duplicate {
                item: item_text,
                to: plan.to.as_str().to_string(),
            }),
            Err(e) => Err(StageActionError::Io(e.to_string())),
        }
    }
}

fn spans_view_state(spans: &[Span]) -> Option<spiral_core::state::ItemState> {
    fold(spans).state
}

/// Store home mode: owner-only (ADR-0001 D12) - the lock artifact is
/// names, but the discipline is the store's.
fn set_dir_mode_0700(dir: &Path) {
    if let Ok(meta) = fs::metadata(dir) {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = meta.permissions();
        if permissions.mode() & 0o070 != 0 {
            permissions.set_mode(0o700);
            let _ = fs::set_permissions(dir, permissions);
        }
    }
}
