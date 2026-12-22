//! spiral_exec::sandbox_manager — the fleet sandbox's lifecycle manager
//! (issue #122): it creates a sandbox before an agent run begins,
//! monitors its health while the run works, gives it more life when the
//! TTL closes in on a still-active run, and tears it down — success,
//! failure or timeout — when the run is over. Every step lands in a
//! trace span (`sandbox_created`, `sandbox_extended`, `sandbox_capped`,
//! `sandbox_destroyed`, `sandbox_error`, source `sandbox`), and every
//! failure degrades to running without a sandbox — the pool is a
//! benefit, never a prerequisite.
//!
//! The audit tie-in (issue #145): when the manager carries an
//! [`AuditConfig`](crate::audit::AuditConfig), every lease it hands
//! back carries an audit shipper — the heartbeat pumps the spool of
//! forwarded signal events, and the teardown flushes the shipper into
//! the trace store *before* the sandbox is destroyed, so no evidence
//! dies with the VM.
//!
//! The TTL rule (issue #122's mid-task-expiration pitfall): the
//! effective TTL is the maximum of the configured default and the
//! expected run duration plus the safety margin, capped at the maximum
//! lifetime; `heartbeat` extends a still-alive sandbox whose remaining
//! time has dropped to the margin. The idempotency rule: the
//! provision's key is tied to the run's identity and stamped, so a
//! retried create can never provision a second sandbox.
//!
//! The runner (and its tests) see only the [`SandboxRuntime`] trait;
//! [`LifecycleManager`] is the shipped implementation over any
//! [`Provider`](crate::sandbox::Provider) — the tests use the
//! in-memory [`crate::sandbox::FakeProvider`] and [`FakeSandboxRuntime`].

use crate::audit::{AuditConfig, AuditShipper};
use crate::sandbox::{
    sandbox_attr, sandbox_span, Provider, ResourceDefaults, SandboxError, SandboxSpec,
    SandboxStatus,
};
use spiral_core::lifecycle::iso;
use spiral_core::runner::FleetConfig;
use spiral_core::runner_image::{
    ImageProvenance, ATTR_IMAGE_BASE_DIGEST, ATTR_IMAGE_BASE_TAG, ATTR_IMAGE_SDK_VERSION,
};
use spiral_core::span::ItemRef;
use spiral_store::trace::TraceStore;
use std::collections::BTreeMap;
use std::sync::Arc;

// -------------------------------------------------------------- policy

/// The TTL policy out of the fleet configuration (issue #122): the
/// default lifetime, the safety margin that guards against mid-task
/// expiration, the extension size and the maximum lifetime the layer
/// enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtlPolicy {
    /// `fleet.ttl_default_seconds`: the sandbox's lifetime when the
    /// expected run duration plus margin is smaller.
    pub default_seconds: u64,
    /// `fleet.ttl_margin_seconds`: the slack above the expected run
    /// duration, and the guard band a heartbeat extends at.
    pub margin_seconds: u64,
    /// `fleet.ttl_extend_by_seconds`: the extension a heartbeat grants.
    pub extend_by_seconds: u64,
    /// `fleet.max_lifetime_seconds`: the ceiling no sandbox lives
    /// beyond, extensions included.
    pub max_lifetime_seconds: u64,
}

impl TtlPolicy {
    /// The policy out of a fleet configuration (issue #122's
    /// configuration step); the manager's constructor reads it from the
    /// same place.
    pub fn from_fleet(fleet: &FleetConfig) -> Self {
        TtlPolicy {
            default_seconds: fleet.ttl_default_seconds,
            margin_seconds: fleet.ttl_margin_seconds,
            extend_by_seconds: fleet.ttl_extend_by_seconds,
            max_lifetime_seconds: fleet.max_lifetime_seconds,
        }
    }

    /// The lifespan one run's sandbox gets: the maximum of the default
    /// and the expected run duration plus margin, capped at the maximum
    /// lifetime (issue #122: sized against the mid-task expiration).
    pub fn ttl_for(&self, expected_run_seconds: u64) -> u64 {
        let asked = expected_run_seconds.saturating_add(self.margin_seconds);
        self.default_seconds
            .max(asked)
            .min(self.max_lifetime_seconds)
    }

    /// Whether the manager may extend `total` (the seconds already
    /// granted) by `add` without passing the maximum lifetime.
    fn may_extend(&self, total: u64, add: u64) -> bool {
        total.saturating_add(add) <= self.max_lifetime_seconds
    }
}

impl Default for TtlPolicy {
    /// The fleet defaults mirrored — a policy to hand-test with.
    fn default() -> Self {
        TtlPolicy {
            default_seconds: 3600,
            margin_seconds: 900,
            extend_by_seconds: 1800,
            max_lifetime_seconds: 21_600,
        }
    }
}

// --------------------------------------------------------------- lease

/// One run's sandbox hold, from provision to teardown (issue #122).
/// The lease carries everything a teardown and a heartbeat need — the
/// sandbox id, the run's identity, the accounting, the run's audit
/// shipper (issue #145) — and nothing secret.
#[derive(Debug, Clone)]
pub struct SandboxLease {
    /// The provider's sandbox identifier.
    pub id: String,
    /// The work item the run serves, for the spans.
    pub item: ItemRef,
    /// The run id, for the spans.
    pub run: u64,
    /// The TTL the sandbox was granted, in seconds, at provision.
    pub ttl_seconds: u64,
    /// The epoch the sandbox was provisioned.
    pub created_epoch: f64,
    /// The epoch the TTL runs out (extensions move it forward).
    pub expires_epoch: f64,
    /// The seconds extensions have added so far.
    pub extended_seconds: u64,
    /// Whether the sandbox was found gone mid-run — heartbeats stop,
    /// the run continues (graceful expiration, issue #122).
    pub expired: bool,
    /// The run's audit shipper (issue #145), `None` when audit is off:
    /// the heartbeat pumps it, the teardown flushes it before the
    /// destroy. Two leases' equality reads the lifecycle state only —
    /// the shipper is not lease identity.
    pub audit: Option<Arc<AuditShipper>>,
    /// The runner image the sandbox rides (issue #197), `None` when no
    /// image pin is configured — the provenance the run metadata
    /// stamps, exactly as [`ImageProvenance::run_attrs`] spells it.
    pub image: Option<ImageProvenance>,
    /// The Spiral-owned log scope the run's host exports its system
    /// logs to (issue #194), `None` when log export is unconfigured or
    /// refused — the run metadata's pointer from a run to the host
    /// logs a post-mortem reconstructs the stop from.
    pub log_scope: Option<String>,
}

