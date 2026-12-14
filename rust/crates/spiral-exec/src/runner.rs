//! spiral-exec::runner — the builder runner's acting half (ADR-0001
//! Phase 5, issue #41). The intake queues work items; this module runs
//! them: one job at a time, the labels and assignee on while the run is
//! in flight, the chain walked model by model with the fallback comment
//! and `model_retry` after every non-zero attempt, the run's transcript
//! under `<spiral home>/runs`, and the trail — the five build-stage
//! spans of [`spiral_core::runner`] — appended to the trace store as it
//! happens.
//!
//! The shapes the outside world sees (the start comment, the queue-ack
//! comment, the done/fail comments) come from [`spiral_core::runner`]'s
//! [`Phase`]/`report_comment`, worded exactly as the daemon's. The
//! transcripts differ in one place by design: the Rust runner names its
//! transcripts `spiral/runs/<name>` (the daemon's was
//! `issue-agent/logs/runs/<name>`), consistently in the comments and the
//! `run_started` span's `log` attr.
//!
//! External effects sit behind the [`GitHub`] and [`AgentRunner`] traits
//! (ADR-0001 D2); the store is the trace store. The clock is passed in
//! (`now`), so the whole loop is deterministic under tests — no test
//! spawns a process or touches the network.

use crate::agent::AgentRunner;
use crate::github::GitHub;
use serde_json::Value;
use spiral_core::assignment::Assignment;
use spiral_core::capabilities::{EffortLevel, EffortPolicy, ModelCatalog};
use spiral_core::context::ContextPropagationConfig;
use spiral_core::governance::{classify, stop_rule, ChurnClass};
use spiral_core::intake::IntakeJob;
use spiral_core::lifecycle::iso;
use spiral_core::runner::{
    agent_exit_span, display_model, empty_run_span, model_retry_span, next_model,
    render_builder_prompt, report_comment, run_elapsed_warning_span, run_finished_span,
    run_log_name, run_started_span, worktree_name, BuilderJob, Phase, RunnerHome,
    RUNNER_PROMPT_MAX_CHARS,
};
use spiral_core::skills::SkillSet;
use spiral_core::span::ItemRef;
use spiral_store::trace::TraceStore;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};

// The fleet sandbox's pieces the runner (and its tests) name: the
// runtime trait the runner drives, the lease it holds and the fleet
// builder the CLI wires with (issue #122).
pub use crate::sandbox_manager::{runtime_from_fleet, SandboxLease, SandboxRuntime};

/// A run's per-attempt limit and the whole run's soft-warning rhythm
/// read `factory.budgets.run_minutes`; the daemon's shape too: each
/// chain attempt gets the limit, and a run still in flight after whole
/// ten-minute marks (10, 20, …) warned once each.
const WARN_MINUTES_STEP: u64 = 10;

/// The rotation's in-line wait bound, in seconds (issue #114): the
/// run's own backoff sleeper caps every single wait — bounded retries
/// never park the runner thread forever.
const MAX_SLEEP_SECONDS: f64 = 60.0;

/// The runner's effort posture (issue #105): the downgrade policy — a
/// level the catalog cannot prove is run with the greatest provable
/// one (or none) and the warning logged, never a silent degradation
/// and never an unproved level sent to the provider.
const EFFORT_POLICY: EffortPolicy = EffortPolicy::Downgrade;

// ------------------------------------------------------------- config

/// The runner's configuration, read once per process (issue #41): the
/// `$SPIRAL_HOME`/`local.toml` shape of [`RunnerHome`], the factory's
/// model chain and budget, and the builder's prompt template.
#[derive(Debug, Clone, PartialEq)]
pub struct RunnerConfig {
    /// The checkouts (`[repos]`), the `agent_login`, the in-flight
    /// label and the marker.
    pub home: RunnerHome,
    /// The model chain (the factory's `models.chain`); entries may be
    /// `""` — the builder's default model. An empty chain runs nothing:
    /// the run fails its chain with no attempt.
    pub chain: Vec<String>,
    /// `factory.budgets.run_minutes`: each attempt's enforced limit, in
    /// minutes.
    pub run_minutes: u64,
    /// `factory/prompts/builder.md`, read by the CLI before the jobs.
    pub template: String,
    /// The factory version the spans stamp.
    pub factory_version: String,
    /// The credential proxy (issue #102), off by default: when set,
    /// every run leases a short-lived credential of this proxy
    /// configuration before it starts, sends its receipt before the
    /// run goes active, and releases the lease when it finishes or is
    /// cancelled.
    pub proxy: Option<crate::credproxy::ProxyConfig>,
    /// The operator's permission manifest (issue #157): the factory's
    /// `[permissions]` table, the authorization every run's required
    /// elevated capabilities resolve against. Absent is the default —
    /// the gate resolves inert and every run is provisioned with
    /// nothing: the runs behave exactly as before the manifest
    /// existed.
    pub permissions: spiral_core::permissions::Permissions,
    /// The merge step's required-scope manifest (issue #246): the
    /// factory's `[merge]` table, the token permissions the merge
    /// mutation needs, as the operator's GitHub App installation
    /// provides them. `None` (the table absent) is the default — the
    /// gate runs nowhere and every run behaves exactly as before a
    /// manifest existed; `Some` arms the pre-merge gate.
    pub merge_manifest: Option<spiral_core::merge_permissions::MergeManifest>,
    /// The capability catalog the run validates against (issue #105):
    /// `None` is a cold cache — a configured level then reads unknown
    /// and, under the runner's downgrade posture, runs effortless.
    pub catalog: Option<ModelCatalog>,
    /// The operator's saved effort per model (issue #105), keyed by the
    /// chain-entry text (`provider/model`); empty, no run carries one.
    pub efforts: BTreeMap<String, EffortLevel>,
    /// The agent-assignment rotation (issue #107): when set, every
    /// dequeued run pins to the rotation's next eligible agent — the
    /// run's credential lease rides the agent's credential and the
    /// run-started span records the assignment. The rotation's home is
    /// the spiral home's `assignment/` directory; an unconfigured
    /// (member-less) rotation dispatches exactly as before — unpinned.
    pub assignment: Option<AssignmentConfig>,
    /// The scoped token rotation (issue #114): when set, every run is
    /// issued a short-lived, scope-bound token for its tool
    /// credentials before it goes active — five-minute TTL, renewed at
    /// 60% of the TTL, delivered atomically, confirmed by receipt, and
    /// rejected the moment the run's execution state no longer
    /// matches. An unconfirmed delivery releases the task reservation;
    /// a failed renewal halts the run. `None` runs exactly as before.
    pub rotation: Option<crate::rotation::RotationConfig>,
    /// The context propagation (issue #136): how each attempt's agent
    /// invocation receives the work item's context envelope — the
    /// frozen paths and capability modes the factory declares, and the
    /// optional caller override. The default is the full default
    /// envelope, zero configuration.
    pub context: ContextPropagationConfig,
    /// The skill and principle definitions (issue #153), loaded from
    /// the factory directories at startup: the router selects per
    /// attempt and the selected skill and the principles ride the
    /// envelope. The default (both registries empty) routes nothing
    /// and records the `none` decision the empty registry makes.
    pub skills: SkillSet,
}

/// The agent-assignment rotation's configuration (issue #107): where
/// the durable rotation state lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignmentConfig {
    /// The assignment store's directory (the spiral home's
    /// `assignment/`): `rotation.json` plus the row lock.
    pub home: PathBuf,
}

