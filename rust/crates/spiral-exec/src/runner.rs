//! spiral-exec::runner - the builder runner's acting half (ADR-0001
//! Phase 5, issue #41). The intake queues work items; this module runs
//! them: one job at a time, the labels and assignee on while the run is
//! in flight, the chain walked model by model with the fallback comment
//! and `model_retry` after every non-zero attempt, the run's transcript
//! under `<spiral home>/runs`, and the trail - the five build-stage
//! spans of [`spiral_core::runner`] - appended to the trace store as it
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
//! (`now`), so the whole loop is deterministic under tests - no test
//! spawns a process or touches the network.

use crate::agent::AgentRunner;
use crate::github::GitHub;
use crate::lease::{epoch_of, epoch_of_iso, thread_of};
use crate::quota_hold::{Ending, Holds, ResumeEnd};
use crate::run_control;
use crate::run_recheck::{self, Recheck};
use serde_json::{json, Value};
use spiral_core::assignment::Assignment;
use spiral_core::capabilities::{EffortLevel, EffortPolicy, ModelCatalog};
use spiral_core::cleanup::{CleanupPhase, CleanupRunner, StepOutcome};
use spiral_core::context::ContextPropagationConfig;
use spiral_core::credential_resolution::{
    resolve as resolve_credential, CredentialCandidate, CredentialSourceKind,
};
use spiral_core::diff_guard::{assess, diff_size_exceeded_span, Assessment, GuardConfig};
use spiral_core::governance::{classify, stop_rule, ChurnClass};
use spiral_core::intake::IntakeJob;
use spiral_core::lifecycle::iso;
use spiral_core::run_ownership::{ClaimOutcome, SupersededPayload};
use spiral_core::runner::{
    agent_exit_span, attribute_model, checkpoint_cancelled_span, checkpoint_expired_span,
    checkpoint_resumed_span, checkpoint_span, credential_divergence_warning_span,
    credential_resolved_span, display_model, empty_run_span, model_chain_span, model_retry_span,
    model_turns_span, next_model, parse_checkpoint_request, render_builder_prompt, report_comment,
    run_denied_span, run_elapsed_warning_span, run_finished_span, run_log_name, run_started_span,
    worktree_name, BuilderJob, Phase, RunnerHome, CHECKPOINT_FILE, RUNNER_PROMPT_MAX_CHARS,
    STATUS_CHECKPOINT,
};
use spiral_core::runner_resolve::{RunnerSelection, RunnerSelector};
use spiral_core::scheduler::{self as scheduler, SchedItem};
use spiral_core::skills::SkillSet;
use spiral_core::span::{ItemRef, Span};
use spiral_store::run_ownership::{now_unix, takeover_span, OwnershipStore, TakeoverEvent};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

// The fleet sandbox's pieces the runner (and its tests) name: the
// runtime trait the runner drives, the lease it holds and the fleet
// builder the CLI wires with (issue #122).
pub use crate::sandbox_manager::{
    runtime_from_fleet, PullWait, SandboxAcquire, SandboxLease, SandboxRuntime,
};

/// A run's per-attempt limit and the whole run's soft-warning rhythm
/// read `factory.budgets.run_minutes`; the daemon's shape too: each
/// chain attempt gets the limit, and a run still in flight after whole
/// ten-minute marks (10, 20, …) warned once each.
const WARN_MINUTES_STEP: u64 = 10;

/// The rotation's in-line wait bound, in seconds (issue #114): the
/// run's own backoff sleeper caps every single wait - bounded retries
/// never park the runner thread forever.
const MAX_SLEEP_SECONDS: f64 = 60.0;

/// The runner's effort posture (issue #105): the downgrade policy - a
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
    /// `""` - the builder's default model. An empty chain runs nothing:
    /// the run fails its chain with no attempt.
    pub chain: Vec<String>,
    /// `factory.models.paused`: the saved entries `chain` leaves out
    /// (issue #5115), recorded on each run's trail.
    pub paused_models: Vec<String>,
    /// `factory.budgets.run_minutes`: each attempt's enforced limit, in
    /// minutes.
    pub run_minutes: u64,
    /// `factory.budgets.command_deadline_seconds` (issue #285): the
    /// one-command wall-clock deadline, in seconds, the guard enforces
    /// around a builder's shell commands - the prompt contract names
    /// it, the builder environment carries it, the transcript scan
    /// judges against it. Every use clamps it to the attempt ceiling.
    pub command_deadline_seconds: u64,
    /// `factory/prompts/builder.md`, read by the CLI before the jobs.
    pub template: String,
    /// `factory.instructions` (issue #5239): composed after the command
    /// contract, never cut, and stamped on `run_started`.
    pub instructions: spiral_core::instructions::Instructions,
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
    /// elevated capabilities resolve against. Absent is the default -
    /// the gate resolves inert and every run is provisioned with
    /// nothing: the runs behave exactly as before the manifest
    /// existed.
    pub permissions: spiral_core::permissions::Permissions,
    /// The merge step's required-scope manifest (issue #246): the
    /// factory's `[merge]` table, the token permissions the merge
    /// mutation needs, as the operator's GitHub App installation
    /// provides them. `None` (the table absent) is the default - the
    /// gate runs nowhere and every run behaves exactly as before a
    /// manifest existed; `Some` arms the pre-merge gate.
    pub merge_manifest: Option<spiral_core::merge_permissions::MergeManifest>,
    /// The capability catalog the run validates against (issue #105):
    /// `None` is a cold cache - a configured level then reads unknown
    /// and, under the runner's downgrade posture, runs effortless.
    pub catalog: Option<ModelCatalog>,
    /// The operator's saved effort per model (issue #105), keyed by the
    /// chain-entry text (`provider/model`); empty, no run carries one.
    pub efforts: BTreeMap<String, EffortLevel>,
    /// The pipeline-level default reasoning effort (issue #213): the
    /// level every step runs at when its chain entry names no override
    /// in `efforts`. `None` is the pre-#213 shape - the harness's own
    /// default governs.
    pub effort: Option<EffortLevel>,
    /// The pipeline-level default advisor model (issue #213): the
    /// identifier every step's harness invocation consults when its
    /// chain entry names no override in `advisors`. `None` runs every
    /// step advisor-less, exactly as before.
    pub advisor: Option<String>,
    /// The per-step advisor overrides (issue #213), keyed by the
    /// chain-entry text like `efforts` is. A key the step's chain
    /// entry answers wins over the pipeline default; neither naming
    /// one means no advisor.
    pub advisors: BTreeMap<String, String>,
    /// The agent-assignment rotation (issue #107): when set, every
    /// dequeued run pins to the rotation's next eligible agent - the
    /// run's credential lease rides the agent's credential and the
    /// run-started span records the assignment. The rotation's home is
    /// the spiral home's `assignment/` directory; an unconfigured
    /// (member-less) rotation dispatches exactly as before - unpinned.
    pub assignment: Option<AssignmentConfig>,
    /// The scoped token rotation (issue #114): when set, every run is
    /// issued a short-lived, scope-bound token for its tool
    /// credentials before it goes active - five-minute TTL, renewed at
    /// 60% of the TTL, delivered atomically, confirmed by receipt, and
    /// rejected the moment the run's execution state no longer
    /// matches. An unconfirmed delivery releases the task reservation;
    /// a failed renewal halts the run. `None` runs exactly as before.
    pub rotation: Option<crate::rotation::RotationConfig>,
    /// The context propagation (issue #136): how each attempt's agent
    /// invocation receives the work item's context envelope - the
    /// frozen paths and capability modes the factory declares, and the
    /// optional caller override. The default is the full default
    /// envelope, zero configuration.
    pub context: ContextPropagationConfig,
    /// The image variant this run uses (issue #341): when set, every
    /// `run_started` span is stamped with the variant's name and its
    /// compressed size (when known). `None` means no variant is
    /// configured - spans carry no image metadata.
    pub image_variant_name: Option<String>,
    /// The compressed size of the image variant, in bytes (issue #341):
    /// stamped onto `run_started` spans when present. `None` means the
    /// size is unknown (the image is not yet measured or not applicable).
    pub image_compressed_size_bytes: Option<u64>,
    /// The skill and principle definitions (issue #153), loaded from
    /// the factory directories at startup: the router selects per
    /// attempt and the selected skill and the principles ride the
    /// envelope. The default (both registries empty) routes nothing
    /// and records the `none` decision the empty registry makes.
    pub skills: SkillSet,
    /// The diff-size guardrail's configuration (issue #243): the
    /// factory's `[diff_guard]` ceiling and exclusions plus the
    /// per-target overrides. The default (2000 lines, the module's
    /// lock/snapshot exclusions, no overrides) arms every run with
    /// exactly the default posture.
    pub diff_guard: GuardConfig,
    /// The fleet scheduler's configuration (issue #242): the factory's
    /// `[scheduling]` table - priority weights, dependency
    /// declarations, per-group caps, retry limits. The default (every
    /// table empty) schedules exactly as before: arrival order, no
    /// deferrals, no caps, no parks.
    pub scheduling: spiral_core::scheduler::SchedulingConfig,
    /// The `[runbook.delivery]` playbook (issue #231): the ordered
    /// steps a successful build records outcomes for - the format
    /// check runs over the run's worktree (untracked files included)
    /// and its outcome lands as a `runbook_step` span stamped with the
    /// branch's head SHA. `None` (the table absent) runs exactly as
    /// before: no extra steps, no extra spans.
    pub runbook: Option<spiral_core::runbook::DeliveryPlaybook>,
    /// The account directory the dequeue-time owner re-validation
    /// re-reads (issue #208): the spiral home's `owner_directory/`
    /// path, wired from the intake's own spiral home. `None` (an
    /// unwired directory, and every test before the feature) checks
    /// nothing - exactly the pre-#208 behavior: an owner the intake
    /// resolved rides the job un-validated at the dequeue.
    pub owner_directory: Option<PathBuf>,
    /// The plugin catalog the dequeue-time plugin re-validation
    /// re-reads (issue #293): the spiral home's `plugins/` path,
    /// wired from the intake's own spiral home. `None` (an unwired
    /// catalog) reads as one that resolves nothing for a target
    /// carrying references - the dispatch fails closed, never past
    /// the gate.
    pub plugin_catalog: Option<PathBuf>,
    /// The targets' plugin and extension references (issue #293),
    /// keyed by the target's `owner/repo` the same map
    /// [`RunnerConfig::identity_targets`] keys by. A target with no
    /// entry (or an empty one) runs exactly as before - no gate, no
    /// spans, no read.
    pub plugin_refs: BTreeMap<String, Vec<spiral_core::plugins::PluginRef>>,
    /// The quota pause's retry budget (issue #158): the factory's
    /// `[budgets] retries_per_item`, the hard maximum of quota waits
    /// one work item's lineage may take - a lineage past it fails
    /// clean (the `quota_budget_exhausted` refusal), never looping.
    /// The pre-#158 intake wiring sets it from the factory's own
    /// budget; tests before the feature carry the count they name.
    pub quota_retries: u64,
    /// Relay handoff (issue #5230): off keeps one continuous run.
    pub relay: spiral_core::relay::RelayConfig,
    /// The factory's `[holds] resume` (issue #4686): whether child
    /// results held for a paused parent deliver on their own or wait for
    /// an operator.
    pub hold_resume: spiral_core::quota_hold::HoldResume,
    /// The factory half of the runner resolution (issue #208): the
    /// targets' explicit selections, their owners and the declared
    /// fleets - what `reconcile_manual_runs` (the manual-run enqueue
    /// path) resolves through, with the workspace half read off
    /// `self.home`. `None` (and every test before the feature) queues
    /// manual runs without a runner label - the dispatch-side denial
    /// then checks only the owner's authority.
    pub runner_selection: Option<RunnerSelection>,
    /// The commit authorship policy (issue #203): the factory's
    /// `[commit_attribution]` table, resolved per run against the
    /// account directory - the builder's identity env and the post-run
    /// verification of the worktree commits' authors. `None` (the
    /// table absent, and every run before the feature) is the feature
    /// off: no identity env, no verification, no spans, exactly the
    /// pre-#203 behavior.
    pub commit_attribution: Option<spiral_core::commit_attribution::Policy>,
    /// The worker delivery's bounds (issue #175): the factory's
    /// `[delivery_limits]` table resolved - the serialized payload's
    /// ceiling the intake judged at admission and the runner re-reads
    /// at the agent's context delivery, and the consecutive delivery
    /// failures a run's item parks behind. The default (1 MiB, 3
    /// failures) arms every run with exactly the default posture.
    pub delivery: spiral_core::delivery_limits::DeliveryLimits,
    /// The agent backend (issue #284): the factory's `[backend]` table
    /// wired - the selection and the dispatch gate's shared handles.
    /// `None` (the table absent) is the plain single backend: every
    /// dispatch is exactly the pre-#284 one-shot invocation, no gate,
    /// no session spans, no behavior change.
    pub backend: Option<crate::backend::BackendOptions>,
    /// The dependency-vulnerability scanner's mode (issue #287): the
    /// factory's `[modes] scan`. `Mode::Off` (the default) scans
    /// nothing - every run is exactly the pre-#287 shape; `Mode::On`
    /// scans each successful run's worktree for lockfile advisories
    /// and records one `security_finding` span per advisory on the
    /// work item's trail.
    pub scan_mode: spiral_core::factory::Mode,
    /// The per-run attachment policy (issue #1720), the factory's
    /// `[attachment_policy]` table. Default `off` leaves legacy inline
    /// prompts untouched (still never recency-shared); `shadow` and `on`
    /// materialize run-scoped attachments, span the manifest, and audit
    /// prompt and worktree scope.
    pub attachment_policy: spiral_core::attachment::AttachmentPolicy,
    /// Per-target `attachment_policy` overrides (issue #1720), keyed by
    /// `owner/repo` like [`RunnerConfig::credential_binding`].
    pub attachment_target_policies: BTreeMap<String, spiral_core::attachment::AttachmentPolicy>,
    /// The run's git identity, the factory half (issue #291): the
    /// definition's `[identity]` table as the operator wrote it.
    /// `None` is no factory block - the settings store's entry (and
    /// then the ambient global config) decides.
    pub identity_factory: Option<spiral_core::git_identity::IdentityConfig>,
    /// The run's git identity, the per-repo half (issue #291): each
    /// target's own `identity` override, keyed by the target's
    /// `owner/repo` - the fields that fill the definition-wide table's
    /// for that repository's runs.
    pub identity_targets: BTreeMap<String, spiral_core::git_identity::IdentityConfig>,
    /// The run's git identity, the settings half (issue #291): the
    /// app settings store's `identity` entry, read off
    /// `$SPIRAL_HOME`/`settings.json` by the daemon's wiring - the same
    /// [`spiral_core::git_identity::GitIdentity`] struct the settings
    /// layer wrote. `None` is no entry (and the resolution's ambient
    /// fallback, unless the factory table demands error).
    pub identity_settings: Option<spiral_core::git_identity::GitIdentity>,
    /// The run's credential binding (issue #357): each target's
    /// `credential_binding` from the factory definition, keyed by the
    /// target's `owner/repo` the same map [`RunnerConfig::identity_targets`]
    /// keys by. A target with no entry (or an empty one) carries no
    /// binding - the credential resolution runs without a `RunOverride`
    /// candidate, exactly as before the field existed; a binding present
    /// arms the `RunOverride` candidate and the divergence warning.
    pub credential_binding: BTreeMap<String, String>,
    /// The credit ledger's home directory (issue #1866): the spiral home's
    /// `credits/` path, where usage-credit records live. `None` (an unwired
    /// ledger) means no credit gating - every run dispatches exactly as
    /// before the feature existed. When set, the runner gates dequeued jobs
    /// on window-valid credits before they start.
    pub credit_ledger_home: Option<std::path::PathBuf>,
    /// The factory's declared usage windows (issue #1866): the window IDs
    /// that credits may be scoped to. Empty (no windows declared) means all
    /// credits are all-scope by default.
    pub usage_windows: Vec<String>,
    /// Each repository's minimum agent CLI version (issue #5060).
    pub min_cli_versions: BTreeMap<String, String>,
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
    /// The repo has no checkout under `[repos]` - nothing was labelled,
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
    /// no agent, no worktree work, no push - and the run's lease,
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
    /// attempted - no agent, no worktree work, no push, no merge
    /// mutation - and the run's lease, sandbox lease and in-flight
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
    /// The dispatch was refused (issue #208) before anything ran: the
    /// mid-queue owner re-validation found the queued owner's authority
    /// lapsed (the account left the directory, went inactive, non-human
    /// or disconnected - or the directory could not be read, fail
    /// closed), or the fleet access check said no. One `run_denied`
    /// span is on the trail, signed on its stable `reason`; no
    /// credential was leased for the refused run - never a fallback to
    /// a sibling's credential, and never a silent rerun onto another
    /// fleet.
    Denied {
        /// The repo full name the run was for.
        repo: String,
        /// The stable denial reason (the span's `reason` code).
        reason: String,
    },
    /// The fleet sandbox pull is throttled (issue #205): the run's
    /// begin named a rate-limited window - the fleet told the burst to
    /// ease off. Nothing of the run started (no run span, no label, no
    /// comment; the credential lease and any rotation reservation
    /// released on the way out) and the serve loop parks the job with
    /// its run id, re-dispatching it when the window has passed. The
    /// park's own `parked` span is on the trail - never a second
    /// record.
    SandboxThrottled {
        /// The repo full name the run was for.
        repo: String,
        /// The run's id - the park keeps it, the re-dispatch rides it.
        run: u64,
        /// The stable throttle reason (`sandbox_rate_limited`).
        reason: String,
        /// The seconds the window asked for.
        retry_after_seconds: u64,
        /// The escalation rung the window opened at (0 the first).
        attempt: u32,
    },
    /// The quota-aware retry's pause (issue #158): the run walked its
    /// chain's end with nothing started and the attempts' own words
    /// named a provider quota - the run paused on a durable record
    /// (the `quota_wait` span and `qr-` token are on the trail, the
    /// public finish status is the checkpoint pause's), the slot
    /// released exactly as a human-input pause's does, and the serve
    /// loop parks the job until the retry-at instant, requeueing it
    /// then with the resume payload, the record's worktree reused.
    QuotaPaused {
        /// The repo full name the run was for.
        repo: String,
        /// The run that paused.
        run: u64,
        /// The retry checkpoint's token - the record key the resume
        /// and the cancel speak.
        token: String,
        /// The seconds the pause waits out.
        wait_seconds: u64,
        /// The pause's lineage number - the `[budgets]` cap reads it
        /// at the next pause.
        attempt: u64,
    },
    /// The worker delivery's bound refused the run (issue #175): the
    /// context envelope the attempt would hand the agent serialized
    /// over `[delivery_limits]`'s ceiling - the delivery happened not
    /// (never a clipped file), the agent never ran, and the run's own
    /// record exists (the `run_started`, the `delivery_decode_failure`
    /// span and the failed `run_finished`). The serve loop counts the
    /// item's refusals: a retry as a fresh run (this id is spent) at
    /// the line's front inside the threshold, a park at it - an
    /// over-bound delivery, retried, only grows.
    DeliveryRefused {
        /// The repo full name the run was for.
        repo: String,
        /// The id of the refused run - spent; the retry mints fresh.
        run: u64,
        /// The bytes the refused envelope measured.
        payload_bytes: u64,
        /// The bound it crossed.
        limit: u64,
    },
    /// A relay slice ended with work left (issue #5230): its artifact and
    /// `relay_handoff` span are written, and the serve loop queues the next
    /// slice.
    Relayed {
        /// The repo full name the run was for.
        repo: String,
        /// The slice's run.
        run: u64,
        /// The slice that just ended, from 1.
        slice: u64,
    },
    /// The dispatch budget refused the run's dispatch (issue #284): the
    /// backend's slot cap was met or the item's usage ceiling was -
    /// nothing ran, and the item parks (the `parked` span on the trail,
    /// the one Warn comment) rather than waiting on the budget to free -
    /// park, not deadlock. The budget's words name the re-arm: raise
    /// `[backend]`'s numbers, or requeue the item when the moment clears.
    BudgetRefused {
        /// The repo full name the run was for.
        repo: String,
        /// The run's id - spent; a requeue mints fresh.
        run: u64,
        /// The first line of the human diagnostic (the full one is on
        /// the item's trail).
        reason: String,
    },
}

impl RunOutcome {
    /// The one-line summary of a run that left the daemon with no
    /// evidence of itself: `NoCheckout`, `LeaseRefused` and
    /// `TokenRefused` append no span, set no label, write no comment -
    /// the loop's `let _ = run_one(...)` dropped them entirely, so a
    /// refused lease or a missing checkout was invisible everywhere
    /// but a running terminal. `Finished`, `PermissionDenied` and
    /// `MergePermissionDenied` already recorded their chain in the
    /// store (`None` here); the budget refusal (issue #284) carries
    /// its own `parked` span but still owes the loop the line. The
    /// runner loop logs the line on stderr so
    /// the daemon log names every never-started run.
    pub fn never_started(&self) -> Option<String> {
        match self {
            RunOutcome::Finished { .. } => None,
            RunOutcome::PermissionDenied { .. } => None,
            RunOutcome::MergePermissionDenied { .. } => None,
            // The delivery refusal (issue #175): the run's own record
            // exists (the `run_started`, the `delivery_decode_failure`
            // span and the failed `run_finished`) - the never-started
            // line would lie twice.
            RunOutcome::DeliveryRefused { .. } => None,
            // The quota pause (issue #158): the run's own record
            // exists (the `run_finished` its checkpoint status, the
            // `quota_wait` span, the record in the store) - the
            // never-started line would lie twice, exactly as a
            // delivery refusal's does.
            RunOutcome::QuotaPaused { .. } => None,
            RunOutcome::Relayed { .. } => None,
            // The dispatch budget's refusal (issue #284): the park's
            // own `parked` span is the trail's record - the run is
            // loud already; the line would read a lie into it (the
            // budget never ran anything, but the trail says exactly
            // that).
            RunOutcome::BudgetRefused { repo, run, reason } => Some(format!(
                "{repo}: run {run}'s dispatch was budget-refused ({reason}), \
                 the item is parked"
            )),
            RunOutcome::NoCheckout { repo } => Some(format!(
                "{repo}: no checkout under [repos], the run never started"
            )),
            RunOutcome::LeaseRefused { repo, reason } => Some(format!(
                "{repo}: the credential lease was refused ({reason}), the run never started"
            )),
            RunOutcome::TokenRefused { repo, reason } => Some(format!(
                "{repo}: the scoped token was refused ({reason}), the run never started"
            )),
            // The dispatch-time denial (issue #208) refuses before any
            // lease or label as well, and its own `run_denied` span is
            // already on the trail - never a second record.
            RunOutcome::Denied { repo, reason } => Some(format!(
                "{repo}: the run was denied ({reason}), it never started"
            )),
            // The throttled pull (issue #205): the fleet named a
            // rate-limited window, the run parked behind it - its own
            // `parked` span is on the trail, the run id kept for the
            // re-dispatch when the window has passed.
            RunOutcome::SandboxThrottled {
                repo,
                run,
                reason,
                retry_after_seconds,
                ..
            } => Some(format!(
                "{repo}: run {run}'s sandbox pull is throttled ({reason}), it never started - retry after {retry_after_seconds}s"
            )),
        }
    }
}

// --------------------------------------------------------------- queue

/// The runner's job queue, shared between the intake (the producer) and
/// the runner thread (the consumer) (issue #41). A job's run id is
/// assigned at enqueue time - the daemon's id fix: ids must be unique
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
    /// stops every dequeue - the runner thread's loop sees it between
    /// runs (an in-flight run always completes first), and the parked
    /// empty-queue wait is woken by [`JobQueue::begin_drain`].
    draining: Mutex<bool>,
    /// The push flag (issue #242): set by every enqueue and requeue,
    /// taken by the runner loop's scheduling pass gate - a push
    /// re-plans the waiting line at once, without waiting out the
    /// scheduler's interval.
    pushed: Mutex<bool>,
    /// Where the waiting line is written through while the queue is held
    /// (issue #4678), so held jobs survive a restart.
    mirror: Mutex<Option<PathBuf>>,
    /// Set when the host hands this queue the held jobs itself.
    handoff: std::sync::atomic::AtomicBool,
    /// The jobs the runner took out of the line to wait for a throttled
    /// image pull (issue #205). They have not started, so the intake's
    /// capacity gate still counts them (issue #4694).
    parked: Mutex<Vec<IntakeJob>>,
}

/// The run in flight (issue #41): the queue-ack comment's `current`
/// line and nothing more - the runner keeps no other shared state.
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

    /// Enqueue one job and take its run id - assigned now, whatever
    /// happens later (the daemon's id fix). The position the ack
    /// comment reports is the queue's length after the push.
    pub fn push(&self, job: IntakeJob) -> (u64, usize) {
        let run = next_run_id();
        let mut jobs = match self.inner.jobs.lock() {
            Ok(jobs) => jobs,
            Err(poisoned) => poisoned.into_inner(),
        };
        jobs.push_back((job, run));
        self.save(&jobs);
        self.mark_pushed();
        self.inner.available.notify_one();
        (run, jobs.len())
    }

    /// Enqueue one job at the head of the queue - the manual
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
        self.save(&jobs);
        self.mark_pushed();
        self.inner.available.notify_one();
        (run, jobs.len())
    }

    /// Whether one work item waits in the queue (issue #141): the
    /// force-start reconcile's dedupe - a manual run whose job is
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

    /// The host will push the waiting jobs itself (a factory reload), so
    /// the runner must not restore them from the held file as well.
    pub fn expect_handoff(&self) {
        self.inner.handoff.store(true, Ordering::SeqCst);
    }

    pub(crate) fn expects_handoff(&self) -> bool {
        self.inner.handoff.load(Ordering::SeqCst)
    }

    /// Take over the held file a reload left behind without reading it:
    /// the host pushes those jobs itself, and the file must still be
    /// removed once they are gone, or a restart would run them again.
    pub(crate) fn adopt_mirror(&self, path: PathBuf) {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *self
            .inner
            .mirror
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
        // Empty means the jobs are not pushed yet: leave the file as it is.
        if !jobs.is_empty() {
            self.save(&jobs);
        }
    }

    /// Start or stop writing the waiting line through to `path` (issue
    /// #4678). Stopping removes the file.
    pub(crate) fn set_mirror(&self, path: Option<PathBuf>) {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mirror = self
            .inner
            .mirror
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let (Some(old), None) = (mirror.as_ref(), path.as_ref()) {
            if let Err(e) = std::fs::remove_file(old) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("spiral runner: could not remove the held queue: {e}");
                }
            }
        }
        let changed = *mirror != path;
        *mirror = path;
        drop(mirror);
        if changed {
            self.save(&jobs);
        }
    }

    /// Write the waiting line to the mirror, when one is set. A release
    /// job is left out: its request span recreates it.
    fn save(&self, jobs: &VecDeque<(IntakeJob, u64)>) {
        let mirror = self
            .inner
            .mirror
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(path) = mirror.as_ref() else {
            return;
        };
        let waiting: Vec<(&IntakeJob, u64)> = jobs
            .iter()
            .filter(|(job, _)| !run_control::is_continuation(job))
            .map(|(job, run)| (job, *run))
            .collect();
        if let Err(e) = run_control::write_held(path, &waiting) {
            eprintln!("spiral runner: could not save the held queue: {e}");
        }
    }

    /// Whether this item's resume or continuation waits (issue #4678).
    pub fn contains_continuation(&self, item: &ItemRef) -> bool {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.iter()
            .any(|(job, _)| job.item == *item && run_control::is_continuation(job))
    }

    /// Every waiting job with its run id, in order.
    pub fn snapshot(&self) -> Vec<(IntakeJob, u64)> {
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Every job that has not started: the waiting line, then the jobs
    /// parked for a throttled pull. The intake's capacity gate judges
    /// this (issue #4694); a popped job stops counting.
    pub fn waiting_jobs(&self) -> Vec<IntakeJob> {
        let mut waiting: Vec<IntakeJob> = self.snapshot().into_iter().map(|(job, _)| job).collect();
        waiting.extend(
            self.inner
                .parked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .cloned(),
        );
        waiting
    }

    /// Publish the runner's pull side line for [`JobQueue::waiting_jobs`].
    fn set_parked(&self, side_line: &BTreeMap<u64, Vec<(IntakeJob, u64)>>) {
        *self
            .inner
            .parked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = side_line
            .values()
            .flatten()
            .map(|(job, _)| job.clone())
            .collect();
    }

    /// Pop the first resume or continuation of a held item (issue
    /// #4678): the only jobs a held queue dispatches.
    pub fn pop_continuation(&self, held: &BTreeSet<ItemRef>) -> Option<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = jobs
            .iter()
            .position(|(job, _)| held.contains(&job.item) && run_control::is_continuation(job))?;
        let popped = jobs.remove(index);
        self.save(&jobs);
        popped
    }

    /// The run id of the oldest waiting job for one item (issue #224):
    /// the contention guard's read - the span names the contender's
    /// run, and a `replace` retires it by id. `None` when the item
    /// waits not (the in-flight slot is the `current`'s, again not
    /// here).
    pub fn waiting_run(&self, item: &ItemRef) -> Option<u64> {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.iter()
            .find(|(job, _)| job.item == *item)
            .map(|(_, run)| *run)
    }

    /// Retire one item's oldest waiting job (issue #224): the
    /// `replace` resolution - a rerun event arrives while the item's
    /// previous run still waits, the previous wait dies and the new
    /// event takes the queue. The retired job's run id comes back (its
    /// queue-ack promised a run; the contention span names what became
    /// of it). The in-flight slot is never touched here: the queue is
    /// the runner's waiting line, not a preemption.
    pub fn remove_item(&self, item: &ItemRef) -> Option<u64> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A release of an interrupted run (issue #4678) is never the
        // wait a newer event replaces.
        let index = jobs
            .iter()
            .position(|(job, _)| job.item == *item && !run_control::is_continuation(job))?;
        let (_, run) = jobs.remove(index)?;
        self.save(&jobs);
        Some(run)
    }

    /// The run id of `current`, the queue's length, and whether the
    /// runner is busy - the queue-ack comment's facts.
    pub fn current(&self) -> Option<Current> {
        self.inner
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Put a run in the in-flight slot (and take it out with `None`):
    /// the runner thread's own bookkeeping while one job runs, exposed
    /// for the process that hosts the queue - the intake's task-creation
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

    /// Set the push flag: every enqueue and requeue marks the line
    /// dirty for the scheduling pass's gate (issue #242).
    fn mark_pushed(&self) {
        let mut pushed = self
            .inner
            .pushed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pushed = true;
    }

    /// The next job, or `None` when the queue is empty.
    pub fn try_pop(&self) -> Option<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let popped = jobs.pop_front();
        self.save(&jobs);
        popped
    }

    /// Release a reserved run (issue #114): a dequeued job whose token
    /// delivery was never confirmed goes back to the front of the queue
    /// with its run id - nothing orphaned, the next pop serves it
    /// again. No new id is taken: the reservation is released, not
    /// re-issued.
    pub fn requeue_front(&self, job: IntakeJob, run: u64) -> usize {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.push_front((job, run));
        self.save(&jobs);
        self.mark_pushed();
        self.inner.available.notify_one();
        jobs.len()
    }

    /// Wait for the next job (the shipped loop's park): blocks until a
    /// push or `timeout_s`. `None` after the timeout - the caller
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
    // dequeues without touching a healthy in-flight run - the flag
    // says stop, the jobs stay in the queue for the requeue.

    /// Stop the dequeues (issue #155): every later `serve` pass sees
    /// the flag at its loop top - after the in-flight run, never
    /// during one - and an empty-queue park wakes up instead of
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
    /// time. The requeue never reuses those ids - the fresh queue
    /// assigns its own, the per-process counter keeps rising.
    pub fn drain_pending(&self) -> Vec<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.drain(..).collect()
    }

    // ------------------------------------------------ the scheduling
    // The scheduler's reads and edits of the waiting line (issue #242).
    // The pass runs on the runner thread; the intake thread pushes. The
    // jobs mutex is the one gate both threads pass through, the same
    // lock every existing method holds.

    /// Take the push flag: `true` once when an enqueue or requeue
    /// happened since the last take - the loop's re-plan trigger.
    pub fn take_pushed(&self) -> bool {
        let mut pushed = self
            .inner
            .pushed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::replace(&mut *pushed, false)
    }

    /// The waiting line's item references, in queue order, deduplicated
    /// (one item may wait in several admission rounds - the planner
    /// plans the item once).
    pub fn waiting_items(&self) -> Vec<String> {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut items: Vec<String> = Vec::new();
        for (job, _) in jobs.iter() {
            let item = job.item.to_string();
            if !items.contains(&item) {
                items.push(item);
            }
        }
        items
    }

    /// Remove every waiting job whose item is in `parked` - the plan's
    /// spent-budget verdicts leave the line. Returns the references
    /// actually removed (a parked item with no waiting job - its park
    /// is already recorded - is simply not named).
    pub fn remove_parked(&self, parked: &BTreeSet<String>) -> Vec<String> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = BTreeSet::new();
        jobs.retain(|(job, _)| {
            let item = job.item.to_string();
            if parked.contains(&item) {
                removed.insert(item);
                false
            } else {
                true
            }
        });
        self.save(&jobs);
        removed.into_iter().collect()
    }

    /// Reorder the waiting line into the plan's dispatch order: the
    /// scheduled items first in rank order, everything else - the
    /// deferred and the unplanned - keeping its relative order behind
    /// them. Rust's stable sort keeps equal ranks (every
    /// `usize::MAX`) in arrival order.
    pub fn reorder_by_rank(&self, rank: &BTreeMap<String, usize>) {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut indexed: Vec<(usize, (IntakeJob, u64))> = jobs
            .drain(..)
            .map(|(job, run)| {
                let reference = job.item.to_string();
                let key = rank.get(&reference).copied().unwrap_or(usize::MAX);
                (key, (job, run))
            })
            .collect();
        indexed.sort_by_key(|(key, _)| *key);
        jobs.extend(indexed.into_iter().map(|(_, job)| job));
    }

    /// Pop the first job the plan dispatches - the waiting line's front
    /// not named in `deferred` (issue #242). A deferred job stays in
    /// place: its blocker may resolve by the next pass, and popping it
    /// would either run it anyway or lose it. `None` when the line is
    /// empty or every waiting job is deferred.
    pub fn pop_scheduled(&self, deferred: &BTreeSet<String>) -> Option<(IntakeJob, u64)> {
        let mut jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = jobs
            .iter()
            .position(|(job, _)| !deferred.contains(&job.item.to_string()))?;
        let popped = jobs.remove(index);
        self.save(&jobs);
        popped
    }

    /// A bounded wait for the next push that pops nothing (issue #242):
    /// the all-deferred line's park. A pop here would run a job the
    /// plan holds; the wait only sleeps the bound and wakes on a push
    /// (or the timeout) for the next pass. Returns at once when jobs
    /// wait.
    pub fn wait_for_push(&self, timeout: std::time::Duration) {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !jobs.is_empty() {
            return;
        }
        let _ = self.inner.available.wait_timeout(jobs, timeout);
    }
}