impl PartialEq for SandboxLease {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.item == other.item
            && self.run == other.run
            && self.ttl_seconds == other.ttl_seconds
            && self.created_epoch == other.created_epoch
            && self.expires_epoch == other.expires_epoch
            && self.extended_seconds == other.extended_seconds
            && self.expired == other.expired
    }
}

impl SandboxLease {
    /// The sandbox's own resource ask, as the provider saw it — the
    /// rebuild a recreate would need (future use; the accounting's
    /// source of truth).
    pub fn spec_shape(&self, resources: ResourceDefaults) -> SandboxSpec {
        SandboxSpec::resources(resources.cpu, resources.memory, resources.disk)
    }
}

// -------------------------------------------------------------- runtime

/// The stable reason a rate-limited pull names (issue #205): the 429
/// (or its `rate_limited` classification) the fleet answers a create
/// with — and, for the trace, the exact reason the throttled park
/// carries, never a disk or generic error.
pub const SANDBOX_RATE_LIMITED_REASON: &str = "sandbox_rate_limited";

/// Why, and for how long, a pull waits (issue #205): the gate's
/// throttle answer — `reason` is the stable code the parked span
/// carries, `retry_after_seconds` the window the caller waits out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullWait {
    /// The stable reason code (`sandbox_rate_limited` for the 429
    /// class, `pull_budget_full` while the burst budget holds a
    /// would-be creator).
    pub reason: String,
    /// The seconds the caller should wait before asking again.
    pub retry_after_seconds: u64,
    /// The throttle strike this wait backs off from (0 the first).
    pub attempt: u32,
}

/// The outcome of a gate-aware begin (issue #205): a lease (or the
/// shipped graceful `None` — the run proceeds on the local worktree),
/// or a throttle the runner parks the job behind.
#[derive(Debug, Clone)]
pub enum SandboxAcquire {
    /// The begin answered — a lease, or `None` (the record's degrade:
    /// every non-throttled failure stays exactly as shipped). The
    /// lease rides the heap (boxed) so the enum's size spread stays
    /// small next to the throttle answer, whatever fields the lease
    /// itself grows over time.
    Ready(Option<Box<SandboxLease>>),
    /// The pull is throttled: the caller parks the job and asks again
    /// when the stated window has passed.
    Throttled(PullWait),
}

/// The pull gate's policy (issue #205), out of the fleet
/// configuration: the burst budget (concurrent creates), the first
/// window a 429 parks the queue behind and the ceiling any window may
/// reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullPolicy {
    /// `fleet.pull_concurrency`.
    pub concurrency: u32,
    /// `fleet.pull_backoff_base_seconds`.
    pub base_backoff_seconds: u64,
    /// `fleet.pull_backoff_max_seconds`.
    pub max_backoff_seconds: u64,
}

impl PullPolicy {
    /// The policy out of the fleet configuration, the values floored
    /// at their minimums — a zero budget or window never deadlocks a
    /// configuration mistake into silence.
    pub fn from_fleet(fleet: &FleetConfig) -> Self {
        PullPolicy {
            concurrency: fleet.pull_concurrency.max(1),
            base_backoff_seconds: fleet.pull_backoff_base_seconds.max(1),
            max_backoff_seconds: fleet
                .pull_backoff_max_seconds
                .max(fleet.pull_backoff_base_seconds.max(1)),
        }
    }
}

impl Default for PullPolicy {
    /// The fleet defaults mirrored (issue #205): four concurrent
    /// creates, a two-second first window, a ten-minute ceiling.
    fn default() -> Self {
        PullPolicy {
            concurrency: 4,
            base_backoff_seconds: 2,
            max_backoff_seconds: 600,
        }
    }
}