/// A run's completion, what [`run_one`] hands back (issue #41).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// The chain walked to its end: `status` is `success`, `failed` or
    /// `timeout` (the last attempt hit its limit).
    Finished {
        /// The run's id (the queue's assignment).
        run: u64,
        /// The span status the run recorded.
        status: String,
    },
    /// The repo has no checkout under `[repos]` — nothing was labelled,
    /// commented or spanned; the run never started.
    NoCheckout {
        /// The repo full name that had no checkout.
        repo: String,
    },
    /// The credential proxy refused the run's lease (issue #102): the
    /// credential is revoked, the store is broken or the receipt was
    /// refused. No span was appended, the labels and comments were
    /// never set, and no lease was left orphaned.
    LeaseRefused {
        /// The repo full name the run was for.
        repo: String,
        /// Why the run's credential lease was refused.
        reason: String,
    },
    /// The run's scoped token was refused (issue #114): the authority
    /// rejected the issuance or the scope/state checks failed. No span
    /// was appended, nothing labelled or commented; an unconfirmed
    /// receipt released the task reservation (the job is back in the
    /// queue, its run id kept).
    TokenRefused {
        /// The repo full name the run was for.
        repo: String,
        /// Why the run's scoped token was refused.
        reason: String,
    },
    /// The permission gate stopped the run (issue #157): the work item
    /// asked for an elevated capability the operator manifest does not
    /// authorize. The run's own record exists (the `run_started`, the
    /// `permission_denied` verdict and the failed `run_finished`, all
    /// attributable) and the capability named; nothing was attempted
    /// — no agent, no worktree work, no push — and the run's lease,
    /// sandbox lease and in-flight slot are all gone again.
    PermissionDenied {
        /// The repo full name the run was for.
        repo: String,
        /// The run's id.
        run: u64,
        /// The capability id the manifest did not authorize.
        capability: String,
        /// The first line of the human diagnostic (the full one is on
        /// the item's trail).
        reason: String,
    },
    /// The merge step's token-scope gate stopped the run (issue #246):
    /// the merge mutation issues under the daemon token's scopes and
    /// the gate proved them missing (`deny`) or unprovable
    /// (`unverified`) before the chain walk. The run's own record
    /// exists (the `run_started`, the `permission_check` verdict and
    /// the failed `run_finished`, all attributable); nothing was
    /// attempted — no agent, no worktree work, no push, no merge
    /// mutation — and the run's lease, sandbox lease and in-flight
    /// slot are all gone again.
    MergePermissionDenied {
        /// The repo full name the run was for.
        repo: String,
        /// The run's id.
        run: u64,
        /// The gate's verdict: `deny` or `unverified`.
        verdict: String,
        /// The first line of the human diagnostic (the full one is on
        /// the item's trail).
        reason: String,
    },
}

// --------------------------------------------------------------- queue

/// The runner's job queue, shared between the intake (the producer) and
/// the runner thread (the consumer) (issue #41). A job's run id is
/// assigned at enqueue time — the daemon's id fix: ids must be unique
/// the moment a job is queued, not when it later records a run.
#[derive(Debug, Clone, Default)]
pub struct JobQueue {
    inner: Arc<QueueInner>,
}

#[derive(Debug, Default)]
struct QueueInner {
    /// The waiting jobs, oldest first, each with its run id.
    jobs: Mutex<VecDeque<(IntakeJob, u64)>>,
    /// Signalled on every push, so the runner thread's wait ends.
    available: Condvar,
    /// The job being run, for the queue-ack's "current" line.
    current: Mutex<Option<Current>>,
    /// The drain flag (issue #155): set once per hot-reload cycle, it
    /// stops every dequeue — the runner thread's loop sees it between
    /// runs (an in-flight run always completes first), and the parked
    /// empty-queue wait is woken by [`JobQueue::begin_drain`].
    draining: Mutex<bool>,
}

/// The run in flight (issue #41): the queue-ack comment's `current`
/// line and nothing more — the runner keeps no other shared state.
#[derive(Debug, Clone, PartialEq)]
pub struct Current {
    /// The in-flight run's id.
    pub run: u64,
    /// The repo full name it works on.
    pub repo: String,
    /// The issue number.
    pub issue: u64,
    /// The epoch the run started.
    pub started_epoch: f64,
    /// The pinned agent (issue #107), `None` on an unpinned run (no
    /// rotation configured, or the dispatch went round the pin).
    pub agent: Option<String>,
}

impl JobQueue {
    /// An empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue one job and take its run id — assigned now, whatever
    /// happens later (the daemon's id fix). The position the ack
    /// comment reports is the queue's length after the push.
    pub fn push(&self, job: IntakeJob) -> (u64, usize) {
        let run = next_run_id();
        let mut jobs = match self.inner.jobs.lock() {
            Ok(jobs) => jobs,
            Err(poisoned) => poisoned.into_inner(),
        };
        jobs.push_back((job, run));
        self.inner.available.notify_one();
        (run, jobs.len())
    }

    /// Enqueue one job at the head of the queue — the manual
    /// force-start's elevated priority (issue #141): the runner takes
    /// it with the next dequeue, ahead of every automatically queued
    /// job (a run already in flight still finishes first; the queue is
    /// the runner's waiting line, not a preemption). The run id is
    /// assigned the same rising way, so the manual run's number is
    /// still the newest one.
    pub fn push_elevated(&self, job: IntakeJob) -> (u64, usize) {
        let run = next_run_id();
        let mut jobs = match self.inner.jobs.lock() {
            Ok(jobs) => jobs,
            Err(poisoned) => poisoned.into_inner(),
        };
        jobs.push_front((job, run));
        self.inner.available.notify_one();
        (run, jobs.len())
    }

    /// Whether one work item waits in the queue (issue #141): the
    /// force-start reconcile's dedupe — a manual run whose job is
    /// already in this waiting line never enqueues twice. The item
    /// being run right now reads through [`JobQueue::current`], not
    /// here: the queue is the waiting jobs, nothing else.
    pub fn contains_item(&self, item: &ItemRef) -> bool {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.iter().any(|(job, _)| job.item == *item)
    }

    /// The run id of `current`, the queue's length, and whether the
    /// runner is busy — the queue-ack comment's facts.
    pub fn current(&self) -> Option<Current> {
        self.inner
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Put a run in the in-flight slot (and take it out with `None`):
    /// the runner thread's own bookkeeping while one job runs, exposed
    /// for the process that hosts the queue — the intake's task-creation
    /// stamp answers "which run is in flight?" from this slot alone
    /// (issue #113).
    pub fn set_current(&self, current: Option<Current>) {
        let mut slot = self
            .inner
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = current;
    }

    /// How many jobs are waiting.
    pub fn len(&self) -> usize {
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The next job, or `None` when the queue is empty.
    pub fn try_pop(&self) -> Option<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.pop_front()
    }

    /// Release a reserved run (issue #114): a dequeued job whose token
    /// delivery was never confirmed goes back to the front of the queue
    /// with its run id — nothing orphaned, the next pop serves it
    /// again. No new id is taken: the reservation is released, not
    /// re-issued.
    pub fn requeue_front(&self, job: IntakeJob, run: u64) -> usize {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.push_front((job, run));
        self.inner.available.notify_one();
        jobs.len()
    }

    /// Wait for the next job (the shipped loop's park): blocks until a
    /// push or `timeout_s`. `None` after the timeout — the caller
    /// re-checks its stop condition.
    pub fn pop_wait(&self, timeout: std::time::Duration) -> Option<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !jobs.is_empty() {
            return jobs.pop_front();
        }
        // The park: a bounded wait, re-checked against the push.
        let (jobs_guard, _timed_out) = match self.inner.available.wait_timeout(jobs, timeout) {
            Ok((guard, result)) => (guard, result.timed_out()),
            Err(poisoned) => {
                let (guard, _result) = poisoned.into_inner();
                (guard, false)
            }
        };
        let mut jobs = jobs_guard;
        // A spurious wakeup leaves the queue empty: a push notifies
        // after the lock is released again, so the caller re-checks.
        jobs.pop_front()
    }

    // The drain side (issue #155): a hot-reload cycle stops the
    // dequeues without touching a healthy in-flight run — the flag
    // says stop, the jobs stay in the queue for the requeue.

    /// Stop the dequeues (issue #155): every later `serve` pass sees
    /// the flag at its loop top — after the in-flight run, never
    /// during one — and an empty-queue park wakes up instead of
    /// waiting out its timeout. Returns how many jobs waited.
    pub fn begin_drain(&self) -> usize {
        {
            let mut draining = self
                .inner
                .draining
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *draining = true;
        }
        // The parked wait wakes on the flag; an empty queue's runner
        // pass sees it at the loop top.
        self.inner.available.notify_all();
        self.len()
    }