/// How often an idle or held line looks for an operator's request.
const CONTROL_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a release whose issue read failed waits for its next try.
const CONTROL_RETRY_S: f64 = 30.0;

/// How many failed issue reads make a release one that cannot start.
const CONTROL_READ_TRIES: u32 = 3;

/// Turn every accepted resume and continuation (issue #4678) into a job
/// at the head of the line, once.
fn reconcile_control(
    queue: &JobQueue,
    github: &dyn GitHub,
    store: &TraceStore,
    control: &run_control::Scan,
    read_failed: &mut BTreeMap<ItemRef, (f64, u32)>,
    now: f64,
) {
    for (item, ticket) in &control.tickets {
        if run_control::already_queued(queue, item)
            || read_failed
                .get(item)
                .is_some_and(|(at, _)| now < at + CONTROL_RETRY_S)
        {
            continue;
        }
        let repo_full = format!("{}/{}", item.owner, item.repo);
        let fetched = match github.issue(&repo_full, item.issue) {
            Ok(issue) => issue,
            Err(e) => {
                eprintln!("spiral runner: run control {item}: the issue read failed ({e})");
                let failed = read_failed.entry(item.clone()).or_default();
                *failed = (now, failed.1 + 1);
                if failed.1 >= CONTROL_READ_TRIES {
                    read_failed.remove(item);
                    let attempt = spiral_core::run_control::attempt_of(ticket).unwrap_or(0);
                    let run = ticket.run.unwrap_or(0);
                    let why = "the issue could not be read";
                    run_control::release_failed(store, item, run, attempt, why, now);
                }
                continue;
            }
        };
        read_failed.remove(item);
        let material = retry_payload(&fetched, &repo_full, None);
        if let Some(job) = run_control::continuation_job(store, item, ticket, material, now) {
            let (run, _) = queue.push_elevated(job);
            eprintln!("spiral runner: run control {item}: queued as run {run}");
        }
    }
}

/// A per-process counter for run ids, seeded at 1 (`run_started`
/// spans, the daemon's ledger seed except per process; a restarted
/// runner reuses the store's trail and folds by time window, so an id
/// collision across restarts does not blend two runs' spans).
pub fn next_run_id() -> u64 {
    NEXT_RUN_ID.fetch_add(1, Ordering::SeqCst)
}

static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(1);

/// Move the counter past `used`, a run id already on a trail (issue
/// #4678): a restarted runner that reused one would have its
/// `run_started` dropped as a duplicate, and a stop could not name it.
pub(crate) fn bump_run_ids(used: u64) {
    NEXT_RUN_ID.fetch_max(used.saturating_add(1), Ordering::SeqCst);
}

/// The run's finish, stamped for the RSI runbook (issue #231): a run on
/// an improvement item - its labels carry the engine's
/// `factory-improvement` label - is an RSI run, and its `run_finished`
/// span carries `runbook = "rsi"`, so the runbook's budget breaker
/// measures the loop's consumed minutes straight off the trace without
/// any other bookkeeping (see `spiral_core::runbook::rsi_state_from_spans`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_finished_for(
    labels: &[String],
    run: u64,
    status: &str,
    model: Option<&str>,
    session: Option<&str>,
    effort: Option<&str>,
    advisor: Option<&str>,
    duration_s: f64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut span = run_finished_span(
        run,
        status,
        model,
        session,
        effort,
        advisor,
        duration_s,
        ts,
        factory_version,
    );
    if labels
        .iter()
        .any(|label| label == spiral_core::signatures::IMPROVE_LABEL)
    {
        span.attrs.insert("runbook".into(), json!("rsi"));
    }
    span
}