/// What the runner needs from the sandbox layer (issue #122's
/// integration step): request a sandbox before dispatch, heartbeat it
/// during the run, tear it down after — success or failure. A runtime
/// never panics and never blocks on a run's behalf beyond its own
/// bounds: a failing sandbox degrades to running without one.
pub trait SandboxRuntime: Send {
    /// Request a sandbox for one run, the TTL sized to
    /// `expected_run_seconds`. `None` (a failed provision, recorded as
    /// a span) means the run proceeds on the local worktree.
    fn begin(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> Option<SandboxLease>;

    /// Monitor and extend: called between the run's attempts. A
    /// mid-run expiration is recorded and tolerated, never fatal.
    fn heartbeat(&self, lease: &mut SandboxLease, now_epoch: f64);

    /// Tear the sandbox down after the run (success, failure or
    /// timeout — issue #122: reclaim in every outcome).
    fn teardown(&self, lease: SandboxLease, status: &str, now_epoch: f64);

    /// The gate-aware begin (issue #205): the throttled-pull answer
    /// the runner reads — a [`SandboxAcquire::Throttled`] parks the job
    /// with its reason instead of degrading the run. The shipped
    /// default never throttles: every runtime that has not opted in
    /// answers [`SandboxAcquire::Ready`] from its [`SandboxRuntime::
    /// begin`], exactly as before.
    fn begin_gated(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> SandboxAcquire {
        SandboxAcquire::Ready(
            self.begin(item, run, expected_run_seconds, now_epoch)
                .map(Box::new),
        )
    }

    /// The dequeue-time gate (issue #205): the runner asks before it
    /// starts a run at all — `Ok(())` begins the run exactly as
    /// shipped, an `Err` parks the job behind the window before any
    /// credential lease, label or span of the run itself. The shipped
    /// default never throttles.
    fn pull_gate(&self, _item: &ItemRef, _now_epoch: f64) -> Result<(), PullWait> {
        Ok(())
    }
}

// -------------------------------------------------------------- manager

/// The shipped [`SandboxRuntime`]: a provider (the remote fleet one, or
/// the tests' fake), the TTL policy, the resource defaults, the trace
/// store the lifecycle spans land in and the factory version they
/// stamp. All of the run's interaction with the pool rides the trait —
/// the runner never sees this struct.
pub struct LifecycleManager {
    provider: Box<dyn Provider>,
    policy: TtlPolicy,
    resources: ResourceDefaults,
    store: TraceStore,
    audit: Option<AuditConfig>,
    factory_version: String,
    /// The pull gate's policy (issue #205): the first window a
    /// rate-limited create names and the burst budget the pull
    /// coordinator uses; defaults when the manager is built by hand.
    pull: PullPolicy,
    /// The runner image the fleet serves work from (issue #197), the
    /// configuration's validated pin — `None` when no pin is
    /// configured, and also `None` (loudly, on stderr) when a pin is
    /// configured but fails the validation: an image Spiral cannot
    /// name is an image whose provenance cannot be stamped.
    image: Option<ImageProvenance>,
    /// The validated log export's scope (issue #194), `None` when the
    /// export is off or its offer was refused at the wiring.
    log_scope: Option<String>,
}

impl LifecycleManager {
    /// A manager over any provider.
    pub fn new(
        provider: Box<dyn Provider>,
        policy: TtlPolicy,
        resources: ResourceDefaults,
        store: TraceStore,
        factory_version: impl Into<String>,
    ) -> Self {
        LifecycleManager {
            provider,
            policy,
            resources,
            store,
            audit: None,
            factory_version: factory_version.into(),
            pull: PullPolicy::default(),
            image: None,
            log_scope: None,
        }
    }

    /// Attach the runner image provenance (issue #197): the validated
    /// pin every lease records — the `sandbox_created` span and the
    /// run's metadata carry the SDK's exact version, the floating base
    /// tag and the base digest.
    pub fn with_image(mut self, image: Option<ImageProvenance>) -> Self {
        self.image = image;
        self
    }

    /// Attach the validated log export (issue #194): the Spiral-owned
    /// log scope every lease records — the `sandbox_created` span and
    /// the run's metadata name it, `None` when the export is off or
    /// its offer was refused.
    pub fn with_log_scope(mut self, log_scope: Option<String>) -> Self {
        self.log_scope = log_scope;
        self
    }

    /// Attach the pull policy (issue #205): the first window a
    /// rate-limited create names when this manager answers the gate
    /// directly — the [`crate::sandbox_pull::PullCoordinator`] keeps
    /// its own ladder above it.
    pub fn with_pull(mut self, pull: PullPolicy) -> Self {
        self.pull = pull;
        self
    }

    /// Attach the audit configuration (issue #145): a builder step —
    /// `Some(config)` arms every run's lease with an audit shipper
    /// (pumped by the heartbeat, flushed by the teardown before the
    /// destroy); `None` leaves the runner exactly as before.
    pub fn with_audit(mut self, audit: Option<AuditConfig>) -> Self {
        self.audit = audit;
        self
    }

    /// The shipped manager out of the fleet configuration (issue #122's
    /// configuration step). The image pin (issue #197) rides here too:
    /// a validated pin is carried for every lease; a configured-but-
    /// broken pin is a loud stderr note and no provenance — the
    /// configuration error must be seen, the fleet otherwise runs on.
    pub fn from_fleet(
        provider: Box<dyn Provider>,
        fleet: &FleetConfig,
        store: TraceStore,
        factory_version: impl Into<String>,
    ) -> Self {
        let image = match fleet.image_provenance() {
            Ok(image) => image,
            Err(problem) => {
                eprintln!("spiral sandbox: {problem}; run metadata will not name image provenance");
                None
            }
        };
        Self::new(
            provider,
            TtlPolicy::from_fleet(fleet),
            ResourceDefaults {
                cpu: fleet.cpu,
                memory: fleet.memory,
                disk: fleet.disk,
            },
            store,
            factory_version,
        )
        .with_pull(PullPolicy::from_fleet(fleet))
        .with_image(image)
    }

    /// The sandbox labels a run carries: the managed flag and the run's
    /// identity — the listing's server-side filter vocabulary (issue
    /// #122), the fleet janitor's search key and (issue #197) the
    /// image's provenance labels, so a fleet can see which images its
    /// live sandboxes ride.
    fn labels(&self, item: &ItemRef, run: u64) -> BTreeMap<String, String> {
        let mut labels = BTreeMap::new();
        labels.insert("spiral".to_string(), "true".to_string());
        labels.insert("spiral-run".to_string(), run.to_string());
        labels.insert("spiral-item".to_string(), format!("{item}"));
        if let Some(image) = &self.image {
            labels.insert("spiral-image-sdk".to_string(), image.sdk_version.clone());
            labels.insert("spiral-image-digest".to_string(), image.base_digest.clone());
        }
        // The host's log scope (issue #194): the fleet sees which scope
        // a live sandbox's host exports its logs to.
        if let Some(scope) = &self.log_scope {
            labels.insert("spiral-log-scope".to_string(), scope.clone());
        }
        labels
    }

    /// The idempotency key: tied to the run (issue #122) and stamped
    /// with the provision moment, so a restart's fresh run cannot
    /// collide. All configuration-controlled characters — no encoding
    /// traps.
    fn idempotency_key(item: &ItemRef, run: u64, now_epoch: f64) -> String {
        let ts = iso(Some(now_epoch)).unwrap_or_default();
        let stamp: String = ts.chars().filter(char::is_ascii_digit).collect();
        format!("sandbox-{}-r{}-{stamp}", item, run)
    }

    /// Record a span, failing soft exactly like the runner's own
    /// appends (a broken store is a stderr note, the run goes on).
    fn record(&self, span: &spiral_core::span::Span) {
        if let Err(e) = self.store.append(span) {
            eprintln!("spiral sandbox: trace store append failed: {e}");
        }
    }

    /// One lifecycle step's span, item-and-run routed, the factory
    /// version stamped.
    fn span(
        &self,
        kind: &str,
        discriminator: &str,
        item: &ItemRef,
        run: u64,
        ts: &str,
        attrs: &[(&str, serde_json::Value)],
    ) {
        self.record(&sandbox_span(
            kind,
            discriminator,
            ts,
            Some(item),
            Some(run),
            attrs,
            &self.factory_version,
        ));
    }

    /// An error span: `sandbox_error` with the classified Display —
    /// `SandboxError` is safe by construction (issues #122, #123: the
    /// token never rides and a provider body is replaced by its
    /// classification), plus the structured `class` and `status`
    /// fields when the error carries an HTTP answer.
    fn error_span(
        &self,
        item: &ItemRef,
        run: u64,
        attempt: usize,
        what: &str,
        error: &SandboxError,
        ts: &str,
    ) {
        let mut attrs: Vec<(&str, serde_json::Value)> = vec![
            ("sandbox", serde_json::Value::Null),
            ("error", serde_json::json!(error.to_string())),
            ("where", serde_json::json!(what)),
        ];
        if let Some(class) = error.class_name() {
            attrs.push(("class", serde_json::json!(class)));
        }
        if let Some(code) = error.http_code() {
            attrs.push(("status", serde_json::json!(code)));
        }
        self.span(
            "sandbox_error",
            &format!("{attempt}"),
            item,
            run,
            ts,
            &attrs,
        );
    }

    /// The provision's answer (issue #205): the lease — or the graceful
    /// `None` with the error that failed it, the classification the
    /// gate-aware begin reads — while [`SandboxRuntime::begin`] keeps
    /// its shipped shape. One `sandbox_error` span rides every failure
    /// exactly as before; the throttle decision sits on top, never in
    /// the span's place.
    fn begin_result(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> (Option<SandboxLease>, Option<SandboxError>) {
        let ttl = self.policy.ttl_for(expected_run_seconds);
        let ts = iso(Some(now_epoch)).unwrap_or_default();
        // The pool read first (issue #328): a sandbox the pool already
        // holds for this item is handed out warm — no provision, no
        // create call. The list is the pool's own inventory; a failure
        // to read it is not a provisioning failure, it just means no
        // warm sandbox was found this round (the create below proceeds
        // as shipped).
        if let Some(status) = self.pool_lookup(item, run) {
            if status.alive() {
                let mut warm_attrs: Vec<(&str, serde_json::Value)> = vec![
                    ("sandbox", sandbox_attr(&status.id)),
                    ("state", serde_json::json!(status.state)),
                    ("ttl_seconds", serde_json::json!(ttl)),
                    (
                        spiral_core::factory::ATTR_SANDBOX_ALLOCATION,
                        serde_json::json!(spiral_core::factory::SandboxAllocation::Warm),
                    ),
                ];
                self.image_attrs(&mut warm_attrs);
                self.log_scope_attr(&mut warm_attrs);
                self.span("sandbox_created", "0", item, run, &ts, &warm_attrs);
                let audit = self.audit.as_ref().map(|cfg| {
                    let shipper = Arc::new(cfg.shipper_for(
                        self.store.clone(),
                        item,
                        run,
                        Some(status.id.clone()),
                        &self.factory_version,
                    ));
                    if cfg.pump_thread {
                        shipper.spawn_pump(cfg.poll_interval_s);
                    }
                    shipper
                });
                return (
                    Some(SandboxLease {
                        id: status.id,
                        item: item.clone(),
                        run,
                        ttl_seconds: ttl,
                        created_epoch: now_epoch,
                        expires_epoch: now_epoch + ttl as f64,
                        extended_seconds: 0,
                        expired: false,
                        audit,
                        image: self.image.clone(),
                        log_scope: self.log_scope.clone(),
                    }),
                    None,
                );
            }
        }
        let spec = SandboxSpec::resources(
            self.resources.cpu,
            self.resources.memory,
            self.resources.disk,
        )
        .for_run(
            ttl,
            self.labels(item, run),
            Self::idempotency_key(item, run, now_epoch),
        );
        match self.provider.create(&spec) {
            Ok(status) => {
                let mut created_attrs: Vec<(&str, serde_json::Value)> = vec![
                    ("sandbox", sandbox_attr(&status.id)),
                    ("state", serde_json::json!(status.state)),
                    ("ttl_seconds", serde_json::json!(ttl)),
                    (
                        spiral_core::factory::ATTR_SANDBOX_ALLOCATION,
                        serde_json::json!(spiral_core::factory::SandboxAllocation::Cold),
                    ),
                ];
                self.image_attrs(&mut created_attrs);
                self.log_scope_attr(&mut created_attrs);
                self.span("sandbox_created", "0", item, run, &ts, &created_attrs);
                // The run's audit shipper (issue #145): armed when the
                // audit configuration rides the manager, spool-tailing
                // from this moment forward. The heartbeat pumps it, the
                // teardown flushes it before the destroy; the optional
                // pump thread only ships a long attempt sooner.
                let audit = self.audit.as_ref().map(|cfg| {
                    let shipper = Arc::new(cfg.shipper_for(
                        self.store.clone(),
                        item,
                        run,
                        Some(status.id.clone()),
                        &self.factory_version,
                    ));
                    if cfg.pump_thread {
                        shipper.spawn_pump(cfg.poll_interval_s);
                    }
                    shipper
                });
                (
                    Some(SandboxLease {
                        id: status.id,
                        item: item.clone(),
                        run,
                        ttl_seconds: ttl,
                        created_epoch: now_epoch,
                        expires_epoch: now_epoch + ttl as f64,
                        extended_seconds: 0,
                        expired: false,
                        audit,
                        image: self.image.clone(),
                        log_scope: self.log_scope.clone(),
                    }),
                    None,
                )
            }
            Err(e) => {
                self.error_span(item, run, 0, "provision", &e, &ts);
                (None, Some(e))
            }
        }
    }

    /// The image provenance attrs (issue #197, factored for the warm
    /// and cold create paths — issue #328): the exact SDK version, the
    /// floating base tag and the base digest ride the sandbox's own
    /// record — the run metadata the scorecards and failure signatures
    /// attribute to.
    fn image_attrs(&self, attrs: &mut Vec<(&str, serde_json::Value)>) {
        if let Some(image) = &self.image {
            attrs.push((ATTR_IMAGE_SDK_VERSION, serde_json::json!(image.sdk_version)));
            attrs.push((ATTR_IMAGE_BASE_DIGEST, serde_json::json!(image.base_digest)));
            attrs.push((ATTR_IMAGE_BASE_TAG, serde_json::json!(image.base_tag)));
        }
    }

    /// The host's log scope attr (issue #194, factored for the warm and
    /// cold create paths — issue #328): the pointer a post-mortem
    /// navigates from a run to the host logs the stop is reconstructed
    /// from.
    fn log_scope_attr(&self, attrs: &mut Vec<(&str, serde_json::Value)>) {
        if let Some(scope) = &self.log_scope {
            attrs.push((
                spiral_core::runner_log::ATTR_LOG_SCOPE,
                serde_json::json!(scope),
            ));
        }
    }

    /// The pool read (issue #328): the first sandbox the provider's
    /// inventory holds for this item's labels, or `None` — a list
    /// failure is not a provisioning failure, it just means no warm
    /// sandbox was found this round and the create path proceeds. The
    /// labels match the run's own (`self.labels`), so a warm hit is a
    /// sandbox already labeled for this item.
    fn pool_lookup(&self, item: &ItemRef, run: u64) -> Option<SandboxStatus> {
        let labels = self.labels(item, run);
        match self.provider.list(&labels) {
            Ok(mut found) if !found.is_empty() => {
                found.sort_by(|a, b| a.id.cmp(&b.id));
                found.into_iter().next()
            }
            _ => None,
        }
    }

    /// Whether the provider's failure is the rate-limit class (issue
    /// #205): the classifier's `rate_limited` variant or the HTTP 429
    /// it is derived from — the one failure the pull gate parks the
    /// queue behind, never a disk or generic error.
    fn is_rate_limited(error: &SandboxError) -> bool {
        error.class_name() == Some("rate_limited") || error.http_code() == Some(429)
    }
}

impl SandboxRuntime for LifecycleManager {
    /// Provision the run's sandbox: TTL sized to the expected run, the
    /// idempotency key tied to the run, labels for the fleet janitor —
    /// then one `sandbox_created` span. A failure is one
    /// `sandbox_error` span and a `None`: the run proceeds on the local
    /// worktree (the pool is a benefit, never a prerequisite).
    fn begin(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> Option<SandboxLease> {
        self.begin_result(item, run, expected_run_seconds, now_epoch)
            .0
    }

    /// The gate-aware begin (issue #205): a rate-limited create — the
    /// [`SandboxError`]'s `rate_limited` class or its HTTP 429 —
    /// becomes a throttle the runner parks the job behind, naming the
    /// policy's first window; every other failed provision stays the
    /// shipped [`SandboxAcquire::Ready`]`(`None`)` degrade (the run
    /// proceeds on the local worktree) and a success is a lease
    /// exactly as before.
    fn begin_gated(
        &self,
        item: &ItemRef,
        run: u64,
        expected_run_seconds: u64,
        now_epoch: f64,
    ) -> SandboxAcquire {
        let (lease, error) = self.begin_result(item, run, expected_run_seconds, now_epoch);
        if lease.is_some() {
            return SandboxAcquire::Ready(lease.map(Box::new));
        }
        match error {
            Some(error) if Self::is_rate_limited(&error) => SandboxAcquire::Throttled(PullWait {
                reason: SANDBOX_RATE_LIMITED_REASON.to_string(),
                retry_after_seconds: self.pull.base_backoff_seconds,
                attempt: 0,
            }),
            _ => SandboxAcquire::Ready(None),
        }
    }

    /// Monitor (issue #122): a gone sandbox is recorded and tolerated;
    /// a still-alive one inside the margin band gets
    /// `extend_ttl` — until the maximum lifetime caps further
    /// extensions (`sandbox_capped`).
    fn heartbeat(&self, lease: &mut SandboxLease, now_epoch: f64) {
        if lease.expired {
            return;
        }
        // The audit shipper's drain step (issue #145): a cheap
        // lock-and-buffer poll between the attempts, flushing at the
        // batch trigger — the near-real-time shipping without ever
        // blocking the run.
        if let Some(shipper) = &lease.audit {
            shipper.pump(now_epoch);
        }
        let ts = iso(Some(now_epoch)).unwrap_or_default();
        let status = match self.provider.status(&lease.id) {
            Ok(status) => status,
            Err(e) => {
                let attempt = lease.extended_seconds as usize + 1;
                self.error_span(&lease.item, lease.run, attempt, "monitor", &e, &ts);
                return;
            }
        };
        if !status.alive() {
            // The sandbox was gone before the run was: record it and
            // carry the run gracefully (issue #122).
            let attempt = lease.extended_seconds as usize + 1;
            self.error_span(
                &lease.item,
                lease.run,
                attempt,
                "monitor",
                &SandboxError::Expired {
                    id: lease.id.clone(),
                },
                &ts,
            );
            lease.expired = true;
            return;
        }
        if status.ttl_remaining_seconds > self.policy.margin_seconds {
            return;
        }
        let total = lease.ttl_seconds + lease.extended_seconds;
        if !self.policy.may_extend(total, self.policy.extend_by_seconds) {
            self.span(
                "sandbox_capped",
                &format!("{}", lease.extended_seconds + 1),
                &lease.item,
                lease.run,
                &ts,
                &[
                    ("sandbox", sandbox_attr(&lease.id)),
                    (
                        "error",
                        serde_json::json!(SandboxError::MaxLifetime {
                            id: lease.id.clone()
                        }
                        .to_string()),
                    ),
                ],
            );
            return;
        }
        match self
            .provider
            .extend_ttl(&lease.id, self.policy.extend_by_seconds)
        {
            Ok(extended) => {
                lease.extended_seconds += self.policy.extend_by_seconds;
                lease.expires_epoch = now_epoch
                    + extended
                        .ttl_remaining_seconds
                        .max(self.policy.extend_by_seconds) as f64;
                self.span(
                    "sandbox_extended",
                    &format!("{}", lease.extended_seconds),
                    &lease.item,
                    lease.run,
                    &ts,
                    &[
                        ("sandbox", sandbox_attr(&lease.id)),
                        (
                            "add_seconds",
                            serde_json::json!(self.policy.extend_by_seconds),
                        ),
                        (
                            "ttl_remaining_seconds",
                            serde_json::json!(extended.ttl_remaining_seconds),
                        ),
                    ],
                );
            }
            Err(e) => {
                let attempt = lease.extended_seconds as usize + 2;
                self.error_span(&lease.item, lease.run, attempt, "extend", &e, &ts);
            }
        }
    }

    /// Teardown — success, failure or timeout (issue #122: reclaim in
    /// every outcome): the audit flush lands first (issue #145 — the
    /// VM's forwarded signal events ship into the store *before* the
    /// destroy, so no evidence dies with the VM), then one destroy,
    /// one `sandbox_destroyed` span, the destroy failure recorded and
    /// tolerated.
    fn teardown(&self, lease: SandboxLease, status: &str, now_epoch: f64) {
        let ts = iso(Some(now_epoch)).unwrap_or_default();
        if let Some(shipper) = &lease.audit {
            let summary = shipper.flush(now_epoch, "teardown");
            shipper.stop();
            if summary.dropped > 0 {
                eprintln!(
                    "spiral audit: {} buffered signal event(s) dropped at the cap before this flush",
                    summary.dropped
                );
            }
        }
        if let Err(e) = self.provider.destroy(&lease.id) {
            let attempt = lease.extended_seconds as usize + 3;
            self.error_span(&lease.item, lease.run, attempt, "destroy", &e, &ts);
        }
        self.span(
            "sandbox_destroyed",
            "0",
            &lease.item,
            lease.run,
            &ts,
            &[
                ("sandbox", sandbox_attr(&lease.id)),
                ("run_status", serde_json::json!(status)),
                ("expired", serde_json::Value::Bool(lease.expired)),
            ],
        );
    }
}

// ----------------------------------------------------- shipped runtime

/// The shipped runtime out of the fleet configuration: a remote
/// provider over curl with the config's credential from the environment
/// (issue #122: credentials stored securely — the token never lands in
/// the configuration file, the ledger or a log), and the audit
/// configuration the caller resolved by their own gate (issue #145 —
/// `Some(config)` arms every run's lease with an audit shipper).
/// `None` when the fleet is not configured or the credential
/// environment variable is unset or empty — the runs then proceed
/// exactly as before.
pub fn runtime_from_fleet(
    fleet: &FleetConfig,
    store: TraceStore,
    factory_version: &str,
    audit: Option<AuditConfig>,
    log_scope: Option<String>,
) -> Option<LifecycleManager> {
    let token = std::env::var(&fleet.token_env).ok()?;
    if token.trim().is_empty() {
        return None;
    }
    let provider = Box::new(crate::sandbox_provider::RemoteProvider::new(
        fleet.endpoint.clone(),
        token,
        Box::new(crate::sandbox_http::CurlTransport::new()),
    ));
    // The log export's validated scope (issue #194): the offer rides
    // the runner host's local.toml — the validated scope stamps every
    // lease; a refused offer would be a stderr note at the wiring and
    // none here, and the export's best-effort posture is the wiring's
    // `with_log_scope` never gating a lease.
    Some(
        LifecycleManager::from_fleet(provider, fleet, store, factory_version)
            .with_audit(audit)
            .with_log_scope(log_scope),
    )
}

// --------------------------------------------------------- fake (tests)

/// The in-memory [`SandboxRuntime`] (ADR-0001 D2): records every call
/// in order, fails provisionings on demand, never touches a network.
/// The runner's tests drive the whole loop through this fake.
#[derive(Debug, Default)]
pub struct FakeSandboxRuntime {
    /// Every call, in order: `begin`, `heartbeat`, `teardown:<status>`.
    events: std::sync::Mutex<Vec<String>>,
    /// Whether `begin` should fail (a pool outage).
    fail_provision: bool,
}

impl FakeSandboxRuntime {
    /// A healthy, recording fake.
    pub fn new() -> Self {
        Self::default()
    }

    /// A fake whose pool cannot provision — the runs go on without one.
    pub fn failing() -> Self {
        FakeSandboxRuntime {
            events: std::sync::Mutex::new(Vec::new()),
            fail_provision: true,
        }
    }

    /// The recorded calls, in order.
    pub fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The sandbox id the last begin leased, if any.
    pub fn leased_id(&self) -> Option<String> {
        self.events()
            .iter()
            .rev()
            .find_map(|e| e.strip_prefix("lease:").map(str::to_string))
    }
}

impl SandboxRuntime for FakeSandboxRuntime {
    fn begin(
        &self,
        _item: &ItemRef,
        _run: u64,
        expected_run_seconds: u64,
        _now_epoch: f64,
    ) -> Option<SandboxLease> {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.push("begin".into());
        if self.fail_provision {
            return None;
        }
        let id = format!("sb-fake-{}", events.len());
        events.push(format!("lease:{id}"));
        Some(SandboxLease {
            id,
            item: ItemRef {
                owner: "octo".into(),
                repo: "spiral".into(),
                issue: 122,
            },
            run: 7,
            ttl_seconds: expected_run_seconds.max(1),
            created_epoch: _now_epoch,
            expires_epoch: _now_epoch + expected_run_seconds.max(1) as f64,
            extended_seconds: 0,
            expired: false,
            audit: None,
            image: None,
            log_scope: None,
        })
    }

    fn heartbeat(&self, _lease: &mut SandboxLease, _now_epoch: f64) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push("heartbeat".into());
    }

    fn teardown(&self, lease: SandboxLease, status: &str, _now_epoch: f64) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("teardown:{status}"));
        let _ = format!("{lease:?}"); // the fake records nothing else
    }
}

/// The manager's unit tests: TTL sizing, the idempotency key, the
/// heartbeat's extend band, and the graceful-expiration rule.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::SandboxStatus;
    use crate::sandbox::SANDBOX_SOURCE;