    /// Whether [`JobQueue::begin_drain`] has been called: the runner
    /// loop's exit condition after the in-flight run lands.
    pub fn is_draining(&self) -> bool {
        *self
            .inner
            .draining
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Hand back every waiting job (issue #155): the drained queue's
    /// rest, in order, each with the run id it was assigned at enqueue
    /// time. The requeue never reuses those ids — the fresh queue
    /// assigns its own, the per-process counter keeps rising.
    pub fn drain_pending(&self) -> Vec<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.drain(..).collect()
    }
}

/// A per-process counter for run ids, seeded at 1 (`run_started`
/// spans, the daemon's ledger seed except per process; a restarted
/// runner reuses the store's trail and folds by time window, so an id
/// collision across restarts does not blend two runs' spans).
pub fn next_run_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

// ------------------------------------------------------------- wording

/// The queued comment's message (issue #41), the daemon's
/// `_queue_ack_message`: the queue position, the current run when one
/// is in flight, and when this run starts.
pub fn queue_ack_message(
    job: &IntakeJob,
    position: usize,
    current: Option<&Current>,
    now: f64,
) -> String {
    let current = match current {
        Some(inflight) => format!(
            "run {r} on {repo}#{n} · elapsed ~{m}m",
            r = inflight.run,
            repo = inflight
                .repo
                .split('/')
                .next_back()
                .unwrap_or(&inflight.repo),
            n = inflight.issue,
            m = ((now - inflight.started_epoch) / 60.0).floor().max(0.0) as u64,
        ),
        None => "idle".to_string(),
    };
    format!(
        "Queued `{event}/{action}` · position {position} in queue · current: {current} · \
         your run starts when the current one exits.",
        event = job.event,
        action = job.action,
    )
}

/// The queue-ack comment's body (issue #41): a [`Phase::Queued`]
/// reporter comment — `spiral report`'s shape, the marker last. The
/// model field shows the chain's first entry (the model this run will
/// try first), the daemon's `opencode-default` shape for an empty one.
pub fn queued_ack_comment(run: u64, chain: &[String], message: &str, marker: &str) -> String {
    let model = chain
        .first()
        .map(|entry| display_model(entry))
        .unwrap_or("");
    report_comment(Phase::Queued, run, model, message, marker)
}

// ------------------------------------------------------------ the loop

/// Run one queued job end to end (issue #41): the run-started span, the
/// label and assignee on, the start comment, the model chain with its
/// fallbacks, the run-finished span, the done or fail comment, the
/// label and assignee off — in every outcome. `now` is the injected
/// clock (epoch seconds); `job.queued_epoch` is the queue's enqueue
/// stamp, the `duration_s` the run-finished span counts from.
///
/// A repo without a checkout under `[repos]` never starts: no span, no
/// label, no comment — the outcome says so. Every GitHub failure on the
/// way is swallowed (the daemon's warn-only posture): the run's trail
/// is the store's, never the comments'.
#[allow(clippy::too_many_arguments)]
pub fn run_one(
    github: &dyn GitHub,
    agent: &dyn AgentRunner,
    store: &TraceStore,
    config: &RunnerConfig,
    queue: Option<&JobQueue>,
    sandbox: Option<&dyn SandboxRuntime>,
    job: &IntakeJob,
    run: u64,
    pinned: Option<&Assignment>,
    now: &mut dyn FnMut() -> f64,
) -> RunOutcome {
    let item = &job.item;
    let repo_full = format!("{}/{}", item.owner, item.repo);
    // The checkout: the run's working directory. Without one the run
    // cannot start (nothing labelled, nothing spanned).
    let Some(repo_dir) = config.home.repos.get(&repo_full) else {
        return RunOutcome::NoCheckout { repo: repo_full };
    };

    // The credential lease (issue #102): each agent run requests a
    // lease before starting. A refused lease never starts the run —
    // no span, no label, no comment, and nothing orphaned (the
    // acquiring ticket releases on the way out). The leased credential
    // rides the pinned agent's (issue #107): the dequeued run's
    // credential ownership stays with the rotation member it was
    // assigned to, for the run's whole duration.
    let mut lease = match &config.proxy {
        Some(proxy) => {
            let credential = pinned
                .map(|p| p.credential.as_str())
                .unwrap_or(&proxy.credential_id);
            match crate::credproxy::LeaseTicket::acquire_credential(proxy, credential, run, now()) {
                Ok(ticket) => Some(ticket),
                Err(fail) => {
                    return RunOutcome::LeaseRefused {
                        repo: repo_full,
                        reason: fail.reason(),
                    };
                }
            }
        }
        None => None,
    };

    let t0 = now();
    let ts0 = iso(Some(t0)).unwrap_or_default();
    let log_name = run_log_name(item, run, &ts0);
    let wt = worktree_name(item, &ts0);
    // The Rust runner's transcript path, in the comment and the span.
    let transcript = format!("spiral/runs/{log_name}");

    // The receipt handshake: the run confirms it is about to go live
    // before the run-started span records it — the store's state is
    // ahead of the trail, never behind. A refused receipt releases the
    // lease and never starts the span.
    if let Some(ticket) = lease.as_mut() {
        if let Err(fail) = ticket.receipt(t0) {
            ticket.release(t0);
            return RunOutcome::LeaseRefused {
                repo: repo_full,
                reason: fail.reason(),
            };
        }
    }

    // The scoped token rotation (issue #114): the run's tool
    // credentials arrive as a short-lived, scope-bound token — a
    // five-minute TTL bound to this runner and the task assignment —
    // before the run goes active. The token rides an atomic file write
    // confirmed by the runner's receipt: a delivery the receipt never
    // confirms is refused here and the task reservation is released
    // (the job is requeued with its run id, nothing orphaned). A
    // refused issuance — a 403 above all, which never retries — is a
    // refused run: no span, no labels, no comment.
    let rotation = match &config.rotation {
        Some(rot_config) => {
            let mut bounded_sleep = |secs: f64| {
                std::thread::sleep(std::time::Duration::from_secs_f64(
                    secs.clamp(0.0, MAX_SLEEP_SECONDS),
                ));
            };
            match crate::rotation::RotationTicket::acquire(
                rot_config,
                &job.delivery,
                crate::rotation::ExecutionState::Pending,
                now,
                &mut bounded_sleep,
            ) {
                Ok(ticket) => Some(ticket),
                Err(fail @ crate::rotation::RotationFail::Receipt(_)) => {
                    // Unconfirmed delivery: release the reservation. The
                    // run never went active — no span, nothing to roll
                    // back or take away.
                    if let Some(queue) = queue {
                        queue.requeue_front(job.clone(), run);
                    }
                    eprintln!(
                        "spiral runner: token receipt unconfirmed: {}",
                        fail.reason()
                    );
                    return RunOutcome::TokenRefused {
                        repo: repo_full,
                        reason: fail.reason(),
                    };
                }
                Err(fail) => {
                    eprintln!("spiral runner: token refused: {}", fail.reason());
                    return RunOutcome::TokenRefused {
                        repo: repo_full,
                        reason: fail.reason(),
                    };
                }
            }
        }
        None => None,
    };

    let version = &config.factory_version;
    // The fleet sandbox (issue #122): requested before the run goes
    // live, its TTL sized to the expected run (`run_minutes`, the
    // manager adds the margin and caps it). A refused provision
    // records its own `sandbox_error` span and hands back `None` — the
    // run proceeds on the local worktree; the pool is a benefit, never
    // a prerequisite. All sandbox failures degrade exactly this way.
    let mut sandbox_lease = match sandbox {
        Some(runtime) => {
            let item_ref = spiral_core::span::ItemRef {
                owner: item.owner.clone(),
                repo: item.repo.clone(),
                issue: item.issue,
            };
            runtime.begin(&item_ref, run, config.run_minutes.saturating_mul(60), t0)
        }
        None => None,
    };
    // The prompt material, before the span: the queued payload is the
    // snapshot the external issue URL and labels read off (issue #121)
    // — queued data, never a fresh fetch.
    let empty = serde_json::Map::new();
    let payload = match &job.payload {
        Some(payload) => payload,
        None => &serde_json::Value::Object(empty),
    };
    let material = BuilderJob::from_payload(item, &job.event, payload);
    // The steering's own trace record (issue #174): a rerun that
    // carries a follow-up names it on the `run_started` span, so the
    // timeline shows what context the attempt received — read the same
    // material the prompt renders, never the raw payload again.
    let mut started = run_started_span(
        item,
        run,
        &job.event,
        &job.action,
        &config.chain,
        &transcript,
        &ts0,
        version,
        pinned.map(|p| p.agent_id.as_str()),
        material.issue_url.as_deref(),
        job.owner.as_deref(),
    );
    if let Some(text) = material
        .follow_up
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        started.attrs.insert(
            spiral_core::retry::FOLLOW_UP_ATTR.into(),
            Value::String(text.into()),
        );
    }
    append(store, &started);

    // In-flight visibility, warn-only like the daemon's apply.
    let _ = github.add_label(&repo_full, item.issue, &config.home.label);
    if !config.home.login.is_empty() {
        let _ = github.add_assignee(&repo_full, item.issue, &config.home.login);
    }

    let start_model = config
        .chain
        .first()
        .map(|entry| display_model(entry))
        .unwrap_or("")
        .to_string();
    let _ = github.comment(
        &repo_full,
        item.issue,
        &report_comment(
            Phase::Start,
            run,
            &start_model,
            &format!(
                "Picked up `{event}/{action}` · working in isolated worktree `{wt}` · \
                 transcript `{transcript}` (local)",
                event = job.event,
                action = job.action,
            ),
            &config.home.marker,
        ),
    );