/// The delivery playbook's build-time check steps (issue #231): a
/// successful build executes the playbook's format check over the run's
/// worktree - the full tree, git's untracked files included, the
/// pitfall the walker exists for - and records one `runbook_step` span
/// per step, stamped with the worktree branch's head SHA, so the
/// verify stage's delivery gate reads a real outcome for this cycle's
/// SHA. A failed check records its failure honestly - the gate, not
/// the run's exit code, holds the transition.
///
/// Fail-open everywhere the gates fail open: a worktree or branch the
/// reader cannot see, or an unreadable walk, records nothing - a
/// recorded step is one that was actually judged.
#[allow(clippy::too_many_arguments)]
fn record_playbook_checks(
    playbook: &spiral_core::runbook::DeliveryPlaybook,
    agent: &dyn AgentRunner,
    repo_dir: &std::path::Path,
    worktree: &str,
    item: &ItemRef,
    run: u64,
    store: &TraceStore,
    ts: &str,
    factory_version: &str,
) {
    if !playbook
        .steps
        .iter()
        .any(|step| step.step_type == spiral_core::runbook::StepType::FormatCheck)
    {
        return;
    }
    let Some(wt_path) = agent.worktree_path(repo_dir, worktree) else {
        return;
    };
    let Some(head) = agent.worktree_head_sha(repo_dir, worktree) else {
        return;
    };
    let formatter = crate::format_check::RustFmt {
        edition: crate::format_check::repo_rs_edition(&wt_path),
    };
    let passed = match crate::format_check::run(&wt_path, &formatter) {
        Ok(()) => true,
        Err(report) => {
            eprintln!("spiral runner: runbook format check failed for {item}: {report}");
            false
        }
    };
    for (index, step) in playbook.steps.iter().enumerate() {
        if step.step_type != spiral_core::runbook::StepType::FormatCheck {
            continue;
        }
        let span = spiral_core::runbook::step_entry_span(
            playbook,
            index,
            passed,
            item,
            Some(run),
            spiral_core::span::Stage::Build,
            &head,
            ts,
            factory_version,
        );
        let Some(span) = span else { continue };
        match store.append(&span) {
            Ok(AppendStatus::Appended) if passed => {}
            Ok(AppendStatus::Appended) => {
                eprintln!("spiral runner: runbook step {} failed ({item})", index)
            }
            Ok(AppendStatus::Duplicate) => {}
            Ok(AppendStatus::Superseded) => {}
            Err(e) => eprintln!("spiral runner: runbook step span: {e}"),
        }
    }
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
/// reporter comment - `spiral report`'s shape, the marker last. The
/// model field shows the chain's first entry (the model this run will
/// try first), the daemon's `opencode-default` shape for an empty one.
pub fn queued_ack_comment(run: u64, chain: &[String], message: &str, marker: &str) -> String {
    let model = chain
        .first()
        .map(|entry| display_model(entry))
        .unwrap_or("");
    report_comment(Phase::Queued, run, model, message, marker)
}

/// The fast-path response comment (issue #169): the one comment an
/// intake-resolved item gets - the intent, the resolution's own words
/// ([`spiral_core::intent::TaskIntent::response`]) and the daemon
/// marker last. The marker in the comment body is what the intake's
/// loop guard reads: a fast-path answer must never be mistaken for
/// user speech and re-worked into a run.
pub fn fast_path_ack_comment(intent: spiral_core::intent::TaskIntent, marker: &str) -> String {
    format!(
        "✅ **Issue agent · resolved (no run scheduled)** · `{intent}`\n\n\
         {response}\n{marker}",
        intent = intent.as_str(),
        response = intent.response(),
    )
}

// ------------------------------------------------------------ the loop

/// The checkout's current branch (issue #224): `git -C <dir> symbolic-ref
/// -q --short HEAD`, without its line ending. `None` when HEAD names no branch (detached,
/// or mid-rebase - issue #4687) and on any failure, so the run's start span
/// and the branch watch both degrade to branchless rather than to noise.
/// Fail-soft, never a run blocker: the branch is reported context, not the
/// run's requirement.
pub fn checkout_base_branch(repo_dir: &str) -> Option<String> {
    let output = crate::branch_status::output_within(
        std::process::Command::new("git").args([
            "-C",
            repo_dir,
            "symbolic-ref",
            "-q",
            "--short",
            "HEAD",
        ]),
        std::time::Duration::from_secs(10),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let branch = text.trim_end_matches(['\r', '\n']);
    (!branch.is_empty()).then(|| branch.to_string())
}

/// Run one queued job end to end (issue #41): the run-started span, the
/// label and assignee on, the start comment, the model chain with its
/// fallbacks, the run-finished span, the done or fail comment, the
/// label and assignee off - in every outcome. `now` is the injected
/// clock (epoch seconds); `job.queued_epoch` is the queue's enqueue
/// stamp, the `duration_s` the run-finished span counts from.
///
/// A repo without a checkout under `[repos]` never starts: no span, no
/// label, no comment - the outcome says so. Every GitHub failure on the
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
    // The item's own model choice heads its chain (issue #4984).
    let pinned_config;
    let chain = chain_for_item(store, item, &config.chain);
    let config = if chain == config.chain {
        config
    } else {
        pinned_config = RunnerConfig {
            chain,
            ..config.clone()
        };
        &pinned_config
    };
    let repo_full = format!("{}/{}", item.owner, item.repo);
    // The checkout: the run's working directory. Without one the run
    // cannot start (nothing labelled, nothing spanned).
    let Some(repo_dir) = config.home.repos.get(&repo_full) else {
        return RunOutcome::NoCheckout { repo: repo_full };
    };
    // The run's base branch (issue #224): the checkout's current branch
    // at dispatch - the start span reports it and the branch watch
    // compares against it. A check that reads not runs branchless (the
    // span's attr is simply absent), never blocked.
    let base_branch = checkout_base_branch(repo_dir);
    // The release of an interrupted run (issue #4678): a ticket that was
    // withdrawn while the job waited starts nothing.
    let release = run_control::continuation(job);
    if release.is_some() && spiral_core::run_control::pickup(&store.read_item(item).spans).is_none()
    {
        return RunOutcome::Denied {
            repo: repo_full,
            reason: "run_control_withdrawn".to_string(),
        };
    }
    let native_resume =
        release.filter(|block| run_control::field(block, "action") == Some("resume"));
    // The relay handoff this run picks up (issue #5230). A person's retry
    // starts over. A resume (issue #4678, #158, #160) carries on the interrupted run's
    // slice, so `max_slices` still counts.
    let resumed_run = release
        .and_then(|block| block.get("run").and_then(Value::as_u64))
        .or_else(|| {
            let token = spiral_core::checkpoint::resume_request(job.payload.as_ref())?.token;
            let records =
                spiral_store::checkpoint_store::CheckpointStore::open(store.home()).ok()?;
            records.load(&token).ok().flatten().map(|record| record.run)
        })
        .or_else(|| {
            let token = spiral_core::quota::resume_request(job.payload.as_ref())?;
            let records = spiral_store::retry_store::RetryStore::open(store.home()).ok()?;
            records.load(token).ok().flatten().map(|record| record.run)
        });
    let picked = if !config.relay.enabled {
        Ok((1, None))
    } else if let Some(run) = resumed_run {
        crate::relay::resumed(agent, store, item, std::path::Path::new(repo_dir), run)
    } else if job
        .payload
        .as_ref()
        .and_then(|payload| payload.get("action"))
        .and_then(Value::as_str)
        == Some("retry")
    {
        Ok((1, None))
    } else {
        crate::relay::pickup(agent, store, item, std::path::Path::new(repo_dir))
            .map(|found| (found.as_ref().map_or(1, |h| h.artifact.slice + 1), found))
    };
    let (slice, handoff) = match picked {
        Ok(picked) => picked,
        Err(why) => {
            let ts = iso(Some(now())).unwrap_or_default();
            append(
                store,
                &run_denied_span(
                    item,
                    run,
                    &ts,
                    &config.factory_version,
                    RELAY_ARTIFACT_INVALID,
                    job.owner.as_deref(),
                    &why,
                ),
            );
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    "none",
                    &format!(
                        "The relay handoff cannot be used, so this slice did not \
                         start: {why}. Retry the item to start the task over."
                    ),
                    &config.home.marker,
                ),
            );
            return RunOutcome::Denied {
                repo: repo_full,
                reason: RELAY_ARTIFACT_INVALID.to_string(),
            };
        }
    };
    // The subscription-runner flag gate (issue #162): the dispatch
    // layer resolves the canonical flag itself. When the job's resolved
    // fleet dispatches through the owner's subscription and the flag is
    // off, the run is denied here - before any credential lease, label
    // or comment - with the one named `flag_off` denial every layer
    // returns. A job whose fleet is not a subscription fleet (the
    // pre-#162 posture) walks on unchanged.
    let subscription_fleet = match (job.runner.as_deref(), config.runner_selection.as_ref()) {
        (Some(runner), Some(selection)) => selection
            .fleets
            .get(runner)
            .map(|fleet| fleet.subscription)
            .unwrap_or(false),
        _ => false,
    };
    if subscription_fleet && spiral_core::subscription_runner::require_flag_env().is_err() {
        let ts = iso(Some(now())).unwrap_or_default();
        append(
            store,
            &run_denied_span(
                item,
                run,
                &ts,
                &config.factory_version,
                SUBSCRIPTION_FLAG_OFF_REASON,
                job.owner.as_deref(),
                spiral_core::subscription_runner::FLAG_OFF_REASON,
            ),
        );
        return RunOutcome::Denied {
            repo: repo_full,
            reason: SUBSCRIPTION_FLAG_OFF_REASON.to_string(),
        };
    }

    // The commit attribution (issue #203): the [commit_attribution]
    // policy resolved once per run, against the account directory the
    // owner re-validation reads. The resolved env rides every builder
    // attempt below; the post-run step verifies what the commits
    // actually carried. A policy-less factory resolves inert - the
    // pre-#203 run, exactly.
    let attribution = resolve_attribution(config, job);

    // The mid-queue owner re-validation (issue #208): the owner the
    // job queued under must still carry its authority when the run is
    // dequeued, re-read from the account directory at the dispatch
    // itself - the same five conditions the intake resolved under
    // (a revoked account, an inactive or non-human or disconnected
    // member, an unreadable directory). Fail closed, deterministic:
    // the denial carries the stable `owner_unresolved` reason, one
    // `run_denied` span, and crucially NOTHING ELSE - no credential
    // lease (a sibling's never stands in), no labels, no comments, no
    // rerun onto another fleet. The span signs on the reason alone, so
    // the same refusal always carries the same signature.
    {
        let use_owner_dir = job
            .owner
            .as_deref()
            .map(str::trim)
            .filter(|owner| !owner.is_empty())
            .is_some()
            && config.owner_directory.is_some();
        if use_owner_dir {
            match owner_authority(config, job) {
                Ok(()) => {}
                Err(detail) => {
                    let ts = iso(Some(now())).unwrap_or_default();
                    append(
                        store,
                        &run_denied_span(
                            item,
                            run,
                            &ts,
                            &config.factory_version,
                            OWNER_UNRESOLVED_REASON,
                            job.owner.as_deref(),
                            &detail,
                        ),
                    );
                    return RunOutcome::Denied {
                        repo: repo_full,
                        reason: OWNER_UNRESOLVED_REASON.to_string(),
                    };
                }
            }
        }
    }

    // The dequeue-time plugin re-validation (issue #293): the target's
    // plugin and extension references must still resolve at the
    // dispatch itself, re-read from the plugin catalog - a revision
    // that moved off the resolved state, a cache gone, a secret that
    // stopped expanding, a source that vanished or its transport down.
    // Nothing is fetched here and nothing falls back: the run is
    // denied with the stable `plugin_unresolved` reason, one
    // `run_denied` span per failed reference (the failing reference's
    // every field, the classified error and the whole detail on the
    // attrs), no credential lease, no labels, no comments - the same
    // nothing-else shape the owner gate above keeps. A target with no
    // references reads nothing: exactly the pre-#293 runs.
    let denied: Option<Vec<spiral_core::plugins::PluginError>> = config
        .plugin_refs
        .get(&repo_full)
        .filter(|refs| !refs.is_empty())
        .and_then(|refs| {
            let attempted = match config
                .plugin_catalog
                .as_ref()
                .map(|dir| spiral_store::plugin_catalog::PluginCatalog::open_dir(dir))
            {
                Some(Ok(catalog)) => catalog.snapshot().map_err(|e| {
                    spiral_core::plugins::CatalogSnapshot::unresolved(refs, &e.to_string())
                }),
                Some(Err(_)) | None => Err(spiral_core::plugins::CatalogSnapshot::unresolved(
                    refs,
                    "the plugin catalog reads not - no store wired or the store cannot open",
                )),
            };
            match attempted {
                Ok(snapshot) => spiral_core::plugins::validate_at_queue(refs, &snapshot).err(),
                Err(errors) => Some(errors),
            }
        });
    if let Some(errors) = denied {
        for error in &errors {
            let ts = iso(Some(now())).unwrap_or_default();
            append(
                store,
                &spiral_core::runner::plugin_run_denied_span(
                    item,
                    run,
                    &ts,
                    &config.factory_version,
                    error,
                ),
            );
        }
        return RunOutcome::Denied {
            repo: repo_full,
            reason: spiral_core::runner::PLUGIN_UNRESOLVED_REASON.to_string(),
        };
    }

    // The run's git identity (issue #291): resolved once per run, in
    // the fixed precedence - the factory's `[identity]` tables (the
    // target's own fields fill the definition-wide ones), then the
    // settings store's entry, then the fallback. The resolution and
    // the applied identity's worktree write both fail closed before
    // anything runs: no credential lease, no labels, no comments - a
    // run whose identity the configuration demanded and could not
    // produce or write never commits under an ambient stranger.
    let identity = spiral_core::git_identity::resolve(
        config.identity_factory.as_ref(),
        config.identity_targets.get(&repo_full),
        config.identity_settings.as_ref(),
    );
    let identity_source: &'static str = match &identity {
        spiral_core::git_identity::Resolution::Applied { source, .. } => source.as_str(),
        spiral_core::git_identity::Resolution::AmbientGlobal => {
            spiral_core::git_identity::IdentityFallback::AmbientGlobal.as_str()
        }
        spiral_core::git_identity::Resolution::Refused { reason } => {
            let ts = iso(Some(now())).unwrap_or_default();
            append(
                store,
                &run_denied_span(
                    item,
                    run,
                    &ts,
                    &config.factory_version,
                    IDENTITY_UNRESOLVED_REASON,
                    job.owner.as_deref(),
                    reason,
                ),
            );
            return RunOutcome::Denied {
                repo: repo_full,
                reason: IDENTITY_UNRESOLVED_REASON.to_string(),
            };
        }
    };
    // The committer variant (issue #291): a committer pair distinct
    // from the author pair cannot ride the worktree config's `user.*`
    // keys - it rides the builder child's `GIT_COMMITTER_*` env, set
    // ahead of the attribution's env so the run's explicit authorship
    // policy (issue #203) wins where both name the variable.
    let identity_committer = match &identity {
        spiral_core::git_identity::Resolution::Applied { identity, .. }
            if identity.committer_differs() =>
        {
            Some((
                identity.committer_name.clone(),
                identity.committer_email.clone(),
            ))
        }
        _ => None,
    };
    if let spiral_core::git_identity::Resolution::Applied { identity, .. } = &identity {
        if let Err(detail) = agent.write_worktree_identity(std::path::Path::new(repo_dir), identity)
        {
            let ts = iso(Some(now())).unwrap_or_default();
            append(
                store,
                &run_denied_span(
                    item,
                    run,
                    &ts,
                    &config.factory_version,
                    IDENTITY_UNAPPLIED_REASON,
                    job.owner.as_deref(),
                    &detail,
                ),
            );
            return RunOutcome::Denied {
                repo: repo_full,
                reason: IDENTITY_UNAPPLIED_REASON.to_string(),
            };
        }
    }

    // The pause's cancel (issue #160): a job whose payload names a
    // token (`{"cancel_checkpoint": "cp-…"}`) ends the pause instead -
    // the record closes `cancelled` (no resume ever speaks that token
    // again), the item fails in place (`checkpoint_cancelled`, the
    // fold's one-gate move) and one comment says so. A token with no
    // record, or a pause not open (resumed, expired, already
    // cancelled), is a denial without a second move.
    if let Some(token) = spiral_core::checkpoint::cancel_request(job.payload.as_ref()) {
        let opened = spiral_store::checkpoint_store::CheckpointStore::open(store.home());
        let record = match &opened {
            Ok(checkpoints) => checkpoints.load(token).ok().flatten(),
            Err(_) => None,
        };
        let ts = iso(Some(now())).unwrap_or_default();
        match record {
            Some(record) if record.status == spiral_core::checkpoint::CheckpointStatus::Open => {
                if let Ok(checkpoints) = opened {
                    let item_ref = item.clone();
                    append(
                        store,
                        &checkpoint_cancelled_span(
                            &item_ref,
                            record.run,
                            token,
                            &ts,
                            &config.factory_version,
                        ),
                    );
                    let mut ended = record.clone();
                    ended.close(
                        spiral_core::checkpoint::CheckpointStatus::Cancelled,
                        None,
                        &ts,
                    );
                    let _ = checkpoints.save(&ended);
                    let _ = github.comment(
                        &repo_full,
                        item.issue,
                        &report_comment(
                            Phase::Fail,
                            run,
                            "none",
                            &format!(
                                "The checkpoint was cancelled (issue #160): \
                                 the pause `{token}` ended with no answer - \
                                 the run failed and nothing resumes. The \
                                 issue can be reopened for a fresh queueing."
                            ),
                            &config.home.marker,
                        ),
                    );
                }
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: format!("checkpoint_cancelled:{token}"),
                };
            }
            _ => {
                append(
                    store,
                    &run_denied_span(
                        item,
                        run,
                        &ts,
                        &config.factory_version,
                        "checkpoint_cancel_refused",
                        job.owner.as_deref(),
                        &format!("the cancel of checkpoint `{token}` named no open pause"),
                    ),
                );
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: format!("checkpoint_cancel_refused:{token}"),
                };
            }
        }
    }

    // The pause's answer (issue #160): a job whose payload carries a
    // resume request (`{"resume": {"token", "answer"}}`) resumes the
    // recorded checkpoint - the record loads off the store's home,
    // and every refusal is decided BEFORE anything runs: no lease, no
    // span beyond the denial's own, no labels, and one comment that
    // tells the human what happened to their answer. An open, fresh
    // record carries: the resume's spans and prompt read it below.
    let mut resume = None;
    if let Some(request) = spiral_core::checkpoint::resume_request(job.payload.as_ref()) {
        let reader = spiral_store::checkpoint_store::CheckpointStore::open(store.home());
        let record = match &reader {
            Ok(reader) => reader.load(&request.token).ok().flatten(),
            Err(_) => None,
        };
        // An answer reaches only the item that asked (issue #4982).
        let record = record.filter(|record| record.item == item.to_string());
        let t_now = now();
        match spiral_core::checkpoint::resume_refusal(record.as_ref(), t_now) {
            Some(refusal) => {
                // The deadline's expiry also closes the record and
                // fails the item - the paused item past its pause
                // window is the anti-forever-pause contract's failure
                // shape, recorded here (the sweep's own move, on the
                // resume's evidence).
                if refusal == spiral_core::checkpoint::Refusal::Expired {
                    if let (Some(record), Ok(reader)) = (record.as_ref(), &reader) {
                        let ts = iso(Some(t_now)).unwrap_or_default();
                        let item_ref = item.clone();
                        append(
                            store,
                            &checkpoint_expired_span(
                                &item_ref,
                                record.run,
                                &record.token,
                                &ts,
                                &config.factory_version,
                            ),
                        );
                        let mut ended = record.clone();
                        ended.close(
                            spiral_core::checkpoint::CheckpointStatus::Expired,
                            None,
                            &ts,
                        );
                        let _ = reader.save(&ended);
                    }
                }
                let ts = iso(Some(t_now)).unwrap_or_default();
                append(
                    store,
                    &run_denied_span(
                        item,
                        run,
                        &ts,
                        &config.factory_version,
                        refusal.as_str(),
                        job.owner.as_deref(),
                        &format!(
                            "the resume of checkpoint `{}:{}` was refused",
                            request.token,
                            refusal.as_str()
                        ),
                    ),
                );
                let _ = github.comment(
                    &repo_full,
                    item.issue,
                    &report_comment(
                        Phase::Fail,
                        run,
                        "none",
                        &format!(
                            "The checkpoint answer was refused \
                             (`{}`): the pause the answer arrives for is \
                             unknown, or it no longer waits - resumed, \
                             cancelled or expired. Nothing resumed.",
                            refusal.as_str(),
                        ),
                        &config.home.marker,
                    ),
                );
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: refusal.as_str().to_string(),
                };
            }
            None => {
                if let Some(record) = record {
                    resume = Some((record, request));
                }
            }
        }
    }

    // The quota wait's cancel (issue #158): a job whose payload names
    // a retry token (`{"cancel_quota": "qr-…"}`) ends the quota pause
    // instead - the mirror of the checkpoint cancel above: the record
    // closes `cancelled` (no resume ever speaks that token again),
    // one `quota_cancelled` span fails the item in place, one comment
    // says so. A token with no record, or a pause no longer open, is a
    // denial without a second move.
    let holds = Holds {
        github,
        store,
        marker: &config.home.marker,
        factory_version: &config.factory_version,
    };
    if let Some(token) = spiral_core::quota::cancel_request(job.payload.as_ref()) {
        let opened = spiral_store::retry_store::RetryStore::open(store.home());
        let record = match &opened {
            Ok(retries) => retries.load(token).ok().flatten(),
            Err(_) => None,
        };
        let ts = iso(Some(now())).unwrap_or_default();
        match record {
            Some(record) if record.status == spiral_core::quota::RetryStatus::Open => {
                cancel_quota_wait(&holds, item, token, run, &ts);
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: format!("quota_cancelled:{token}"),
                };
            }
            _ => {
                append(
                    store,
                    &run_denied_span(
                        item,
                        run,
                        &ts,
                        &config.factory_version,
                        "quota_cancel_refused",
                        job.owner.as_deref(),
                        &format!("the cancel of quota wait `{token}` named no open pause"),
                    ),
                );
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: format!("quota_cancel_refused:{token}"),
                };
            }
        }
    }

    // The quota wait's resume (issue #158): a job whose payload
    // carries the requeue's request (`{"quota_resume": {"token"}}`)
    // resumes the recorded quota pause - the record loads off the
    // store's home, and every refusal is decided BEFORE anything
    // runs: no lease, no span beyond the denial's own, no labels, no
    // comment needed - a machine contract, never a human's answer. An
    // open, fresh record carries: the resume's spans, worktree and
    // prompt read it below.
    let mut quota_resume: Option<spiral_core::quota::RetryCheckpoint> = None;
    if let Some(token) = spiral_core::quota::resume_request(job.payload.as_ref()) {
        let reader = spiral_store::retry_store::RetryStore::open(store.home());
        let record = match &reader {
            Ok(retries) => retries.load(token).ok().flatten(),
            Err(_) => None,
        };
        let t_now = now();
        match spiral_core::quota::resume_refusal(record.as_ref(), t_now) {
            Some(refusal) => {
                // The deadline's expiry also closes the record and
                // fails the item - the wait past its deadline is the
                // anti-forever-wait contract's failure shape, recorded
                // here (the sweep's own move, on the retry's evidence).
                if refusal == spiral_core::quota::Refusal::Expired {
                    let ts = iso(Some(t_now)).unwrap_or_default();
                    holds.end_wait(item, token, Ending::Expired, &ts);
                }
                let ts = iso(Some(t_now)).unwrap_or_default();
                append(
                    store,
                    &run_denied_span(
                        item,
                        run,
                        &ts,
                        &config.factory_version,
                        refusal.as_str(),
                        job.owner.as_deref(),
                        &format!(
                            "the resume of quota wait `{token}` was refused ({})",
                            refusal.as_str()
                        ),
                    ),
                );
                eprintln!(
                    "spiral runner: run {run}'s quota resume refused: {} ({token})",
                    refusal.as_str()
                );
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: refusal.as_str().to_string(),
                };
            }
            None => {
                // The holds' say (issue #4686): an operator's cancel
                // outranks the window, and a delivery that needs a
                // confirmation leaves the wait open. The setting is read
                // here once, against the one the arm recorded.
                let ts = iso(Some(t_now)).unwrap_or_default();
                if let Some(record) = record {
                    if record.cancel_requested_at.is_some() {
                        cancel_quota_wait(&holds, item, token, run, &ts);
                        return RunOutcome::Denied {
                            repo: repo_full,
                            reason: format!("quota_cancelled:{token}"),
                        };
                    }
                    if !holds.may_resume(item, &record, config.hold_resume, t_now, &ts) {
                        return RunOutcome::Denied {
                            repo: repo_full,
                            reason: spiral_core::quota_hold::AWAITING_KIND.to_string(),
                        };
                    }
                    quota_resume = Some(record);
                }
            }
        }
    }

    // The resumed run keeps the model it paused on (issue #5037).
    let bound_config;
    let config = match &quota_resume {
        None => config,
        Some(record) => {
            let spans = store.read_item(item).spans;
            match spiral_core::model_pin::resume_chain(
                &config.chain,
                &spans,
                &record.model,
                &record.created_at,
            ) {
                Some(chain) => {
                    bound_config = RunnerConfig {
                        chain,
                        ..config.clone()
                    };
                    &bound_config
                }
                None => {
                    let ts = iso(Some(now())).unwrap_or_default();
                    refuse_unbound_resume(&holds, record, item, run, job.owner.as_deref(), &ts);
                    return RunOutcome::Denied {
                        repo: repo_full,
                        reason: RESUME_MODEL_UNAVAILABLE.to_string(),
                    };
                }
            }
        }
    };

    // The credential lease (issue #102): each agent run requests a
    // lease before starting. A refused lease never starts the run -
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

    // A release's run sorts after the request it serves (issue #4678):
    // request stamps run up to a second ahead of the clock, so wait the
    // clock past them - every span of the run then sorts after.
    if release.is_some() {
        run_control::wait_past(store, item, now);
    }
    let t0 = now();
    let ts0 = iso(Some(t0)).unwrap_or_default();
    let log_name = run_log_name(item, run, &ts0);
    // The resume's worktree (issue #160; the quota wait's, issue
    // #158): the paused record's own worktree, not a fresh name - the
    // run resumes standing where it paused, the committed work still
    // in the tree. Absent or unset (or never a record), the fresh
    // worktree name as always.
    let wt = resume
        .as_ref()
        .and_then(|(record, _)| record.worktree.as_deref().filter(|wt| !wt.is_empty()))
        .map(str::to_string)
        .or_else(|| {
            quota_resume
                .as_ref()
                .and_then(|record| record.worktree.as_deref().filter(|wt| !wt.is_empty()))
                .map(str::to_string)
        })
        // A native resume (issue #4678) stays in the interrupted run's
        // worktree.
        .or_else(|| {
            native_resume
                .and_then(|block| run_control::field(block, "worktree"))
                .map(str::to_string)
        })
        // The next relay slice stands on the last one's commits.
        .or_else(|| handoff.as_ref().map(|h| h.artifact.worktree.clone()))
        .unwrap_or_else(|| worktree_name(item, &ts0));
    // No earlier run's note or mark speaks for this one.
    if config.relay.enabled {
        if let Err(why) = crate::relay::prepare(agent, std::path::Path::new(repo_dir), &wt) {
            // `save` still refuses a tracked note.
            eprintln!("spiral runner: run {run} relay: {why}");
        }
    }
    if handoff.is_some() {
        if let Some(dir) = agent.worktree_path(std::path::Path::new(repo_dir), &wt) {
            let _ = std::fs::remove_file(dir.join(spiral_core::runner::STATUS_FILE));
        }
    }
    // The Rust runner's transcript path, in the comment and the span.
    let transcript = format!("spiral/runs/{log_name}");

    // The receipt handshake: the run confirms it is about to go live
    // before the run-started span records it - the store's state is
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
    // credentials arrive as a short-lived, scope-bound token - a
    // five-minute TTL bound to this runner and the task assignment -
    // before the run goes active. The token rides an atomic file write
    // confirmed by the runner's receipt: a delivery the receipt never
    // confirms is refused here and the task reservation is released
    // (the job is requeued with its run id, nothing orphaned). A
    // refused issuance - a 403 above all, which never retries - is a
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
                    // run never went active - no span, nothing to roll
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

    // The credential resolution (issue #357): which source funded the
    // run, computed once the lease is held and the receipt confirmed -
    // after both, so a refused lease or receipt leaves the item's trail
    // empty, exactly as before. The candidates walk the contract's
    // priority order: the factory's `credential_binding` (the run's own
    // named binding, `run_override`) first, the leased credential
    // (the daemon's store's answer, `saved_secret`) second, the ambient
    // default (`environment_default`) last - the first that matches
    // wins and no later source overrides it. The spans record the
    // winning kind and the non-sensitive identifier only: never the
    // secret value, by construction. A binding that names one
    // credential and the resolution picks another spells a
    // `credential_divergence_warning` - the visible record of the
    // divergence, the two names and nothing else. The spans are
    // stamped with `ts0` - the same instant the `run_started` span
    // carries - plus a fixed half-second fraction, so the trace's
    // chronological sort (by `ts`, then `id`) orders them after the
    // start regardless of the hash tiebreak: the trail's order is the
    // append order - the start leads, the resolution rides behind it.
    let binding = config
        .credential_binding
        .get(&repo_full)
        .map(|b| b.trim())
        .filter(|b| !b.is_empty());
    let leased_credential = config.proxy.as_ref().map(|proxy| {
        pinned
            .map(|p| p.credential.as_str())
            .unwrap_or(&proxy.credential_id)
            .to_string()
    });
    let mut candidates: Vec<CredentialCandidate> = Vec::new();
    if let Some(binding) = binding {
        candidates.push(CredentialCandidate::RunOverride {
            identifier: binding.to_string(),
        });
    }
    if let Some(credential) = leased_credential.as_deref() {
        candidates.push(CredentialCandidate::SavedSecret {
            identifier: credential.to_string(),
        });
    }
    if candidates.is_empty() {
        candidates.push(CredentialCandidate::EnvironmentDefault {
            identifier: "ambient".to_string(),
        });
    }
    let resolution = resolve_credential(&candidates, &ts0);
    // The spans' stamp: `ts0` with a half-second fraction. Same
    // second, later nanos - the store's sort is by `ts` then `id`, and
    // the span ids are FNV hashes, so without the fraction the
    // credential span could hash below the start and sort ahead of it
    // (issue #357). `.5` is valid RFC 3339 (validate_ts takes the
    // fraction) and orders after any whole-second `ts`.
    let credential_ts = format!("{}.5+00:00", &ts0[..ts0.len() - 6]);
    // The started span's `credential_source` attr (issue #357): the
    // winning source kind, so the run's own record - and the fold that
    // reads it - answers "where did this run's credential come from"
    // without reading the trace. The ambient default is the pre-#357
    // invisible case, spelled out here.
    let credential_source = resolution
        .as_ref()
        .map(|r| r.source_kind.as_str().to_string())
        .unwrap_or_else(|| {
            CredentialSourceKind::EnvironmentDefault
                .as_str()
                .to_string()
        });

    let version = &config.factory_version;
    // The fleet sandbox (issue #122): requested before the run goes
    // live, its TTL sized to the expected run (`run_minutes`, the
    // manager adds the margin and caps it). A refused provision
    // records its own `sandbox_error` span and hands back `None` - the
    // run proceeds on the local worktree; the pool is a benefit, never
    // a prerequisite. All sandbox failures degrade exactly this way.
    let mut sandbox_lease = match sandbox {
        Some(runtime) => {
            let item_ref = spiral_core::span::ItemRef {
                owner: item.owner.clone(),
                repo: item.repo.clone(),
                issue: item.issue,
            };
            match runtime.begin_gated(&item_ref, run, config.run_minutes.saturating_mul(60), t0) {
                SandboxAcquire::Ready(lease) => lease.map(|boxed| *boxed),
                SandboxAcquire::Throttled(wait) => {
                    // The throttle (issue #205): the fleet's rate
                    // limit - a 429 or its `rate_limited` class -
                    // parks this run instead of degrading it (only
                    // that class; every other failure stays the
                    // gracious local-worktree run). Nothing started:
                    // the receipt already ran, so the lease and the
                    // reservation release on the way out, and no span,
                    // label or comment of the run exists. The serve
                    // loop parks the job - its run id kept - and
                    // re-dispatches it when the window has passed.
                    return RunOutcome::SandboxThrottled {
                        repo: repo_full,
                        run,
                        reason: wait.reason,
                        retry_after_seconds: wait.retry_after_seconds,
                        attempt: wait.attempt,
                    };
                }
            }
        }
        None => None,
    };
    // The prompt material, before the span: the queued payload is the
    // snapshot the external issue URL and labels read off (issue #121)
    // - queued data, never a fresh fetch.
    let empty = serde_json::Map::new();
    let payload = match &job.payload {
        Some(payload) => payload,
        None => &serde_json::Value::Object(empty),
    };
    let material = BuilderJob::from_payload(item, &job.event, payload);
    // The resume's own trail (issue #160), ahead of the run's start
    // record: the pause's answer - one `checkpoint_resumed` span (the
    // fold's one-gate move, `AwaitingInput` → `Building`, this span
    // alone) and the record's rewrite, the answer carried. From here
    // on a second resume of the same token is refused - the record
    // says resumed before the run starts, the store ahead of the
    // trail.
    if let Some((record, request)) = &resume {
        let resume_ts = iso(Some(now())).unwrap_or_default();
        append(
            store,
            &checkpoint_resumed_span(
                item,
                run,
                &record.token,
                &request.answer,
                Some(&record.position),
                &resume_ts,
                &config.factory_version,
            ),
        );
        if let Ok(reader) = spiral_store::checkpoint_store::CheckpointStore::open(store.home()) {
            let mut ended = record.clone();
            ended.close(
                spiral_core::checkpoint::CheckpointStatus::Resumed,
                Some(&request.answer),
                &resume_ts,
            );
            let _ = reader.save(&ended);
        }
    }
    // The quota resume's own trail (issue #158), the mirror of the
    // checkpoint resume's: one `quota_resumed` span (the fold's
    // one-gate move, `AwaitingInput` → `Building`, this span alone)
    // and the record's rewrite `resumed` - from here on a second
    // resume of the same token is refused (the store ahead of the
    // trail), and the record's lineage number rides on: a pause the
    // retried run asks for is this one's +1.
    let mut held_section = String::new();
    if let Some(record) = &quota_resume {
        let t_resume = now();
        let resume_ts = iso(Some(t_resume)).unwrap_or_default();
        // The settlement (issue #4686): the record closes and every
        // child result it held is this run's, all in its one prompt. A
        // cancel that arrived while the run was being provisioned wins:
        // nothing started yet, so what was leased goes back.
        let Some((settled, results)) = holds.deliver(item, &record.token, run, &resume_ts) else {
            finish_run_teardown(
                store,
                &mut None,
                sandbox,
                &mut sandbox_lease,
                github,
                item,
                &repo_full,
                config,
                queue,
                &mut lease,
                rotation.as_ref(),
                "failed",
                run,
                t_resume,
            );
            if holds.cancel_requested(&record.token) {
                cancel_quota_wait(&holds, item, &record.token, run, &resume_ts);
                return RunOutcome::Denied {
                    repo: repo_full,
                    reason: format!("quota_cancelled:{}", record.token),
                };
            }
            return RunOutcome::Denied {
                repo: repo_full,
                reason: format!("quota_wait_not_open:{}", record.token),
            };
        };
        held_section = spiral_core::quota_hold::prompt_section(&settled, &results);
    }
    // A run that starts replaces whatever run an armed wait points at
    // (issue #4686): that resume is ended here, with its reason, never
    // left to fire into a run that is gone.
    let resumed = quota_resume.as_ref().map(|record| record.token.as_str());
    holds.supersede(item, run, resumed, now);
    // The steering's own trace record (issue #174): a rerun that
    // carries a follow-up names it on the `run_started` span, so the
    // timeline shows what context the attempt received - read the same
    // material the prompt renders, never the raw payload again.
    // The CLI this run resolved and the factory's minimum (issue #5060).
    let cli = agent.cli_info();
    let min_cli = config.min_cli_versions.get(&repo_full).cloned();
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
        job.runner.as_deref(),
        job.owner.as_deref(),
        base_branch.as_deref(),
    );
    if let Some(stamp) = config.instructions.stamp() {
        started.attrs.insert("instruction_set".into(), json!(stamp));
    }
    if let Some(cli) = cli.as_ref() {
        started.attrs.insert("cli_path".into(), json!(cli.path));
        started
            .attrs
            .insert("cli_version".into(), json!(cli.version));
        started
            .attrs
            .insert("cli_ownership".into(), json!(cli.ownership));
    }
    if let Some(min) = min_cli.as_deref() {
        started.attrs.insert("min_cli_version".into(), json!(min));
    }
    // Held until this function returns: while it is, no other runner on
    // this home may answer for the run (issue #4678).
    let owner_lock = run_control::own(store, item, run);
    if owner_lock.is_some() {
        started.attrs.insert(
            spiral_core::run_control::OWNER_LOCK_ATTR.into(),
            Value::Bool(true),
        );
    }
    // The worktree this run works in (issue #4687): a reader asks for it by
    // name, so a removed one is never answered with an earlier run's.
    started
        .attrs
        .insert("worktree".into(), Value::String(wt.clone()));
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
    // The rotation turn (issue #210): the number the pinned dispatch
    // rode, on the run's own record - the state fold, the scorecard
    // and the API answer "which member, on which turn" off it, never
    // by inference. Absent on an unpinned run - the same schema the
    // pre-rotation fleet carried.
    if let Some(pin) = pinned {
        started.attrs.insert("turn".into(), json!(pin.turn));
    }
    // The image provenance (issue #197): when the run's fleet sandbox
    // rides a pinned runner image, the run's own record names it -
    // the exact SDK version, the base digest and the floating tag -
    // so scorecards and failure signatures attribute a problem to the
    // image provenance. Absent when no sandbox or no pin: the same
    // schema the pin-less runner carries.
    if let Some(lease) = &sandbox_lease {
        if let Some(image) = &lease.image {
            for (name, value) in image.run_attrs() {
                started.attrs.insert(name.to_string(), value);
            }
        }
        // The host's log scope (issue #194): when the run's host
        // exports its system logs, the run's own record names the
        // scope - the pointer an operator walks from a run to the
        // host logs an unexpected stop is reconstructed from. Absent
        // when no sandbox, no export, or a refused export: the same
        // schema the pre-export runner carries.
        if let Some(scope) = &lease.log_scope {
            started
                .attrs
                .insert(spiral_core::runner_log::ATTR_LOG_SCOPE.into(), json!(scope));
        }
    }
    // The identity source (issue #291): where the run's git identity
    // came from - the resolution's provenance, the answer a
    // misattributed commit's trail always carries. `ambient_global`
    // when nothing configured one: the machine's own spelling.
    started
        .attrs
        .insert("identity_source".into(), json!(identity_source));
    // The credential source (issue #357): where the run's credential
    // came from - the resolution's winning source kind, the same answer
    // the `credential_resolved` span carries. `environment_default`
    // when nothing named one: the ambient default, spelled out so a run
    // that resolved implicitly reads no differently from one that
    // resolved by name.
    started
        .attrs
        .insert("credential_source".into(), json!(credential_source));
    // The image variant metadata (issue #341): when a variant is
    // configured, stamp the run-started span with its name and, when
    // known, its compressed size - the fleet's image-efficiency
    // signal. No variant, no stamp; the run carries no image metadata.
    if let Some(ref name) = config.image_variant_name {
        spiral_core::runner::stamp_image_variant(
            &mut started,
            name,
            config.image_compressed_size_bytes,
        );
    }
    if let Some(handoff) = &handoff {
        started.attrs.insert(
            spiral_core::relay::ATTR_FROM_RUN.into(),
            json!(handoff.from_run),
        );
        started
            .attrs
            .insert(spiral_core::relay::ATTR_SLICE.into(), json!(slice));
    }
    // The run's ownership claim (issue #2030): the durable record is
    // persisted BEFORE any execution starts. A run that starts while
    // another is on record is the takeover - the epoch advances
    // atomically and the superseded run is recorded in the history.
    // The run's own record and every finish below carry the epoch; a
    // superseded run's spans are refused at the store's append.
    let ownership = OwnershipStore::new(store.home());
    // The claim is a persist; when the ledger cannot be written the run
    // takes epoch 0, which the recheck before its first attempt reads as
    // unreadable and interrupts (issue #4679).
    let (ownership_record, ownership_outcome) = crate::run_recheck::retried(|| {
        ownership.claim(item, &run.to_string(), Some("runner"), None, now_unix())
    })
    .unwrap_or_else(|error| {
        eprintln!("spiral run: ownership claim: {error}");
        (
            spiral_core::run_ownership::RunOwnership {
                item: item.clone(),
                epoch: 0,
                run: run.to_string(),
                holder: Some("runner".into()),
                claimed_at: 0,
            },
            ClaimOutcome::Held(0),
        )
    });
    let ownership_epoch = ownership_record.epoch;
    if let ClaimOutcome::TookOver {
        epoch: after,
        superseded,
    } = &ownership_outcome
    {
        let event = TakeoverEvent {
            epoch: *after,
            superseded: superseded.clone(),
            run: run.to_string(),
            reason: None,
            at: now_unix(),
        };
        if let Ok(mut span) = takeover_span(item, &event, None, "runner") {
            // The ts override rides the run's own clock at the credential's
            // synthetic +0.5s slot plus a quarter second (iso() floors
            // whole seconds, so the span's ts is re-stamped here): the
            // trail reads credential_resolved → run_takeover → the next
            // stage, deterministic in the ts order (issue #2030).
            span.ts = format!("{}.75+00:00", &ts0[..ts0.len() - 6]);
            append(store, &span);
        }
    }
    // Epoch 0 is no claim: stamped, the store would refuse the span.
    if ownership_epoch != 0 {
        started.attrs.insert(
            spiral_core::run_ownership::EPOCH_ATTR.into(),
            json!(ownership_epoch),
        );
    }
    match store.append(&started) {
        // An earlier process used this run number: the span that would name
        // the worktree is dropped, so the name goes in one of its own.
        Ok(AppendStatus::Duplicate) => append(
            store,
            &spiral_core::runner::run_worktree_span(item, run, &wt, &ts0, version),
        ),
        Ok(_) => {}
        Err(e) => eprintln!("spiral runner: trace store append failed: {e}"),
    }
    // The acceptance criteria are frozen before the agent starts (issue
    // #5071): the verifier judges this list, not a body edited later.
    // Read off the raw payload - the prompt material clips long bodies.
    // A person's retry, resume or continue (`retry_payload`) reads the
    // body again and its list replaces the old one; the runner's own
    // requeues of that payload do not. An empty list is never frozen: it
    // would skip verification for good.
    let criteria = payload
        .pointer("/issue/body")
        .and_then(serde_json::Value::as_str)
        .map(spiral_core::verify::parse_criteria)
        .unwrap_or_default();
    let refresh = quota_resume.is_none()
        && resume.is_none()
        && payload.get("action").and_then(serde_json::Value::as_str) == Some("retry");
    if !criteria.is_empty()
        && (refresh || spiral_core::verify::frozen_criteria(&store.read_item(item).spans).is_none())
    {
        append(
            store,
            &spiral_core::verify::criteria_frozen_span(
                item, run, refresh, &criteria, &ts0, version,
            ),
        );
    }
    if !config.paused_models.is_empty() {
        append(
            store,
            &model_chain_span(
                item,
                run,
                &config.chain,
                &config.paused_models,
                &ts0,
                version,
            ),
        );
    }
    // The resume is acknowledged only once its run is on the trail
    // (issue #4678); a continuation's `run_started` speaks for itself.
    if let Some(block) = native_resume {
        let number = |key: &str| block.get(key).and_then(Value::as_u64).unwrap_or(0);
        run_control::acknowledge(
            store,
            item,
            spiral_core::run_control::RESUME_ACKNOWLEDGED_KIND,
            number("run"),
            number("attempt"),
            &[(spiral_core::run_control::OUTCOME_ATTR, "resumed")],
            now(),
        );
    }
    // The thread lease (issue #4689): the run reserved its agent thread
    // at dequeue - the durable hold the fold, the dashboard and the API
    // serve next to the work-item states, with the renewal scheduler
    // keeping the deadline ahead of the wall clock while the run lives.
    // Unpinned runs hold the runner lane's own name, the same record a
    // later multi-lane fleet reuses. The acquire reads the trail's own
    // start stamp - the injected clock sequences are contract.
    let thread = thread_of(pinned);
    let lease_ts = epoch_of_iso(&ts0);
    let item_ref_text = item.to_string();
    append(
        store,
        &spiral_core::lease::lease_acquired_span(
            &thread,
            run,
            Some(&item_ref_text),
            lease_ts,
            &config.factory_version,
        ),
    );
    let mut thread_lease = Some(crate::lease::ThreadLeaseRenewer::start(
        store.clone(),
        &thread,
        run,
        Some(item_ref_text.clone()),
        &config.factory_version,
        lease_ts,
        crate::lease::LeaseSchedule::factory_default(),
    ));
    // The resolution's own spans (issue #357) ride behind the start:
    // `run_started` still leads the trail, the `credential_resolved`
    // (and any `credential_divergence_warning`) follow it - and a
    // refused lease or receipt, which returned before any of this,
    // leaves the item's trail empty.
    if let Some(resolution) = &resolution {
        append(
            store,
            &credential_resolved_span(
                item,
                run,
                resolution.source_kind.as_str(),
                &resolution.identifier,
                &credential_ts,
                &config.factory_version,
            ),
        );
        if let Some(binding) = binding {
            if binding != resolution.identifier {
                append(
                    store,
                    &credential_divergence_warning_span(
                        item,
                        run,
                        binding,
                        resolution.source_kind.as_str(),
                        &credential_ts,
                        &config.factory_version,
                    ),
                );
            }
        }
    }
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
    // payload - issue #121's URL and labels ride the same snapshot),
    // then the command-execution contract appended inside the same
    // budget (issue #285): the rules the agent reads before it issues
    // a command. The deadline number comes from the factory's
    // `[budgets]` - never from an edited prompt file - so the contract
    // the agent reads and the guard's rewrites stay one source of
    // truth.
    let deadline = config
        .command_deadline_seconds
        .min(config.run_minutes.saturating_mul(60).max(1));
    // Which machine this is (issue #5237) rides with the contract, inside
    // the budget, so no cut takes it.
    let guard = format!(
        "{}\n\n{}",
        crate::harness::host_note(),
        spiral_core::cmd_safety::contract_block(deadline)
    );
    let guard = match config.instructions.block() {
        Some(block) => format!("{guard}\n\n{block}"),
        None => guard,
    };
    let guard_chars = guard.chars().count();
    let control_section = release
        .map(|block| {
            let previous = run_control::field(block, "worktree")
                .and_then(|name| agent.worktree_path(std::path::Path::new(repo_dir), name));
            // The span names it `spiral/runs/<name>`; the file is
            // `<home>/runs/<name>`.
            let tail = run_control::field(block, "transcript")
                .and_then(|name| std::path::Path::new(name).file_name())
                .map(|name| store.home().join("runs").join(name))
                .and_then(|path| attempt_transcript_tail(&path.to_string_lossy()));
            let lost =
                run_control::transcript_lost(block, tail.as_deref(), &store.read_item(item).spans);
            if lost {
                let number = |key: &str| block.get(key).and_then(Value::as_u64).unwrap_or(0);
                let reason = format!(
                    "the transcript of run {} could not be read: the new session starts \
                     without it",
                    number("run")
                );
                run_control::acknowledge(
                    store,
                    item,
                    spiral_core::run_control::RECOVERY_LOSS_WARNING_KIND,
                    number("run"),
                    number("attempt"),
                    &[(spiral_core::run_control::REASON_ATTR, reason.as_str())],
                    now(),
                );
            }
            run_control::prompt_section(block, previous.as_deref(), tail.as_deref(), lost)
        })
        .unwrap_or_default();
    let slice_minutes = if config.relay.enabled {
        config.run_minutes.min(config.relay.slice_minutes.max(1))
    } else {
        config.run_minutes
    };
    let relay_section = if config.relay.enabled {
        let path = handoff
            .as_ref()
            .map(|h| h.path.display().to_string())
            .unwrap_or_default();
        spiral_core::relay::prompt_section(
            slice,
            &config.relay,
            slice_minutes,
            handoff.as_ref().map(|h| (&h.artifact, path.as_str())),
        )
    } else {
        String::new()
    };
    // Per-run attachment isolation (issue #1720): materialize this run's
    // attachment set into its isolated run root (and worktree when the
    // directory exists) BEFORE the prompt is constructed, and stamp the
    // manifest on the trace store. Off mode leaves legacy inline prompts
    // untouched - and no recency lookup exists in any mode.
    let attachment_policy = config
        .attachment_target_policies
        .get(&repo_full)
        .copied()
        .unwrap_or(config.attachment_policy);
    let attachment_plan = if attachment_policy.enforces() {
        let scope =
            spiral_core::attachment::AttachmentScope::new(version.clone(), item.clone(), run);
        let wt_dir = agent.worktree_path(std::path::Path::new(repo_dir), &wt);
        let plan = crate::attachment_run::RunAttachmentPlan::prepare(
            store.home(),
            scope,
            attachment_policy,
            &material.body,
            material.comment.as_ref(),
            job.payload.as_ref(),
            wt_dir,
            &ts0,
        );
        let manifest_ts = iso(Some(now())).unwrap_or_default();
        append(
            store,
            &spiral_core::attachment::attachment_manifest_span(
                &plan.manifest,
                &wt,
                attachment_policy.mode,
                &manifest_ts,
            ),
        );
        Some(plan)
    } else {
        None
    };
    let attachment_section = attachment_plan
        .as_ref()
        .map(|plan| plan.section())
        .unwrap_or_default();
    let attachment_section_chars = if attachment_section.is_empty() {
        0
    } else {
        attachment_section.chars().count() + 1
    };
    let prompt = render_builder_prompt(
        &config.template,
        &material,
        // The held results' room (issue #4686) comes off the top: they
        // are delivered once, so the cap never cuts them.
        RUNNER_PROMPT_MAX_CHARS
            .saturating_sub(guard_chars + 1)
            .saturating_sub(held_section.chars().count())
            .saturating_sub(control_section.chars().count())
            .saturating_sub(relay_section.chars().count())
            .saturating_sub(attachment_section_chars),
    );
    let prompt = format!("{prompt}{control_section}{relay_section}\n{guard}");
    // The resume's prompt (issue #160): the pause's record rides its
    // own block - the position the agent paused at, the question and
    // the human's answer - so the agent stands at the recorded
    // position, not at the prompt's start. A resumed run reads the
    // answer the same way any mid-run fact does: from its input.
    let prompt = match &resume {
        Some((record, request)) => format!(
            "{prompt}\n\n---\n\n# Resumed checkpoint `{token}`\n\nYou \
             paused this task at a checkpoint; a human answered. Resume \
             from exactly where you paused - the committed work is still \
             in the worktree.\n\n- Position: {position}\n- Question: \
             {question}\n- Answer: {answer}\n",
            token = record.token,
            position = record.position_spelling(),
            question = record.question_spelling(),
            answer = request.answer,
        ),
        None => prompt,
    };
    // The quota resume's prompt (issue #158): the wait the agent rode
    // out names itself - the provider that refused the quota, the
    // window that passed and the attempt this run is - so the agent
    // resumes standing where its chain stopped, the committed work
    // still in the worktree, the earlier attempts' retries already on
    // its trail.
    let prompt = match &quota_resume {
        Some(record) => format!(
            "{prompt}\n\n---\n\n# Resumed after quota wait `{token}`\n\nYour \
             earlier run was interrupted by a temporary provider quota \
             refusal (`{model}`, `{marker}`); the quota window has \
             passed. Resume exactly where that run stopped - the \
             committed work is still in the worktree, the walk's \
             completed steps ride the trail below.\n\n- Attempt: \
             {attempt} of this task's quota pauses\n- Waited: \
             {wait_seconds}s\n{held_section}",
            token = record.token,
            model = record.model,
            marker = record.marker,
            attempt = record.attempt,
            wait_seconds = record.wait_seconds,
        ),
        None => prompt,
    };
    let prompt = if attachment_section.is_empty() {
        prompt
    } else {
        format!("{prompt}{attachment_section}")
    };
    // Attachment scope audit before any agent prompt is delivered: in
    // `on` mode an out-of-scope reference fails the job here (failed
    // `run_finished`, teardown, no agent attempt, no edit, no PR). In
    // `shadow` mode the span and daemon log record what would have been
    // blocked/shared without failing the run.
    if let Some(plan) = attachment_plan.as_ref() {
        let violations = plan.prompt_violations(&prompt);
        if !violations.is_empty() {
            let is_shadow = attachment_policy.mode == spiral_core::factory::Mode::Shadow;
            let disposition = if is_shadow { "shadow" } else { "failed" };
            let ts = iso(Some(now())).unwrap_or_default();
            for v in violations.iter().take(16) {
                append(
                    store,
                    &spiral_core::attachment::attachment_isolation_span(
                        item,
                        run,
                        version,
                        attachment_policy.mode,
                        spiral_core::attachment::CROSS_RUN_ATTACHMENT_REASON,
                        &v.reference,
                        &format!("{}: {}", v.reason, v.detail),
                        disposition,
                        &ts,
                        &v.reason,
                    ),
                );
            }
            if is_shadow {
                for v in &violations {
                    eprintln!(
                        "spiral runner: run {run} attachment shadow: would block {} ({})",
                        v.reference, v.detail
                    );
                }
            } else {
                let t_end = now();
                let ts = iso(Some(t_end)).unwrap_or_default();
                {
                    let mut finished = run_finished_for(
                        &material.labels,
                        run,
                        "failed",
                        None,
                        None,
                        None,
                        None,
                        t_end - job.queued_epoch,
                        &ts,
                        version,
                    );
                    if fenced_run_finished(
                        &ownership,
                        store,
                        item,
                        run,
                        ownership_epoch,
                        &mut finished,
                    ) {
                        append(store, &finished);
                    }
                }
                finish_run_teardown(
                    store,
                    &mut thread_lease,
                    sandbox,
                    &mut sandbox_lease,
                    github,
                    item,
                    &repo_full,
                    config,
                    queue,
                    &mut lease,
                    rotation.as_ref(),
                    "failed",
                    run,
                    t_end,
                );
                eprintln!(
                    "spiral runner: run {run} failed attachment isolation before prompt: {}",
                    violations[0].detail
                );
                return RunOutcome::Finished {
                    run,
                    status: "failed".to_string(),
                };
            }
        }
    }
    let timeout_s = slice_minutes.saturating_mul(60);

    // The context envelope's configuration (issue #136): the budgets,
    // the chain and the factory's declared pieces, read once per run -
    // the envelope itself is assembled per attempt, so a retry reads
    // the prior attempts' evidence off the item's trail.
    let context_config = spiral_core::context::ContextConfig {
        prompt_budget_chars: RUNNER_PROMPT_MAX_CHARS,
        run_timeout_seconds: timeout_s,
        model_chain: config.chain.clone(),
        factory_version: version.to_string(),
        frozen_paths: config.context.frozen_paths.clone(),
        capability_modes: config.context.capability_modes.clone(),
        runbook_scheduled: config.context.runbook_scheduled.clone(),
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
    // recorded - the state the token acceptance reads - and the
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
    // worktree goes to work. The gate runs here - after the
    // `run_started` span, the labels and the start comment, so the
    // stopped run is attributable - and before the chain walk, so a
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
            // diagnostic - the capability, the missing scope and the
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
            {
                let mut finished = run_finished_for(
                    &material.labels,
                    run,
                    "failed",
                    None,
                    None,
                    None,
                    None,
                    t_end - job.queued_epoch,
                    &ts,
                    version,
                );
                if fenced_run_finished(&ownership, store, item, run, ownership_epoch, &mut finished)
                {
                    append(store, &finished);
                }
            }
            // The teardown on the cleanup runner (issue #3916): every
            // step registered with its name, every step runs whatever
            // the earlier ones did, the transport releases last.
            finish_run_teardown(
                store,
                &mut thread_lease,
                sandbox,
                &mut sandbox_lease,
                github,
                item,
                &repo_full,
                config,
                queue,
                &mut lease,
                rotation.as_ref(),
                "failed",
                run,
                t_end,
            );
            eprintln!(
                "spiral runner: permission denied for {repo_full}#{issue}: {}",
                diagnostic,
                issue = item.issue
            );
            let denied_ts = iso(Some(t_end)).unwrap_or_default();
            holds.intercept(item, run, "permission_denied", &denied_ts);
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
            // capabilities and the manifest authorized exactly these -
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
        // The inert resolution: nothing required - no span, no change
        // of behavior (issue #157's acceptance: a factory with no
        // `[permissions]` table runs exactly as before).
        _ => {}
    }

    // The merge step's token-scope gate (issue #246): armed by the
    // factory's `[merge]` table, the daemon token's effective
    // permissions are introspected and compared against the
    // required-scope manifest BEFORE the chain walk - the merge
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
        // item's trail - the fold's, the scorecards' and the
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
            {
                let mut finished = run_finished_for(
                    &material.labels,
                    run,
                    "failed",
                    None,
                    None,
                    None,
                    None,
                    t_end - job.queued_epoch,
                    &ts,
                    version,
                );
                if fenced_run_finished(&ownership, store, item, run, ownership_epoch, &mut finished)
                {
                    append(store, &finished);
                }
            }
            // The teardown on the cleanup runner (issue #3916): every
            // step registered with its name, every step runs whatever
            // the earlier ones did, the transport releases last.
            finish_run_teardown(
                store,
                &mut thread_lease,
                sandbox,
                &mut sandbox_lease,
                github,
                item,
                &repo_full,
                config,
                queue,
                &mut lease,
                rotation.as_ref(),
                "failed",
                run,
                t_end,
            );
            eprintln!(
                "spiral runner: merge permission denied for {repo_full}#{issue}: {}",
                diagnostic,
                issue = item.issue
            );
            let denied_ts = iso(Some(t_end)).unwrap_or_default();
            holds.intercept(item, run, "merge_permission_denied", &denied_ts);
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
    // dispatches - an adjusted level is warned here, and what was proven
    // applicable is what attempt one is recorded with. (The decision is
    // the dispatch contract: when the agent invocation surface grows a
    // real effort knob, this is the level it sends - and since #213 it
    // does: the applied level rides every attempt's harness invocation.)
    // The request resolves per step (issue #213): the chain entry's own
    // override first, the pipeline-level default filling the gap.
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
            // The resolved request (issue #213): the entry's own
            // override first, the pipeline-level default filling the
            // gap - the same resolution the dispatch below repeats per
            // attempt.
            config.efforts.get(first).copied().or(config.effort),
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

    // The run's backend (issue #284): the factory's `[backend]` table
    // selects the backend the chain dispatches through. The plain
    // single shape (`None`, the table absent) wraps the same agent
    // path with no behavior change; a resumable selection rides the
    // item's spans: the session, its usage and the dispatch budget all
    // live there, so a crashed process resumes instead of orphaning.
    // The session opens (or resumes) once per run, before the walk;
    // a single backend keeps no session and ticks no clock.
    let backend = crate::backend::open_backend(agent, store, version, config.backend.as_ref());
    let backend_session = if backend.name() == spiral_core::backend::BACKEND_SINGLE {
        None
    } else {
        let session_ts = iso(Some(now())).unwrap_or_default();
        crate::backend::ensure_session(backend.as_ref(), item, run, &session_ts)
    };

    // The chain walk. `attempts` counts what was tried; `tried` keeps
    // each attempt's display name and exit code, the fail comment's
    // list; `started` is the successful attempt. `was_killed` is the
    // interrupted-stop evidence (issue #217): an attempt the harness
    // ended (its own limit, rc 124) or one killed to a signal / by an
    // outside terminator - a run the agent never got to finish.
    let mut attempts = 0usize;
    // The dispatch budget's refusal (issue #284): a dispatch the
    // backend refused (a met slot cap, a met usage ceiling) ends the
    // walk - the park's own `parked` span rides the trail and the
    // outcome is the refusal's, never a fake finish (the attempt is
    // counted, but nothing ran and no exit exists to record).
    let mut budget_refused: Option<String> = None;
    let mut tried: Vec<(String, i64)> = Vec::new();
    let mut started: Option<(String, Option<String>)> = None;
    // The newest attempt's last words (issue #5100), for the finish.
    let mut last_reply: Option<String> = None;
    // What its notification will say (issue #5007).
    let mut notice = None;
    // The model that answered the successful attempt (issue #4935).
    let mut started_answered: Option<String> = None;
    let mut started_effort: Option<EffortLevel> = None;
    // The successful attempt's resolved advisor (issue #213), tracked
    // beside the effort for the run's finish span - the dashboard's
    // per-run headline carries what the step dispatched.
    let mut started_advisor: Option<String> = None;
    let mut warned_minutes = 0u64;
    let mut was_killed = false;
    // The startup failure (issue #169): a run_build that erred (the
    // agent never came up) keeps its scrubbed error text and the
    // recovery instructions built for it - the `agent_startup_failed`
    // span rides the trail, and the chain-exhausted comment carries
    // the same lines. Erased at every attempt's start: only the
    // newest failure's instructions are live.
    let mut startup_failure: Option<(String, String)> = None;
    // The quota probe (issue #158): the latest failed attempt's own
    // words, probed for a provider-quota refusal - every non-zero
    // attempt's transcript tail is read (a bounded tail, the head
    // never stored), the newest matching signal kept. A signal names
    // nothing by itself: the pause decision reads it at the walk's
    // end, only when nothing started, and the raw transcript text
    // never enters a span or a comment - the taxonomy's marker word,
    // the parsed window and the chain entry are all that ride.
    let mut quota_signal: Option<spiral_core::quota::QuotaExhausted> = None;
    // The newest attempt ended on a rejected credential (issue #5188).
    let mut refused = false;
    // The operator's stop (issue #4678): read by the agent while its
    // child runs, and here before each attempt. `Some(confirmed)` once
    // the stop ended the walk.
    let mut operator_stop: Option<bool> = None;
    // Why the signal fired: an operator, or ownership that the recheck
    // (issue #4679) found lost or could not read.
    let halted: Arc<Mutex<Option<Recheck>>> = Arc::default();
    let stop_signal = {
        let store = store.clone();
        let item = item.clone();
        let halted = Arc::clone(&halted);
        crate::agent::StopSignal::new(move || {
            let answer = run_recheck::recheck(&store, &item, run, ownership_epoch);
            if answer == Recheck::Owned {
                return false;
            }
            if let Ok(mut why) = halted.lock() {
                *why = Some(answer);
            }
            true
        })
    };
    // A CLI below the factory's minimum is never launched; a refusal a
    // model makes is read off each failed attempt.
    let mut update_needed = min_cli.clone().filter(|min| {
        cli.as_ref()
            .and_then(|cli| cli.version.as_deref())
            .is_some_and(|have| spiral_core::cli_version::older(have, min))
    });
    let outdated = update_needed.is_some();
    while let Some(model) = next_model(&config.chain, attempts).filter(|_| !outdated) {
        if stop_signal.requested() {
            operator_stop = Some(true);
            break;
        }
        attempts += 1;
        // The renewal checkpoint (issue #114): the token is renewed at
        // 60% of its TTL - before it can expire - and a failed renewal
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
                // The log hygiene (issue #114 - the additional
                // pitfalls, pitfall 5): the failure's reason is
                // scrubbed through the live token before it reaches a
                // comment, a log line or the run's outcome - a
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
                            "Token renewal failed: {} - halting the run \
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
        // receives the work item's context without wiring - the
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
        // material - the decision rides as a `skill_decision` span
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
        // The worker delivery's bound (issue #175): the envelope is
        // measured before anything is written - a non-truncating cap,
        // never a clipped file. Over the ceiling the delivery aborts
        // loudly: the `delivery_decode_failure` span names the size it
        // measured and the bound it crossed, the run finishes failed,
        // and the run refuses whole (the serve loop counts the item's
        // refusals - requeue inside the threshold, park at it). An
        // unarmed bound (`0`) measures nothing.
        let context_json = context_envelope.to_json();
        let envelope_bytes = context_json.len() as u64;
        let delivery_limit = config.delivery.max_payload_bytes as u64;
        if config.delivery.payload_exceeds(envelope_bytes) {
            let t_end = now();
            let ts = iso(Some(t_end)).unwrap_or_default();
            append(
                store,
                &spiral_core::delivery_limits::delivery_decode_failure_span(
                    item,
                    run,
                    attempts,
                    envelope_bytes,
                    delivery_limit,
                    spiral_core::delivery_limits::CONTEXT_OVERSIZE_REASON,
                    &ts,
                    version,
                ),
            );
            // The run's failure record (the daemon's ledger order): the
            // verdict span, then the finish - the run went active (the
            // start span and the labels are on the trail), so the
            // aborted attempt finishes failed like any stopped run.
            {
                let mut finished = run_finished_for(
                    &material.labels,
                    run,
                    "failed",
                    None,
                    None,
                    None,
                    None,
                    t_end - job.queued_epoch,
                    &ts,
                    version,
                );
                if fenced_run_finished(&ownership, store, item, run, ownership_epoch, &mut finished)
                {
                    append(store, &finished);
                }
            }
            // The teardown on the cleanup runner (issue #3916): every
            // step registered with its name, every step runs whatever
            // the earlier ones did, the transport releases last.
            finish_run_teardown(
                store,
                &mut thread_lease,
                sandbox,
                &mut sandbox_lease,
                github,
                item,
                &repo_full,
                config,
                queue,
                &mut lease,
                rotation.as_ref(),
                "failed",
                run,
                t_end,
            );
            eprintln!(
                "spiral runner: run {run}'s context envelope is over the \
                 delivery bound ({envelope_bytes} > {delivery_limit} bytes) \
                 - delivery refused"
            );
            return RunOutcome::DeliveryRefused {
                repo: repo_full,
                run,
                payload_bytes: envelope_bytes,
                limit: delivery_limit,
            };
        }
        let context_file = if !context_json.is_empty() {
            match context_path
                .parent()
                .map(std::fs::create_dir_all)
                .unwrap_or(Err(std::io::Error::other("no runs directory")))
                .and_then(|()| std::fs::write(&context_path, &context_json))
            {
                Ok(()) => Some(context_path.to_string_lossy().into_owned()),
                Err(_) => {
                    eprintln!(
                        "spiral runner: the context envelope file wrote not: {}",
                        context_path.display()
                    );
                    None
                }
            }
        } else {
            None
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
            stop: Some(stop_signal.clone()),
            process_record: Some(run_recheck::record_path(store, item, run)),
            resume_session: native_resume
                .and_then(|block| run_control::field(block, "session"))
                .map(str::to_string),
            run,
            repo: repo_full.clone(),
            issue: item.issue,
            event: job.event.clone(),
            action: job.action.clone(),
            log: log_name.clone(),
            marker: config.home.marker.clone(),
            // The queued payload's origin (issue #121): the agent reads
            // the URL and labels off its environment at startup. The
            // URL comes only from the payload - never computed from
            // the run id.
            issue_url: material.issue_url.clone(),
            labels: material.labels.clone(),
            // The assembled envelope's file (issue #136): rides as a
            // payload path when the JSON wrote, unset when it did not
            // - never a placeholder.
            context_file: context_file.clone(),
            // The resolved identity env (issue #203): the policy's
            // applied author/committer/trailer when the owner
            // resolved, none otherwise - the child's `git commit`s
            // read it as they run.
            attribution: attribution.env.clone(),
            // The run's base committer pair (issue #291): the env
            // variant of the resolved identity's distinct committer
            // (the worktree config carries the author pair), unset
            // when the pairs agree.
            identity_committer: identity_committer.clone(),
            // The one-command deadline (issue #285): the factory's
            // configured bound, already clamped to the attempt's own
            // ceiling above - the env number the agent sees is one it
            // can always trust.
            command_deadline_seconds: deadline,
            mock_keychain_rule: config.instructions.temp_home_browser_mock_keychain,
        });
        // The sandbox heartbeat (issue #122): between the attempts the
        // lease is re-checked - a sandbox running out of life mid-run
        // is extended, one found gone is recorded and the run goes on
        // (the graceful-expiration rule). Only a live lease is touched;
        // an expired one stays expired, its end already spanned.
        if let (Some(runtime), Some(lease)) = (sandbox, sandbox_lease.as_mut()) {
            if !lease.expired {
                runtime.heartbeat(lease, now());
            }
        }
        // The resolved step tuning (issue #213), computed before the
        // dispatch it arms: the effort request resolves through the
        // entry override and the pipeline default, then the catalog's
        // enforcement decides the level the invocation sends - the
        // same decision that stamps the attempt's exit span below. The
        // advisor resolves the same ladder with no catalog to prove
        // it: an open identifier, the pipeline-definition contract.
        let requested_effort = config.efforts.get(model).copied().or(config.effort);
        let enforced = if attempts == 1 {
            pre_decision.clone()
        } else {
            // A fallback computes its own verdict: the model the chain
            // moved to is re-checked at the moment of dispatch - the
            // decision hoisted before the attempt it arms, its warning
            // held for after the attempt (the comment order the daemon
            // set: the run warns for what ran, never before it).
            spiral_core::capabilities::enforce_effort(
                config.catalog.as_ref(),
                model,
                requested_effort,
                EFFORT_POLICY,
            )
        };
        let applied = enforced.applied();
        let effort_text = applied.map(EffortLevel::as_str);
        // A paused model is not called as an advisor either (issue #5115).
        let unpaused = |name: &&String| !config.paused_models.contains(name);
        let advisor_text = config
            .advisors
            .get(model)
            .filter(unpaused)
            .or(config.advisor.as_ref().filter(unpaused))
            .map(String::as_str);
        // The resolved values for the step (issue #213): logged here,
        // recorded on the exit span below - what dispatched is never a
        // guess on the dashboards.
        eprintln!(
            "spiral runner: run {run} attempt {attempts} model {display} \
             effort {e} advisor {a}",
            e = effort_text.unwrap_or("default"),
            a = advisor_text.unwrap_or("none")
        );
        let attempt_start = now();
        let result = match backend.dispatch_attempt(&crate::backend::Attempt {
            item: item.clone(),
            run,
            repo_dir: repo_dir.clone(),
            worktree: wt.clone(),
            model: model.to_string(),
            prompt: prompt.clone(),
            timeout_s,
            effort: effort_text.map(str::to_string),
            advisor: advisor_text.map(str::to_string),
        }) {
            crate::backend::DispatchResult::Ran(result) => result,
            crate::backend::DispatchResult::BudgetRefused { reason } => {
                // The budget said no and nothing ran (issue #284): the
                // park's own span is the trail's record and the walk
                // ends - park, not deadlock (no attempt waits on the
                // budget to free; the item is parked until the
                // budget's own word re-arms it).
                let ts = iso(Some(now())).unwrap_or_default();
                append(
                    store,
                    &spiral_core::backend::budget_parked_span(item, run, &reason, &ts, version),
                );
                budget_refused = Some(reason);
                break;
            }
        };
        let (code, terminating_signal, terminator, session, duration_s, startup_error, attempt_log) =
            match result {
                Ok(exit) => (
                    exit.code,
                    exit.terminating_signal,
                    exit.terminator,
                    exit.session,
                    exit.duration_s,
                    None,
                    // The attempt's transcript full path (issue #158): the
                    // quota probe reads its bounded tail on a failure.
                    Some(exit.log),
                ),
                // A spawn failure is an attempt that never came back: the
                // core's recorded exit code for one (the daemon's rc for a
                // missing model was its chain moving on - same shape). The
                // error itself (issue #169) survives the match: the
                // startup-failure span names it and its recovery.
                Err(error) => (-1, None, None, None, 0.0, Some(error.to_string()), None),
            };
        // What the attempt tried to open and was refused (issue #5197).
        if let Some(log) = &attempt_log {
            let record = crate::headless::record_beside(std::path::Path::new(log));
            let refused = crate::headless::take(&record);
            // The clock is read only for something to stamp.
            let ts = (!refused.is_empty()).then(|| iso(Some(now())).unwrap_or_default());
            for (n, tried) in refused.iter().enumerate() {
                append(
                    store,
                    &spiral_core::runner::window_attempt_span(
                        item,
                        run,
                        (attempts, n),
                        &tried.command,
                        tried.reason,
                        ts.as_deref().unwrap_or_default(),
                        version,
                    ),
                );
            }
        }
        // The execution-time enforcement's warning (issue #105), the
        // safety net's comment: a fallback whose verdict changed or
        // dropped the request warns here - after the attempt, as
        // today; the first attempt's verdict was the pre-run one
        // (already warned).
        if attempts > 1 {
            if let Some(warning) = enforced.warning() {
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
        }
        let ts = iso(Some(now())).unwrap_or_default();
        // The command-execution guard's scan (issue #285): the
        // attempt's transcript, its shell commands judged, and every
        // intervention - rewrite or refusal - a span on the run's
        // trail. The scan itself is pure (ADR-0001 D2); the file read
        // is the only I/O, and an unreadable transcript reads as empty
        // - a missing log is never a failure, it is nothing to judge.
        let transcript =
            std::fs::read_to_string(store.home().join("runs").join(&log_name)).unwrap_or_default();
        let said = match lease.as_ref() {
            Some(ticket) => ticket.redact_output(&transcript),
            None => transcript.clone(),
        };
        last_reply = spiral_core::failure_reason::excerpt(&said);
        notice = Some(spiral_core::notification_content::build(&said));
        for span in spiral_core::cmd_safety::guard_spans_for_attempt(
            &transcript,
            item,
            run,
            attempts - 1,
            &ts,
            version,
        ) {
            append(store, &span);
        }
        // The attempt's tokens and streaming time (issue #5292), read
        // first: the turns also name the model that answered (issue
        // #4935). An unreadable transcript records nothing and fails
        // nothing.
        let turns = session.as_deref().map_or_else(Vec::new, |session| {
            agent
                .model_turns(session, (attempt_start * 1000.0) as u64)
                .unwrap_or_else(|why| {
                    eprintln!("spiral runner: run {run} token counts: {why}");
                    Vec::new()
                })
        });
        let answered = spiral_core::throughput::answering_model(&turns);
        let mut exit = agent_exit_span(
            item,
            attempts - 1,
            &display,
            code,
            duration_s,
            session.as_deref(),
            effort_text,
            advisor_text,
            terminating_signal,
            terminator.as_deref(),
            &ts,
            version,
        );
        // What was asked for, so a level that was changed or dropped is
        // on the record beside the one that was sent (issue #5259).
        if let Some(level) = requested_effort {
            exit.attrs.insert(
                spiral_core::runner::ATTR_REQUESTED_EFFORT.into(),
                serde_json::json!(level.as_str()),
            );
        }
        append(store, &attribute_model(exit, answered));
        if !turns.is_empty() {
            let span = model_turns_span(item, run, attempts - 1, &display, &turns, &ts, version);
            append(store, &attribute_model(span, answered));
        }
        // The startup failure's own span (issue #169): an attempt that
        // never started is recorded beside its `agent_exit` (which
        // keeps the machine-readable `-1`), with the error's own
        // words - credential-scrubbed, an env-shaped leak never lands
        // in the trail - and the structured recovery instructions, so
        // the next attempt's context envelope and the operator read
        // the fix where the failure is shown, not buried in logs.
        // Fail-soft: an unreadable trail never blocks the chain.
        if let Some(error) = startup_error {
            // The log hygiene (issue #114): the error text is scrubbed
            // through the lease's secrets before it reaches the trail -
            // a credential never echoes into a persisted span.
            let error = match lease.as_ref() {
                Some(ticket) => ticket.redact_output(&error),
                None => error,
            };
            let recovery = spiral_core::runner::startup_recovery_instructions(
                &error,
                config.home.opencode_path.trim(),
                repo_dir,
                &transcript,
                "spiral/runs",
            );
            append(
                store,
                &spiral_core::runner::agent_startup_failed_span(
                    item,
                    run,
                    attempts - 1,
                    &display,
                    &error,
                    &recovery,
                    &ts,
                    version,
                ),
            );
            startup_failure = Some((display.clone(), recovery));
        }
        tried.push((display.clone(), code));
        // The interrupted-stop evidence (issue #217): this attempt was
        // ended by its limit (the harness rc 124) or killed to a
        // signal / by an outside terminator - the runner or someone
        // else ended the agent, the run never finished on its own.
        if code != 0 && (code == 124 || terminating_signal.is_some() || terminator.is_some()) {
            was_killed = true;
        }

        // The soft watchdog, at the whole ten-minute marks the attempt
        // crossed - stamps backdated to the moment each mark came due,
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

        // A stopped attempt is neither a success nor a model to fall
        // back from, whatever code the child left with.
        if let Some(by) = terminator.as_deref() {
            if by == crate::agent::TERMINATOR_OPERATOR || by == crate::agent::TERMINATOR_UNCONFIRMED
            {
                operator_stop = Some(by == crate::agent::TERMINATOR_OPERATOR);
                was_killed = true;
                break;
            }
        }

        // A slice cut off at its budget with its note written is a
        // boundary (issue #5230), not a model to fall back from.
        let cut_off = config.relay.enabled
            && code == 124
            && crate::relay::note(agent, std::path::Path::new(repo_dir), &wt)
                .is_some_and(|note| note.is_ok());
        if code == 0 || cut_off {
            started_answered = answered.map(str::to_string);
            started = Some((model.to_string(), session));
            started_effort = applied;
            started_advisor = advisor_text.map(str::to_string);
            break;
        }
        // The chain moves on (the span is logged for every non-zero
        // attempt, the warning only when a next model exists).
        let ts = iso(Some(now())).unwrap_or_default();
        append(
            store,
            &attribute_model(
                model_retry_span(item, run, attempts - 1, &display, code, &ts, version),
                answered,
            ),
        );
        // The quota probe (issue #158): the failed attempt's own words
        // decide whether a provider quota refusal is walking the chain
        // - read off the transcript's bounded tail, fail-open (an
        // unreadable transcript probes nothing; a quota pause is never
        // invented from a file the reader cannot see). The newest
        // signal stays the live one: a later attempt's window or
        // marker replaces the earlier's.
        if code != 0 {
            if let Some(signal) = attempt_log
                .as_deref()
                .and_then(attempt_transcript_tail)
                .and_then(|tail| spiral_core::quota::probe(&tail, model))
            {
                quota_signal = Some(signal);
            }
            refused = attempt_log
                .as_deref()
                .and_then(attempt_transcript_tail)
                .is_some_and(|tail| {
                    spiral_core::error_classification::credential_rejected_in(&tail)
                });
            if let Some(required) = attempt_log
                .as_deref()
                .and_then(attempt_transcript_tail)
                .and_then(|tail| spiral_core::cli_version::refusal(&tail))
            {
                update_needed = Some(required);
            }
        }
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
                        "Model `{display}` failed (exit {code}) - rerunning with next in chain: `{next}`."
                    ),
                    &config.home.marker,
                ),
            );
        }
    }

    // Ownership lost or unreadable interrupts the run. It is rechecked
    // once more here, before anything the agent did is taken as a result.
    let mut lost = halted
        .lock()
        .ok()
        .and_then(|why| *why)
        .filter(|why| *why != Recheck::StopRequested);
    if lost.is_none() && operator_stop.is_none() && attempts > 0 {
        lost = Some(run_recheck::recheck(store, item, run, ownership_epoch))
            .filter(|why| matches!(why, Recheck::NotOwned | Recheck::Unreadable));
    }
    if lost.is_some() {
        started = None;
    }

    let t_end = now();
    let update_needed =
        update_needed.filter(|_| started.is_none() && operator_stop.is_none() && lost.is_none());
    if update_needed.is_some() {
        // Waiting out a quota window would not update the CLI.
        quota_signal = None;
    }
    // The quota pause's decision (issue #158): a line's-end-of-walk
    // move - only a chain that ended with nothing started and a live
    // quota signal may pause. The lineage numbers through the resume
    // chain (a resumed wait's next attempt is its record's +1), the
    // budget reads it against the configured maximum, and the horizon
    // validates the window - a refusal (budget or horizon) is the
    // clean failure the pre-#158 walk always returned, a daemon-log
    // line naming why, never a silent loop.
    if operator_stop.is_some() || lost.is_some() {
        // A stopped run waits for the operator, never for a quota window.
        quota_signal = None;
        was_killed = true;
    }
    let quota_pause = quota_pause_decision(
        quota_signal.as_ref(),
        quota_resume
            .as_ref()
            .map(|record| record.attempt + 1)
            .unwrap_or(1),
        config.quota_retries,
        Some(wt.clone()),
        job.payload.clone(),
        &tried,
        item,
        run,
        t_end,
    )
    .map(|mut record| {
        // The arm (issue #4686): the setting it was armed under, and the
        // wait whose undelivered results it inherits.
        record.hold_resume = config.hold_resume;
        record.resumed_from = quota_resume.as_ref().map(|from| from.token.clone());
        record.job = spiral_core::quota::JobPins::of(job);
        record.account = pinned
            .map(|p| p.credential.clone())
            .or_else(|| config.proxy.as_ref().map(|p| p.credential_id.clone()));
        // One account, one window (issue #5051). Fail-open: an unreadable
        // store leaves this run its own window.
        match spiral_store::retry_store::RetryStore::open(store.home())
            .map_err(|e| e.to_string())
            .and_then(|retries| retries.list().map_err(|e| e.to_string()))
        {
            Ok(waits) => record.join_window(&waits, t_end),
            Err(error) => {
                eprintln!("spiral runner: run {run} quota pause: no shared window ({error})");
            }
        }
        record
    });
    // The empty-run gate (issue #177): a run whose agent exited zero
    // but produced no commits has done nothing - it is a failure, not
    // an empty success an empty branch would push into the pipeline.
    // The gate runs after the agent has fully exited (the chain walk is
    // over), reads the worktree itself - never the agent's exit code or
    // self-reported status - and fails open: a worktree its reader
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
    // diff the gate labels churn - cosmetic, speculative,
    // coverage-padding or megadiff - is a failure too. The gate runs
    // after the empty-run gate (its measured diff assumes measured
    // commits) and before any verdict is recorded, reads the agent's
    // measured `DiffSummary` - never the agent's own answer - and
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
    // The diff-size guard (issue #243): a run whose changeset measures
    // above the configured `max_diff_lines` fails too - an enormous
    // changeset is unreviewable, expensive to CI, and the regressions
    // it likely carries are exactly what review exists to catch. The
    // gate runs after the build (the agent has exited) and after the
    // churn gate (a diff already refused by class is not re-judged),
    // before anything could publish; it reads the run's per-path
    // numstat - never the agent's answer - counts added plus deleted
    // lines behind the target's ceiling, and never counts the applied
    // exclusions (lock and snapshot churn the factory tunes out). The
    // guard fails open: a diff its reader could not measure never
    // fails a run. The verdict travels as the assessment the comment
    // arm and the span append both read.
    let size = if started.is_some() && !empty_run && gate_reject.is_none() {
        agent
            .worktree_numstat(std::path::Path::new(repo_dir), &wt)
            .map(|rows| {
                assess(
                    &rows,
                    config
                        .diff_guard
                        .effective_max(&format!("{}/{}", item.owner, item.repo)),
                    &config.diff_guard.exclude_paths,
                )
            })
    } else {
        None
    };
    let size_reject = size
        .as_ref()
        .and_then(|assessment| (!assessment.accepted).then_some(assessment));
    // The commit-attribution step (issue #203): measurement + enforcement,
    // never history rewriting - the worktree commits' raw author
    // metadata read after the agent has exited (the same branch walk
    // the gates' reads make), and the observed authors verified
    // against the policy's allowed set. The step runs only behind the
    // other gates (a diff the churn or size gate already refused is
    // failed by its own record) and on a started run with commits -
    // an empty worktree is the empty-run gate's verdict. The step
    // fails open: commits its reader could not see never fail a run;
    // the policy's record span below still lands.
    let attribution_read = if started.is_some()
        && !empty_run
        && gate_reject.is_none()
        && size_reject.is_none()
        && attribution.active()
    {
        agent
            .worktree_commit_authors(std::path::Path::new(repo_dir), &wt)
            .map(|authors| {
                let verdict = spiral_core::commit_attribution::verify(&attribution, &authors);
                (authors, verdict)
            })
    } else {
        None
    };
    // The run's rejection, if any: the churn gate's (issue #180), the
    // diff-size guard's (issue #243) and the attribution policy's
    // (issue #203), mutually exclusive by construction - the size and
    // authorship questions are asked only of work the earlier gates
    // accepted, so one rejection decides the run.
    // Post-agent attachment containment gate (issue #1720): an agent
    // that wrote or linked another run's attachment directory into its
    // worktree fails here, before the verdict/publish path, and foreign
    // entries are removed from the worktree so none land in a change.
    let post_attachment_failures: Vec<spiral_store::attachment_store::WorktreeViolation> = match (
        attachment_plan.as_ref(),
        agent.worktree_path(std::path::Path::new(repo_dir), &wt),
    ) {
        (Some(plan), Some(wt_dir)) if started.is_some() => {
            let found = plan.audit_worktree(&wt_dir);
            if found.is_empty() {
                Vec::new()
            } else if attachment_policy.mode == spiral_core::factory::Mode::Shadow {
                let ts = iso(Some(now())).unwrap_or_default();
                for v in found.iter().take(16) {
                    append(
                        store,
                        &spiral_core::attachment::attachment_isolation_span(
                            item,
                            run,
                            version,
                            attachment_policy.mode,
                            spiral_core::attachment::CROSS_RUN_ATTACHMENT_REASON,
                            &v.path.to_string_lossy(),
                            &v.detail,
                            "shadow",
                            &ts,
                            "post-shadow",
                        ),
                    );
                }
                eprintln!(
                        "spiral runner: run {run} attachment shadow: post-run worktree would fail ({} violation(s))",
                        found.len()
                    );
                Vec::new()
            } else {
                let ts = iso(Some(now())).unwrap_or_default();
                for v in found.iter().take(16) {
                    append(
                        store,
                        &spiral_core::attachment::attachment_isolation_span(
                            item,
                            run,
                            version,
                            attachment_policy.mode,
                            spiral_core::attachment::CROSS_RUN_ATTACHMENT_REASON,
                            &v.path.to_string_lossy(),
                            &v.detail,
                            "failed",
                            &ts,
                            "post-fail",
                        ),
                    );
                }
                plan.clean_worktree(&wt_dir, &found);
                found
            }
        }
        _ => Vec::new(),
    };
    enum Reject<'a> {
        Churn(ChurnClass, &'a str),
        Size(&'a Assessment),
        Attribution(spiral_core::commit_attribution::Verification),
        Attachment(usize),
    }
    let rejection = if !post_attachment_failures.is_empty() {
        Some(Reject::Attachment(post_attachment_failures.len()))
    } else if let Some((class, reason)) = gate_reject {
        Some(Reject::Churn(class, reason))
    } else if let Some(assessment) = size_reject {
        Some(Reject::Size(assessment))
    } else {
        attribution_read
            .as_ref()
            .map(|(_, verdict)| verdict.clone())
            .filter(|verdict| verdict.violation().is_some())
            .map(Reject::Attribution)
    };
    // The agent's own stop mark (issue #217): the `.spiral-status`
    // file the builder prompt names, read off the worktree checkout -
    // only after the chain ended with a started attempt, so a killed
    // attempt's leftover never speaks, and fail-open (an unreadable
    // worktree or file marks nothing). The measured gates outrank it
    // below: a refused diff and a committed-work mark with no commits
    // are the failures they always were.
    let agent_mark = if started.is_some() {
        agent
            .worktree_path(std::path::Path::new(repo_dir), &wt)
            .and_then(|path| {
                std::fs::read_to_string(path.join(spiral_core::runner::STATUS_FILE)).ok()
            })
            .map(|text| text.trim().to_string())
            .filter(|mark| {
                mark == spiral_core::runner::STATUS_SPLIT
                    || mark == spiral_core::runner::STATUS_NO_CHANGE_NEEDED
                    || mark == STATUS_CHECKPOINT
            })
    } else {
        None
    };
    // The pause's own words (issue #160): the mark's sibling request
    // file - the question, the position and the optional pause
    // timeout. Read with the mark, before the verdict, so the comment
    // and the record speak the agent's words. Fail-open: a missing or
    // unreadable file pauses with the spare wordings, never no pause.
    let checkpoint_request = if agent_mark.as_deref() == Some(STATUS_CHECKPOINT) {
        agent
            .worktree_path(std::path::Path::new(repo_dir), &wt)
            .and_then(|path| std::fs::read_to_string(path.join(CHECKPOINT_FILE)).ok())
            .and_then(|text| parse_checkpoint_request(&text))
            .unwrap_or_default()
    } else {
        Default::default()
    };
    // The slice's note (issue #5230): the agent says work is left. A
    // pause for a person outranks it.
    let relay_note = (config.relay.enabled
        && started.is_some()
        && !empty_run
        && rejection.is_none()
        && agent_mark.as_deref() != Some(STATUS_CHECKPOINT))
    .then(|| crate::relay::note(agent, std::path::Path::new(repo_dir), &wt))
    .flatten();
    let (status, model, session): (&str, Option<&str>, Option<&str>) = match &started {
        Some((model, session)) => {
            let verdict = if rejection.is_some() {
                // The measured gates (issues #180/#243) outrank any
                // mark: a diff they refuse is a failure whatever the
                // file said.
                "failed"
            } else if empty_run
                && agent_mark.as_deref() == Some(spiral_core::runner::STATUS_NO_CHANGE_NEEDED)
            {
                // The explicit no-change-needed (issue #217): the
                // agent's mark and the measured no-op agree - the run
                // stopped because there was nothing to change.
                "no_change_needed"
            } else if agent_mark.as_deref() == Some(STATUS_CHECKPOINT) {
                // The mid-step human input checkpoint (issue #160): the
                // agent's own pause - the run stopped to ask a human a
                // question. The measured gates still outrank it (a
                // diff they refuse is a failure above), and it
                // outranks the measured no-op: a pause before any
                // commit is a pause, not the empty-run failure - the
                // question is the work this run did.
                "checkpoint"
            } else if relay_note.is_some() {
                // Unfinished: never read as a success, so nothing merges
                // before the last slice.
                "split"
            } else if !empty_run && agent_mark.as_deref() == Some(spiral_core::runner::STATUS_SPLIT)
            {
                // The explicit partial mark (issue #217): the agent
                // committed its portion and named the work a split.
                "split"
            } else if empty_run {
                // The measured no-op without the agreeing mark is the
                // empty-run failure (issue #177): a silent no-op, and
                // a `split` mark with no commits, never reads as a
                // successful stop.
                "failed"
            } else {
                "success"
            };
            (verdict, Some(model.as_str()), session.as_deref())
        }
        None => {
            // The run never started an attempt: a timeout or signal
            // kill is the runner ending the run - an interrupted stop
            // (issue #217), never a plain failure. (The legacy
            // `timeout` spelling stays readable at every consumer; the
            // new status is what the runner writes from here on.)
            // The quota pause (issue #158) outranks both: a chain's
            // walk that ended on a live provider quota refused its
            // signal - the run paused on the record, its slot
            // released, the retry scheduled. The public status is the
            // checkpoint pause's, so every #160 surface reads it.
            (
                if quota_pause.is_some() {
                    "checkpoint"
                } else if budget_refused.is_some() {
                    // The dispatch budget's refusal (issue #284): the
                    // agent never ran, nothing failed - the run stops
                    // without a failure, the park's own span and the
                    // one Warn comment are its record. (`interrupted`
                    // is the honest finish spelling: a stop that was
                    // not the agent's failure.)
                    "interrupted"
                } else if was_killed || update_needed.is_some() {
                    "interrupted"
                } else {
                    "failed"
                },
                None,
                None,
            )
        }
    };

    // The run's public ending - the comments first, the run-finished
    // record after (the daemon's ledger order). The record's fields are
    // owned copies: the comment below reads the started model too.
    let (status, model, session) = (
        status.to_string(),
        model.map(str::to_string),
        session.map(str::to_string),
    );

    // The pause's key and clock (issue #160), minted once before the
    // comments: the token names the record the resume speaks, the
    // deadline is the request's window (seconds, from now) - the
    // machine half for the record, the human spelling for its attrs.
    // The clock is the run's own end stamp - no second tick, the
    // durations below stay the run's.
    let ts_pause = iso(Some(t_end)).unwrap_or_default();
    let checkpoint_pause = status == "checkpoint" && quota_pause.is_none();
    let checkpoint_token = if checkpoint_pause {
        Some(spiral_core::checkpoint::CheckpointRecord::mint_token(
            item, run, &ts_pause,
        ))
    } else {
        None
    };
    // The deadline pair: the human spelling for the record and the
    // comment, the epoch for the record's pure compare (now + the
    // request's window).
    let checkpoint_deadline = if checkpoint_pause {
        checkpoint_request.timeout_s.map(|seconds| {
            (
                iso(Some(t_end + seconds as f64)).unwrap_or_default(),
                t_end + seconds as f64,
            )
        })
    } else {
        None
    };
    // The pause's record (issue #160), built once before the comments:
    // the comment names its question, the trail carries its span and
    // the store keeps its JSON - one shape, every surface.
    let checkpoint_record = checkpoint_token.as_ref().map(|token| {
        spiral_core::checkpoint::CheckpointRecord::open(
            item,
            run,
            token.clone(),
            &checkpoint_request,
            &ts_pause,
            Some(wt.clone()),
            checkpoint_deadline.clone(),
        )
    });

    // The artifact is written before the comment that names the outcome.
    let relayed: Option<Result<PathBuf, String>> =
        relay_note.filter(|_| status == "split").map(|note| {
            let note = note?;
            let scrub = |text: &str| match lease.as_ref() {
                Some(ticket) => ticket.redact_output(text),
                None => text.to_string(),
            };
            if slice >= config.relay.max_slices {
                let left = spiral_core::redact::redact(&scrub(&note.remaining));
                return Err(format!(
                    "the task used all {} relay slices; still left: {}",
                    config.relay.max_slices,
                    left.chars().take(RELAY_COMMENT_CHARS).collect::<String>()
                ));
            }
            let transcript = std::fs::read_to_string(store.home().join("runs").join(&log_name))
                .unwrap_or_default();
            let transcript = scrub(&transcript);
            crate::relay::save(
                agent,
                store,
                std::path::Path::new(repo_dir),
                &crate::relay::Slice {
                    item,
                    run,
                    slice,
                    worktree: &wt,
                    base: base_branch.as_deref(),
                    factory_version: version,
                    transcript: &transcript,
                    note: &note,
                    previous: handoff.as_ref().map(|h| &h.artifact),
                    scrub: &scrub,
                },
            )
        });

    match (&started, empty_run, rejection.as_ref()) {
        _ if lost.is_some() => {
            let why = if lost == Some(Recheck::NotOwned) {
                "another run owns this work item now"
            } else {
                "its ownership could not be read"
            };
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Warn,
                    run,
                    "none",
                    &format!(
                        "This run was interrupted: {why}. Its work was not taken as a result."
                    ),
                    &config.home.marker,
                ),
            );
        }
        _ if operator_stop.is_some() => {
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Warn,
                    run,
                    "none",
                    "An operator stopped this run. Queued work is held until \
                     it is resumed, continued or cancelled.",
                    &config.home.marker,
                ),
            );
        }
        _ if budget_refused.is_some() => {
            // The dispatch budget's refusal (issue #284): the park's
            // own span and the finish's `interrupted` spelling are the
            // trail's record; one Warn comment names the budget and
            // the re-arm to the human - never a success face and
            // never the failure face (nothing ran, nothing failed).
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Warn,
                    run,
                    "none",
                    &format!(
                        "The dispatch budget refused this run (issue #284): \
                         {reason} - the item is parked, it never waits on the \
                         budget to free (park, not deadlock). Re-arm it by \
                         raising `[backend]`'s budget, or by requeueing the \
                         item when the budget has room.",
                        reason = budget_refused.as_deref().unwrap_or("unknown"),
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some(_), _, None) if status == "checkpoint" => {
            // The mid-step human input checkpoint (issue #160): the
            // pause's public comment - the question and the token the
            // answer speaks. Never the done note (the issue closes
            // for nothing) and never a failure face: the run is
            // waiting, its slot released either way - the queue's
            // next job runs while this one waits.
            let model_text = started.as_ref().map(|(model, _)| display_model(model));
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Checkpoint,
                    run,
                    model_text.unwrap_or("none"),
                    &format!(
                        "The run paused for human input (issue #160): \
                         **{question}** - the agent's checkpoint token is \
                         `{token}`; resume it with the token and the \
                         answer.\n\n- Position: {position}\n- Worktree: \
                         `{wt}`\n- Deadline: {deadline}",
                        question = checkpoint_record
                            .as_ref()
                            .map(|r| r.question_spelling())
                            .unwrap_or("(none)"),
                        token = checkpoint_token.as_deref().unwrap_or("unknown"),
                        position = checkpoint_record
                            .as_ref()
                            .map(|r| r.position_spelling())
                            .unwrap_or("(none)"),
                        wt = wt,
                        deadline = checkpoint_deadline
                            .as_ref()
                            .map(|(human, _)| human.clone())
                            .unwrap_or_else(|| "none - the pause waits until the resume".into()),
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), false, None) => {
            // A split mark (issue #217) reads beside the done note:
            // this run delivered its portion of a deliberate split -
            // the run finished, the work continues in later runs.
            let split_note = if let Some(relayed) = &relayed {
                match relayed {
                    Ok(_) => format!(
                        " · relay slice {slice} ended with work left: the next slice \
                         continues from its handoff."
                    ),
                    Err(why) => {
                        format!(" · relay stopped with work left, no next slice is queued: {why}")
                    }
                }
            } else if agent_mark.as_deref() == Some(spiral_core::runner::STATUS_SPLIT) {
                " · the work is split: this run delivered only its portion \
                 (`.spiral-status` mark), later runs deliver the rest."
                    .to_string()
            } else {
                String::new()
            };
            let note = match summary_posted(github, &repo_full, item.issue, run) {
                Ok(true) => {
                    "the agent's full analysis is in its `· summary` comment above.".to_string()
                }
                _ => "⚠️ agent exited without a summary comment - inspect the transcript."
                    .to_string(),
            } + &issue_closed_note(github, &repo_full, item.issue)
                + &split_note;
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
        (Some((model, session)), true, _)
            if agent_mark.as_deref() == Some(spiral_core::runner::STATUS_NO_CHANGE_NEEDED) =>
        {
            // The explicit no-change-needed stop (issue #217): the
            // agent's mark and the empty-run measurement agree - the
            // run stopped because the issue required no code change.
            // Never reads as a failure: the done note and the issue
            // close never fire, but the wording names the stop, not a
            // gate failure.
            let display = display_model(model);
            let session_text = session.as_deref().unwrap_or("unknown");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Done,
                    run,
                    display,
                    &format!(
                        "Run stopped · no code change needed (issue #217): the agent \
                         determined the issue requires no code change (the \
                         `.spiral-status` mark agrees with the run's measured no-op). \
                         Session `{session_text}`, transcript `{transcript}` (local).",
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), true, _) => {
            // The empty-run failure (issue #177): the done note and the
            // issue close never fire - there is no work to report and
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
                        "Agent exited clean but produced no commits - run failed as \
                         `{}` (issue #177): nothing to publish, no PR, no merge. \
                         Session `{session_text}`, transcript `{transcript}` (local).",
                        spiral_core::runner::EMPTY_RUN_REASON,
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), false, Some(Reject::Attachment(count))) => {
            // Attachment isolation refusal: never a done note, never an
            // issue close, and the Failed fold stops ingest from opening
            // or merging a PR on this branch.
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
                        "Run failed per-run attachment isolation ({count} cross-run attachment \
                         violation(s)): nothing to publish, no PR, no merge. Foreign attachment \
                         entries were removed from the worktree. Session `{session_text}`, \
                         transcript `{transcript}` (local)."
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), false, Some(Reject::Churn(class, reason))) => {
            // The churn failure (issue #180): the done note and the
            // issue close never fire - a diff the anti-churn gate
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
                        "The anti-churn gate rejected the run's diff - class `{}`, \
                         {reason} (issue #180): nothing to publish, no PR, no merge. \
                         Session `{session_text}`, transcript `{transcript}` (local).",
                        class.as_str(),
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), false, Some(Reject::Size(assessment))) => {
            // The diff-size refusal (issue #243): the done note and the
            // issue close never fire - an oversized changeset is
            // nothing to publish and never merges (the empty-run and
            // anti-churn precedent). The wording carries the actual
            // diff size, the configured threshold, the top
            // contributors and the applied exclusions, so an operator
            // reads why without digging through logs (not a generic
            // error code).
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
                        "The diff-size guardrail refused the run's changeset - \
                         {} (issue #243): nothing to publish, no PR, no merge. \
                         Session `{session_text}`, transcript `{transcript}` (local).",
                        assessment.exceeding_note(),
                    ),
                    &config.home.marker,
                ),
            );
        }
        (Some((model, session)), false, Some(Reject::Attribution(verification))) => {
            // The attribution policy's reject (issue #203): the done
            // note and the issue close never fire - commits authored
            // by an identity the policy does not approve are nothing
            // to publish and never merge (the empty-run and anti-churn
            // precedent). The wording names the mode, the stable
            // reason and every unapproved author, so an operator reads
            // why without digging through logs. Reject, never strip:
            // the work stays on its ref, unmerged.
            let display = display_model(model);
            let session_text = session.as_deref().unwrap_or("unknown");
            let violation = verification
                .violation()
                .expect("the attribution arm is a violation");
            let authors_text = violation
                .violators
                .iter()
                .map(|email| format!("`{email}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    display,
                    &format!(
                        "The commit-attribution policy refused the run's commits - \
                         a worktree author the `{}` policy does not approve (issue #203). \
                         Unapproved authors: {}. The work stays on its branch, \
                         unmerged. Session `{session_text}`, transcript `{transcript}` \
                         (local).",
                        violation.mode,
                        if authors_text.is_empty() {
                            String::from("none named")
                        } else {
                            authors_text
                        },
                    ),
                    &config.home.marker,
                ),
            );
        }
        (None, _, _) if status == "checkpoint" && quota_pause.is_some() => {
            // The quota pause's public comment (issue #158): the
            // provider that named the quota, the window the pause
            // honours and the token the cancel speaks - the mirror of
            // the checkpoint pause's words. Never the done note and
            // never a failure face: the run is waiting its window
            // out, its slot released either way.
            let record = quota_pause.as_ref().expect("the pause record");
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Checkpoint,
                    run,
                    "none",
                    &format!(
                        "The run paused on a provider quota (issue #158): \
                         the model `{model}` hit `{marker}` with every chain \
                         step tried - the run waits `{wait_seconds}s`, then \
                         requeues.{no_reset} Run it now with `spiral holds \
                         resume {token}`, or end it with `spiral holds \
                         cancel {token}`.\n\n- Token: \
                         `{token}`\n- Provider: `{provider}` (attempt \
                         {attempt} of this task's quota waits)\n- Resumes: \
                         {reset}\n- Walked: {tried}\n- Worktree: `{wt}` \
                         (the partial work stays in it)",
                        no_reset = if record.reset_known {
                            ""
                        } else {
                            " The provider named no reset time, so this is \
                             a probe: the wait ends by itself when the \
                             retry budget is spent."
                        },
                        token = record.token,
                        model = record.model,
                        marker = record.marker,
                        provider = record.provider,
                        attempt = record.attempt,
                        wait_seconds = record.wait_seconds,
                        reset = record.reset_at,
                        tried = record.tried.to_vec().join(", "),
                        wt = record.worktree.as_deref().unwrap_or("(fresh)"),
                    ),
                    &config.home.marker,
                ),
            );
        }
        (None, _, _) if update_needed.is_some() => {
            let note = spiral_core::cli_version::note(
                update_needed.as_deref().unwrap_or_default(),
                cli.as_ref().and_then(|cli| cli.version.as_deref()),
            );
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Warn,
                    run,
                    "none",
                    &format!(
                        "The run is parked, not failed (issue #5060). {note} \
                         The dashboard's work item names the steps."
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
            // The recovery surface (issue #169): when an attempt never
            // started, the chain-exhausted comment carries the
            // structured recovery instructions the span recorded -
            // the fix the operator (and the retry) needs, where the
            // failure was already reported, not a buried span.
            let recovery_text = startup_failure
                .as_ref()
                .map(|(_, recovery)| {
                    format!("\n\nThe agent never started; before a rerun:\n{recovery}")
                })
                .unwrap_or_default();
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    run,
                    "none",
                    &format!(
                        "All models failed: {attempts_text}. No code or PR was produced - \
                         see transcript `{transcript}` (local).{recovery_text}"
                    ),
                    &config.home.marker,
                ),
            );
        }
    }

    let ts = iso(Some(t_end)).unwrap_or_default();
    // The gate's verdict span (issue #177): an item-side fact - the
    // fold reads it and flips the item `Failed`, so the ingest pass
    // never opens, verifies or merges on an empty branch. An unreadable
    // worktree (the gate's fail-open) leaves no span: only a measured
    // verdict is recorded. The agent's own no-change-needed mark
    // (issue #217) outranks the flip: when the mark agrees with the
    // measurement, the run is spelled `no_change_needed` (above) and
    // the item closes at its finish - the gate's failure flip is the
    // silent no-op's punishment (the mark is the agent speaking), so
    // the span never lands behind a marked stop.
    if empty_run && agent_mark.as_deref() != Some(spiral_core::runner::STATUS_NO_CHANGE_NEEDED) {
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
    // fact - the fold reads it and flips the item `Failed` (the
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
        // keyed on recent run classification - an item the gate keeps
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
            // - a silent park would read as an agent that wandered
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
                         runs (issue #180) - no further run starts until a run \
                         produces substantive work.",
                        spiral_core::governance::rejected_tail(&history),
                    ),
                    &config.home.marker,
                ),
            );
        }
    }
    // The diff-size guard's verdict span (issue #243): an item-side
    // fact - the fold reads it and flips the item `Failed` (the
    // empty-run and anti-churn precedent), so the ingest pass never
    // opens, verifies, reviews or merges on an oversized branch. An
    // unmeasurable diff (the guard's fail-open) leaves no span: only
    // a measured verdict is recorded. The span carries the counted
    // total, the limit judged against, the applied exclusions and the
    // note the comment spelled.
    if let Some(Reject::Size(assessment)) = rejection {
        append(
            store,
            &diff_size_exceeded_span(item, run, &wt, assessment, &ts, version),
        );
    }
    // The attribution record span (issue #203): the run's fact - the
    // policy mode, the author and committer the run carried and, on
    // the resolved fallback, the reason - recorded for every started
    // run a configured policy governs, rejected or not (the record is
    // what actually rode the commits, the violation is only one
    // verdict on it). A policy-less factory records nothing. The
    // observed authors ride beside when the read measured any; an
    // unreadable worktree (the fail-open) records the resolution
    // without them.
    if started.is_some() && attribution.active() {
        let observed = attribution_read
            .as_ref()
            .map(|(authors, _)| authors.clone())
            .unwrap_or_default();
        append(
            store,
            &spiral_core::commit_attribution::attribution_span(
                &attribution,
                &observed,
                &wt,
                item,
                run,
                &ts,
                version,
            ),
        );
    }
    // The attribution policy's violation span (issue #203): an
    // item-side fact - the fold reads it and flips the item `Failed`
    // (the gates' precedent), so the ingest pass never opens, verifies
    // or merges on a branch an unapproved identity authored. The
    // span carries the stable reason, the mode and every unapproved
    // author, sorted.
    if let Some(Reject::Attribution(verification)) = rejection.as_ref() {
        if let Some(violation) = verification.violation() {
            append(
                store,
                &spiral_core::commit_attribution::violation_span(
                    violation, &wt, item, run, &ts, version,
                ),
            );
        }
    }
    // The delivery playbook's build-time steps (issue #231): a
    // successful build - commits on the branch, nothing the gates
    // refuse - runs the playbook's format check over the worktree and
    // records the outcomes, head SHA stamped, before the run's finish.
    // A factory without a playbook records nothing.
    if started.is_some() && !empty_run && rejection.is_none() {
        if let Some(playbook) = &config.runbook {
            record_playbook_checks(
                playbook,
                agent,
                std::path::Path::new(repo_dir),
                &wt,
                item,
                run,
                store,
                &ts,
                version,
            );
        }
        // The dependency-vulnerability scan (issue #287): a successful
        // run whose factory arms `[modes] scan` has its worktree
        // scanned for lockfile advisories - one `security_finding`
        // span per advisory on the work item's trail, idempotent by
        // the span id, every fix version re-verified against the
        // advisory database. Fail-soft like every trail step: a scan
        // that cannot answer records the failure and the run proceeds.
        if config.scan_mode == spiral_core::factory::Mode::On {
            if let Some(wt_path) = agent.worktree_path(std::path::Path::new(repo_dir), &wt) {
                crate::scanner::scan_checkout_for_run(
                    store,
                    version,
                    item,
                    Some(run),
                    &wt_path,
                    &ts,
                );
            }
        }
    }
    // The run's finish (the run's own record): a refused run (issue
    // #284) never records one - nothing ran to finish, and the
    // trail's `interrupted` finish would feed the metrics a stop the
    // agent never touched (the park's span and the comment are the
    // refusal's record, and the item's fold keeps the park).
    if budget_refused.is_none() {
        {
            let finished = run_finished_for(
                &material.labels,
                run,
                &status,
                model.as_deref(),
                session.as_deref(),
                started_effort.map(EffortLevel::as_str),
                started_advisor.as_deref(),
                t_end - job.queued_epoch,
                &ts,
                version,
            );
            let mut finished = attribute_model(finished, started_answered.as_deref());
            if let Some(words) = last_reply.filter(|_| status != "success") {
                finished.attrs.insert(
                    spiral_core::failure_reason::LAST_REPLY_ATTR.into(),
                    serde_json::json!(words),
                );
            }
            if let Some(notice) = notice.filter(|_| status != "success") {
                finished.attrs.insert(
                    spiral_core::notification_content::NOTICE_ATTR.into(),
                    serde_json::json!(notice),
                );
            }
            if fenced_run_finished(&ownership, store, item, run, ownership_epoch, &mut finished) {
                append(store, &finished);
                if let Some(Ok(path)) = &relayed {
                    append(
                        store,
                        &spiral_core::relay::handoff_span(
                            item,
                            run,
                            slice,
                            &path.display().to_string(),
                            &ts,
                            version,
                        ),
                    );
                }
                // An operational stop is not a failure of the work (issue
                // #5188): a usage limit no wait could be planned for, or a
                // rejected credential, with nothing started. The finish
                // above is the fleet's record, so the item gets its own.
                let cause = if quota_signal.is_some() {
                    Some(spiral_core::state::BLOCKED_QUOTA)
                } else {
                    refused.then_some(spiral_core::state::BLOCKED_REFUSAL)
                };
                if let Some(cause) = cause.filter(|_| status == "failed" && started.is_none()) {
                    // A fraction past the whole-second stamps: a tie must
                    // not sort before the run's own start.
                    let after = ts.replacen("+00:00", ".001+00:00", 1);
                    append(store, &blocked_finish(&finished, item, cause, after));
                }
                // The turn finalization beside the failed finish (issue
                // #4684): a prompt error closes the turn on the record -
                // the run's prompt was at work and failed. A finish whose
                // chain never started an attempt records no turn: the
                // halt's own spans are its record. What the runner still
                // owed is nothing - its worktree commands are its own
                // rows, already settled - so the continuation is unset
                // and the outstanding set empty: the honest shape of
                // today's runner, ready for a producer that runs live
                // background work.
                if started.is_some() && status == "failed" {
                    append(
                        store,
                        &spiral_core::turn_activity::finalization_span(
                            Some(item),
                            Some(run),
                            &spiral_core::turn_activity::TurnFinalized {
                                turn_id: None,
                                reason: None,
                                outstanding: Vec::new(),
                                continuation: false,
                            },
                            // One milli after the finish: the turn's
                            // close stamps after the run's own record,
                            // the store's canonical order sorts the
                            // ts-tied close beside the gate spans by id.
                            &iso(Some(t_end + 0.001)).unwrap_or_default(),
                            version,
                        ),
                    );
                }
            }
        }
    }

    // The reviewer state's background refresh (issue #204): the run is
    // over; the task-level reviewer decision re-reads the pull
    // request's review history (hints reconciled, a failed read recorded
    // as unknown - never an approval, never a block) so the state fold -
    // not the run's output - carries it. An item without a pull request
    // has nothing to refresh.
    crate::review_refresh::refresh_task_reviewer_state(
        store,
        github,
        item,
        &repo_full,
        Some(run),
        &ts,
        version,
    );

    // The pause's own trail (issue #160): one `checkpoint` span - the
    // fold's one-gate move, `Building` → `AwaitingInput` - then the
    // durable record under the store home, the document the resume
    // speaks. The trail carries the pause even if the write fails
    // (fail-open, like the marks); the failure only goes to the daemon
    // log.
    if checkpoint_pause {
        if let Some(record) = checkpoint_record.as_ref() {
            append(
                store,
                &checkpoint_span(
                    item,
                    run,
                    &record.token,
                    &checkpoint_request,
                    Some(&wt),
                    record.deadline.as_deref(),
                    &ts,
                    version,
                ),
            );
            match spiral_store::checkpoint_store::CheckpointStore::open(store.home()) {
                Ok(checkpoints) => {
                    if let Err(error) = checkpoints.save(record) {
                        eprintln!(
                            "spiral runner: run {run} checkpoint: the record \
                             kept itself out of the store ({error})"
                        );
                    }
                }
                Err(error) => {
                    eprintln!(
                        "spiral runner: run {run} checkpoint: the store did \
                         not open ({error})"
                    );
                }
            }
        }
    }
    // After the finish: the park is the item's last word (issue #5060).
    if let Some(required) = update_needed.as_deref() {
        let need = spiral_core::cli_version::Need {
            required,
            declared: min_cli.as_deref(),
            cli: cli.as_ref(),
        };
        append(
            store,
            &spiral_core::cli_version::update_span(item, run, &need, &ts, version),
        );
    }
    // The quota pause's own trail (issue #158), the mirror of the
    // checkpoint pause's: one `quota_wait` span - the fold's one-gate
    // move, `Building` → `AwaitingInput`, beside the finish's own
    // checkpoint status - and the durable record under the store
    // home, the document the retry and the cancel speak. The trail
    // carries the pause even if the write fails (fail-open, like the
    // marks); the failure only goes to the daemon log.
    if let Some(record) = quota_pause.as_ref() {
        match spiral_store::retry_store::RetryStore::open(store.home()) {
            Ok(retries) => {
                if let Err(error) = retries.save(record) {
                    eprintln!(
                        "spiral runner: run {run} quota pause: the record \
                         kept itself out of the store ({error})"
                    );
                }
            }
            Err(error) => {
                eprintln!(
                    "spiral runner: run {run} quota pause: the store did \
                     not open ({error})"
                );
            }
        }
        // After the record (issue #4686): the span moves an earlier
        // wait's undelivered results under this token, so the token must
        // already name a wait.
        append(
            store,
            &spiral_core::quota::wait_span(item, run, record, &ts, version),
        );
    }

    // The teardown, in every outcome (the daemon's `finally`, on the
    // cleanup runner of issue #3916): the run's release steps are
    // registered names the walk runs in phase order - the transport
    // releases last, whatever failed before - and each step's failure
    // is one log record, never a skipped step or a changed outcome.
    finish_run_teardown(
        store,
        &mut thread_lease,
        sandbox,
        &mut sandbox_lease,
        github,
        item,
        &repo_full,
        config,
        queue,
        &mut lease,
        rotation.as_ref(),
        &status,
        run,
        t_end,
    );

    // The child results this run was handed (issue #4686) get their
    // outcome, then this run's own result goes to its parent - held when
    // that parent is paused, and nothing otherwise. A pause is not a
    // finish: the run that continues it reports.
    if let Some(record) = &quota_resume {
        let end = if quota_pause.is_some() {
            ResumeEnd::PausedAgain
        } else if budget_refused.is_some()
            || matches!(status.as_str(), "failed" | "interrupted" | "timeout")
        {
            ResumeEnd::Lost(spiral_core::quota_hold::REASON_FAILED)
        } else {
            ResumeEnd::Consumed
        };
        holds.finish_resume(item, &record.token, end, &ts);
    }
    if budget_refused.is_some() {
        holds.intercept(item, run, "budget_refused", &ts);
    } else if status != STATUS_CHECKPOINT
        && operator_stop.is_none()
        && lost.is_none()
        && !matches!(relayed, Some(Ok(_)))
    {
        // A stop is a pause, not this run's result.
        holds.intercept(item, run, &status, &ts);
    }

    // The stop's answer (issue #4678), after the run's own record: the
    // item reads stopped only when the processes were seen to exit.
    {
        use spiral_core::run_control::{self as control, StopOutcome};
        // A trail that stays unreadable cannot hide a stop this walk saw.
        let (spans, pending) =
            match run_recheck::retried(|| store.read_item_strict(item).map(|trace| trace.spans)) {
                Ok(spans) => {
                    let pending = control::stop_pending(&spans, run);
                    (spans, pending)
                }
                Err(_) => (Vec::new(), operator_stop.is_some() && lost.is_none()),
            };
        if pending {
            let outcome = match operator_stop {
                Some(true) => StopOutcome::Stopped,
                Some(false) => StopOutcome::Unconfirmed,
                None => StopOutcome::AlreadyFinished,
            };
            let attempt = control::target(&spans).map_or(0, |target| target.attempt);
            run_control::acknowledge(
                store,
                item,
                control::STOP_ACKNOWLEDGED_KIND,
                run,
                attempt,
                &[(control::OUTCOME_ATTR, outcome.as_str())],
                t_end,
            );
        }
    }

    // The quota pause's outcome (issue #158): the serve loop parks the
    // job until the retry-at instant and requeues it with the resume
    // payload - the in-loop path that never touches the trail again.
    if let Some(record) = quota_pause {
        return RunOutcome::QuotaPaused {
            repo: repo_full,
            run,
            token: record.token,
            wait_seconds: record.wait_seconds,
            attempt: record.attempt,
        };
    }

    // The budget refusal's outcome (issue #284): the serve loop logs
    // the never-started line and leaves the item parked (its span and
    // comment on the trail) - a requeue is the re-arm, and nothing
    // waits on the budget to free.
    if let Some(reason) = budget_refused {
        return RunOutcome::BudgetRefused {
            repo: repo_full,
            run,
            reason,
        };
    }

    // The run's session end (issue #284): a success run closes its
    // session (the agent's work landed); every other ending - failed,
    // interrupted, split, paused - leaves it open for the next run to
    // resume (the spans' truth: the open session is what survived).
    // A handed-off slice closes its session too: the next one starts from
    // the artifact, not the conversation.
    let handed_off = matches!(relayed, Some(Ok(_)));
    crate::backend::close_run_session(
        backend.as_ref(),
        item,
        backend_session.as_ref(),
        if handed_off { "success" } else { &status },
        &ts,
    );

    if handed_off {
        return RunOutcome::Relayed {
            repo: repo_full,
            run,
            slice,
        };
    }

    RunOutcome::Finished {
        run,
        status: status.to_string(),
    }
}