    /// The item of these tests.
    fn item() -> ItemRef {
        "octo/spiral#122".parse().unwrap()
    }

    /// A manager over a fallback-minting fake, with a temp store.
    fn with_manager(
        provider: crate::sandbox::FakeProvider,
        policy: TtlPolicy,
    ) -> (LifecycleManager, TraceStore) {
        let store = temp_store();
        (
            LifecycleManager::new(
                Box::new(provider),
                policy,
                ResourceDefaults {
                    cpu: 2,
                    memory: 4096,
                    disk: 20,
                },
                store.clone(),
                "test-factory",
            ),
            store,
        )
    }

    /// A unique temp store per test.
    fn temp_store() -> TraceStore {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spiral-sandbox-mgr-{}-{id}",
            std::process::id() as u64
        ));
        TraceStore::open(dir).expect("temp store opens")
    }

    /// The sandbox ids of one run's spans of a kind.
    fn span_ids(store: &TraceStore, item: &ItemRef, kind: &str) -> Vec<serde_json::Value> {
        store
            .read_item(item)
            .spans
            .iter()
            .filter(|span| span.kind == kind)
            .map(|span| span.attrs["sandbox"].clone())
            .collect()
    }

    /// The kinds of one run's spans, in append order.
    fn span_kinds(store: &TraceStore, item: &ItemRef) -> Vec<String> {
        store
            .read_item(item)
            .spans
            .iter()
            .filter(|s| s.source == SANDBOX_SOURCE)
            .map(|s| s.kind.clone())
            .collect()
    }

    /// TTL sizing: the expected run plus margin beats the default; the
    /// maximum lifetime caps everything.
    #[test]
    fn ttl_sizing_gives_the_run_room_and_respects_the_cap() {
        let policy = TtlPolicy {
            default_seconds: 3600,
            margin_seconds: 900,
            extend_by_seconds: 1800,
            max_lifetime_seconds: 7200,
        };
        // A short run: the default stands.
        assert_eq!(policy.ttl_for(1200), 3600);
        // A long run: expected + margin wins, even over the default.
        assert_eq!(policy.ttl_for(5400), 6300, "5400 + 900");
        // Sanity: the ask can never exceed the cap.
        assert_eq!(policy.ttl_for(1_000_000), 7200);
    }

    /// The idempotency key ties to the run and stamps the moment — two
    /// provisions of one run at one instant share nothing, run id and
    /// issue both appear.
    #[test]
    fn the_idempotency_key_is_tied_to_the_run() {
        let a = LifecycleManager::idempotency_key(&item(), 5, 1_765_000_000.0);
        let b = LifecycleManager::idempotency_key(&item(), 6, 1_765_000_000.0);
        assert_ne!(a, b, "a different run is a different key");
        assert!(a.contains("octo/spiral#122"), "{a}");
        assert!(a.contains("r5"), "{a}");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '#' || c == '-' || c == '/'),
            "{a}"
        );
    }

    /// Provision → healthy heartbeat far from the margin (no extend) →
    /// heartbeat inside the margin band (extend) → teardown. The spans
    /// tell the story in order, one sandbox end to end.
    #[test]
    fn the_lifecycle_provisions_extends_and_reclaims() {
        let item = item();
        // The fallback create mints `sb-life-1`; its statuses come
        // scripted: first far from the margin, then inside it, and the
        // extension answers with the new remaining seconds.
        let fake = crate::sandbox::FakeProvider::new()
            .with_create_fallback("sb-life")
            .with_status(
                "sb-life-1",
                vec![
                    Ok(SandboxStatus {
                        id: "sb-life-1".into(),
                        state: "running".into(),
                        ttl_remaining_seconds: 3000,
                    }),
                    Ok(SandboxStatus {
                        id: "sb-life-1".into(),
                        state: "running".into(),
                        ttl_remaining_seconds: 800,
                    }),
                ],
            )
            .with_extend(
                "sb-life-1",
                vec![Ok(SandboxStatus {
                    id: "sb-life-1".into(),
                    state: "running".into(),
                    ttl_remaining_seconds: 2600,
                })],
            );
        let (manager, store) = with_manager(fake, TtlPolicy::default());
        let now = 1_765_000_000.0;

        let Some(mut lease) = manager.begin(&item, 9, 2400, now) else {
            panic!("a fallback provision works");
        };
        assert_eq!(lease.ttl_seconds, 3600, "the default ttl, run 40m");
        // Healthy, far from the margin: no extend.
        manager.heartbeat(&mut lease, now + 300.0);
        // Inside the margin: the extend.
        manager.heartbeat(&mut lease, now + 400.0);
        manager.teardown(lease.clone(), "success", now + 2400.0);

        assert_eq!(
            span_kinds(&store, &item),
            vec!["sandbox_created", "sandbox_extended", "sandbox_destroyed",]
        );
        let created = span_ids(&store, &item, "sandbox_created");
        let destroyed = span_ids(&store, &item, "sandbox_destroyed");
        assert_eq!(
            created[0], destroyed[0],
            "one sandbox, created and reclaimed"
        );
        assert_eq!(created[0].as_str().unwrap_or(""), "sb-life-1");
    }

    /// A sandbox gone mid-run reads as an error span, sets the lease
    /// expired, and no extension rides a dead sandbox; the run (the
    /// test) carries on and the teardown still records.
    #[test]
    fn a_mid_run_expiration_is_recorded_and_tolerated() {
        let item = item();
        let fake = crate::sandbox::FakeProvider::new()
            .with_create_fallback("sb-dead")
            .with_status(
                "sb-dead-1",
                vec![Ok(SandboxStatus {
                    id: "sb-dead-1".into(),
                    state: "expired".into(),
                    ttl_remaining_seconds: 0,
                })],
            );
        let (manager, store) = with_manager(fake, TtlPolicy::default());
        let now = 1_765_000_000.0;
        let Some(mut lease) = manager.begin(&item, 11, 600, now) else {
            panic!("a fallback provision works");
        };
        manager.heartbeat(&mut lease, now + 1.0);
        assert!(lease.expired);
        manager.teardown(lease, "failed", now + 2.0);
        let kinds = span_kinds(&store, &item);
        assert_eq!(
            kinds,
            vec![
                "sandbox_created".to_string(),
                "sandbox_error".to_string(),
                "sandbox_destroyed".to_string(),
            ],
            "{kinds:?}"
        );
    }

    /// The max lifetime caps extensions: no extend past the ceiling.
    #[test]
    fn the_maximum_lifetime_caps_the_extensions() {
        let item = item();
        // 60s lifetime, 0 margin — a heartbeat hits the band at once.
        let policy = TtlPolicy {
            default_seconds: 60,
            margin_seconds: 30,
            extend_by_seconds: 45,
            max_lifetime_seconds: 100,
        };
        let fake = crate::sandbox::FakeProvider::new()
            .with_create_fallback("sb-cap")
            .with_status(
                "sb-cap-1",
                vec![Ok(SandboxStatus {
                    id: "sb-cap-1".into(),
                    state: "running".into(),
                    ttl_remaining_seconds: 5,
                })],
            )
            .with_extend(
                "sb-cap-1",
                vec![Ok(SandboxStatus {
                    id: "sb-cap-1".into(),
                    state: "running".into(),
                    ttl_remaining_seconds: 50,
                })],
            );
        let (manager, store) = with_manager(fake, policy);
        let now = 1_765_000_000.0;
        let Some(mut lease) = manager.begin(&item, 12, 0, now) else {
            panic!("a fallback provision works");
        };
        // 60 + 45 = 105 > 100: the first heartbeat is capped.
        manager.heartbeat(&mut lease, now + 1.0);
        let kinds = span_kinds(&store, &item);
        assert!(kinds.contains(&"sandbox_capped".to_string()), "{kinds:?}");
        assert!(
            !kinds.contains(&"sandbox_extended".to_string()),
            "{kinds:?}"
        );
    }

    /// A failed provision is one `sandbox_error` span and a `None` —
    /// the run goes on without a sandbox.
    #[test]
    fn a_failed_provision_degrades_to_none() {
        let item = item();
        let fake = crate::sandbox::FakeProvider::new().with_create(vec![Err(
            SandboxError::Transport("connection refused".into()),
        )]);
        let (manager, store) = with_manager(fake, TtlPolicy::default());
        let now = 1_765_000_000.0;
        let lease = manager.begin(&item, 13, 600, now);
        assert!(lease.is_none());
        assert_eq!(
            span_kinds(&store, &item),
            vec!["sandbox_error"],
            "exactly one recorded failure"
        );
    }

    /// No provider body — sanitized or not — can carry the token: the
    /// whole run's trail is credential-free.
    #[test]
    fn no_span_carries_a_credential() {
        let item = item();
        let secret = "sk-live-secret-42";
        // A provider whose errors echo the credential (issue #122's
        // pitfall): the spans must still come out clean.
        let fake =
            crate::sandbox::FakeProvider::new().with_create(vec![Err(SandboxError::Status {
                code: 500,
                class: "server_internal",
                detail: crate::sandbox::sanitize_error_body(
                    "boom: Authorization: Bearer sk-live-secret-42",
                    secret,
                ),
            })]);
        let (manager, store) = with_manager(fake, TtlPolicy::default());
        let _ = manager.begin(&item, 14, 600, 1_765_000_000.0);
        let all = store
            .read_item(&item)
            .spans
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!all.contains(secret), "{all}");
        assert!(!all.contains("sk-live"), "{all}");
    }

    /// The audit tie-in end-to-end (issue #145): a lease armed from the
    /// audit configuration, a heartbeat pump that buffers the spool's
    /// forwarded signal event, and a teardown whose flush lands the
    /// `signal_audit` and `signal_audit_flushed` spans in the store
    /// with the sandbox's own identity — the destroy's ordering step,
    /// no evidence dying with the VM.
    #[test]
    fn the_lease_carries_the_audit_shipper_and_the_teardown_flushes_before_destroy() {
        let item = item();
        let fake = crate::sandbox::FakeProvider::new().with_create_fallback("sb-audit");
        let store = temp_store();
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("temp dir: {e:?}"));
        let spool = dir.path().join("fleet.log");
        std::fs::write(&spool, b"").unwrap_or_else(|e| panic!("empty spool: {e:?}"));
        let manager = LifecycleManager::new(
            Box::new(fake),
            TtlPolicy::default(),
            ResourceDefaults {
                cpu: 2,
                memory: 4096,
                disk: 20,
            },
            store.clone(),
            "test-factory",
        )
        .with_audit(Some(crate::audit::AuditConfig {
            separation: crate::audit::default_user_separation(),
            spool_path: spool.clone(),
            shipper: crate::audit::AuditShipperConfig {
                max_buffered: 8,
                flush_batch: 100,
            },
            poll_interval_s: 2.0,
            pump_thread: false,
        }));
        let now = 1_765_000_000.0;
        let Some(mut lease) = manager.begin(&item, 21, 600, now) else {
            panic!("a fallback provision works");
        };
        assert!(lease.audit.is_some(), "the audit config arms the lease");

        // The signal event arrives on the spool after the lease anchored:
        // the heartbeat's pump reads it, the buffer holds it.
        let mut spool_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&spool)
            .unwrap_or_else(|e| panic!("open the spool for appending: {e:?}"));
        use std::io::Write as _;
        spool_file
            .write_all(
                br#"type=SYSCALL msg=audit(1657001685.727:558): arch=c000003e syscall=62 success=yes exit=0 a0=3b60 a1=9 a2=0 a3=0 ppid=1 pid=4217 auid=1000 uid=1000 comm="kill" exe="/usr/bin/kill" key="spiral-signal"
type=OBJ_PID msg=audit(1657001685.727:558): opid=15200 oauid=-1 ouid=0 oses=-1 obj=system_u:system_r:httpd_t:s0 ocomm="httpd"
"#,
            )
            .unwrap_or_else(|e| panic!("append the event: {e:?}"));
        drop(spool_file);
        manager.heartbeat(&mut lease, now + 1.0);

        manager.teardown(lease, "success", now + 2.0);
        let trace = store.read_item(&item);
        let audit_kinds: Vec<&str> = trace
            .spans
            .iter()
            .filter(|span| span.source == crate::audit::AUDIT_SOURCE)
            .map(|span| span.kind.as_str())
            .collect();
        assert_eq!(
            audit_kinds,
            vec!["signal_audit", "signal_audit_flushed"],
            "{audit_kinds:?}"
        );
        let signals: Vec<&spiral_core::span::Span> = trace
            .spans
            .iter()
            .filter(|span| span.kind == "signal_audit")
            .collect();
        assert_eq!(signals[0].attrs["sandbox"], "sb-audit-1");
        assert_eq!(signals[0].attrs["signal_name"], "SIGKILL");
        assert_eq!(signals[0].attrs["sender_pid"], 4217);
        assert_eq!(signals[0].run, Some(21));
    }

    /// No provider body — an edge proxy's WAF page in particular
    /// (issue #123) — can reach a span's error fields: the sandbox
    /// error surfaces classified (`class`, `status`, the concise
    /// message), the page's HTML is discarded at the classification
    /// boundary.
    #[test]
    fn no_span_carries_html_from_a_provider_error() {
        let item = item();
        // A provider whose 403 error body is a full WAF page, the
        // content type naming it (issue #123's pitfall): the span
        // path must show the classification only.
        let fake =
            crate::sandbox::FakeProvider::new().with_create(vec![Err(SandboxError::Status {
                code: 403,
                class: "infrastructure_block",
                detail: spiral_core::error_classification::classify(
                    403,
                    Some("text/html"),
                    b"<html><body><h1>403</h1><div>request blocked by rule 7</div></body></html>",
                    None,
                )
                .message,
            })]);
        let (manager, store) = with_manager(fake, TtlPolicy::default());
        let _ = manager.begin(&item, 15, 600, 1_765_000_000.0);
        let all = store
            .read_item(&item)
            .spans
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!all.contains('<'), "raw HTML may never reach a span: {all}");
        assert!(
            !all.contains("rule 7"),
            "page content may never reach a span: {all}"
        );
        assert!(
            all.contains("infrastructure_block"),
            "the class is the structured field: {all}"
        );
        assert!(
            all.contains("firewall"),
            "the message names the block: {all}"
        );
    }
}