    // The prompt, rendered once from the material above (the queued
    // payload — issue #121's URL and labels ride the same snapshot).
    let prompt = render_builder_prompt(&config.template, &material, RUNNER_PROMPT_MAX_CHARS);
    let timeout_s = config.run_minutes.saturating_mul(60);

    // The context envelope's configuration (issue #136): the budgets,
    // the chain and the factory's declared pieces, read once per run —
    // the envelope itself is assembled per attempt, so a retry reads
    // the prior attempts' evidence off the item's trail.
    let context_config = spiral_core::context::ContextConfig {
        prompt_budget_chars: RUNNER_PROMPT_MAX_CHARS,
        run_timeout_seconds: timeout_s,
        model_chain: config.chain.clone(),
        factory_version: version.to_string(),
        frozen_paths: config.context.frozen_paths.clone(),
        capability_modes: config.context.capability_modes.clone(),
    };

    // The in-flight slot, for the queue-ack's `current` line, held for
    // the whole chain (set before the comment, cleared with the
    // cleanup below). The line names the pinned agent too (issue
    // #107): an operator watching the queue sees who is running it.
    if let Some(queue) = queue {
        queue.set_current(Some(Current {
            run,
            repo: repo_full.clone(),
            issue: item.issue,
            started_epoch: t0,
            agent: pinned.map(|p| p.agent_id.clone()),
        }));
    }

    // The run is now active (issue #114): span, labels and comment
    // recorded — the state the token acceptance reads — and the
    // renewal scheduler starts. From here the token lives exactly as
    // long as the run: renewed at 60% of its TTL in the checkpoints
    // below and by the scheduler thread, and finished with the run.
    if let Some(ticket) = rotation.as_ref() {
        ticket.set_run_state(crate::rotation::ExecutionState::Active);
        ticket.start_renewal();
    }