/// The attempt transcript's bounded tail (issue #158): the last ~32 KiB
/// of the attempt's own log file, read fail-open - a missing or
/// unreadable file probes nothing (a quota pause is never invented from
/// a transcript the reader cannot see). Only the tail is held, in
/// memory; the head never is, and no raw transcript text leaves the
/// process - the probe reads it and the marker taxonomy answers.
fn attempt_transcript_tail(path: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_BYTES: u64 = 32 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::with_capacity(TAIL_BYTES as usize);
    file.read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).into_owned())
}

/// The quota pause's decision (issue #158), factored off `run_one`:
/// a live signal, a lineage number inside the budget and a window
/// inside the horizon become the pause's record; anything else is
/// `None` - the clean failure the walk always returned, with a
/// daemon-log line naming why. The record carries the run's worktree
/// and the job's queued payload (the snapshot the restart's sweep
/// requeue reads), the tried steps' face and both window halves.
#[allow(clippy::too_many_arguments)]
fn quota_pause_decision(
    signal: Option<&spiral_core::quota::QuotaExhausted>,
    lineage: u64,
    max_retries: u64,
    worktree: Option<String>,
    payload: Option<serde_json::Value>,
    tried: &[(String, i64)],
    item: &ItemRef,
    run: u64,
    t_end: f64,
) -> Option<spiral_core::quota::RetryCheckpoint> {
    let signal = signal?;
    if let Some(refusal) = spiral_core::quota::budget_refusal(lineage, max_retries) {
        eprintln!(
            "spiral runner: run {run}'s quota pause refused ({}, attempt \
             {lineage} over the {max_retries} budget) - failing clean",
            refusal.as_str()
        );
        return None;
    }
    let wait = match spiral_core::quota::plan(signal) {
        Ok(wait) => wait,
        Err(refusal) => {
            eprintln!(
                "spiral runner: run {run}'s quota pause refused ({}) - \
                 failing clean",
                refusal.as_str()
            );
            return None;
        }
    };
    let ts = iso(Some(t_end)).unwrap_or_default();
    let token = spiral_core::quota::RetryCheckpoint::mint_token(item, run, &ts);
    let reset = t_end + wait as f64;
    let deadline = reset + spiral_core::quota::WAIT_GRACE_SECONDS as f64;
    let tried_face: Vec<String> = tried
        .iter()
        .map(|(model, code)| format!("{model} (exit {code})"))
        .collect();
    Some(spiral_core::quota::RetryCheckpoint::open(
        item,
        run,
        token,
        lineage,
        signal,
        &tried_face,
        worktree,
        payload,
        wait,
        (iso(Some(reset)).unwrap_or_default(), reset),
        (iso(Some(deadline)).unwrap_or_default(), deadline),
        &ts,
    ))
}