    // The permission gate (issue #157): the work item's declared scope
    // (its labels plus the queued payload's `changed_paths`) resolves
    // against the operator's `[permissions]` manifest BEFORE the
    // worktree goes to work. The gate runs here — after the
    // `run_started` span, the labels and the start comment, so the
    // stopped run is attributable — and before the chain walk, so a
    // denied run attempts nothing: no agent, no commit, no push. The
    // inert resolution (no manifest table, or a declaration nothing
    // required) is no code path at all: the run proceeds exactly as
    // before, and no permission span exists.
    let decision = spiral_core::permissions::resolve(
        &config.permissions,
        &material.labels,
        &spiral_core::permissions::declared_paths(Some(payload)),
    );
    match &decision {
        spiral_core::permissions::Decision::Denied {
            capability, scope, ..
        } => {
            let diagnostic = decision
                .diagnostic()
                .unwrap_or_else(|| "permission denied".to_string());
            let t_end = now();
            let ts = iso(Some(t_end)).unwrap_or_default();
            // The gate's verdict span (issue #157): the structured
            // diagnostic — the capability, the missing scope and the
            // configuration path that enables it, the fold's, the
            // scorecards' and the dashboard's distinct class.
            append(
                store,
                &spiral_core::permissions::permission_denied_span(
                    item,
                    run,
                    *capability,
                    scope,
                    &ts,
                    version,
                ),
            );
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    "none",
                    &format!("{diagnostic} See transcript `{transcript}` (local)."),
                    &config.home.marker,
                ),
            );
            // The run's failure record (the daemon's ledger order): the
            // verdict span, then the finish.
            append(
                store,
                &run_finished_span(
                    run,
                    "failed",
                    None,
                    None,
                    None,
                    t_end - job.queued_epoch,
                    &ts,
                    version,
                ),
            );
            // The cleanup, in every outcome: the sandbox (the worktree
            // went to work for nothing — the fleet takes it back), the
            // in-flight visibility, the in-flight slot, the credential
            // lease and the scoped token.
            if let (Some(runtime), Some(lease)) = (sandbox, sandbox_lease.take()) {
                runtime.teardown(lease, "failed", t_end);
            }
            let _ = github.remove_label(&repo_full, item.issue, &config.home.label);
            if !config.home.login.is_empty() {
                let _ = github.remove_assignee(&repo_full, item.issue, &config.home.login);
            }
            if let Some(queue) = queue {
                queue.set_current(None);
            }
            if let Some(ticket) = lease.take() {
                ticket.finish(t_end);
            }
            if let Some(ticket) = rotation.as_ref() {
                ticket.finish();
            }
            eprintln!(
                "spiral runner: permission denied for {repo_full}#{issue}: {}",
                diagnostic,
                issue = item.issue
            );
            return RunOutcome::PermissionDenied {
                repo: repo_full,
                run,
                capability: capability.as_str().to_string(),
                reason: diagnostic,
            };
        }
        spiral_core::permissions::Decision::Granted {
            capabilities,
            scopes,
        } if !capabilities.is_empty() => {
            // The grant record (issue #157): the run asks for elevated
            // capabilities and the manifest authorized exactly these —
            // the token's scope set is provisioned as this exact union,
            // no more, no less, recorded from run start as the span
            // with the scopes on it.
            let ts = iso(Some(now())).unwrap_or_default();
            append(
                store,
                &spiral_core::permissions::permission_granted_span(
                    item,
                    run,
                    capabilities,
                    scopes,
                    &ts,
                    version,
                ),
            );
        }
        // The inert resolution: nothing required — no span, no change
        // of behavior (issue #157's acceptance: a factory with no
        // `[permissions]` table runs exactly as before).
        _ => {}
    }

    // The merge step's token-scope gate (issue #246): armed by the
    // factory's `[merge]` table, the daemon token's effective
    // permissions are introspected and compared against the
    // required-scope manifest BEFORE the chain walk — the merge
    // mutation is never issued by a token whose scopes are missing,
    // or whose scopes cannot be proved (fail closed: "the merge
    // worked before" is never a substitute for proof). Like the
    // permission gate above, the check runs after the `run_started`
    // span (the stopped run is attributable) and before any agent
    // work: a stop is no attempt, no push, no mutation. The inert
    // posture (the `[merge]` table absent) is no code path at all:
    // the runs proceed exactly as before.
    if let Some(manifest) = &config.merge_manifest {
        // The manifest resolves once; the load-time factory check
        // refuses an unparseable one, and this runner-side read is
        // the belt-and-braces fail closed: the verdict is
        // `unverified` and names the manifest, never a guess.
        let (scopes, verdict) = match manifest.effective() {
            Ok(scopes) => {
                let verdict = match github.token_permissions() {
                    Ok(permissions) => spiral_core::merge_permissions::check(&scopes, &permissions),
                    Err(e) => spiral_core::merge_permissions::Check::Unverified {
                        reason: e.to_string(),
                    },
                };
                (scopes, verdict)
            }
            Err(e) => (
                spiral_core::merge_permissions::MergeScopes::default(),
                spiral_core::merge_permissions::Check::Unverified {
                    reason: format!("factory.toml: merge.required_scopes: {e}"),
                },
            ),
        };
        let t_end = now();
        let ts = iso(Some(t_end)).unwrap_or_default();
        // The verdict span (issue #246): the merge-stage fact on the
        // item's trail — the fold's, the scorecards' and the
        // dashboard's distinct class, allow and stop alike.
        append(
            store,
            &spiral_core::merge_permissions::permission_check_span(
                item, run, &verdict, &scopes, &ts, version,
            ),
        );
        if !verdict.is_allow() {
            let diagnostic = verdict
                .diagnostic()
                .unwrap_or_else(|| "merge permission check failed".to_string());
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    "none",
                    &format!("{diagnostic} See transcript `{transcript}` (local)."),
                    &config.home.marker,
                ),
            );
            // The run's failure record (the daemon's ledger order): the
            // verdict span, then the finish.
            append(
                store,
                &run_finished_span(
                    run,
                    "failed",
                    None,
                    None,
                    None,
                    t_end - job.queued_epoch,
                    &ts,
                    version,
                ),
            );
            // The cleanup, in every outcome: the sandbox (the worktree
            // went to work for nothing — the fleet takes it back), the
            // in-flight visibility, the in-flight slot, the credential
            // lease and the scoped token.
            if let (Some(runtime), Some(lease)) = (sandbox, sandbox_lease.take()) {
                runtime.teardown(lease, "failed", t_end);
            }
            let _ = github.remove_label(&repo_full, item.issue, &config.home.label);
            if !config.home.login.is_empty() {
                let _ = github.remove_assignee(&repo_full, item.issue, &config.home.login);
            }
            if let Some(queue) = queue {
                queue.set_current(None);
            }
            if let Some(ticket) = lease.take() {
                ticket.finish(t_end);
            }
            if let Some(ticket) = rotation.as_ref() {
                ticket.finish();
            }
            eprintln!(
                "spiral runner: merge permission denied for {repo_full}#{issue}: {}",
                diagnostic,
                issue = item.issue
            );
            return RunOutcome::MergePermissionDenied {
                repo: repo_full,
                run,
                verdict: verdict.verdict().to_string(),
                reason: diagnostic.lines().next().unwrap_or_default().to_string(),
            };
        }
    }

    // The pre-run validation (issue #105): the configured effort of the
    // chain's first model is checked against the catalog before the run
    // dispatches — an adjusted level is warned here, and what was proven
    // applicable is what attempt one is recorded with. (The decision is
    // the dispatch contract: when the agent invocation surface grows a
    // real effort knob, this is the level it sends.)
    let first = config.chain.first().map(String::as_str).unwrap_or("");
    let pre_decision = if config.chain.is_empty() {
        // Nothing dispatches: no model to validate a level against.
        spiral_core::capabilities::EffortDecision::Applied {
            requested: None,
            applied: None,
        }
    } else {
        spiral_core::capabilities::enforce_effort(
            config.catalog.as_ref(),
            first,
            config.efforts.get(first).copied(),
            EFFORT_POLICY,
        )
    };
    if let Some(warning) = pre_decision.warning() {
        let _ = github.comment(
            &repo_full,
            item.issue,
            &report_comment(
                Phase::Warn,
                run,
                display_model(first),
                &format!("Effort check: {warning}."),
                &config.home.marker,
            ),
        );
    }

    // The chain walk. `attempts` counts what was tried; `tried` keeps
    // each attempt's display name and exit code, the fail comment's
    // list; `started` is the successful attempt.
    let mut attempts = 0usize;
    let mut tried: Vec<(String, i64)> = Vec::new();
    let mut started: Option<(String, Option<String>)> = None;
    let mut started_effort: Option<EffortLevel> = None;
    let mut warned_minutes = 0u64;
    while let Some(model) = next_model(&config.chain, attempts) {
        attempts += 1;
        // The renewal checkpoint (issue #114): the token is renewed at
        // 60% of its TTL — before it can expire — and a failed renewal
        // or a scheduler-set fault halts the chain immediately: the run
        // keeps no token it cannot refresh, and never works on stale
        // credentials.
        if let Some(ticket) = rotation.as_ref() {
            let mut bounded_sleep = |secs: f64| {
                std::thread::sleep(std::time::Duration::from_secs_f64(
                    secs.clamp(0.0, MAX_SLEEP_SECONDS),
                ));
            };
            if let Err(fail) = ticket.checkpoint(now, &mut bounded_sleep) {
                // The log hygiene (issue #114 — the additional
                // pitfalls, pitfall 5): the failure's reason is
                // scrubbed through the live token before it reaches a
                // comment, a log line or the run's outcome — a
                // credential never echoes into persisted output.
                let reason = crate::recovery::scrub(&fail.reason(), ticket.current().token());
                let _ = github.comment(
                    &repo_full,
                    item.issue,
                    &report_comment(
                        Phase::Warn,
                        run,
                        "",
                        &format!(
                            "Token renewal failed: {} — halting the run \
                             (issue #114: the agent never works on stale or \
                             unrenewable credentials).",
                            reason
                        ),
                        &config.home.marker,
                    ),
                );
                eprintln!("spiral runner: token renewal failed: {}", reason);
                break;
            }
        }
        let display = display_model(model).to_string();
        // The context propagation (issue #136): every agent invocation
        // receives the work item's context without wiring — the
        // envelope assembled from the item's trail as it stands at
        // this attempt (the run's start, the earlier attempts' exits
        // and retries included), the optional caller override applied,
        // the JSON written next to the transcript and handed to the
        // agent as a structured payload (`SPIRAL_AGENT_CONTEXT_FILE`),
        // the dispatch recorded as a `context_assembled` span. An
        // override that renders to nothing falls back to the default
        // envelope and warns (`context_warning`).
        let context_spans = store.read_item(item).spans;
        let context_view = spiral_core::state::fold(&context_spans);
        let mut context_envelope = spiral_core::context::assemble(
            &material,
            Some(&context_view),
            &context_spans,
            context_config.clone(),
        );
        let context_ts = iso(Some(now())).unwrap_or_default();
        // The skill routing (issue #153): the router selects per
        // attempt against the item's folded state and the queued
        // material — the decision rides as a `skill_decision` span
        // (the version stamp of the selection rides with it), a
        // selected skill and the principle registry ride the envelope,
        // and a halt injects nothing: the agent stops before working.
        let skill_state = context_view
            .state
            .as_ref()
            .map(|state| spiral_core::context::item_state_name(*state));
        let skill_input = spiral_core::skills::SkillInput {
            state: skill_state.as_deref(),
            labels: &material.labels,
            title: &material.title,
            action: &material.action,
            criteria: spiral_core::verify::parse_criteria(&material.body).len(),
            runs: context_view.runs.len(),
        };
        let skill_decision = spiral_core::skills::select_skill(&config.skills.skills, &skill_input);
        spiral_core::skills::inject(
            &mut context_envelope,
            &skill_decision,
            &config.skills.principles,
        );
        append(
            store,
            &spiral_core::skills::skill_decision_span(
                item,
                run,
                attempts,
                &skill_decision,
                &context_ts,
                version,
            ),
        );
        if let Some(spec) = &config.context.override_spec {
            match spiral_core::context::apply_override(
                &context_envelope,
                spec,
                RUNNER_PROMPT_MAX_CHARS,
            ) {
                Some(filled) => context_envelope = filled,
                None => append(
                    store,
                    &spiral_core::context::context_fallback_span(
                        item,
                        run,
                        attempts,
                        spec.mode,
                        &context_ts,
                        version,
                    ),
                ),
            }
        }
        let context_path = store
            .home()
            .join("runs")
            .join(format!("{log_name}.context.json", log_name = log_name));
        let context_file = match context_envelope.to_json() {
            json if !json.is_empty() => match context_path
                .parent()
                .map(std::fs::create_dir_all)
                .unwrap_or(Err(std::io::Error::other("no runs directory")))
                .and_then(|()| std::fs::write(&context_path, &json))
            {
                Ok(()) => Some(context_path.to_string_lossy().into_owned()),
                Err(_) => {
                    eprintln!(
                        "spiral runner: the context envelope file wrote not: {}",
                        context_path.display()
                    );
                    None
                }
            },
            _ => None,
        };
        append(
            store,
            &spiral_core::context::context_assembled_span(
                item,
                run,
                attempts,
                &context_envelope,
                &context_ts,
                version,
            ),
        );
        agent.set_builder_context(crate::agent::BuilderContext {
            run,
            repo: repo_full.clone(),
            issue: item.issue,
            event: job.event.clone(),
            action: job.action.clone(),
            log: log_name.clone(),
            marker: config.home.marker.clone(),
            // The queued payload's origin (issue #121): the agent reads
            // the URL and labels off its environment at startup. The
            // URL comes only from the payload — never computed from
            // the run id.
            issue_url: material.issue_url.clone(),
            labels: material.labels.clone(),
            // The assembled envelope's file (issue #136): rides as a
            // payload path when the JSON wrote, unset when it did not
            // — never a placeholder.
            context_file: context_file.clone(),
        });
        // The sandbox heartbeat (issue #122): between the attempts the
        // lease is re-checked — a sandbox running out of life mid-run
        // is extended, one found gone is recorded and the run goes on
        // (the graceful-expiration rule). Only a live lease is touched;
        // an expired one stays expired, its end already spanned.
        if let (Some(runtime), Some(lease)) = (sandbox, sandbox_lease.as_mut()) {
            if !lease.expired {
                runtime.heartbeat(lease, now());
            }
        }
        let attempt_start = now();
        let result = agent.run_build(
            std::path::Path::new(repo_dir),
            &wt,
            model,
            &prompt,
            timeout_s,
        );
        let (code, terminating_signal, terminator, session, duration_s) = match result {
            Ok(exit) => (
                exit.code,
                exit.terminating_signal,
                exit.terminator,
                exit.session,
                exit.duration_s,
            ),
            // A spawn failure is an attempt that never came back: the
            // core's recorded exit code for one (the daemon's rc for a
            // missing model was its chain moving on — same shape).
            Err(_) => (-1, None, None, None, 0.0),
        };
        // The execution-time enforcement (issue #105), the safety net:
        // the model actually invoked — after whatever fallback-chain
        // transition moved the run here — re-checked at the moment of
        // dispatch. The first attempt's verdict is the pre-run one
        // above (already warned); a fallback warns on its own change.
        let enforced = if attempts == 1 {
            pre_decision.clone()
        } else {
            let decision = spiral_core::capabilities::enforce_effort(
                config.catalog.as_ref(),
                model,
                config.efforts.get(model).copied(),
                EFFORT_POLICY,
            );
            if let Some(warning) = decision.warning() {
                let _ = github.comment(
                    &repo_full,
                    item.issue,
                    &report_comment(
                        Phase::Warn,
                        run,
                        &display,
                        &format!("Effort check on the fallback: {warning}."),
                        &config.home.marker,
                    ),
                );
            }
            decision
        };
        let applied = enforced.applied();
        let effort_text = applied.map(EffortLevel::as_str);
        let ts = iso(Some(now())).unwrap_or_default();
        append(
            store,
            &agent_exit_span(
                item,
                attempts - 1,
                &display,
                code,
                duration_s,
                session.as_deref(),
                effort_text,
                terminating_signal,
                terminator.as_deref(),
                &ts,
                version,
            ),
        );
        tried.push((display.clone(), code));

        // The soft watchdog, at the whole ten-minute marks the attempt
        // crossed — stamps backdated to the moment each mark came due,
        // the daemon's mid-flight minute read.
        let mut mark = warned_minutes + WARN_MINUTES_STEP;
        let attempt_seconds = (attempt_start - t0).max(0.0) + duration_s;
        while (mark * 60) as f64 <= attempt_seconds {
            let ts = iso(Some(t0 + (mark * 60) as f64)).unwrap_or_default();
            append(
                store,
                &run_elapsed_warning_span(item, run, mark, &ts, version),
            );
            warned_minutes = mark;
            mark += WARN_MINUTES_STEP;
        }

        if code == 0 {
            started = Some((model.to_string(), session));
            started_effort = applied;
            break;
        }
        // The chain moves on (the span is logged for every non-zero
        // attempt, the warning only when a next model exists).
        let ts = iso(Some(now())).unwrap_or_default();
        append(
            store,
            &model_retry_span(item, run, attempts - 1, &display, code, &ts, version),
        );
        if attempts < config.chain.len() {
            let next =
                display_model(next_model(&config.chain, attempts).unwrap_or_default()).to_string();
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Warn,
                    run,
                    &display,
                    &format!(
                        "Model `{display}` failed (exit {code}) — rerunning with next in chain: `{next}`."
                    ),
                    &config.home.marker,
                ),
            );
        }
    }

    let t_end = now();
    // The empty-run gate (issue #177): a run whose agent exited zero
    // but produced no commits has done nothing — it is a failure, not
    // an empty success an empty branch would push into the pipeline.
    // The gate runs after the agent has fully exited (the chain walk is
    // over), reads the worktree itself — never the agent's exit code or
    // self-reported status — and fails open: a worktree its reader
    // could not see never fails a run.
    let empty_run = if started.is_some() {
        matches!(
            agent.worktree_commit_count(std::path::Path::new(repo_dir), &wt),
            Some(0)
        )
    } else {
        false
    };
    // The anti-churn gate (issue #180): a run with commits but with a
    // diff the gate labels churn — cosmetic, speculative,
    // coverage-padding or megadiff — is a failure too. The gate runs
    // after the empty-run gate (its measured diff assumes measured
    // commits) and before any verdict is recorded, reads the agent's
    // measured `DiffSummary` — never the agent's own answer — and
    // fails open: a diff its reader could not measure never fails a
    // run. The verdict travels as the `(class, reason)` pair the
    // comment arm and the span append both read.
    let churn = if started.is_some() && !empty_run {
        agent
            .worktree_diff_summary(std::path::Path::new(repo_dir), &wt)
            .map(|summary| (summary, classify(&summary, &Default::default())))
    } else {
        None
    };
    let gate_reject = churn
        .as_ref()
        .and_then(|(_, verdict)| (!verdict.accepted).then_some((verdict.class, verdict.reason)));
    let (status, model, session): (&str, Option<&str>, Option<&str>) = match &started {
        Some((model, session)) => {
            let verdict = if empty_run || gate_reject.is_some() {
                "failed"
            } else {
                "success"
            };
            (verdict, Some(model.as_str()), session.as_deref())
        }
        None => {
            // The last attempt's code decides: a limit kill is a
            // timeout, everything else a plain failure.
            let timed_out = tried.last().map(|(_, code)| *code == 124).unwrap_or(false);
            (if timed_out { "timeout" } else { "failed" }, None, None)
        }
    };

    // The run's public ending — the comments first, the run-finished
    // record after (the daemon's ledger order). The record's fields are
    // owned copies: the comment below reads the started model too.
    let (status, model, session) = (
        status.to_string(),
        model.map(str::to_string),
        session.map(str::to_string),
    );

    match (&started, empty_run, gate_reject.as_ref()) {
        (Some((model, session)), false, None) => {
            let note = match summary_posted(github, &repo_full, item.issue, run) {
                Ok(true) => {
                    "the agent's full analysis is in its `· summary` comment above.".to_string()
                }
                _ => "⚠️ agent exited without a summary comment — inspect the transcript."
                    .to_string(),
            } + &issue_closed_note(github, &repo_full, item.issue);
            let display = display_model(model);
            let queued = round1(t0 - job.queued_epoch).0;
            let ran = round1(t_end - t0).0;
            let session_text = session.as_deref().unwrap_or("unknown");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Done,
                    run,
                    display,
                    &format!(
                        "Run finished · queued {queued}s, ran {ran}s · \
                         session `{session_text}`. {note}"
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), true, _) => {
            // The empty-run failure (issue #177): the done note and the
            // issue close never fire — there is no work to report and
            // nothing to close on. The reviewer-facing wording names
            // the gate, so a silent no-op never reads as a success.
            let display = display_model(model);
            let session_text = session.as_deref().unwrap_or("unknown");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    display,
                    &format!(
                        "Agent exited clean but produced no commits — run failed as \
                         `{}` (issue #177): nothing to publish, no PR, no merge. \
                         Session `{session_text}`, transcript `{transcript}` (local).",
                        spiral_core::runner::EMPTY_RUN_REASON,
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), false, Some((class, reason))) => {
            // The churn failure (issue #180): the done note and the
            // issue close never fire — a diff the anti-churn gate
            // rejected is nothing to publish and never merges. The
            // wording names the class and the gate, so a rejected
            // no-op never reads as a success (the empty-run
            // precedent).
            let display = display_model(model);
            let session_text = session.as_deref().unwrap_or("unknown");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    display,
                    &format!(
                        "The anti-churn gate rejected the run's diff — class `{}`, \
                         {reason} (issue #180): nothing to publish, no PR, no merge. \
                         Session `{session_text}`, transcript `{transcript}` (local).",
                        class.as_str(),
                    ),
                    &config.home.marker,
                ),
            );
        }
        (None, _, _) => {
            let attempts_text = tried
                .iter()
                .map(|(model, code)| format!("{model} (exit {code})"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    "none",
                    &format!(
                        "All models failed: {attempts_text}. No code or PR was produced — \
                         see transcript `{transcript}` (local)."
                    ),
                    &config.home.marker,
                ),
            );
        }
    }

    let ts = iso(Some(t_end)).unwrap_or_default();
    // The gate's verdict span (issue #177): an item-side fact — the
    // fold reads it and flips the item `Failed`, so the ingest pass
    // never opens, verifies or merges on an empty branch. An unreadable
    // worktree (the gate's fail-open) leaves no span: only a measured
    // verdict is recorded.
    if empty_run {
        append(
            store,
            &empty_run_span(
                item,
                run,
                &wt,
                "the agent exited 0 but produced no commits beyond the base",
                &ts,
                version,
            ),
        );
    }
    // The anti-churn gate's verdict span (issue #180): an item-side
    // fact — the fold reads it and flips the item `Failed` (the
    // empty-run precedent), so the ingest pass never opens, verifies,
    // reviews or merges on a churn branch. An unmeasurable diff (the
    // gate's fail-open) leaves no span: only a measured verdict is
    // recorded. The span carries the class, the five measures and the
    // worktree the gate read.
    if let Some((summary, verdict)) = churn.as_ref().filter(|(_, verdict)| !verdict.accepted) {
        append(
            store,
            &spiral_core::governance::anti_churn_span(
                item, run, &wt, verdict, summary, &ts, version,
            ),
        );
        // The stop rule (issue #180): the runner-loop's park decision,
        // keyed on recent run classification — an item the gate keeps
        // rejecting parks with the trail's `parked` span (the fold's
        // existing arm), so no further run churns until its tail
        // turns substantive. An unreadable trail is an empty
        // history: the park only fires on evidence the trail tells.
        let history = churn_history(store, item);
        if stop_rule(&history, spiral_core::governance::DEFAULT_PARK_AFTER_RUNS) {
            append(
                store,
                &spiral_core::governance::governance_parked_span(
                    item, run, &wt, &history, &ts, version,
                ),
            );
            // A park a human can see: the gate's comments said why
            // each run failed; one Warn comment names the stop rule
            // — a silent park would read as an agent that wandered
            // off.
            let park_display = started
                .as_ref()
                .map(|(model, _)| display_model(model))
                .unwrap_or("none");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Warn,
                    run,
                    park_display,
                    &format!(
                        "Anti-churn stop rule: parked after {} churn-rejected \
                         runs (issue #180) — no further run starts until a run \
                         produces substantive work.",
                        spiral_core::governance::rejected_tail(&history),
                    ),
                    &config.home.marker,
                ),
            );
        }
    }
    append(
        store,
        &run_finished_span(
            run,
            &status,
            model.as_deref(),
            session.as_deref(),
            started_effort.map(EffortLevel::as_str),
            t_end - job.queued_epoch,
            &ts,
            version,
        ),
    );

    // The sandbox's reclaim (issue #122): in every outcome — success,
    // failure or timeout — the lease is torn down and the sandbox goes
    // back to the fleet. Without a lease there is nothing to reclaim.
    if let (Some(runtime), Some(lease)) = (sandbox, sandbox_lease.take()) {
        runtime.teardown(lease, &status, t_end);
    }

    // The cleanup, in every outcome (the daemon's `finally`), and the
    // in-flight slot off.
    let _ = github.remove_label(&repo_full, item.issue, &config.home.label);
    if !config.home.login.is_empty() {
        let _ = github.remove_assignee(&repo_full, item.issue, &config.home.login);
    }
    if let Some(queue) = queue {
        queue.set_current(None);
    }

    // The lease release (issue #102): the run is over either way — the
    // lease is reclaimed before the outcome returns, never orphaned.
    if let Some(ticket) = lease.take() {
        ticket.finish(t_end);
    }

    // The token's finish (issue #114): the scheduler is stopped and
    // joined, the run state is marked finished (no renewal binds after
    // this), the token file and the receipt are removed and the
    // in-memory token cleared — nothing long-lived outlives the run,
    // whatever the run's status was.
    if let Some(ticket) = rotation.as_ref() {
        ticket.finish();
    }

    RunOutcome::Finished {
        run,
        status: status.to_string(),
    }
}

/// The item's churn history, oldest first (issue #180): the classes
/// the trail tells, one per run, as the anti-churn gate's stop rule
/// reads it.
///
///   - A run whose gate recorded an `anti_churn` span carries that
///     class — the label the trail spells; a label the gate does not
///     spell is no verdict.
///   - A run whose fleet record ended `success` is an accepted run:
///     the gate measured and said substantive.
///   - Every other run — never started, a pre-gate failure, an
///     empty-run failure, a timeout — is no verdict: skipped, neither
///     churn nor substance, and the stop rule never counts it.
///
/// The runs considered are the `run_started` spans' run numbers; the
/// accepted runs come from the fleet trail's `run_finished` records
/// (the run's authoritative terminal status, keyed by run number).
/// An unreadable trail reads as an empty history — the park only
/// fires on evidence the trail tells.
fn churn_history(store: &TraceStore, item: &ItemRef) -> Vec<ChurnClass> {
    let started: Vec<u64> = store
        .read_item(item)
        .spans
        .iter()
        .filter(|span| span.kind == "run_started")
        .filter_map(|span| span.run)
        .collect();
    let rejected: Vec<(u64, ChurnClass)> = store
        .read_item(item)
        .spans
        .iter()
        .filter(|span| span.kind == "anti_churn")
        .filter_map(|span| {
            let run = span.run?;
            span.attrs
                .get("class")
                .and_then(Value::as_str)
                .and_then(ChurnClass::from_label)
                .map(|class| (run, class))
        })
        .collect();
    let accepted: Vec<u64> = store
        .fleet_spans()
        .iter()
        .filter(|span| span.kind == "run_finished")
        .filter(|span| span.attrs.get("status").and_then(Value::as_str) == Some("success"))
        .filter_map(|span| span.run)
        .collect();
    started
        .iter()
        .filter_map(|run| {
            let verdict = rejected
                .iter()
                .find(|(churn_run, _)| churn_run == run)
                .map(|(_, class)| *class);
            verdict.or_else(|| {
                if accepted.contains(run) {
                    Some(ChurnClass::Substantive)
                } else {
                    None
                }
            })
        })
        .collect()
}