/// The item's churn history, oldest first (issue #180): the classes
/// the trail tells, one per run, as the anti-churn gate's stop rule
/// reads it.
///
///   - A run whose gate recorded an `anti_churn` span carries that
///     class - the label the trail spells; a label the gate does not
///     spell is no verdict.
///   - A run whose fleet record ended `success` is an accepted run:
///     the gate measured and said substantive.
///   - Every other run - never started, a pre-gate failure, an
///     empty-run failure, a timeout - is no verdict: skipped, neither
///     churn nor substance, and the stop rule never counts it.
///
/// The runs considered are the `run_started` spans' run numbers; the
/// accepted runs come from the fleet trail's `run_finished` records
/// (the run's authoritative terminal status, keyed by run number).
/// An unreadable trail reads as an empty history - the park only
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

/// The daemon's `round(x, 1)`, as `(text, number)` - the done comment's
/// seconds text and the value behind it.
fn round1(seconds: f64) -> (String, f64) {
    let rounded = (seconds * 10.0).round() / 10.0;
    // The daemon formats by round(x, 1): a whole number prints without
    // decimals through str() of round(...) - 185.0 prints as "185.0" in
    // Python str, actually; match that: one decimal always.
    (format!("{rounded:.1}"), rounded)
}

/// The run's teardown, on the issue-#3916 cleanup runner: every early
/// exit and the finished run's own release site register the same
/// named steps - the sandbox lease (a cache entry, back to the fleet),
/// the in-flight label and assignee plus the queue's in-flight slot
/// (the run's stream keys), and the transport releases, the credential
/// lease and the scoped-token scheduler, always the LAST phase. The
/// walk runs every step whatever the earlier ones did, catches a step
/// that panics, and one failed step is one log record - the release
/// path can abort nothing and never turns a cleanup failure into run
/// state. The paused checkpoint (issue #160) keeps its label and
/// assignee - the work pauses claimed, waiting on the human's answer -
/// and frees its slot all the same.
// The sites share one signature made of the run's own locals - the
// shape run_one's allow carries.
#[allow(clippy::too_many_arguments)]
fn finish_run_teardown(
    store: &TraceStore,
    thread_lease: &mut Option<crate::lease::ThreadLeaseRenewer>,
    runtime: Option<&dyn SandboxRuntime>,
    sandbox_lease: &mut Option<SandboxLease>,
    github: &dyn GitHub,
    item: &ItemRef,
    repo_full: &str,
    config: &RunnerConfig,
    queue: Option<&JobQueue>,
    lease: &mut Option<crate::credproxy::LeaseTicket>,
    rotation: Option<&crate::rotation::RotationTicket>,
    status: &str,
    run: u64,
    t_end: f64,
) {
    let mut teardown = CleanupRunner::new();
    if let (Some(runtime), Some(lease)) = (runtime, sandbox_lease.take()) {
        teardown.named(CleanupPhase::Cache, "fleet sandbox lease", move || {
            runtime.teardown(lease, status, t_end);
            Ok(())
        });
    }
    if status != "checkpoint" {
        teardown.named(CleanupPhase::Stream, "in-flight label", || {
            github
                .remove_label(repo_full, item.issue, &config.home.label)
                .map_err(|e| e.to_string())
        });
        if !config.home.login.is_empty() {
            teardown.named(CleanupPhase::Stream, "assignee", || {
                github
                    .remove_assignee(repo_full, item.issue, &config.home.login)
                    .map_err(|e| e.to_string())
            });
        }
    }
    if let Some(queue) = queue {
        teardown.named(CleanupPhase::Stream, "queue in-flight slot", || {
            queue.set_current(None);
            Ok(())
        });
    }
    if let Some(ticket) = lease.take() {
        teardown.named(CleanupPhase::Transport, "credential lease", move || {
            ticket.finish(t_end);
            Ok(())
        });
    }
    if let Some(rotation) = rotation {
        teardown.named(CleanupPhase::Transport, "token rotation", || {
            rotation.finish();
            Ok(())
        });
    }
    // The thread lease's release (issue #4689), the walk's last step:
    // the renewing scheduler stops first - a finished run cannot extend
    // its hold - and the release span lands after the run's whole trail
    // is durable. The run's own end is the Finished reason; a paused
    // checkpoint frees the hold all the same (the resume re-acquires a
    // fresh hold), and the reconciliation pass names the other ends.
    if let Some(handle) = thread_lease.take() {
        let thread = handle.thread_name();
        let run = handle.run_id();
        let stamp_ts = epoch_of(t_end);
        let release_store = store.clone();
        let release_item = item.to_string();
        let release_version = config.factory_version.clone();
        teardown.named(CleanupPhase::Transport, "thread lease", move || {
            handle.stop();
            if !thread.trim().is_empty() {
                append(
                    &release_store,
                    &spiral_core::lease::lease_released_span(
                        &thread,
                        run,
                        Some(release_item.as_str()),
                        stamp_ts,
                        spiral_core::lease::ReleaseReason::Finished,
                        &release_version,
                    ),
                );
            }
            Ok(())
        });
    }
    // The steps' outcomes are advisory (issue #3916): nothing here
    // changes run state; a failed step is recorded so the operator sees
    // it (issue #4905).
    let mut log = |name: &str, text: &str| {
        eprintln!("spiral runner: cleanup step '{name}' failed: {text}");
    };
    for failed in teardown
        .run(&mut log)
        .iter()
        .filter(|step| matches!(step.outcome, StepOutcome::Failed(_)))
    {
        append(
            store,
            &spiral_core::background_failure::failed_span(
                item,
                run,
                &failed.name,
                &spiral_core::lifecycle::iso(Some(t_end)).unwrap_or_default(),
                &config.factory_version,
            ),
        );
    }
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
/// The run's finish fence (issue #2030): the durable ownership record
/// is read fresh (never a cached flag, same file the takeover wrote) -
/// a run whose epoch is no longer current never finishes: its whole
/// finish payload is quarantined (never merged), a `superseded_payload`
/// marker span records the fence for the fold's readers, and only the
/// winning execution's finish is appended. A ledger read that cannot
/// complete is the graceful fallback: the finish lands (the store
/// gate still refuses a stale epoch-stamped span).
fn fenced_run_finished(
    ownership: &OwnershipStore,
    store: &TraceStore,
    item: &ItemRef,
    run: u64,
    epoch: u64,
    span: &mut spiral_core::span::Span,
) -> bool {
    // A claim that never persisted was not superseded: its finish lands.
    if epoch == 0 {
        return true;
    }
    span.attrs
        .insert(spiral_core::run_ownership::EPOCH_ATTR.into(), json!(epoch));
    // Nor was a run whose record is gone with a ledger set aside.
    let record = match ownership.record(item) {
        Ok(None) | Err(_) => return true,
        Ok(record) => record,
    };
    if spiral_core::run_ownership::fence(record.as_ref(), &run.to_string(), epoch)
        == spiral_core::run_ownership::Fence::Current
    {
        return true;
    }
    let payload = json!({
        "epoch": epoch,
        "status": span.attrs.get("status").cloned().unwrap_or(serde_json::Value::Null),
    });
    let _ = ownership.quarantine(
        item,
        SupersededPayload {
            claimed_epoch: epoch,
            run: run.to_string(),
            reason: "superseded".into(),
            payload: payload.clone(),
            quarantined_at: spiral_store::run_ownership::now_unix(),
        },
    );
    let ts = iso(None).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
    let id = spiral_core::span::span_id(
        "runner",
        &format!("superseded_payload:{}:{}:{}", item, run, epoch),
    );
    let marker = spiral_core::span::Span::new(
        id,
        ts,
        Some(item.clone()),
        Some(run),
        spiral_core::span::Stage::Run,
        spiral_core::run_ownership::QUARANTINE_KIND,
        "runner",
        "runner",
        json!({
            "epoch": epoch,
            "reason": "superseded",
            "payload": payload,
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    );
    append(store, &marker);
    false
}

/// `chain` as this item walks it: its pinned model first (issue #4984).
fn chain_for_item(
    store: &TraceStore,
    item: &spiral_core::span::ItemRef,
    chain: &[String],
) -> Vec<String> {
    spiral_core::model_pin::chain_for(chain, &store.read_item(item).spans)
}

/// The item-trail copy of a finish that stopped for an operational reason
/// (issue #5188): status and cause only, so nothing is measured twice.
fn blocked_finish(
    finished: &spiral_core::span::Span,
    item: &ItemRef,
    cause: &str,
    ts: String,
) -> spiral_core::span::Span {
    let mut span = finished.clone();
    span.ts = ts;
    span.id = spiral_core::span::span_id(&span.source, &format!("blocked:{item}:{}", span.id));
    span.item = Some(item.clone());
    span.attrs
        .retain(|key, _| key == "status" || key == spiral_core::run_ownership::EPOCH_ATTR);
    span.attrs
        .insert(spiral_core::state::BLOCKED_ATTR.into(), json!(cause));
    span
}

fn append(store: &TraceStore, span: &spiral_core::span::Span) {
    if let Err(e) = store.append(span) {
        eprintln!("spiral runner: trace store append failed: {e}");
    }
}

// --------------------------------------------------- recovery (#4683)

/// The fresh projection the recovery stage reads: every work item's
/// spans, read now - never the last pass's copy (issue #4683: every
/// pass is followed by a fresh read, and the stage's own head is one).
fn recovery_spans(store: &TraceStore) -> Vec<spiral_core::span::Span> {
    let items = match store.list_items() {
        Ok(items) => items,
        Err(e) => {
            eprintln!("spiral runner: recovery could not list work items: {e}");
            return Vec::new();
        }
    };
    let mut spans = Vec::new();
    for item in &items {
        spans.extend(store.read_item(item).spans);
    }
    spans
}

/// Whether the run's item waits in this queue or runs right now - the
/// requeue's own guards, the reconciles' shape (a second entry would
/// run the item twice).
fn item_in_flight_or_waiting(queue: &JobQueue, item: &spiral_core::span::ItemRef) -> bool {
    queue.contains_item(item)
        || queue.current().is_some_and(|current| {
            current.repo == format!("{}/{}", item.owner, item.repo) && current.issue == item.issue
        })
}

/// The turn-start checkpoint recovery (issue #4683): before the queue
/// advances, the runs interrupted mid-turn walk back. One directive a
/// call - a recovery pass, or the park its exhausted budget earns - and
/// the projection is read fresh at the head and again after the
/// append: the compare target is the fold as the store holds it right
/// now, never the earlier effect. The call returns how many runs are
/// still pending after it; the caller holds the pop while that count
/// stands, so the queue advances on settled or parked runs only. The
/// clock rides in `stamp` and is read only when a directive actually
/// appends - a pass-less sweep consumes no ticks of it.
pub fn recovery_stage(
    store: &TraceStore,
    queue: &JobQueue,
    config: &RunnerConfig,
    stamp: &mut dyn FnMut() -> f64,
) -> usize {
    let fresh = recovery_spans(store);
    let pending = spiral_core::recover::pending_runs(&fresh);
    let Some(first) = pending.first().cloned() else {
        return 0;
    };
    let factory_version = config.factory_version.clone();
    match spiral_core::recover::decide(&fresh, &first) {
        spiral_core::recover::Directive::Settled { run } => {
            // The projection confirmed between directives: this call
            // spends nothing, the re-read below reports the truth.
            let _ = run;
        }
        spiral_core::recover::Directive::Pass { run } => {
            let attempts = spiral_core::recover::attempted_passes(&fresh, run) + 1;
            // The stamp floor: a clock that reads behind the trail (a
            // skewed or restored host) still stamps the recovery
            // strictly after the interruption it settles - the
            // canonical order the fresh read relies on (issue #4683).
            let epoch = spiral_core::recover::stamp_floor(&fresh, &first)
                .map(|floor| stamp().max(floor))
                .unwrap_or_else(&mut *stamp);
            let [pass, cut] = spiral_core::recover::pass_spans(
                run,
                &first.item,
                epoch,
                attempts,
                &factory_version,
            );
            // The re-queue first, the spans after: an entry waiting in
            // this queue already (the guards skip the push) still needs
            // its pass on the record - the projection carries both.
            if !item_in_flight_or_waiting(queue, &first.item) {
                let job = spiral_core::recover::job(&first.item, &pass, epoch);
                queue.push(job);
            }
            append(store, &pass);
            append(store, &cut);
        }
        spiral_core::recover::Directive::Park { run, reason } => {
            // The same stamp floor the pass keeps: the park lands
            // strictly after the interruption (the skew guard).
            let epoch = spiral_core::recover::stamp_floor(&fresh, &first)
                .map(|floor| stamp().max(floor))
                .unwrap_or_else(&mut *stamp);
            let park = spiral_core::recover::parked_span(
                run,
                &first.item,
                epoch,
                reason,
                &factory_version,
            );
            append(store, &park);
            eprintln!("spiral runner: run {run} parked: {reason}");
        }
    }
    // The fresh read the pass or the park owes (issue #4683): the count
    // the caller holds the pop against is the projection as it stands
    // after the append, never the read the directive decided on.
    spiral_core::recover::pending_runs(&recovery_spans(store)).len()
}

// --------------------------------------------------- dispatch denial (#208)

/// The stable reason the mid-queue owner re-validation denies with
/// (issue #208): one code, on every span the check produces, so the
/// repeated refusal carries one signature.
pub const OWNER_UNRESOLVED_REASON: &str = "owner_unresolved";

/// The stable reason the subscription-runner flag gate denies with
/// (issue #162): the dispatch layer resolves the canonical flag itself
/// and refuses a subscription fleet's job when it is off - one code on
/// every span the check produces, so the repeated refusal carries one
/// signature.
pub const SUBSCRIPTION_FLAG_OFF_REASON: &str = "flag_off";

/// The identity refusal's stable reason (issue #291): the configuration
/// demanded a git identity (`fallback = "error"`) and the resolution
/// could not produce one - the same spelling on every such denial, the
/// failure one signature.
pub const IDENTITY_UNRESOLVED_REASON: &str = "identity_unresolved";

/// The identity write's refusal reason (issue #291): the resolution
/// produced an identity but the machine's git config write failed -
/// fail-closed, like the resolution's own refusal.
pub const IDENTITY_UNAPPLIED_REASON: &str = "identity_unapplied";

/// The owner's authority, re-read at the dequeue itself (issue #208):
/// the same five conditions the intake resolved under, freshly - an
/// owner the account directory no longer resolves (`unknown_email`,
/// `inactive_member`, `not_human`, `not_connected`), a directory that
/// reads not, or a defective one (duplicate accounts), all deny. Fail
/// closed and deterministic: an authority the dispatch cannot confirm
/// is an authority the dispatch does not assume. `Ok(())` for a job
/// with no owner (pre-#126 targets) and for an unwired directory - the
/// pre-#208 shapes, exactly as they behaved.
fn owner_authority(config: &RunnerConfig, job: &IntakeJob) -> Result<(), String> {
    let Some(owner) = job
        .owner
        .as_deref()
        .map(str::trim)
        .filter(|owner| !owner.is_empty())
    else {
        return Ok(());
    };
    let Some(directory) = &config.owner_directory else {
        return Ok(());
    };
    let store = spiral_store::owner_directory::OwnerDirectory::open_dir(directory)
        .map_err(|e| format!("the account directory reads not: {e}"))?;
    let accounts = store
        .accounts()
        .map_err(|e| format!("the account directory reads not: {e}"))?;
    let directory = spiral_core::owners::AccountDirectory::build(accounts)
        .map_err(|e| format!("the account directory is defective: {e}"))?;
    match directory.resolve(owner) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

// ------------------------------------------------- commit attribution (#203)

/// The run's attribution resolution (issue #203): the policy as the
/// factory wrote it plus the owner the account directory resolves -
/// the same directory read [`owner_authority`] makes, but a reading
/// that never denies: a defect, an unresolvable owner, an unwired
/// directory or a job with no owner all become the recorded fallback
/// the run completes under (the builder rides no identity env, the
/// agent identity authors, the reason rides the span). The resolution
/// happens once per run, before the builder attempts, so every
/// attempt's child env carries the same identity block the run's
/// record span names.
fn resolve_attribution(
    config: &RunnerConfig,
    job: &IntakeJob,
) -> spiral_core::commit_attribution::Attribution {
    let Some(policy) = &config.commit_attribution else {
        // The feature off: inert, no reads, no spans, exactly the
        // pre-#203 run.
        return spiral_core::commit_attribution::Attribution::default();
    };
    let owner = job
        .owner
        .as_deref()
        .map(str::trim)
        .filter(|owner| !owner.is_empty());
    let resolution = match (owner, &config.owner_directory) {
        (None, _) => spiral_core::commit_attribution::OwnerResolution::NoOwner,
        (Some(_), None) => spiral_core::commit_attribution::OwnerResolution::Unwired,
        (Some(owner), Some(directory_path)) => {
            let read = spiral_store::owner_directory::OwnerDirectory::open_dir(directory_path)
                .map_err(|e| format!("the account directory reads not: {e}"))
                .and_then(|store| {
                    store
                        .accounts()
                        .map_err(|e| format!("the account directory reads not: {e}"))
                });
            match read {
                Err(problem) => spiral_core::commit_attribution::OwnerResolution::Failed {
                    reason: spiral_core::commit_attribution::FALLBACK_DIRECTORY_UNREADABLE,
                    problem,
                },
                Ok(accounts) => {
                    match spiral_core::owners::AccountDirectory::build(accounts.clone())
                        .map_err(|e| format!("the account directory is defective: {e}"))
                    {
                        Err(problem) => spiral_core::commit_attribution::OwnerResolution::Failed {
                            reason: spiral_core::commit_attribution::FALLBACK_DIRECTORY_DEFECTIVE,
                            problem,
                        },
                        Ok(directory) => match directory.resolve(owner) {
                            Ok(identity) => {
                                // The account's display name is
                                // the author name git carries; the
                                // email is the author identity.
                                let display_name = accounts
                                    .iter()
                                    .find(|a| a.email == identity.email)
                                    .map(|a| a.display_name.clone())
                                    .filter(|name| !name.trim().is_empty());
                                spiral_core::commit_attribution::OwnerResolution::Resolved {
                                    email: identity.email,
                                    display_name,
                                }
                            }
                            Err(error) => {
                                spiral_core::commit_attribution::OwnerResolution::Unresolved(error)
                            }
                        },
                    }
                }
            }
        }
    };
    spiral_core::commit_attribution::Attribution::resolve(Some(policy), owner, resolution)
}

// ------------------------------------------------------ the drive loop

/// How often the drive loop re-reads the store for un-served manual-run
/// and retry tickets (issues #141, #174) while the queue idles: the
/// same bound the empty-queue wait uses, so a re-read costs one pass at
/// most once per idle window.
pub const FORCE_START_RECONCILE_INTERVAL_S: f64 = 30.0;

/// How often the scheduling pass re-plans without a push (issue #242):
/// the interval resolved blockers (a PR merges, a release ships) and
/// freed group caps (a run finishes) read into the line. The same
/// bound the other idle passes use, so an idle fleet re-plans at most
/// once per idle window.
pub const SCHEDULING_PASS_INTERVAL_S: f64 = 30.0;

/// The all-deferred line's park bound (issue #242), in milliseconds:
/// nothing pops, nothing runs - the park only bounds the loop's spin
/// while blockers hold, caps bind or budgets are spent. A push wakes
/// the line at once (`wait_for_push`).
pub const ALL_DEFERRED_PARK_MS: u64 = 250;

/// One scheduling pass (issue #242): fold the store's fleet, plan the
/// waiting line against the configuration, remove the parked items
/// from the queue (their park spans recorded), reorder the line into
/// the plan's dispatch order, and record the one `scheduling_decided`
/// span a *changed* plan names - an identical re-plan stamps the same
/// span id, the store's dedupe keeps it single, and the pass skips the
/// append when the id already landed. `last_span_id` is the previous
/// pass's decision span id; `deferred` (cleared and refilled) is the
/// plan's deferral set, the pop gate's skip list. Returns the new
/// decision span id (the next pass's compare), `None` when the plan
/// recorded nothing new.
fn scheduling_pass(
    queue: &JobQueue,
    store: &TraceStore,
    config: &RunnerConfig,
    tick: f64,
    last_span_id: Option<String>,
    deferred: &mut BTreeSet<String>,
) -> Option<String> {
    // Snooze expiry from the hold store before the scheduling fold
    // (issue #5965): an expired snooze emits its transition span and
    // re-enters the queue on this pass rather than lapsing unseen.
    let now_ms = (tick * 1000.0).max(0.0) as u64;
    if let Err(e) = spiral_store::operator_hold_store::sweep_snooze_expiry(store, now_ms) {
        eprintln!("spiral runner: the snooze expiry sweep failed: {e}");
    }
    let views = match crate::ingest_github::views_from_store(store) {
        Ok(views) => views,
        Err(e) => {
            eprintln!("spiral runner: the scheduling pass could not read the store: {e}");
            return None;
        }
    };
    // The plan's inputs: the waiting line's items (in queue order,
    // deduplicated), the folded fleet, the in-flight read (the current
    // job the queue carries - the fold's own in-flight items join
    // inside the planner) and the configuration.
    let waiting_refs = queue.waiting_items();
    let fleet: BTreeMap<String, SchedItem> = views
        .iter()
        .map(|(item, view)| (item.to_string(), SchedItem::of_view(item, view)))
        .collect();
    let waiting: Vec<SchedItem> = waiting_refs
        .iter()
        .filter_map(|reference| {
            views
                .iter()
                .find(|(item, _)| &item.to_string() == reference)
                .map(|(item, view)| SchedItem::of_view(item, view))
        })
        .collect();
    let mut running: Vec<String> = Vec::new();
    if let Some(current) = queue.current() {
        // The `Current.repo` is the owner/name the run started with.
        running.push(format!("{}#{}", current.repo, current.issue));
    }
    // The declared fleets' concurrent-run ceilings (issue #184): the
    // runner config's own selection carries the declarations, so the
    // plan consults them without any other read. Unwired (the
    // pre-#208 shape) plans with no caps - exactly the old behavior.
    let fleet_caps: BTreeMap<String, usize> = config
        .runner_selection
        .as_ref()
        .map(|selection| {
            selection
                .fleets
                .iter()
                .filter_map(|(name, fleet)| {
                    fleet.max_concurrent.map(|cap| (name.clone(), cap as usize))
                })
                .collect()
        })
        .unwrap_or_default();
    let plan = scheduler::plan(&waiting, &fleet, &running, &config.scheduling, &fleet_caps);

    // The parks leave the line, each recording its park span (issue
    // #242) - the fold's `parked` kind, so the item's state table
    // shows the exclusion. Only items whose job actually left record:
    // an earlier pass's park is already in the store.
    let parked_refs: BTreeSet<String> = plan.park.iter().map(|p| p.item.clone()).collect();
    let removed = queue.remove_parked(&parked_refs);
    let ts = iso(Some(tick)).unwrap_or_default();
    for park in &plan.park {
        if !removed.contains(&park.item) {
            continue;
        }
        if let Ok(item) = park.item.parse::<ItemRef>() {
            append(
                store,
                &scheduler::parked_span(
                    &item,
                    park.retries,
                    park.limit,
                    &ts,
                    &config.factory_version,
                ),
            );
        }
    }

    // The line reorders into the plan's dispatch order: scheduled
    // items first in rank order, the deferrals keeping their relative
    // order behind - the pop takes the plan's front.
    let rank: BTreeMap<String, usize> = plan
        .dispatch
        .iter()
        .enumerate()
        .map(|(index, dispatch)| (dispatch.item.clone(), index))
        .collect();
    queue.reorder_by_rank(&rank);

    // The pop gate's skip list: this pass's deferrals.
    *deferred = plan.deferred();

    // The decision span: only a *changed* plan appends (issue #242) -
    // the span id is the plan's content, so the same decisions on a
    // quiet queue do not spam the trail.
    let span = scheduler::decided_span(&plan, &ts, &config.factory_version);
    if last_span_id.as_deref() == Some(span.id.as_str()) {
        return None;
    }
    append(store, &span);
    Some(span.id)
}

/// The force-start reconcile (issue #141): the runner queue lives in
/// this process, while the manual-run invocations - the JSON API, the
/// desktop button, a later CLI - only ever append the `force_started`
/// span to the trace store. The span is the cross-process queue
/// ticket, and this read is what turns it into one elevated queue
/// entry: an un-served span (`force_start::pickup` - no later
/// `run_started` or `queued` span names it served), whose item neither
/// waits in this queue nor runs right now. The enqueue is the gate's
/// enqueue shape: the queue's head slot, the `queued` span that makes
/// the ticket served forever (an intake restart re-serves only a
/// ticket whose job died with it), and the queue-ack comment -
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
        let mut job = spiral_core::force_start::job(&item, &force_span.id, now);
        let repo_key = format!("{}/{}", item.owner, item.repo);
        // The manual path resolves like every other enqueue (issue
        // #208): the target's explicit selection, the workspace's own
        // configuration, the labeled fallback - with the fleet's
        // access check against the target's own owner (the principal
        // the manual job carries no resolved copy of). A refusal is
        // deterministic and never a rerun: one `run_denied` span on
        // the trail (stable `reason` signing), no queue entry, no ack
        // comment, and the ticket reads served forever (`pickup`
        // counts the denial).
        let via = match &config.runner_selection {
            None => {
                // No selections wired - exactly the pre-#208 behavior:
                // the manual job queues without a runner label.
                None
            }
            Some(selection) => {
                let fleets = selection.fleets.clone();
                let mut selector = RunnerSelector::new(move |name: &str| fleets.get(name).cloned());
                // Run number 0 marks the refusal: no queue entry was
                // ever assigned a run.
                let run = 0;
                match selection.resolve_and_authorize(
                    &mut selector,
                    &config.home.workspace_runners,
                    &config.home.runner_default,
                    &repo_key,
                    None,
                ) {
                    Ok(resolution) => {
                        job.runner = Some(resolution.runner.clone());
                        Some(resolution)
                    }
                    Err((_, error)) => {
                        let ts = iso(Some(now)).unwrap_or_default();
                        append(
                            store,
                            &run_denied_span(
                                &item,
                                run,
                                &ts,
                                &config.factory_version,
                                error.code(),
                                selection.owners.get(&repo_key).map(String::as_str),
                                &error.to_string(),
                            ),
                        );
                        eprintln!(
                            "spiral runner: manual run {item} denied: {} ({})",
                            error.code(),
                            error
                        );
                        continue;
                    }
                }
            }
        };
        let (run, position) = queue.push_elevated(job.clone());
        let mut queued = spiral_core::force_start::queued_span(
            &item,
            run,
            force_span,
            now,
            &config.factory_version,
        );
        // The requested model (issue #190): the chain entry this queue
        // will dispatch onto - the same resolution `run_started` stamps
        // (`next_model`), written at enqueue like the fleet resolution
        // rides. An empty chain stamps nothing: the span carries no
        // `model`, never an empty string.
        if let Some(model) = next_model(&chain_for_item(store, &item, &config.chain), 0) {
            if !model.is_empty() {
                queued
                    .attrs
                    .insert("model".into(), serde_json::json!(model));
            }
        }
        // The runner resolution (issue #208): the fleet and the
        // resolution's step ride the record - `runner` always (the job
        // carries), `runner_via` when the selection resolved it (an
        // unwired selection leaves the label off, as before).
        if let Some(runner) = job.runner.as_deref() {
            queued
                .attrs
                .insert("runner".into(), serde_json::json!(runner));
        }
        if let Some(resolution) = &via {
            queued.attrs.insert(
                "runner_via".into(),
                serde_json::json!(resolution.source.as_str()),
            );
        }
        append(store, &queued);
        // The ack comment (issue #41's shape), warn-only: the operator
        // sees the elevated position and the current run, the run takes
        // the queue's front when the current one exits.
        let current = queue.current();
        let message = queue_ack_message(&job, position, current.as_ref(), now);
        let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
        let _ = github.comment(
            &repo_full,
            job.item.issue,
            &queued_ack_comment(
                run,
                &chain_for_item(store, &item, &config.chain),
                &message,
                &config.home.marker,
            ),
        );
        enqueued += 1;
        eprintln!("spiral runner: manual run {item} enqueued (run {run}, position {position})");
    }
    enqueued
}

/// The prompt material of one rerun (issue #174): the issue's webhook
/// shape, read live from the issue the work item names - a retry queues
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
/// process, while the rerun invocations - the JSON API's retry endpoint,
/// the dashboard button - only ever append the `retry_initiated` span
/// with the failing run's facts and, since this issue, the operator's
/// follow-up steering. The span is the cross-process queue ticket, and
/// this read turns it into one normal-priority queue entry: an un-served
/// span (`retry::pickup` - no later `run_started` or `queued` span names
/// it served), whose item neither waits in this queue nor runs right
/// now (an in-flight or queued attempt is the enqueue's own guard; the
/// API's plan rejected the run-colliding submissions already). The
/// enqueue mirrors the manual-run reconcile: the queue's `push` (a
/// retry re-queues, it does not jump the line), the `queued` span that
/// makes the ticket served forever, and the queue-ack comment -
/// warn-only, exact [`queue_ack_message`]'s shape, so the operator sees
/// the rerun's position. The serve reads the issue's material live
/// (`retry_payload`); a failed read serves nothing this pass - the
/// ticket stays un-served and the next pass retries the read, so a
/// rerun never starts without the original context beside its
/// follow-up. Each pass returns the entries it enqueued.
// ----------------------------------------------------- checkpoints (#160)
/// The pause's deadline sweep (issue #160): every open record whose
/// deadline has passed leaves the anti-forever-pause contract - one
/// `checkpoint_expired` span (the fold's one-gate move,
/// `AwaitingInput` → `Failed`), one fail comment naming the expiry,
/// and the record rewritten `expired` so later passes and later
/// resumes read the same verdict. An unopenable store, a record the
/// reader refuses (unknown schema, fail-closed) or an item the
/// comment could not reach is a skip, not a crash: the sweep repeats
/// next empty window.
///
/// The store read decides the move, never the trail alone: a record
/// the fold already failed (cancelled by an operator's span) is left
/// to the record's own status - the sweep expires only still-open
/// records. Returns the count of records it expired.
pub fn sweep_expired_checkpoints(
    github: &dyn GitHub,
    store: &TraceStore,
    config: &RunnerConfig,
    now: f64,
) -> usize {
    let checkpoints = match spiral_store::checkpoint_store::CheckpointStore::open(store.home()) {
        Ok(checkpoints) => checkpoints,
        Err(error) => {
            eprintln!("spiral runner: checkpoint sweep: the store did not open ({error})");
            return 0;
        }
    };
    let records = match checkpoints.list() {
        Ok(records) => records,
        Err(error) => {
            eprintln!("spiral runner: checkpoint sweep: the listing failed ({error})");
            return 0;
        }
    };
    let version = &config.factory_version;
    let ts = iso(Some(now)).unwrap_or_default();
    let mut expired = 0usize;
    for record in records {
        if record.status != spiral_core::checkpoint::CheckpointStatus::Open
            || !spiral_core::checkpoint::past_deadline(&record, now)
        {
            continue;
        }
        let item = match record.item.parse::<ItemRef>() {
            Ok(item) => item,
            Err(_) => continue,
        };
        let repo_full = format!("{}/{}", item.owner, item.repo);
        append(
            store,
            &checkpoint_expired_span(&item, record.run, &record.token, &ts, version),
        );
        let mut ended = record.clone();
        ended.close(
            spiral_core::checkpoint::CheckpointStatus::Expired,
            None,
            &ts,
        );
        let _ = checkpoints.save(&ended);
        let _ = github.comment(
            &repo_full,
            item.issue,
            &report_comment(
                Phase::Fail,
                record.run,
                "none",
                &format!(
                    "The checkpoint expired (issue #160): the pause deadline \
                     `{}` passed with no answer - the run failed and the \
                     slot it held is free. Reopening the issue queues it \
                     fresh.",
                    record.deadline.as_deref().unwrap_or("unknown"),
                ),
                &config.home.marker,
            ),
        );
        expired += 1;
    }
    if expired > 0 {
        eprintln!("spiral runner: checkpoint sweep expired {expired} pause(s)");
    }
    expired
}

/// Queue the resume of every open pause a person has answered (issue
/// #4982). The job is for the item the record names, never one the
/// request chose. Nothing is queued unless the item still waits on this
/// very pause and its issue is open. A failed issue read leaves the
/// record for the next pass. Returns how many resumes it queued.
pub fn sweep_answered_checkpoints(
    queue: &JobQueue,
    github: &dyn GitHub,
    store: &TraceStore,
    now: f64,
) -> usize {
    let records = spiral_store::checkpoint_store::CheckpointStore::open(store.home())
        .ok()
        .and_then(|checkpoints| checkpoints.list().ok())
        .unwrap_or_default();
    let mut queued = 0usize;
    for record in records {
        let Some(answer) = record.answer.as_deref() else {
            continue;
        };
        if record.status != spiral_core::checkpoint::CheckpointStatus::Open {
            continue;
        }
        let Ok(item) = record.item.parse::<ItemRef>() else {
            continue;
        };
        if !due_to_requeue(queue, &item) {
            continue;
        }
        // Denied, cancelled, closed or run again since: the answer is stale.
        let spans = store.read_item(&item).spans;
        let paused_at = spans
            .iter()
            .find(|span| {
                span.kind == "checkpoint"
                    && span.attrs.get("token").and_then(serde_json::Value::as_str)
                        == Some(record.token.as_str())
            })
            .map(|span| &span.ts);
        if spiral_core::state::fold(&spans).state
            != Some(spiral_core::state::ItemState::AwaitingInput)
            || paused_at.is_none_or(|paused| {
                spans
                    .iter()
                    .any(|span| span.kind == "run_started" && &span.ts > paused)
            })
        {
            continue;
        }
        let repo_full = format!("{}/{}", item.owner, item.repo);
        let issue = match github.issue(&repo_full, item.issue) {
            Ok(issue) => issue,
            Err(error) => {
                eprintln!(
                    "spiral runner: answered checkpoint {item}: the issue read failed ({error})"
                );
                continue;
            }
        };
        if issue.state != "open" {
            continue;
        }
        let mut payload = retry_payload(&issue, &repo_full, None);
        payload["resume"] = serde_json::json!({"token": record.token, "answer": answer});
        // A run id already on the trail would dedup the new spans away.
        bump_run_ids(spans.iter().filter_map(|span| span.run).max().unwrap_or(0));
        queue.push_elevated(IntakeJob {
            item,
            event: "retry".into(),
            action: "requeue".into(),
            delivery: record.token.clone(),
            queued_epoch: now,
            payload: Some(payload),
            owner: None,
            runner: None,
            model: None,
            force_start: false,
            stage: String::new(),
            step: String::new(),
        });
        queued += 1;
    }
    queued
}

/// The quota wait's sweep (issue #158), the mirror of the checkpoint
/// deadline's: every open record that outlived its move leaves the
/// anti-forever-wait contract - a record past its deadline is one
/// `quota_expired` span (the fold's one-gate move, `AwaitingInput` →
/// `Failed`), one fail comment naming the expiry, the record rewritten
/// `expired`; a record whose window passed while it was unheld (a
/// restart dropped the side line, a busy line missed its turn) is
/// requeued - the record's own payload rides, the resume token
/// stamped, a fresh run id carries the line on. A record still inside
/// its window and not due is nobody's move. An unopenable store, a
/// record the reader refuses (unknown schema, fail-closed), an
/// unparseable item or a job the queue already holds is a skip, not a
/// crash: the sweep repeats next empty window. Returns the count of
/// records it moved (expired or requeued).
pub fn sweep_quota_retries(
    queue: &JobQueue,
    github: &dyn GitHub,
    store: &TraceStore,
    config: &RunnerConfig,
    now: f64,
) -> usize {
    let retries = match spiral_store::retry_store::RetryStore::open(store.home()) {
        Ok(retries) => retries,
        Err(error) => {
            eprintln!("spiral runner: quota sweep: the store did not open ({error})");
            return 0;
        }
    };
    let records = match retries.list() {
        Ok(records) => records,
        Err(error) => {
            eprintln!("spiral runner: quota sweep: the listing failed ({error})");
            return 0;
        }
    };
    let holds = Holds {
        github,
        store,
        marker: &config.home.marker,
        factory_version: &config.factory_version,
    };
    let ts = iso(Some(now)).unwrap_or_default();
    let mut moved = 0usize;
    for record in records {
        // The sweep runs between runs, so a resume still in flight here
        // is one whose run was lost (issue #4686).
        let lost = record.handover == Some(spiral_core::quota::Handover::InFlight);
        if record.status != spiral_core::quota::RetryStatus::Open && !lost {
            continue;
        }
        let item = match record.item.parse::<ItemRef>() {
            Ok(item) => item,
            Err(_) => continue,
        };
        if lost {
            if due_to_requeue(queue, &item) {
                let end = ResumeEnd::Lost(spiral_core::quota_hold::REASON_INTERRUPTED);
                holds.finish_resume(&item, &record.token, end, &ts);
                let reason = spiral_core::quota_hold::REASON_INTERRUPTED;
                holds.intercept(&item, record.run, reason, &ts);
                moved += 1;
            }
            continue;
        }
        if record.cancel_requested_at.is_some() {
            cancel_quota_wait(&holds, &item, &record.token, record.run, &ts);
            moved += 1;
            continue;
        }
        if record.past_deadline(now) {
            // The deadline's expiry (issue #158): the wait outlived its
            // contract - the record closes `expired` and the item
            // fails in place, the fold's one-gate move beside it.
            let repo_full = format!("{}/{}", item.owner, item.repo);
            holds.end_wait(&item, &record.token, Ending::Expired, &ts);
            let _ = github.comment(
                &repo_full,
                item.issue,
                &report_comment(
                    Phase::Fail,
                    record.run,
                    "none",
                    &format!(
                        "The quota wait expired (issue #158): the pause deadline \
                         `{}` passed with no window to resume in - the run \
                         failed and the slot it held is free. Reopening the \
                         issue queues it fresh.",
                        record.deadline,
                    ),
                    &config.home.marker,
                ),
            );
            moved += 1;
            continue;
        }
        // The requeue half: a record whose window passed (the pause is
        // due but its side line is gone - a restart between the park
        // and the resume) requeues from the record's own payload. A
        // record still waiting its window out is nobody's move; one
        // the queue or a run already holds is being served.
        if record.reset_at_epoch > now || !due_to_requeue(queue, &item) {
            continue;
        }
        // A wait that asked for a confirmation stays until it has one,
        // or until the setting no longer asks (issue #4686).
        if record.awaiting_confirmation
            && record.confirmed_at.is_none()
            && config.hold_resume == spiral_core::quota_hold::HoldResume::Confirm
        {
            continue;
        }
        if let Some(job) = spiral_core::quota::requeue_job(&record, now) {
            // At the head, like the side line's own resume: its wait is
            // already served.
            let (run, position) = queue.push_elevated(job);
            eprintln!(
                "spiral runner: quota sweep requeued wait `{}` for {item} \
                 (run {run}, position {position})",
                record.token,
            );
            moved += 1;
        }
    }
    if moved > 0 {
        eprintln!("spiral runner: quota sweep moved {moved} wait(s)");
    }
    moved
}

/// Whether an open quota wait carries a request of `spiral holds`.
fn operator_request_waits(store: &TraceStore) -> bool {
    spiral_store::retry_store::RetryStore::open(store.home())
        .ok()
        .and_then(|retries| retries.list().ok())
        .is_some_and(|records| {
            records.iter().any(|record| {
                record.status == spiral_core::quota::RetryStatus::Open
                    && (record.cancel_requested_at.is_some() || record.confirmed_at.is_some())
            })
        })
}

/// Ends a quota wait as cancelled (issues #158, #4686) and says so on
/// the issue: the one path of the cancel payload, the operator's
/// `spiral holds cancel` met by the sweep, and the same met at a resume.
fn cancel_quota_wait(holds: &Holds<'_>, item: &ItemRef, token: &str, run: u64, ts: &str) {
    if !holds.end_wait(item, token, Ending::Cancelled, ts) {
        return;
    }
    let _ = holds.github.comment(
        &format!("{}/{}", item.owner, item.repo),
        item.issue,
        &report_comment(
            Phase::Fail,
            run,
            "none",
            &format!(
                "The quota wait was cancelled (issue #158): the pause \
                 `{token}` ended with no retry - the run failed. Reopening \
                 the issue queues it fresh."
            ),
            holds.marker,
        ),
    );
}

/// The stable code of a resume whose model the chain no longer holds.
pub const RESUME_MODEL_UNAVAILABLE: &str = "quota_resume_model_unavailable";

/// End a wait whose bound model is gone (issue #5037). The wait closes, or
/// the sweep would requeue it into the same refusal forever.
fn refuse_unbound_resume(
    holds: &Holds<'_>,
    record: &spiral_core::quota::RetryCheckpoint,
    item: &ItemRef,
    run: u64,
    owner: Option<&str>,
    ts: &str,
) {
    let model = display_model(&record.model);
    let token = &record.token;
    let why = format!(
        "the resume of quota wait `{token}` was refused \
         ({RESUME_MODEL_UNAVAILABLE}): the paused run used `{model}`, which \
         `models.chain` no longer offers"
    );
    append(
        holds.store,
        &run_denied_span(
            item,
            run,
            ts,
            holds.factory_version,
            RESUME_MODEL_UNAVAILABLE,
            owner,
            &why,
        ),
    );
    if !holds.end_wait(item, token, Ending::Cancelled, ts) {
        return;
    }
    let _ = holds.github.comment(
        &format!("{}/{}", item.owner, item.repo),
        item.issue,
        &report_comment(
            Phase::Fail,
            run,
            "none",
            &format!(
                "`{RESUME_MODEL_UNAVAILABLE}`: {why}. No other model was \
                 substituted. Reopening the issue queues it fresh."
            ),
            holds.marker,
        ),
    );
}

/// The line's availability, the retry reconcile's shape (issue #174):
/// an item already queued is being served, an item in flight waits
/// for the queue to free - a sweep never double-queues a resume.
fn due_to_requeue(queue: &JobQueue, item: &ItemRef) -> bool {
    if queue.contains_item(item) {
        return false;
    }
    !queue.current().is_some_and(|current| {
        current.repo == format!("{}/{}", item.owner, item.repo) && current.issue == item.issue
    })
}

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
        // contract) - stderr once per pass, the next pass re-reads.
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
        let mut queued =
            spiral_core::retry::queued_span(&item, run, retry_span, now, &config.factory_version);
        // The requested model (issue #190): the chain entry this queue
        // will dispatch onto - the same resolution `run_started` stamps
        // (`next_model`), written at enqueue like the fleet resolution
        // rides. An empty chain stamps nothing: the span carries no
        // `model`, never an empty string.
        if let Some(model) = next_model(&chain_for_item(store, &item, &config.chain), 0) {
            if !model.is_empty() {
                queued
                    .attrs
                    .insert("model".into(), serde_json::json!(model));
            }
        }
        append(store, &queued);
        // The ack comment (issue #41's shape), warn-only: the operator
        // sees the rerun's position and the current run, the run takes
        // the queue's turn when the current one exits.
        let current = queue.current();
        let message = queue_ack_message(&job, position, current.as_ref(), now);
        let _ = github.comment(
            &repo_full,
            job.item.issue,
            &queued_ack_comment(
                run,
                &chain_for_item(store, &item, &config.chain),
                &message,
                &config.home.marker,
            ),
        );
        enqueued += 1;
        eprintln!("spiral runner: retry {item} enqueued (run {run}, position {position})");
    }
    enqueued
}

/// The runner thread's loop (issue #41): pop a job, run it, until
/// `stop`. `now` is the injected clock; `park` is what an empty queue
/// does - the shipped thread waits on the queue's condvar (bounded,
/// re-checking `stop`), the tests' park is a no-op while their `stop`
/// closes in after the last job. Returns the runs served.
/// Dispatch-boundary sender re-validation (issue #6191): when `revalidate`
/// is `Some(check)`, every job leaving the queue — including queued
/// follow-up items that carry a sender's answer or choice (`issue_comment`
/// jobs with their own payload and sender) — is re-validated individually
/// at its own dequeue, immediately before [`run_one`] could spawn an
/// agent, create a worktree, branch or pull request, or touch
/// labels/comments.
///
/// On a negative look (`check` returns `Some(reason)`):
/// - the job has already left the queue (`try_pop` removed it) and is
///   NEVER requeued — it leaves visibly rather than lingering pending;
/// - a `job_cancelled` span carrying `attrs.reason` is appended to the
///   trace store, so the state fold moves the item `Queued` -> `Cancelled`
///   with `ItemView::cancel_reason` set;
/// - `run_one` is never called: no lease is requested, `queue.current`
///   (the single in-flight execution slot) is never set, no process is
///   spawned, and the slot is free for the next job on the next pass;
/// - the run id is never pushed into `view.runs` (the span's `run` field
///   is `None`), so scorecards never absorb a run that never ran.
///
/// The dispatch-boundary hook runs holding NO queue mutex (lock-order
/// audit in the loop body below).
pub type DispatchRevalidation<'a> = &'a dyn Fn(&IntakeJob) -> Option<String>;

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
    revalidate: Option<DispatchRevalidation<'_>>,
) -> u64 {
    let mut served = 0u64;
    // Run control (issue #4678): the store look, the held queue a
    // restart left behind, and run ids past every one on a trail.
    let mut watch = run_control::Watch::default();
    let mut read_failed: BTreeMap<ItemRef, (f64, u32)> = BTreeMap::new();
    run_control::restore_held(queue, store, config, now);
    // Turns an earlier runner could not end are stopped before anything
    // is dequeued (issue #4679).
    run_control::recover_unstopped(store, now);
    // A run its dead runner never ended is closed, so it cannot read as
    // in flight for good (issue #5242).
    run_control::settle_abandoned(store, config, now);
    // The reconcile's last look (issues #141, #174): bounded like the
    // empty-queue wait, so an idle loop never spins on the store.
    let mut last_reconcile = f64::NEG_INFINITY;
    let ledger = OwnershipStore::new(store.home());
    let mut ledger_down = false;
    let mut last_request_sweep = f64::NEG_INFINITY;
    // The loud park's dedupe (issue #210): (item, run, reason) pairs
    // the loop already named on stderr - a spinning park stays silent
    // after its first line, a new park (or a new reason) shouts again.
    let mut parked_notices: BTreeSet<(String, u64, String)> = BTreeSet::new();
    // The delivery refusals' count (issue #175): (failures, last bytes,
    // last limit) per item - a run whose envelope the bound refuses
    // requeues and retries (a quieter trail shrinks the envelope), and
    // a line that refuses the threshold times in a row parks instead.
    // A delivery that succeeds clears the count: the item reads
    // healthy again, never parked behind a stale blip. The retry
    // itself is a fresh run (`push_elevated`), never the spent id -
    // the refused attempt's trail is complete, and the fresh run's
    // spans must not dedup into it.
    let mut delivery_failures: BTreeMap<String, (u32, u64, u64)> = BTreeMap::new();
    // The pull side line (issue #205): jobs a throttled pull parked -
    // keyed by the epoch each re-dispatches. The popped job has left
    // the waiting line; the side line holds it (its run id) until the
    // window it named has passed, then the loop-top resume requeues it
    // at the head - the line's order restored by due time.
    let mut pull_parked: BTreeMap<u64, Vec<(IntakeJob, u64)>> = BTreeMap::new();
    // The quota side line (issue #158): jobs a quota wait parked -
    // keyed by the epoch each resumes at, the entry carrying the run
    // id the pause wore and the token the record speaks, the payload
    // stamped with the resume request. The pause released the slot and
    // recorded the durable record already; the side line is only the
    // in-loop timer. A restart drops it - the sweep's requeue half
    // requeues from the record, the durability the store carries.
    let mut retry_parked: BTreeMap<u64, Vec<(IntakeJob, u64, String)>> = BTreeMap::new();
    // The burst being waited out (issue #205): when it opened (the
    // first park's clock), the reason it opened with, and how many
    // parks it has taken - the one resume summary span reads it.
    let mut burst: Option<(f64, String, u64)> = None;
    // The scheduling pass's clock (issue #242): the pass re-plans on a
    // push or once per interval - and only when the factory arms it;
    // the default configuration runs the loop exactly as before.
    let scheduling_on = !config.scheduling.is_absent();
    let mut last_pass = f64::NEG_INFINITY;
    let mut last_plan_span: Option<String> = None;
    let mut deferred: BTreeSet<String> = BTreeSet::new();
    loop {
        if stop() {
            // The stop handoff (issue #205): every throttled job
            // requeues - the line is exactly what the next host reads.
            reinject_pull_parked(queue, &mut pull_parked);
            return served;
        }
        // The drain (issue #155): the flag is seen only between runs -
        // the in-flight run above finished recording before the loop
        // came back here, so a drain never interrupts a healthy run
        // and never marks it failed. The waiting jobs stay where they
        // are; the draining host re-homes them (fresh run ids) with
        // the reloaded wiring.
        if queue.is_draining() {
            // The thread lease's drain pass (issue #4689, step 6): the
            // reconciliation runs here, on the scheduling pass - the
            // leases whose owner is no longer this host's live run (a
            // takeover's superseded run, a stale startup leftover)
            // release without a process restart, and every decision is
            // named. The waiting jobs themselves hand over through the
            // reload's requeue half - a fresh run id per job is the
            // 'starts the queued message under a new owner' arm the
            // lease's trail records there (the intake's requeue span).
            reinject_pull_parked(queue, &mut pull_parked);
            let span_view = {
                let read = store.reader();
                spiral_core::lease::fold_leases(&read.fleet_spans())
            };
            let ts = epoch_of(now());
            let release_spans = spiral_core::lease::reconcile(
                &span_view,
                queue.current().map(|current| current.run),
                |lease| {
                    spiral_core::lease::lease_released_span(
                        &lease.thread,
                        lease.owner,
                        lease.item.as_deref(),
                        ts,
                        spiral_core::lease::ReleaseReason::Reconciled,
                        &config.factory_version,
                    )
                },
            );
            for span in &release_spans {
                append(store, span);
                append(
                    store,
                    &spiral_core::lease::delivery_decided_span(
                        "runner",
                        None,
                        None,
                        ts,
                        "released_and_started",
                        "drain reconciliation released the ended owner's hold",
                        &config.factory_version,
                    ),
                );
            }
            return served;
        }
        // The pull side line's resume (issue #205): entries whose
        // window has passed requeue at the head (their run ids kept),
        // and the burst's one summary span lands exactly then - how
        // many jobs the throttle parked, the reason it named, the
        // seconds the line waited out. One span per burst, on the
        // first resumed run's trail.
        if !pull_parked.is_empty() {
            let tick = now();
            let due: Vec<(IntakeJob, u64)> = pull_parked
                .range(..=(tick as u64))
                .flat_map(|(_, entries)| entries.iter().cloned())
                .collect();
            if !due.is_empty() {
                let expired: Vec<u64> = pull_parked
                    .keys()
                    .copied()
                    .take_while(|key| *key <= tick as u64)
                    .collect();
                for key in expired {
                    pull_parked.remove(&key);
                }
                queue.set_parked(&pull_parked);
                if let Some((opened, reason, parked)) = burst.take() {
                    let (job, run) = due.first().expect("a due entry");
                    let gate_open = sandbox
                        .map(|runtime| runtime.pull_gate(&job.item, tick).is_ok())
                        .unwrap_or(true);
                    if gate_open {
                        let ts = iso(Some(tick)).unwrap_or_default();
                        append(
                            store,
                            &sandbox_burst_span(
                                &job.item,
                                *run,
                                parked,
                                &reason,
                                (tick - opened) as u64,
                                &ts,
                                &config.factory_version,
                            ),
                        );
                    } else {
                        // The window is under way again (a resumed run
                        // struck a fresh 429 between resumes): the
                        // burst continues - its summary rides the next
                        // resume.
                        burst = Some((opened, reason, parked));
                    }
                }
                // The earliest due requeues last, so it takes the head
                // of the line - the bursts' order restored by due time
                // (requeue_front inserts at the front).
                for (job, run) in due.into_iter().rev() {
                    queue.requeue_front(job, run);
                }
            }
        }
        // The quota side line's resume (issue #158): entries whose wait
        // is out requeue at the head - a fresh run id (the pause's run
        // finished recording; a re-served id would dedup its spans into
        // a lie) and only while the record is still open: a wait a
        // cancel or an expiry closed during the pause drops out here,
        // its verdict already on the trail.
        if !retry_parked.is_empty() {
            let tick = now();
            let mut due: Vec<(IntakeJob, u64, String)> = Vec::new();
            let due_keys: Vec<u64> = retry_parked
                .keys()
                .copied()
                .take_while(|key| *key <= tick as u64)
                .collect();
            for key in due_keys {
                if let Some(entries) = retry_parked.remove(&key) {
                    due.extend(entries);
                }
            }
            if !due.is_empty() {
                let reader = spiral_store::retry_store::RetryStore::open(store.home());
                // The latest due requeues first, the earliest last - the
                // line's order restored by due time (push_elevated
                // inserts at the front, so the earliest due takes the
                // head).
                for (job, run, token) in due.into_iter().rev() {
                    let still_open = reader
                        .as_ref()
                        .ok()
                        .and_then(|retries| retries.load(&token).ok().flatten())
                        .is_some_and(|record| {
                            record.status == spiral_core::quota::RetryStatus::Open
                        });
                    // Open is only half the gate (issue #158): the other
                    // requeue path - the restart sweep - may already
                    // hold this wait's job. Both paths read the record
                    // open in the same gap; a line with two copies of
                    // the same wait serves a denial as its second run.
                    // The sweep's own shape answers here too: served.
                    if still_open && due_to_requeue(queue, &job.item) {
                        let fresh = queue.push_elevated(job).0;
                        eprintln!(
                            "spiral runner: run {run}'s quota wait ended - \
                             requeued as run {fresh}"
                        );
                    }
                }
            }
        }
        // An operator's request on a wait (issue #4686) is acted on
        // between two runs: a line that never goes idle would otherwise
        // leave it unread. Once per interval, so a resume that is refused
        // (no lease, no checkout) cannot hold the line's head; and never
        // while a throttled pull is parked, whose job the queue does not
        // show.
        if pull_parked.is_empty() && operator_request_waits(store) {
            let tick = now();
            if tick >= last_request_sweep + FORCE_START_RECONCILE_INTERVAL_S {
                last_request_sweep = tick;
                sweep_quota_retries(queue, github, store, config, tick);
            }
        }
        // The turn-start checkpoint recovery (issue #4683): before the
        // queue advances, the interrupted runs walk back. One directive
        // a pass, the projection read fresh at the head and again after
        // every append; while the count stands the pop holds - the
        // queue advances on settled or parked runs only, so the line
        // never runs the job behind a run that was not making progress.
        // The stamp clock is read only when a directive appends.
        if recovery_stage(store, queue, config, &mut *now) > 0 {
            continue;
        }
        // The scheduling pass (issue #242): before the pop, when the
        // configuration arms it. A push re-plans at once; the interval
        // re-plans so resolved blockers and spent group caps reach the
        // line even when nothing was pushed. The pass reorders the
        // waiting line, removes the parked items and records the one
        // decision span a changed plan names.
        if scheduling_on {
            let tick = now();
            if queue.take_pushed() || tick >= last_pass + SCHEDULING_PASS_INTERVAL_S {
                last_pass = tick;
                last_plan_span =
                    scheduling_pass(queue, store, config, tick, last_plan_span, &mut deferred);
                // The thread lease's reconciliation (issue #4689, step 6)
                // rides the same pass: leases whose owner run is no
                // longer the recorded live owner (a takeover's
                // superseded run, a stale startup leftover) release
                // here, without a process restart - the release spans
                // land in the fleet stream, the deliveries get named.
                let lease_view = {
                    let read = store.reader();
                    spiral_core::lease::fold_leases(&read.fleet_spans())
                };
                let release_spans = spiral_core::lease::reconcile(
                    &lease_view,
                    queue.current().map(|current| current.run),
                    |lease| {
                        spiral_core::lease::lease_released_span(
                            &lease.thread,
                            lease.owner,
                            lease.item.as_deref(),
                            tick as u64,
                            spiral_core::lease::ReleaseReason::Reconciled,
                            &config.factory_version,
                        )
                    },
                );
                for span in &release_spans {
                    append(store, span);
                    append(
                        store,
                        &spiral_core::lease::delivery_decided_span(
                            "runner",
                            None,
                            None,
                            tick as u64,
                            "released_and_started",
                            "reconciliation released the ended owner's hold",
                            &config.factory_version,
                        ),
                    );
                }
            }
        }
        // The operator's controls (issue #4678): accepted resumes and
        // continuations join the line, and while an interrupted run
        // holds the queue only they are dispatched.
        let control = watch.scan(store);
        // The clock is read only when there is a ticket to serve.
        if pull_parked.is_empty() && !control.tickets.is_empty() {
            reconcile_control(queue, github, store, &control, &mut read_failed, now());
        }
        let holding = !control.held.is_empty();
        if holding {
            queue.set_mirror(Some(run_control::held_path(store)));
        }
        // The pop: the scheduler's line skips the plan's deferrals in
        // place (issue #242); without the configuration the pop is
        // exactly the shipped first-in-first-out one.
        // No job leaves the line while its run could not be claimed
        // (issue #4679): it waits for the ledger, it is not spent.
        if !queue.is_empty() {
            let answer = run_recheck::retried(|| ledger.writable());
            if let Err(e) = &answer {
                if !ledger_down {
                    eprintln!("spiral runner: the ownership ledger is unwritable, waiting: {e}");
                }
            }
            ledger_down = answer.is_err();
        }
        let popped = if ledger_down {
            None
        } else if holding {
            queue.pop_continuation(&control.held)
        } else if scheduling_on {
            queue.pop_scheduled(&deferred)
        } else {
            queue.try_pop()
        };
        // Released and drained: nothing is left to keep.
        if !holding && queue.is_empty() {
            queue.set_mirror(None);
        }
        let Some((job, run)) = popped else {
            // The queue is empty (or every waiting job is deferred):
            // the reconciles look once per idle window
            // (issues #141 and #174) - the manual-run and retry
            // spans land in the store while nothing runs, and this pass
            // turns them into queue entries the next pop takes. A fully deferred
            // line parks briefly (issue #242): bounded - a push or the
            // next pass's re-plan wakes the line, and a pop here would
            // run a job the plan holds.
            let tick = now();
            // Nothing is running here, so a stop still unanswered has
            // no run to reach.
            for item in &control.pending_stops {
                run_control::settle_orphan_stop(store, config, item, tick);
            }
            for item in &control.stranded {
                run_control::settle_stranded(store, item, tick);
            }
            if tick >= last_reconcile + FORCE_START_RECONCILE_INTERVAL_S {
                last_reconcile = tick;
                reconcile_manual_runs(queue, github, store, config, tick);
                reconcile_retries(queue, github, store, config, tick);
                // The pause's deadline sweep (issue #160): the same
                // idle window the reconciles ride - a pause the
                // deadline passed leaves the line even when nothing
                // else wakes it.
                sweep_expired_checkpoints(github, store, config, tick);
                if pull_parked.is_empty() {
                    sweep_answered_checkpoints(queue, github, store, tick);
                }
                // The quota wait's sweep (issue #158): the same idle
                // window - a wait the deadline passed expires, a wait
                // whose window passed unheld requeues, even when
                // nothing else wakes the line. Not while a throttled
                // pull is parked: the queue does not show its job.
                if pull_parked.is_empty() {
                    sweep_quota_retries(queue, github, store, config, tick);
                }
            }
            if park_idle {
                if ledger_down {
                    std::thread::sleep(CONTROL_POLL);
                } else if scheduling_on && !queue.is_empty() && !holding {
                    // A fully deferred line (issue #242): a bounded
                    // park that pops nothing - a push or the next
                    // interval's re-plan wakes the line.
                    queue.wait_for_push(std::time::Duration::from_millis(ALL_DEFERRED_PARK_MS));
                } else if holding && !queue.is_empty() {
                    // A held line (issue #4678) waits on the operator,
                    // whose request arrives through the store.
                    std::thread::sleep(CONTROL_POLL);
                } else {
                    // A wait that pops nothing (issue #4686): the job a
                    // reconcile just queued, or a push that ends the
                    // wait, is the next pass's to take. Bounded short:
                    // an operator's request arrives through the store.
                    queue.wait_for_push(CONTROL_POLL);
                }
            }
            continue;
        };
        // Dispatch-boundary lock-order audit (issue #6191):
        // `queue.try_pop()` above already released `inner.jobs`'s mutex
        // before returning (its guard drops inside `try_pop`), and
        // `inner.current` is only locked inside `run_one` / `set_current`
        // below. So `check(&job)` runs holding NO queue mutex, NO intake
        // state lock (the runner never holds `IntakeState`), NO
        // credential-lease lock and NO assignment-rotation lock. The only
        // lock taken on the cancel path is the trace store's internal
        // append lock — released before the next `try_pop` — matching the
        // producer's order (intake releases `jobs` in `push` before
        // appending spans, never holding `jobs` across `store.append`).
        // A job queued behind a message whose handling holds a lock can
        // therefore never deadlock this dispatcher, and the second look
        // cannot block on anything the waiting job itself holds.
        if let Some(check) = revalidate {
            if let Some(reason) = check(&job) {
                let ts = iso(Some(now())).unwrap_or_default();
                let span = spiral_core::intake::job_cancelled_span(
                    &job,
                    run,
                    &reason,
                    &ts,
                    &config.factory_version,
                );
                append(store, &span);
                eprintln!(
                    "spiral runner: cancelled queued job {} (run {run}) at dispatch: {reason}",
                    job.item
                );
                continue;
            }
        }
        // The dequeue-time pin (issues #107, #210): the rotation hands
        // the dequeued run its agent, and the run's credential lease
        // rides that agent's credential for the run's whole duration.
        // A configured rotation that cannot dispatch parks the job
        // with its reason (the loud #210 posture - a silent unpinned
        // fallback never outranks a configured pool); an unconfigured
        // rotation dispatches exactly as before.
        let pinned = match config.assignment.as_ref() {
            None => None,
            Some(assignment) => match dispatch_query(assignment, &job.delivery) {
                DispatchPin::Pinned(assignment) => Some(assignment),
                DispatchPin::Unpinned => None,
                DispatchPin::Unavailable(reason) => {
                    // Pitfall (a) of issue #210: a configured-but-empty
                    // (or fully-ineligible) pool is a loud park, not a
                    // silent fallback. The job keeps its run id and its
                    // place in the line; the parked span names the
                    // reason in the state table (the API's item fold)
                    // and the daemon log names it too - once per
                    // (item, run, reason), not once per spin. No turn
                    // is numbered and no delivery recorded (the engine
                    // refuses whole), so once a member is eligible the
                    // same job dispatches normally - the park recovers
                    // with the operator's action, no re-queue ticket
                    // needed.
                    let item = job.item.to_string();
                    let already_shouted = !parked_notices.insert((item, run, reason.clone()));
                    if !already_shouted {
                        eprintln!("spiral runner: run {run} parked: {reason}");
                    }
                    let ts = iso(Some(now())).unwrap_or_default();
                    append(
                        store,
                        &assignment_parked_span(
                            &job.item,
                            run,
                            &reason,
                            &ts,
                            &config.factory_version,
                        ),
                    );
                    queue.requeue_front(job.clone(), run);
                    // The bounded backoff (the same spin bound the
                    // all-deferred line parks with): the next pass
                    // re-asks the rotation - the pool may have been
                    // repaired since.
                    std::thread::sleep(std::time::Duration::from_millis(ROTATION_PARK_BACKOFF_MS));
                    continue;
                }
            },
        };
        // The dequeue-time pull gate (issue #205): before the run's
        // credential is leased or any span of it exists, the gate names
        // an open throttle window - the job parks in the side line (its
        // run id kept), the fleet API is never asked for it inside the
        // window, and the loop's re-dispatch pulls it back when the
        // window has passed.
        if let Some(runtime) = sandbox {
            let tick = now();
            if let Err(wait) = runtime.pull_gate(&job.item, tick) {
                park_throttled_pull(
                    queue,
                    store,
                    config,
                    &mut parked_notices,
                    &mut pull_parked,
                    &mut burst,
                    &job,
                    run,
                    &wait,
                    tick,
                );
                continue;
            }
        }
        // The credit redemption gate (issue #1866): before the run starts,
        // redeem one window-valid credit from the ledger. The gate is
        // opt-in - an unwired ledger (`credit_ledger_home: None`) dispatches
        // every run exactly as before. When wired, the runner reads the
        // ledger, filters for credits valid for this job's target window
        // (or all-scope), redeems one, and records a span with the redeemed
        // credit's id. A run with no valid credits to redeem still dispatches
        // (the gate is permissive - credits are a bonus, not a blocker).
        let _redeemed_credit_id = if let Some(ref ledger_home) = config.credit_ledger_home {
            redeem_credit_for_run(store, config, &job, run, ledger_home, now())
        } else {
            None
        };
        let outcome = run_one(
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
        // A release whose run started is an ordinary job from here (issue
        // #4678): a later requeue of it must not read as withdrawn.
        let job = run_control::after_dispatch(store, queue, job, &outcome, now);
        // The throttled pull (issue #205): a 429 the begin hit after
        // the gate passed - the window opened under the run's own ask.
        // The serve loop parks the job exactly as the dequeue-time
        // gate does: loud once, the parked span with the reason and
        // the window, the side line, the run id kept.
        if let RunOutcome::SandboxThrottled {
            run: parked_run,
            reason,
            retry_after_seconds,
            attempt,
            ..
        } = &outcome
        {
            let wait = PullWait {
                reason: reason.clone(),
                retry_after_seconds: *retry_after_seconds,
                attempt: *attempt,
            };
            let tick = now();
            park_throttled_pull(
                queue,
                store,
                config,
                &mut parked_notices,
                &mut pull_parked,
                &mut burst,
                &job,
                *parked_run,
                &wait,
                tick,
            );
            continue;
        }
        // The quota pause (issue #158): the run's walk ended on a live
        // provider quota with nothing started - the pause itself is
        // recorded (the `quota_wait` span, the record, the checkpoint
        // status, the slot released through the pause's own finish) and
        // the side line takes over: the job parks until the window
        // passes, its payload stamped with the resume request the
        // requeued run speaks.
        if let RunOutcome::QuotaPaused {
            run: paused_run,
            token,
            wait_seconds,
            ..
        } = &outcome
        {
            park_quota_pause(
                &job,
                *paused_run,
                token,
                *wait_seconds,
                &mut retry_parked,
                now(),
            );
            continue;
        }
        // The delivery refusals (issue #175): the item's consecutive
        // refusals count up - a requeue with the run id inside the
        // threshold, a park at it (the parked span and the one comment
        // are the loud record; the line never re-spins an over-bound
        // run past the count). A successful delivery anywhere clears
        // the item's count.
        if let RunOutcome::DeliveryRefused {
            run: refused_run,
            payload_bytes,
            limit,
            ..
        } = &outcome
        {
            let item_key = job.item.to_string();
            let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
            let threshold = config.delivery.effective_threshold();
            let failures = delivery_failures
                .entry(item_key.clone())
                .and_modify(|entry| entry.0 += 1)
                .or_insert((1, *payload_bytes, *limit));
            if failures.0 < threshold {
                // The retry is a fresh run (the refused run's trail is
                // complete - its `run_started`, refusal span and failed
                // finish are recorded): re-serving the spent id would
                // dedup those spans into a lie. The fresh id takes the
                // line's front (`push_elevated`), the refused job's
                // place.
                let fresh_run = queue.push_elevated(job.clone()).0;
                let n = failures.0;
                eprintln!(
                    "spiral runner: run {refused_run}'s delivery refused \
                     ({payload_bytes} > {limit} bytes) - requeued as run \
                     {fresh_run}, {n} of {threshold} refusal(s)"
                );
                continue;
            }
            // The park branch clears the count as it parks: the
            // parked item's next queue entry (a fresh event, a
            // shrunken payload) starts honest. The count's own values
            // read out first - the map releases before anything reads.
            let (n, refused_bytes, refused_limit) = *failures;
            delivery_failures.remove(&item_key);
            let ts = iso(Some(now())).unwrap_or_default();
            append(
                store,
                &delivery_parked_span(
                    &job.item,
                    *refused_run,
                    n,
                    refused_bytes,
                    refused_limit,
                    &ts,
                    &config.factory_version,
                ),
            );
            let _ = github.comment(
                &repo_full,
                job.item.issue,
                &report_comment(
                    Phase::Warn,
                    *refused_run,
                    "",
                    &format!(
                        "The worker delivery refused this item's context \
                         envelope {n} times in a row ({refused_bytes} > \
                         {refused_limit} bytes) - the item is parked. A \
                         shrunken payload or a raised `[delivery_limits]` \
                         re-arms the line."
                    ),
                    &config.home.marker,
                ),
            );
            eprintln!(
                "spiral runner: run {refused_run} parked: delivery refused \
                 ({refused_bytes} > {refused_limit} bytes), {n} consecutive \
                 refusal(s)"
            );
            // Parked for good: a paused parent hears it (issue #4686).
            Holds {
                github,
                store,
                marker: &config.home.marker,
                factory_version: &config.factory_version,
            }
            .intercept(&job.item, *refused_run, "delivery_refused", &ts);
            continue;
        }
        // The next relay slice (issue #5230) is the same job, on the same
        // queue, at its front. Its action is no longer a person's retry or
        // a resume.
        if let RunOutcome::Relayed {
            run: from, slice, ..
        } = &outcome
        {
            let (next, _) = queue.push_elevated(relay_job(&job));
            eprintln!("spiral runner: run {from} handed relay slice {slice} on to run {next}");
        }
        // A finished run says something about the item's delivery
        // health: whatever refusals preceded it, one success clears.
        if let RunOutcome::Finished { .. } = &outcome {
            delivery_failures.remove(&job.item.to_string());
        }
        // The never-started outcomes (issue #232): a refused lease, a
        // refused token and a missing checkout leave no span, no
        // label, no comment - without the line the daemon log shows
        // nothing but the loop's silence.
        if let Some(reason) = outcome.never_started() {
            eprintln!("spiral runner: run {run} never started: {reason}");
        }
        served += 1;
    }
}

/// The denial of a run whose waiting handoff cannot be used.
const RELAY_ARTIFACT_INVALID: &str = "relay_artifact_invalid";

/// The most of the note a public comment quotes.
const RELAY_COMMENT_CHARS: usize = 500;

/// The job of the next relay slice.
fn relay_job(job: &IntakeJob) -> IntakeJob {
    let mut next = job.clone();
    next.action = "relay".to_string();
    if let Some(Value::Object(payload)) = next.payload.as_mut() {
        payload.insert("action".into(), json!("relay"));
        payload.remove("resume");
        payload.remove("quota_resume");
        payload.remove(run_control::PAYLOAD_KEY);
    }
    next
}

// ------------------------------------------------- throttled pulls (#205)

/// The throttled pull's park (issue #205): the loud, deduped notice -
/// the #210 posture, a spinning park names itself once per
/// (item, run, reason) - the fold's `parked` span with the reason and
/// the window it named, and the side line's entry keyed by the epoch
/// the job re-dispatches. The run id rides every step; a resumed run
/// keeps it.
#[allow(clippy::too_many_arguments)]
fn park_throttled_pull(
    queue: &JobQueue,
    store: &TraceStore,
    config: &RunnerConfig,
    notices: &mut BTreeSet<(String, u64, String)>,
    pull_parked: &mut BTreeMap<u64, Vec<(IntakeJob, u64)>>,
    burst: &mut Option<(f64, String, u64)>,
    job: &IntakeJob,
    run: u64,
    wait: &PullWait,
    tick: f64,
) {
    let item = job.item.to_string();
    let already_shouted = !notices.insert((item, run, wait.reason.clone()));
    if !already_shouted {
        eprintln!(
            "spiral runner: run {run} parked: sandbox pull throttled ({}) - retry after {}s",
            wait.reason, wait.retry_after_seconds
        );
    }
    let ts = iso(Some(tick)).unwrap_or_default();
    append(
        store,
        &pull_parked_span(&job.item, run, wait, &ts, &config.factory_version),
    );
    // The due epoch: the ceiling of the tick plus the window, so a
    // resume never lands a fraction of a second inside the window it
    // waits out (the gate would park it again).
    let due = tick.ceil() as u64 + wait.retry_after_seconds.max(1);
    pull_parked.entry(due).or_default().push((job.clone(), run));
    queue.set_parked(pull_parked);
    match burst {
        None => *burst = Some((tick, wait.reason.clone(), 1)),
        Some((_, _, parked)) => *parked += 1,
    }
}

/// The stop/drain handoff (issue #205): every throttled job requeues
/// with its run id - a drain never swallows a parked job, and a
/// stopped loop leaves the line exactly what the next host reads.
fn reinject_pull_parked(queue: &JobQueue, pull_parked: &mut BTreeMap<u64, Vec<(IntakeJob, u64)>>) {
    let mut all: Vec<(IntakeJob, u64)> = Vec::new();
    for entries in pull_parked.values_mut() {
        all.append(entries);
    }
    pull_parked.clear();
    queue.set_parked(pull_parked);
    for (job, run) in all.into_iter().rev() {
        queue.requeue_front(job, run);
    }
}

/// The quota pause's park (issue #158): the paused job joins the quota
/// side line, keyed by the epoch its window ends at (the same ceiling
/// arithmetic the throttled pull's uses), the entry carrying the run
/// id the pause wore, its token, and the payload stamped with the
/// resume request the requeued run speaks. No span and no comment
/// here: the pause's own trail (the `quota_wait` span, the record, the
/// checkpoint status) recorded inside the run already. A stop or a
/// drain drops the side line deliberately - unlike the throttled
/// pull's seconds-long windows, a quota window does not survive a
/// restart; the sweep's requeue half requeues the record when its
/// window has passed, the store is the durability.
#[allow(clippy::too_many_arguments)]
fn park_quota_pause(
    job: &IntakeJob,
    run: u64,
    token: &str,
    wait_seconds: u64,
    retry_parked: &mut BTreeMap<u64, Vec<(IntakeJob, u64, String)>>,
    tick: f64,
) {
    let mut parked = job.clone();
    let mut payload = parked
        .payload
        .clone()
        .unwrap_or_else(|| json!({ "item": job.item.to_string() }));
    if !payload.is_object() {
        payload = serde_json::Value::Object(serde_json::Map::new());
    }
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            spiral_core::quota::RESUME_KEY.into(),
            json!({ "token": token }),
        );
    }
    parked.payload = Some(payload);
    // The due epoch: the ceiling of the tick plus the window, so the
    // resume never lands a fraction of a second inside the window the
    // wait honours.
    let due = tick.ceil() as u64 + wait_seconds.max(1);
    retry_parked
        .entry(due)
        .or_default()
        .push((parked, run, token.to_string()));
}