/// The daemon's `round(x, 1)`, as `(text, number)` — the done comment's
/// seconds text and the value behind it.
fn round1(seconds: f64) -> (String, f64) {
    let rounded = (seconds * 10.0).round() / 10.0;
    // The daemon formats by round(x, 1): a whole number prints without
    // decimals through str() of round(...) — 185.0 prints as "185.0" in
    // Python str, actually; match that: one decimal always.
    (format!("{rounded:.1}"), rounded)
}

/// Whether the agent posted its `· summary` comment for this run (the
/// daemon's `_summary_posted`): a comment whose body carries both the
/// run marker `· run {id} ·` and `· summary`. An unreadable comment
/// list reads as none.
fn summary_posted(github: &dyn GitHub, repo: &str, issue: u64, run: u64) -> Result<bool, ()> {
    let bodies = github.issue_comments(repo, issue).map_err(|_| ())?;
    let needle = format!("· run {run} ·");
    for body in bodies {
        if body.contains(&needle) && body.contains("· summary") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The done note's lifecycle assertion (the daemon's
/// `_issue_closed_note`): an issue closed while the run worked reads as
/// ` · issue closed ✅`; anything unreadable reads as nothing.
fn issue_closed_note(github: &dyn GitHub, repo: &str, issue: u64) -> String {
    match github.issue(repo, issue) {
        Ok(issue) if issue.state == "closed" => " · issue closed ✅".to_string(),
        _ => String::new(),
    }
}

/// Append a span, failing soft: a broken store line is a stderr note
/// and the run goes on (the intake's rule; the runner's too).
fn append(store: &TraceStore, span: &spiral_core::span::Span) {
    if let Err(e) = store.append(span) {
        eprintln!("spiral runner: trace store append failed: {e}");
    }
}

// ------------------------------------------------------ the drive loop

/// How often the drive loop re-reads the store for un-served manual-run
/// and retry tickets (issues #141, #174) while the queue idles: the
/// same bound the empty-queue wait uses, so a re-read costs one pass at
/// most once per idle window.
pub const FORCE_START_RECONCILE_INTERVAL_S: f64 = 30.0;

/// The force-start reconcile (issue #141): the runner queue lives in
/// this process, while the manual-run invocations — the JSON API, the
/// desktop button, a later CLI — only ever append the `force_started`
/// span to the trace store. The span is the cross-process queue
/// ticket, and this read is what turns it into one elevated queue
/// entry: an un-served span (`force_start::pickup` — no later
/// `run_started` or `queued` span names it served), whose item neither
/// waits in this queue nor runs right now. The enqueue is the gate's
/// enqueue shape: the queue's head slot, the `queued` span that makes
/// the ticket served forever (an intake restart re-serves only a
/// ticket whose job died with it), and the queue-ack comment —
/// warn-only: a failed comment never unqueues the job. Each pass
/// returns the entries it enqueued; callers decide what reporting
/// reads.
pub fn reconcile_manual_runs(
    queue: &JobQueue,
    github: &dyn GitHub,
    store: &TraceStore,
    config: &RunnerConfig,
    now: f64,
) -> usize {
    let items = match store.list_items() {
        Ok(items) => items,
        Err(e) => {
            eprintln!("spiral runner: could not list work items for manual runs: {e}");
            return 0;
        }
    };
    let mut enqueued = 0usize;
    for item in items {
        let spans = store.read_item(&item).spans;
        let Some(force_span) = spiral_core::force_start::pickup(&spans) else {
            continue;
        };
        // Already waiting in the queue: the ticket is being served; the
        // run's spans answer the pickup from here.
        if queue.contains_item(&item) {
            continue;
        }
        // In flight right now: a second manual run would collide; the
        // ticket waits for a later pass, when the queue is free.
        if queue.current().is_some_and(|current| {
            current.repo == format!("{}/{}", item.owner, item.repo) && current.issue == item.issue
        }) {
            continue;
        }
        let job = spiral_core::force_start::job(&item, &force_span.id, now);
        let (run, position) = queue.push_elevated(job.clone());
        append(
            store,
            &spiral_core::force_start::queued_span(
                &item,
                run,
                force_span,
                now,
                &config.factory_version,
            ),
        );
        // The ack comment (issue #41's shape), warn-only: the operator
        // sees the elevated position and the current run, the run takes
        // the queue's front when the current one exits.
        let current = queue.current();
        let message = queue_ack_message(&job, position, current.as_ref(), now);
        let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
        let _ = github.comment(
            &repo_full,
            job.item.issue,
            &queued_ack_comment(run, &config.chain, &message, &config.home.marker),
        );
        enqueued += 1;
        eprintln!("spiral runner: manual run {item} enqueued (run {run}, position {position})");
    }
    enqueued
}

/// The prompt material of one rerun (issue #174): the issue's webhook
/// shape, read live from the issue the work item names — a retry queues
/// long after the original webhook is gone, so this serve-time read is
/// the only moment the material can be rebuilt (the run itself still
/// reads its prompt off the queued payload, issue #121's queued-data
/// rule, because the material was queued). The `follow_up` rides the
/// payload's own key when the retry span carries one. Labels and
/// assignees the `Issue` shape does not carry fall to the render's
/// `none`, the way a payload without them always has.
fn retry_payload(
    issue: &crate::github::Issue,
    repo_full: &str,
    follow_up: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "action": "retry",
        "sender": {"login": issue.author},
        "issue": {
            "number": issue.number,
            "title": issue.title,
            "state": issue.state,
            "body": issue.body.as_deref().unwrap_or(""),
            "html_url": format!("https://github.com/{repo_full}/issues/{}", issue.number),
        },
        "follow_up": follow_up,
    })
}