/// The throttled pull's parked span (issue #205): the fold's `parked`
/// kind - the state table shows the exclusion, the signature reads the
/// throttle - carrying the stable reason, the window's seconds and the
/// escalation rung. The id names the rung and the park's moment, so a
/// re-park at the next rung (or a later burst's first rung) is a fresh
/// record, never a swallowed second.
fn pull_parked_span(item: &ItemRef, run: u64, wait: &PullWait, ts: &str, factory: &str) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("item".into(), json!(item.to_string()));
    attrs.insert("run".into(), json!(run));
    attrs.insert("reason".into(), json!(wait.reason));
    attrs.insert(
        "retry_after_seconds".into(),
        json!(wait.retry_after_seconds),
    );
    attrs.insert("attempt".into(), json!(wait.attempt));
    attrs.insert(
        "note".into(),
        json!(format!("sandbox pull: {}", wait.reason)),
    );
    Span::new(
        spiral_core::span::span_id(
            "spiral",
            &format!("parked:pull:{item}:{run}:{}:{ts}", wait.attempt),
        ),
        ts.to_string(),
        Some(item.clone()),
        None,
        spiral_core::span::Stage::Plan,
        "parked",
        "spiral",
        factory,
        attrs,
    )
}

/// The throttled burst's one summary span (issue #205): emitted once -
/// at the resume, when the window the burst parked behind has passed -
/// naming how many jobs the throttle parked, the reason it named and
/// the seconds the line waited out. The id carries the burst's opening
/// moment, so a second burst on the same run is its own record.
fn sandbox_burst_span(
    item: &ItemRef,
    run: u64,
    parked: u64,
    reason: &str,
    waited_seconds: u64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("item".into(), json!(item.to_string()));
    attrs.insert("run".into(), json!(run));
    attrs.insert("parked".into(), json!(parked));
    attrs.insert("reason".into(), json!(reason));
    attrs.insert("waited_seconds".into(), json!(waited_seconds));
    Span::new(
        spiral_core::span::span_id("spiral", &format!("sandbox_burst:{item}:{run}:{ts}")),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        spiral_core::span::Stage::Plan,
        "sandbox_burst",
        "spiral",
        factory,
        attrs,
    )
}