/// The retry reconcile (issue #174): the runner queue lives in this
/// process, while the rerun invocations — the JSON API's retry endpoint,
/// the dashboard button — only ever append the `retry_initiated` span
/// with the failing run's facts and, since this issue, the operator's
/// follow-up steering. The span is the cross-process queue ticket, and
/// this read turns it into one normal-priority queue entry: an un-served
/// span (`retry::pickup` — no later `run_started` or `queued` span names
/// it served), whose item neither waits in this queue nor runs right
/// now (an in-flight or queued attempt is the enqueue's own guard; the
/// API's plan rejected the run-colliding submissions already). The
/// enqueue mirrors the manual-run reconcile: the queue's `push` (a
/// retry re-queues, it does not jump the line), the `queued` span that
/// makes the ticket served forever, and the queue-ack comment —
/// warn-only, exact [`queue_ack_message`]'s shape, so the operator sees
/// the rerun's position. The serve reads the issue's material live
/// (`retry_payload`); a failed read serves nothing this pass — the
/// ticket stays un-served and the next pass retries the read, so a
/// rerun never starts without the original context beside its
/// follow-up. Each pass returns the entries it enqueued.
pub fn reconcile_retries(
    queue: &JobQueue,
    github: &dyn GitHub,
    store: &TraceStore,
    config: &RunnerConfig,
    now: f64,
) -> usize {
    let items = match store.list_items() {
        Ok(items) => items,
        Err(e) => {
            eprintln!("spiral runner: could not list work items for retries: {e}");
            return 0;
        }
    };
    let mut enqueued = 0usize;
    for item in items {
        let spans = store.read_item(&item).spans;
        let Some(retry_span) = spiral_core::retry::pickup(&spans) else {
            continue;
        };
        // Already waiting in the queue: the ticket is being served; the
        // run's spans answer the pickup from here.
        if queue.contains_item(&item) {
            continue;
        }
        // In flight right now: a second rerun would collide; the ticket
        // waits for a later pass, when the queue is free.
        if queue.current().is_some_and(|current| {
            current.repo == format!("{}/{}", item.owner, item.repo) && current.issue == item.issue
        }) {
            continue;
        }
        // The material, before the enqueue: a rerun whose issue read
        // fails serves nothing this pass (the steer-with-context
        // contract) — stderr once per pass, the next pass re-reads.
        let repo_full = format!("{}/{}", item.owner, item.repo);
        let fetched = match github.issue(&repo_full, item.issue) {
            Ok(issue) => issue,
            Err(e) => {
                eprintln!(
                    "spiral runner: retry {item}: the issue read failed ({e}); \
                     the rerun waits for the next pass"
                );
                continue;
            }
        };
        let follow_up = spiral_core::retry::follow_up_of(retry_span);
        let payload = retry_payload(&fetched, &repo_full, follow_up.as_deref());
        let job = spiral_core::retry::job(&item, retry_span, Some(payload), now);
        let (run, position) = queue.push(job.clone());
        append(
            store,
            &spiral_core::retry::queued_span(&item, run, retry_span, now, &config.factory_version),
        );
        // The ack comment (issue #41's shape), warn-only: the operator
        // sees the rerun's position and the current run, the run takes
        // the queue's turn when the current one exits.
        let current = queue.current();
        let message = queue_ack_message(&job, position, current.as_ref(), now);
        let _ = github.comment(
            &repo_full,
            job.item.issue,
            &queued_ack_comment(run, &config.chain, &message, &config.home.marker),
        );
        enqueued += 1;
        eprintln!("spiral runner: retry {item} enqueued (run {run}, position {position})");
    }
    enqueued
}

/// The runner thread's loop (issue #41): pop a job, run it, until
/// `stop`. `now` is the injected clock; `park` is what an empty queue
/// does — the shipped thread waits on the queue's condvar (bounded,
/// re-checking `stop`), the tests' park is a no-op while their `stop`
/// closes in after the last job. Returns the runs served.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    queue: &JobQueue,
    github: &dyn GitHub,
    agent: &dyn AgentRunner,
    store: &TraceStore,
    config: &RunnerConfig,
    sandbox: Option<&dyn SandboxRuntime>,
    stop: &mut dyn FnMut() -> bool,
    now: &mut dyn FnMut() -> f64,
    park_idle: bool,
) -> u64 {
    let mut served = 0u64;
    // The reconcile's last look (issues #141, #174): bounded like the
    // empty-queue wait, so an idle loop never spins on the store.
    let mut last_reconcile = f64::NEG_INFINITY;
    loop {
        if stop() {
            return served;
        }
        // The drain (issue #155): the flag is seen only between runs —
        // the in-flight run above finished recording before the loop
        // came back here, so a drain never interrupts a healthy run
        // and never marks it failed. The waiting jobs stay where they
        // are; the draining host re-homes them (fresh run ids) with
        // the reloaded wiring.
        if queue.is_draining() {
            return served;
        }
        let Some((job, run)) = queue.try_pop() else {
            // The queue is empty: the reconcile looks once per idle
            // window (issues #141 and #174) — the manual-run and retry
            // spans land in the store while nothing runs, and this pass
            // turns them into queue entries the next pop takes.
            let tick = now();
            if tick >= last_reconcile + FORCE_START_RECONCILE_INTERVAL_S {
                last_reconcile = tick;
                reconcile_manual_runs(queue, github, store, config, tick);
                reconcile_retries(queue, github, store, config, tick);
            }
            if park_idle {
                let _ = queue.pop_wait(std::time::Duration::from_secs(30));
            }
            continue;
        };
        // The dequeue-time pin (issue #107): the rotation hands the
        // dequeued run its agent, and the run's credential lease rides
        // that agent's credential for the run's whole duration. A busy
        // rotation is answered by retrying once and then dispatching
        // unpinned — the queue never waits on an operator's mutation.
        let pinned = config
            .assignment
            .as_ref()
            .and_then(|assignment| pinned_agent(assignment, &job.delivery));
        let _ = run_one(
            github,
            agent,
            store,
            config,
            Some(queue),
            sandbox,
            &job,
            run,
            pinned.as_ref(),
            now,
        );
        served += 1;
    }
}

/// The dispatch query (issue #107): the rotation's next eligible agent
/// for this delivery, from the store's non-blocking turn-taking. A busy
/// rotation is retried once, then the run goes unpinned for this
/// dispatch — retryable-busy, never a blocking wait. A refused or
/// duplicate-dispatched event (`None` in both) runs unpinned too: the
/// duplicate guard inside the store means a redelivered event never
/// spends a second turn even when the intake's in-memory guard forgot
/// it across a restart.
fn pinned_agent(config: &AssignmentConfig, delivery: &str) -> Option<Assignment> {
    use spiral_store::assignment_store::AssignmentStore;
    let store = AssignmentStore::open(&config.home).ok()?;
    for attempt in 0..2 {
        match store.next_task_agent(delivery) {
            Ok(assignment) => return assignment,
            Err(e) if e.is_retryable() && attempt == 0 => continue,
            Err(_) => return None,
        }
    }
    None
}