/// The dispatch query's answer (issues #107, #210): one of the three
/// postures the dequeue-time pin can take.
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchPin {
    /// The run is pinned: the assignment the run's credential lease
    /// and ownership attribution ride.
    Pinned(Assignment),
    /// The run dispatches unpinned, exactly as the pre-rotation
    /// runner did - the legacy posture, for a rotation that is not
    /// configured (no document, the opt-in flow's before state) and
    /// for a delivery that already spent its turn (the duplicate
    /// guard: a redelivered event never runs pinned twice).
    Unpinned,
    /// The rotation is configured and cannot dispatch now. The loud
    /// posture of issue #210: the job parks with this reason, and no
    /// silent fallback to the default credential path ever outranks
    /// the pin.
    Unavailable(String),
}

/// The bounded backoff of the dispatch park (issue #210), in
/// milliseconds: the loop re-asks the rotation on this clock while it
/// waits for a member to become eligible - a human-scale action needs
/// no sub-second spin, and a push wakes the loop's other duties
/// regardless.
pub const ROTATION_PARK_BACKOFF_MS: u64 = 250;

/// The dispatch query (issues #107, #210): the rotation's next
/// eligible agent for this delivery, from the store's non-blocking
/// turn-taking. A busy rotation is retried once, in place - then the
/// distinction that keeps pitfall (a) loud: a configured rotation (the
/// document exists) answers **any** refusal - a persistent busy, an
/// empty or fully-ineligible pool, a refused or unreadable document -
/// with [`DispatchPin::Unavailable`]; the job parks with the reason.
/// An absent document is the unconfigured rotation, and its refusals
/// dispatch unpinned exactly as #107 shipped (the store's own rule: a
/// missing document is an empty, unconfigured rotation).
fn dispatch_query(config: &AssignmentConfig, delivery: &str) -> DispatchPin {
    use spiral_store::assignment_store::AssignmentStore;
    let store = match AssignmentStore::open(&config.home) {
        Ok(store) => store,
        Err(e) => {
            // The store itself is unread: fail-closed. Whether the
            // rotation were configured or not is unknown - a loud park
            // beats a silent guess in either direction.
            return DispatchPin::Unavailable(format!("the assignment store is unavailable: {e}"));
        }
    };
    let configured = store.has_document();
    for attempt in 0..2 {
        match store.next_task_agent(delivery) {
            Ok(Some(assignment)) => return DispatchPin::Pinned(assignment),
            Ok(None) => {
                // A duplicate delivery (an already-processed event) or
                // an unpinned-nothing: no second turn, the run goes
                // out unpinned (the #107 posture).
                return DispatchPin::Unpinned;
            }
            Err(e) if e.is_retryable() && attempt == 0 => continue,
            Err(e) => {
                if !configured {
                    // No rotation document: an empty, unconfigured
                    // rotation dispatches unpinned - the #107 posture
                    // the opt-in flow depends on.
                    return DispatchPin::Unpinned;
                }
                return DispatchPin::Unavailable(e.to_string());
            }
        }
    }
    unreachable!("the retry loop returns from every arm");
}

/// The span a parked job records (issue #210): the fold's `parked`
/// kind - the state table (the API's item fold) shows the exclusion -
/// with the reason in the `note` and the run id in `run`, so the
/// parked job is answerable on the API: *this run waited because* the
/// pool was empty or ineligible, not silently rerouted. The id carries
/// the run id (a requeue keeps its run id, so one parked job stays one
/// span; a later parking after a recovery is a new run with a fresh
/// record).
fn assignment_parked_span(item: &ItemRef, run: u64, reason: &str, ts: &str, factory: &str) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("item".into(), json!(item.to_string()));
    attrs.insert("run".into(), json!(run));
    attrs.insert("note".into(), json!(format!("assignment: {reason}")));
    Span::new(
        spiral_core::span::span_id("spiral", &format!("parked:assignment:{item}:{run}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        spiral_core::span::Stage::Plan,
        "parked",
        "spiral",
        factory,
        attrs,
    )
}

/// The delivery park's span (issue #175): the item's line parked
/// behind its consecutive `delivery_decode_failure` refusals - the
/// run id kept, the reason, the count that tripped and the last
/// envelope's size against the bound all named, so the fold's
/// `parked` verdict and the daemon log read the whole story.
#[allow(clippy::too_many_arguments)]
fn delivery_parked_span(
    item: &ItemRef,
    run: u64,
    failures: u32,
    payload_bytes: u64,
    limit: u64,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("item".into(), json!(item.to_string()));
    attrs.insert("run".into(), json!(run));
    attrs.insert("reason".into(), json!("delivery_decode_failure"));
    attrs.insert("failures".into(), json!(failures));
    attrs.insert("payload_bytes".into(), json!(payload_bytes));
    attrs.insert("decoder_limit".into(), json!(limit));
    attrs.insert(
        "note".into(),
        json!(format!(
            "delivery: the envelope {payload_bytes} bytes over the \
             {limit}-byte bound, {failures} refusals"
        )),
    );
    Span::new(
        spiral_core::span::span_id("spiral", &format!("parked:delivery:{item}:{run}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        spiral_core::span::Stage::Plan,
        "parked",
        "spiral",
        factory,
        attrs,
    )
}

// ------------------------------------------------- credit redemption (#1866)

/// Redeem one window-valid credit for a run (issue #1866).
///
/// This function is the credit redemption gate: it reads the credit ledger,
/// filters for credits valid for the job's target window (or all-scope),
/// redeems one, and records a span with the redeemed credit's id. The gate
/// is permissive - a run with no valid credits to redeem still dispatches
/// (credits are a bonus, not a blocker).
///
/// # Arguments
/// * `store` - The trace store for recording the redemption span
/// * `config` - The runner configuration (contains usage windows)
/// * `job` - The job being dispatched
/// * `run` - The run id
/// * `ledger_home` - The credit ledger's home directory
/// * `now` - The current timestamp as f64 (unix epoch seconds)
///
/// # Returns
/// `Some(credit_id)` if a credit was redeemed, `None` otherwise.
fn redeem_credit_for_run(
    store: &TraceStore,
    config: &RunnerConfig,
    job: &IntakeJob,
    run: u64,
    ledger_home: &std::path::Path,
    now: f64,
) -> Option<String> {
    use spiral_core::credits::{filter_redeemable_credits, redeem_credit};
    use spiral_store::credit_ledger::CreditLedgerStore;

    // Open the credit ledger store.
    let ledger = match CreditLedgerStore::open(ledger_home) {
        Ok(ledger) => ledger,
        Err(e) => {
            eprintln!("spiral runner: credit ledger open failed: {e}");
            return None;
        }
    };

    // Read all credits from the ledger.
    let entry = match ledger.read_all() {
        Ok(entry) => entry,
        Err(e) => {
            eprintln!("spiral runner: credit ledger read failed: {e}");
            return None;
        }
    };

    if entry.credits.is_empty() {
        return None;
    }

    // Determine the target window for this job. For now, we use the first
    // configured usage window if any exist; otherwise, we treat it as
    // all-scope (no window filtering). In a future iteration, the job's
    // payload could carry a specific window target.
    let target_window = config.usage_windows.first().map(|s| s.as_str());

    // Convert the f64 timestamp to RFC 3339 UTC string.
    let now_str = iso(Some(now)).unwrap_or_default();

    // Filter for redeemable credits (valid for the target window and active).
    let redeemable =
        filter_redeemable_credits(&entry.credits, target_window.unwrap_or(""), &now_str);

    if redeemable.is_empty() {
        return None;
    }

    // Redeem the first available credit.
    let credit = &redeemable[0];
    let redeemed = match redeem_credit(credit, run, &now_str, target_window) {
        Ok(redeemed) => redeemed,
        Err(e) => {
            eprintln!("spiral runner: credit redemption failed: {e}");
            return None;
        }
    };

    // Record the redemption span.
    let ts = iso(Some(now)).unwrap_or_default();
    let span = credit_redeemed_span(&job.item, run, &redeemed.id, &ts, &config.factory_version);
    append(store, &span);

    Some(redeemed.id)
}

/// The credit redemption span (issue #1866): records that a run redeemed
/// a usage credit. The span carries the credit's id, the run id, and the
/// item being worked on.
fn credit_redeemed_span(
    item: &ItemRef,
    run: u64,
    credit_id: &str,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("item".into(), json!(item.to_string()));
    attrs.insert("run".into(), json!(run));
    attrs.insert("credit_id".into(), json!(credit_id));
    attrs.insert(
        "note".into(),
        json!(format!("redeemed usage credit {credit_id} for run {run}")),
    );
    Span::new(
        spiral_core::span::span_id(
            "spiral",
            &format!("credit_redeemed:{item}:{run}:{credit_id}"),
        ),
        ts.to_string(),
        Some(item.clone()),
        None,
        spiral_core::span::Stage::Plan,
        "credit_redeemed",
        "spiral",
        factory,
        attrs,
    )
}
