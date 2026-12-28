//! Isolated Linux desktop providers (issue #1561): the daemon-side
//! manager that turns a [`DesktopProvider`] into a run-lifecycle
//! resource with the same shape the sandbox manager gives the runner -
//! boot budgets, spans, fail-soft persistence - so a run that asks for
//! a desktop gets one, and every desktop a run started is torn down.
//!
//! The manager owns the whole lifecycle the issue lays down:
//!
//! * **Detection at startup, never at request time.** The provider's
//!   [`DesktopProvider::host_support`] runs once per daemon start and
//!   its result is persisted; a request never re-probes the host.
//! * **Budgets from the factory.** [`DesktopBudgets`] (disk ceiling,
//!   boot deadline, concurrency cap) arrive from the factory definition
//!   and are enforced here - the scheduler's existing budget machinery
//!   refuses an over-ceiling request, and the concurrency cap holds
//!   the running-desktop disk total under the ceiling (pitfall a).
//! * **Persistence and reaping.** Every handle the manager hands out
//!   is written to the store home's `desktop.json`; on the next start
//!   the manager adopts what it lists before it writes the file again,
//!   and tears down every handle the provider still knows - a daemon
//!   killed mid-provision leaves no VM behind (pitfall d). A handle
//!   leaves the file only once its desktop is gone: one that will not
//!   stop stays on record, counts against the budgets and is tried
//!   again.
//! * **Spans.** `desktop_provisioned`, `desktop_ready`,
//!   `desktop_torn_down` and `desktop_error` land in the trace store
//!   with the factory version stamped, exactly like the sandbox
//!   lifecycle's spans.
//!
//! The concrete backend (KVM today, more later) is a feature of the
//! binary: the default build carries no backend and every call reports
//! a structured [`UnsupportedReason`]. No code path outside this module
//! names a concrete backend type - the manager deals only in the
//! [`DesktopProvider`] trait object and its domain types.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use spiral_core::desktop::{
    spans, DesktopBudgets, DesktopError, DesktopHandle, DesktopProvider, DesktopSpec, HostSupport,
    UnsupportedReason,
};
use spiral_core::lifecycle::iso;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;

/// The span source of the desktop lifecycle (ADR-0001 D3's open set),
/// mirroring `spiral_exec::sandbox::SANDBOX_SOURCE`.
pub const DESKTOP_SOURCE: &str = "desktop";

/// The persistence file's name under the store home (issue #1561).
const DESKTOP_STATE_FILE: &str = "desktop.json";

/// The schema version of `desktop.json`.
const STATE_SCHEMA: u64 = 1;

// ------------------------------------------------------------- backend

/// The provider the daemon runs (issue #1561): the feature-off build
/// carries `NoneBackend`, the `desktop-kvm` build swaps in the KVM
/// provider. No call site outside this module names either - the
/// feature-off build reports unsupported, never panics (pitfall b).
fn backend() -> Option<Box<dyn DesktopProvider + Send + Sync>> {
    #[cfg(feature = "desktop-kvm")]
    {
        KvmBackend::boxed()
    }
    #[cfg(not(feature = "desktop-kvm"))]
    {
        NoneBackend::boxed()
    }
}

/// The feature-off backend: a host with nothing. Every call answers
/// with the structured `UnsupportedReason`; the daemon never panics.
#[cfg(not(feature = "desktop-kvm"))]
struct NoneBackend;

/// The feature-off backend's boxed constructor.
#[cfg(not(feature = "desktop-kvm"))]
impl NoneBackend {
    fn boxed() -> Option<Box<dyn DesktopProvider + Send + Sync>> {
        Some(Box::new(Self))
    }
}

#[cfg(not(feature = "desktop-kvm"))]
impl DesktopProvider for NoneBackend {
    fn name(&self) -> &'static str {
        "none"
    }

    fn host_support(&self) -> HostSupport {
        HostSupport::Unsupported {
            reason: UnsupportedReason::NoKvm,
        }
    }

    fn start(&self, _spec: &DesktopSpec) -> Result<DesktopHandle, DesktopError> {
        Err(DesktopError::Unsupported(UnsupportedReason::NoKvm))
    }

    fn status(
        &self,
        _handle: &DesktopHandle,
    ) -> Result<spiral_core::desktop::DesktopStatus, DesktopError> {
        Err(DesktopError::Unsupported(UnsupportedReason::NoKvm))
    }

    fn stop(&self, _handle: &DesktopHandle) -> Result<(), DesktopError> {
        Err(DesktopError::Unsupported(UnsupportedReason::NoKvm))
    }
}

// ------------------------------------------------------- kvm backend

/// The `desktop-kvm` backend (issue #1561): detection is real - the
/// `/dev/kvm` device's existence and the daemon's write permission
/// are measured here, once, and the result is the `HostCapabilities`
/// the daemon carries verbatim. Boot stays unimplemented: this crate
/// pins no VMM dependency (ADR-0001 D13), so a request past detection
/// answers with the structured `UnsupportedReason::MissingImage`
/// naming the real gap - never a panic (pitfall b).
#[cfg(feature = "desktop-kvm")]
struct KvmBackend;

/// The `/dev/kvm` device the backend measures (issue #1561).
#[cfg(feature = "desktop-kvm")]
const KVM_DEVICE: &str = "/dev/kvm";

#[cfg(feature = "desktop-kvm")]
impl KvmBackend {
    fn boxed() -> Option<Box<dyn DesktopProvider + Send + Sync>> {
        Some(Box::new(Self))
    }

    /// The measurement behind `host_support`: the device exists and
    /// the daemon may write to it. `false` when either fails - the
    /// daemon reads this once at startup and never guesses.
    fn kvm_usable(&self) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(KVM_DEVICE)
            .map(|metadata| metadata.permissions().mode() & 0o222 != 0)
            .unwrap_or(false)
    }
}

#[cfg(feature = "desktop-kvm")]
impl DesktopProvider for KvmBackend {
    fn name(&self) -> &'static str {
        "kvm"
    }

    fn host_support(&self) -> HostSupport {
        if self.kvm_usable() {
            HostSupport::Supported(spiral_core::desktop::HostCapabilities {
                kvm_available: true,
                nested: false,
                image_store: None,
                free_disk_bytes: free_disk_bytes(),
            })
        } else {
            HostSupport::Unsupported {
                reason: UnsupportedReason::NoKvm,
            }
        }
    }

    fn start(&self, _spec: &DesktopSpec) -> Result<DesktopHandle, DesktopError> {
        // Detection passed but the boot path is unimplemented (no VMM
        // dependency in this crate): the refusal is structured, the
        // reason names the real gap, nothing panics.
        Err(DesktopError::Unsupported(UnsupportedReason::MissingImage))
    }

    fn status(
        &self,
        _handle: &DesktopHandle,
    ) -> Result<spiral_core::desktop::DesktopStatus, DesktopError> {
        Err(DesktopError::Unknown)
    }

    fn stop(&self, _handle: &DesktopHandle) -> Result<(), DesktopError> {
        Err(DesktopError::Unknown)
    }
}

/// The bytes free on the store's filesystem (issue #1561): best
/// effort - `0` when the query fails, which reads as "no disk".
#[cfg(feature = "desktop-kvm")]
fn free_disk_bytes() -> u64 {
    let home = spiral_store::trace::spiral_home();
    if !home.exists() {
        return 0;
    }
    // `df` is a stable POSIX interface; the crate adds no dependency
    // for a best-effort figure.
    let output = std::process::Command::new("df")
        .arg("-k")
        .arg(&home)
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            // The second line holds one record: filesystem, 1K
            // blocks, used, available, capacity, mount.
            text.lines()
                .nth(1)
                .and_then(|line| line.split_whitespace().nth(3))
                .and_then(|available| available.parse::<u64>().ok())
                .map(|kilobytes| kilobytes.saturating_mul(1024))
                .unwrap_or(0)
        }
        _ => 0,
    }
}

// ------------------------------------------------------------ state

/// The persisted desktop state (issue #1561): what the daemon knows
/// when it starts, so a crash or a restart reaps every VM it left.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopStateFile {
    /// The schema version.
    pub v: u64,
    /// The support detection the startup ran, verbatim.
    pub support: HostSupport,
    /// Every handle the manager handed out and not yet torn down.
    pub handles: Vec<PersistedHandle>,
}

/// One persisted handle: the provider's handle plus the run and item
/// it serves, so reaping can route the spans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedHandle {
    /// The provider's desktop identifier.
    pub id: String,
    /// The work item the desktop serves.
    pub workspace_id: String,
    /// The run that holds the desktop.
    pub run: Option<u64>,
    /// Disk the desktop was created with, in bytes.
    pub disk_bytes: u64,
    /// The item the spans route to, when the manager knows one.
    pub item: Option<String>,
}

impl From<&DesktopHandle> for PersistedHandle {
    fn from(handle: &DesktopHandle) -> Self {
        Self {
            id: handle.id.clone(),
            workspace_id: handle.workspace_id.clone(),
            run: handle.run,
            disk_bytes: handle.disk_bytes,
            item: None,
        }
    }
}

impl From<&PersistedHandle> for DesktopHandle {
    fn from(persisted: &PersistedHandle) -> Self {
        Self {
            id: persisted.id.clone(),
            workspace_id: persisted.workspace_id.clone(),
            run: persisted.run,
            disk_bytes: persisted.disk_bytes,
            created_epoch: 0.0,
        }
    }
}

// ----------------------------------------------------------- manager

/// Why a desktop request was refused, in the structured vocabulary the
/// log and the JSON API carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopRefusal {
    /// The host does not support desktops.
    Unsupported(UnsupportedReason),
    /// The request passed a budget ceiling.
    Budget(DesktopError),
    /// The provider could not serve the request.
    Provider(DesktopError),
}

impl std::fmt::Display for DesktopRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(reason) => write!(f, "host unsupported: {reason}"),
            Self::Budget(error) => write!(f, "{error}"),
            Self::Provider(error) => write!(f, "{error}"),
        }
    }
}

/// The desktop lifecycle manager (issue #1561): the daemon-side owner
/// of the `DesktopProvider` trait object, the budget enforcement, the
/// persistence and the reaping. The shape `LifecycleManager` gives the
/// sandbox lifecycle, with the desktop vocabulary.
pub struct DesktopManager {
    provider: Box<dyn DesktopProvider + Send + Sync>,
    budgets: DesktopBudgets,
    home: PathBuf,
    store: TraceStore,
    factory_version: String,
    /// The startup detection, verbatim, served by the JSON API.
    support: Mutex<Option<HostSupport>>,
    /// The live handles, one per running desktop, the adopted ones
    /// included until they are reaped.
    handles: Mutex<Vec<DesktopHandle>>,
    /// The disk the running desktops hold, bytes.
    used_disk: AtomicU64,
    /// The running desktop count.
    running: AtomicUsize,
    /// The handles a previous life left in `desktop.json`, still to be
    /// stopped. Read once, at construction: every later write of the
    /// file carries them until they are reaped.
    orphans: Mutex<Vec<DesktopHandle>>,
}

impl DesktopManager {
    /// A manager over the compiled-in backend, budgets and factory
    /// version included, persisting under `home` and routing spans
    /// through `store`. The startup detection runs lazily on first
    /// use - the daemon calls `detect` itself at construction.
    pub fn new(
        budgets: DesktopBudgets,
        home: PathBuf,
        store: TraceStore,
        factory_version: impl Into<String>,
    ) -> Self {
        Self::with_provider(
            backend().expect("a provider backend is always compiled in"),
            budgets,
            home,
            store,
            factory_version,
        )
    }

    /// A manager over an explicit provider (the tests' seam, mirroring
    /// `LifecycleManager`'s injection): the fake runtimes plug in
    /// here, the production path never sees them.
    pub fn with_provider(
        provider: Box<dyn DesktopProvider + Send + Sync>,
        budgets: DesktopBudgets,
        home: PathBuf,
        store: TraceStore,
        factory_version: impl Into<String>,
    ) -> Self {
        let orphans: Vec<DesktopHandle> = read_state(&home)
            .map(|state| state.handles.iter().map(DesktopHandle::from).collect())
            .unwrap_or_default();
        let used_disk = orphans
            .iter()
            .fold(0u64, |sum, handle| sum.saturating_add(handle.disk_bytes));
        Self {
            provider,
            budgets,
            home,
            store,
            factory_version: factory_version.into(),
            support: Mutex::new(None),
            handles: Mutex::new(orphans.clone()),
            used_disk: AtomicU64::new(used_disk),
            running: AtomicUsize::new(orphans.len()),
            orphans: Mutex::new(orphans),
        }
    }

    /// The backend's stable name (`"none"` by default, `"kvm"` with
    /// the feature): the value the daemon log and the JSON API carry.
    pub fn backend_name(&self) -> &'static str {
        self.provider.name()
    }

    /// The startup detection (issue #1561, pitfall b): run once per
    /// daemon start, persist the result, and never re-probe. The
    /// artificial-host tests plug a provider whose detection answers
    /// with the structured cause; the default build answers `NoKvm`
    /// without panicking.
    pub fn detect(&self) -> HostSupport {
        let support = self.provider.host_support();
        *self.support.lock().expect("desktop support lock") = Some(support.clone());
        self.persist();
        support
    }

    /// The detection the startup ran, verbatim.
    pub fn support(&self) -> Option<HostSupport> {
        self.support.lock().expect("desktop support lock").clone()
    }

    /// The persisted state, for the JSON API and the tests.
    pub fn state(&self) -> Option<DesktopStateFile> {
        read_state(&self.home)
    }

    /// The live handles: one per running desktop, in provision order.
    pub fn handles(&self) -> Vec<DesktopHandle> {
        self.handles.lock().expect("desktop handles lock").clone()
    }

    /// The disk the running desktops hold, bytes.
    pub fn used_disk(&self) -> u64 {
        self.used_disk.load(Ordering::Acquire)
    }

    /// The running desktop count.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::Acquire)
    }

    /// The budgets a factory definition carries (issue #1561): the
    /// factory's own desktop keys, the same defaults the daemon falls
    /// back to when a factory cannot be read.
    pub fn budgets_from(factory: &spiral_core::factory::Factory) -> DesktopBudgets {
        DesktopBudgets {
            max_desktops: factory.budgets.max_desktops,
            disk_ceiling_bytes: factory.budgets.desktop_disk_bytes,
            boot_deadline_seconds: factory.budgets.desktop_boot_seconds,
        }
    }

    /// The daemon's fallback budgets (issue #1561): the factory
    /// defaults, for the fail-soft path where no factory loaded.
    pub fn default_budgets() -> DesktopBudgets {
        DesktopBudgets {
            max_desktops: 2,
            disk_ceiling_bytes: 20 * 1024 * 1024 * 1024,
            boot_deadline_seconds: 120,
        }
    }

    /// The budget the manager enforces, for the tests and the API.
    pub fn budgets(&self) -> DesktopBudgets {
        self.budgets
    }

    /// Provision a desktop for `spec` (issue #1561): refuse when the
    /// host is unsupported or a budget ceiling stops the request, then
    /// start the boot, record the handle and emit the spans. The boot
    /// deadline is the spec's; a provider that misses it answers
    /// `BootDeadline`, which becomes a structured refusal.
    pub fn provision(
        &self,
        spec: &DesktopSpec,
        run: Option<u64>,
    ) -> Result<DesktopHandle, DesktopRefusal> {
        self.reap_orphans();
        // The detection: startup measured it, this reads it.
        let support = self.support.lock().expect("desktop support lock").clone();
        match &support {
            Some(HostSupport::Unsupported { reason }) => {
                return Err(DesktopRefusal::Unsupported(reason.clone()));
            }
            Some(HostSupport::Supported(_)) => {}
            None => {
                // A request before any detection: detect now (the
                // daemon detects at construction, but a manager built
                // by hand must still refuse cleanly, never guess).
                let support = self.detect();
                if let HostSupport::Unsupported { reason } = &support {
                    return Err(DesktopRefusal::Unsupported(reason.clone()));
                }
            }
        }
        // The budget enforcement: the factory's ceilings, applied to
        // the request before the provider sees it.
        self.enforce_budgets(spec)?;
        // The boot.
        let mut handle = match self.provider.start(spec) {
            Ok(handle) => handle,
            Err(error) => {
                self.error_span(spec, run, None, &error);
                return Err(DesktopRefusal::Provider(error));
            }
        };
        handle.run = run;
        // The record: the handle is persisted before the run is told,
        // so a crash between the two still leaves a reaper's trail.
        {
            let mut handles = self.handles.lock().expect("desktop handles lock");
            handles.push(handle.clone());
            self.used_disk
                .fetch_add(handle.disk_bytes, Ordering::AcqRel);
            self.running.fetch_add(1, Ordering::AcqRel);
        }
        self.persist();
        self.provision_span(&handle, spec, run);
        Ok(handle)
    }

    /// The shadow-mode validation (issue #1561): the startup
    /// detection, the orphan reaping and the budget checks - every
    /// refusal the real provision would hit - with no VM started.
    /// Shadow mode must exercise exactly what `on` would refuse on,
    /// so a factory misconfiguration or an unsupported host is
    /// visible in the shadow telemetry before the flip.
    pub fn validate_request(&self, spec: &DesktopSpec) -> Result<(), DesktopRefusal> {
        self.reap_orphans();
        let support = self.support.lock().expect("desktop support lock").clone();
        match &support {
            Some(HostSupport::Unsupported { reason }) => {
                return Err(DesktopRefusal::Unsupported(reason.clone()));
            }
            Some(HostSupport::Supported { .. }) => {}
            None => return Err(DesktopRefusal::Provider(DesktopError::Unknown)),
        }
        self.enforce_budgets(spec)
    }

    /// Tear a desktop down (issue #1561): idempotent, and always
    /// recorded - a teardown that fails is still an error span, never
    /// a silent hole.
    pub fn teardown(&self, handle: &DesktopHandle) -> Result<(), DesktopError> {
        let started = Instant::now();
        let result = self.provider.stop(handle);
        let duration_s = started.elapsed().as_secs_f64();
        match &result {
            Ok(()) => {
                self.forget(handle);
                self.teardown_span(handle, duration_s);
            }
            Err(error) => {
                self.error_span(&spec_of(handle), handle.run, Some(handle), error);
            }
        }
        result
    }

    /// The state of a handle, from the provider's view.
    pub fn status(
        &self,
        handle: &DesktopHandle,
    ) -> Result<spiral_core::desktop::DesktopStatus, DesktopError> {
        self.provider.status(handle)
    }

    /// Reap every handle a previous life left behind (issue #1561,
    /// pitfall d): a daemon killed mid-provision leaves the handle on
    /// disk, and the next start tears the VM down. Each handle is
    /// forgotten only after its desktop is gone; one that fails to stop
    /// stays on record and is tried again on the next call or the next
    /// start. Returns how many are gone. Never touches a desktop this
    /// manager provisioned itself.
    pub fn reap_orphans(&self) -> usize {
        let orphans = std::mem::take(&mut *self.orphans());
        let mut reaped = 0usize;
        for handle in orphans {
            // A handle the provider no longer knows is already gone;
            // forgetting it is the correct outcome, not an error.
            match self.provider.stop(&handle) {
                Ok(()) | Err(DesktopError::Unknown) => {
                    self.forget(&handle);
                    reaped += 1;
                }
                Err(error) => {
                    self.error_span(&spec_of(&handle), handle.run, Some(&handle), &error);
                    self.orphans().push(handle);
                }
            }
        }
        reaped
    }

    /// How many desktops of a previous life would not stop yet.
    pub fn unreaped(&self) -> usize {
        self.orphans().len()
    }

    // ------------------------------------------------------------ internals

    /// The orphans still to be stopped.
    fn orphans(&self) -> MutexGuard<'_, Vec<DesktopHandle>> {
        self.orphans.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The factory's ceilings against the request (issue #1561,
    /// pitfall a): the concurrency cap, the disk total and the boot
    /// deadline. Zero ceilings do not apply.
    fn enforce_budgets(&self, spec: &DesktopSpec) -> Result<(), DesktopRefusal> {
        let max = self.budgets.max_desktops;
        if max > 0 && self.running.load(Ordering::Acquire) >= max as usize {
            let error = DesktopError::BudgetExceeded {
                ceiling: "max_desktops",
                limit: max,
                requested: self.running.load(Ordering::Acquire) as u64 + 1,
            };
            self.error_span(spec, None, None, &error);
            return Err(DesktopRefusal::Budget(error));
        }
        let ceiling = self.budgets.disk_ceiling_bytes;
        if ceiling > 0 && self.used_disk.load(Ordering::Acquire) + spec.disk_bytes > ceiling {
            let error = DesktopError::BudgetExceeded {
                ceiling: "disk",
                limit: ceiling,
                requested: self.used_disk.load(Ordering::Acquire) + spec.disk_bytes,
            };
            self.error_span(spec, None, None, &error);
            return Err(DesktopRefusal::Budget(error));
        }
        let deadline = self.budgets.boot_deadline_seconds;
        if deadline > 0 && spec.boot_deadline > Duration::from_secs(deadline) {
            let error = DesktopError::BudgetExceeded {
                ceiling: "boot_deadline",
                limit: deadline,
                requested: spec.boot_deadline.as_secs(),
            };
            self.error_span(spec, None, None, &error);
            return Err(DesktopRefusal::Budget(error));
        }
        Ok(())
    }

    /// Forget a handle: the running set, the disk total and the
    /// persistence all shed it together.
    fn forget(&self, handle: &DesktopHandle) {
        {
            let mut handles = self.handles.lock().expect("desktop handles lock");
            if let Some(position) = handles.iter().position(|known| known.id == handle.id) {
                let removed = handles.remove(position);
                self.used_disk.fetch_sub(
                    removed
                        .disk_bytes
                        .min(self.used_disk.load(Ordering::Acquire)),
                    Ordering::AcqRel,
                );
                self.running.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.persist();
    }

    /// Persist the live set and the detection (issue #1561): the
    /// reaper's trail. Fail-soft - a home that will not write degrades
    /// to no persistence, never a panic (the manager keeps working).
    fn persist(&self) {
        let handles: Vec<PersistedHandle> = self
            .handles
            .lock()
            .expect("desktop handles lock")
            .iter()
            .map(PersistedHandle::from)
            .collect();
        let support = self.support.lock().expect("desktop support lock").clone();
        let state = DesktopStateFile {
            v: STATE_SCHEMA,
            support: support.unwrap_or(HostSupport::Unsupported {
                reason: UnsupportedReason::NoKvm,
            }),
            handles,
        };
        if let Err(error) = write_state(&self.home, &state) {
            eprintln!("spiral: could not persist the desktop state: {error}");
        }
    }

    /// The `desktop_provisioned` span: the boot started, the spec's
    /// shape recorded.
    fn provision_span(&self, handle: &DesktopHandle, spec: &DesktopSpec, run: Option<u64>) {
        let attrs = [
            ("backend", json!(self.provider.name())),
            ("workspace_id", json!(handle.workspace_id)),
            ("desktop_id", json!(handle.id)),
            ("disk_bytes", json!(handle.disk_bytes)),
            ("cpu", json!(spec.cpu)),
            ("memory_mib", json!(spec.memory_mib)),
            ("boot_deadline_s", json!(spec.boot_deadline.as_secs())),
        ];
        self.record(
            spans::DESKTOP_PROVISIONED,
            &handle.id,
            item_of(spec),
            run,
            &attrs,
        );
    }

    /// The `desktop_ready` span: the boot finished, with the duration
    /// and the disk recorded (issue #1561's cost vocabulary).
    pub fn ready_span(&self, handle: &DesktopHandle, duration_s: f64) {
        let attrs = [
            ("backend", json!(self.provider.name())),
            ("workspace_id", json!(handle.workspace_id)),
            ("desktop_id", json!(handle.id)),
            ("disk_bytes", json!(handle.disk_bytes)),
            ("duration_s", json!(duration_s)),
        ];
        self.record(
            spans::DESKTOP_READY,
            &handle.id,
            item_of(&spec_of(handle)),
            handle.run,
            &attrs,
        );
    }

    /// The `desktop_torn_down` span: the teardown, with the duration.
    fn teardown_span(&self, handle: &DesktopHandle, duration_s: f64) {
        let attrs = [
            ("backend", json!(self.provider.name())),
            ("workspace_id", json!(handle.workspace_id)),
            ("desktop_id", json!(handle.id)),
            ("disk_bytes", json!(handle.disk_bytes)),
            ("duration_s", json!(duration_s)),
        ];
        self.record(
            spans::DESKTOP_TORN_DOWN,
            &handle.id,
            item_of(&spec_of(handle)),
            handle.run,
            &attrs,
        );
    }

    /// The `desktop_error` span: a failure, with `error` and `where_`.
    fn error_span(
        &self,
        spec: &DesktopSpec,
        run: Option<u64>,
        handle: Option<&DesktopHandle>,
        error: &DesktopError,
    ) {
        let attrs = [
            ("backend", json!(self.provider.name())),
            ("workspace_id", json!(spec.workspace_id)),
            (
                "desktop_id",
                json!(handle.map(|handle| handle.id.clone()).unwrap_or_default()),
            ),
            ("error", json!(error.to_string())),
            ("error_kind", json!(error_kind(error))),
            ("where_", json!("provision")),
        ];
        self.record(
            spans::DESKTOP_ERROR,
            &spec.workspace_id,
            item_of(spec),
            run,
            &attrs,
        );
    }

    /// One span to the store (issue #122's shape): fail-soft - a span
    /// that will not write is printed, never fatal (the manager's
    /// lifecycle outlives any one store write).
    fn record(
        &self,
        kind: &str,
        discriminator: &str,
        item: Option<ItemRef>,
        run: Option<u64>,
        attrs: &[(&str, Value)],
    ) {
        let mut map = Map::new();
        for (key, value) in attrs {
            map.insert((*key).to_string(), value.clone());
        }
        let key = match (item.as_ref(), run) {
            (Some(item), Some(run)) => format!("{kind}:{item}:{run}:{discriminator}"),
            _ => format!("{kind}:{discriminator}"),
        };
        let span = Span::new(
            span_id(DESKTOP_SOURCE, &key),
            iso_now(),
            item,
            run,
            Stage::Build,
            kind,
            DESKTOP_SOURCE,
            self.factory_version.clone(),
            map,
        );
        if let Err(error) = self.store.append(&span) {
            eprintln!("spiral: could not record the {kind} span: {error}");
        }
    }
}

// -------------------------------------------------------------- errors

/// The structured error kind: the `DesktopError`'s tag, the vocabulary
/// the spans carry.
fn error_kind(error: &DesktopError) -> &'static str {
    match error {
        DesktopError::Unsupported(_) => "unsupported",
        DesktopError::BootDeadline => "boot_deadline",
        DesktopError::BudgetExceeded { .. } => "budget_exceeded",
        DesktopError::Unavailable(_) => "unavailable",
        DesktopError::Unknown => "unknown",
    }
}

// --------------------------------------------------------- persistence

/// Read `desktop.json` under `home`, when it parses.
fn read_state(home: &Path) -> Option<DesktopStateFile> {
    let path = home.join(DESKTOP_STATE_FILE);
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write `desktop.json` under `home`, atomically (the temp + rename
/// shape every other store write uses).
fn write_state(home: &Path, state: &DesktopStateFile) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    let path = home.join(DESKTOP_STATE_FILE);
    let temp = home.join(format!("{DESKTOP_STATE_FILE}.tmp"));
    let text = serde_json::to_string_pretty(state)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, &path)?;
    Ok(())
}

// --------------------------------------------------------------- clock

/// The span clock: the wall clock, RFC 3339 UTC, the same shape
/// `run::now_utc` stamps its spans with - empty only on a broken
/// clock, which the store rejects as any other malformed span.
fn iso_now() -> String {
    iso(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64()))
    .unwrap_or_default()
}

/// The item a spec routes its spans to: the workspace parses to an
/// `ItemRef` when it is one (`owner/repo#12`), else the span rides
/// without an item - the workspace id is still on the attrs.
fn item_of(spec: &DesktopSpec) -> Option<ItemRef> {
    ItemRef::parse(&spec.workspace_id).ok()
}

/// The spec shape a bare handle carries: the reaper's spans route to
/// the workspace, the provider's identifiers.
fn spec_of(handle: &DesktopHandle) -> DesktopSpec {
    DesktopSpec {
        workspace_id: handle.workspace_id.clone(),
        cpu: 0,
        memory_mib: 0,
        disk_bytes: handle.disk_bytes,
        image: None,
        idempotency_key: handle.id.clone(),
        boot_deadline: Duration::ZERO,
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::desktop::{DesktopState, DesktopStatus, HostCapabilities};

    /// A temporary store home, unique per construction (process id +
    /// counter), removed on drop - even when the test body panics.
    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new(label: &str) -> TempHome {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "spiral-desktop-test-{}-{}-{label}",
                std::process::id(),
                id
            ));
            TempHome { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            if self.path.exists() {
                std::fs::remove_dir_all(&self.path).ok();
            }
        }
    }

    /// A fake provider (the tests' seam, mirroring the lifecycle
    /// tests' injection): it records every call so the tests can
    /// assert the lifecycle, not just the refusals.
    struct FakeProvider {
        supports: HostSupport,
        boots: std::sync::Mutex<Vec<String>>,
        stops: std::sync::Mutex<Vec<String>>,
        boot_error: Option<DesktopError>,
    }

    impl FakeProvider {
        fn supported() -> Self {
            Self {
                supports: HostSupport::Supported(HostCapabilities {
                    kvm_available: true,
                    nested: false,
                    image_store: Some("/images".to_string()),
                    free_disk_bytes: 100 * 1024 * 1024 * 1024,
                }),
                boots: std::sync::Mutex::new(Vec::new()),
                stops: std::sync::Mutex::new(Vec::new()),
                boot_error: None,
            }
        }

        fn unsupported(reason: UnsupportedReason) -> Self {
            Self {
                supports: HostSupport::Unsupported { reason },
                boots: std::sync::Mutex::new(Vec::new()),
                stops: std::sync::Mutex::new(Vec::new()),
                boot_error: None,
            }
        }

        fn with_boot_error(mut self, error: DesktopError) -> Self {
            self.boot_error = Some(error);
            self
        }
    }

    impl DesktopProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn host_support(&self) -> HostSupport {
            self.supports.clone()
        }

        fn start(&self, spec: &DesktopSpec) -> Result<DesktopHandle, DesktopError> {
            if let Some(error) = &self.boot_error {
                return Err(error.clone());
            }
            let id = format!("fake-{}", self.boots.lock().expect("boots lock").len() + 1);
            self.boots
                .lock()
                .expect("boots lock")
                .push(spec.workspace_id.clone());
            Ok(DesktopHandle {
                id,
                workspace_id: spec.workspace_id.clone(),
                run: None,
                disk_bytes: spec.disk_bytes,
                created_epoch: 0.0,
            })
        }

        fn stop(&self, handle: &DesktopHandle) -> Result<(), DesktopError> {
            self.stops
                .lock()
                .expect("stops lock")
                .push(handle.id.clone());
            Ok(())
        }

        fn status(&self, handle: &DesktopHandle) -> Result<DesktopStatus, DesktopError> {
            Ok(DesktopStatus {
                handle: handle.clone(),
                state: DesktopState::Ready,
            })
        }
    }

    /// A fresh manager over a fake provider: a temp home, a real
    /// store over it, the budgets given.
    fn manager(provider: FakeProvider, budgets: DesktopBudgets) -> (DesktopManager, TempHome) {
        let home = TempHome::new("mgr");
        let store = spiral_store::trace::TraceStore::open(home.path()).expect("a fresh store");
        let manager = DesktopManager::with_provider(
            Box::new(provider),
            budgets,
            home.path().to_path_buf(),
            store,
            "test",
        );
        (manager, home)
    }

    /// A spec of the given disk, under the default boot deadline.
    fn spec_of_disk(workspace: &str, disk_bytes: u64) -> DesktopSpec {
        DesktopSpec {
            workspace_id: workspace.to_string(),
            cpu: 1,
            memory_mib: 512,
            disk_bytes,
            image: None,
            idempotency_key: format!("{workspace}-{disk_bytes}"),
            boot_deadline: Duration::from_secs(60),
        }
    }

    fn budgets(max: u64, disk: u64) -> DesktopBudgets {
        DesktopBudgets {
            max_desktops: max,
            disk_ceiling_bytes: disk,
            boot_deadline_seconds: 120,
        }
    }

    /// Pitfall (a): the concurrency cap holds. With `max_desktops = 2`
    /// a third provision is refused while two run, the running count
    /// never passes the cap, and the disk total stays under the
    /// ceiling - every refused request adds nothing.
    #[test]
    fn concurrency_cap_holds_under_the_ceiling() {
        let (manager, _home) = manager(
            FakeProvider::supported(),
            budgets(2, 30 * 1024 * 1024 * 1024),
        );
        let first = manager
            .provision(
                &spec_of_disk("owner/repo#1", 10 * 1024 * 1024 * 1024),
                Some(1),
            )
            .expect("the first desktop provisions");
        let second = manager
            .provision(
                &spec_of_disk("owner/repo#2", 10 * 1024 * 1024 * 1024),
                Some(2),
            )
            .expect("the second desktop provisions");
        assert_eq!(manager.running(), 2);
        // The third: refused by the concurrency cap.
        let third = manager.provision(
            &spec_of_disk("owner/repo#3", 10 * 1024 * 1024 * 1024),
            Some(3),
        );
        assert!(matches!(third, Err(DesktopRefusal::Budget(_))));
        assert_eq!(manager.running(), 2);
        // The disk total: two desktops at 10 GiB, the 30 GiB ceiling -
        // under it, and the refused third added nothing.
        assert_eq!(manager.used_disk(), 20 * 1024 * 1024 * 1024);
        // The cap is a cap, not a floor: a teardown frees a slot.
        manager.teardown(&first).expect("teardown");
        let third = manager
            .provision(
                &spec_of_disk("owner/repo#3", 10 * 1024 * 1024 * 1024),
                Some(3),
            )
            .expect("the slot freed by the teardown takes the third");
        assert_eq!(third.workspace_id, "owner/repo#3");
        let _ = manager.teardown(&second);
        let _ = manager.teardown(&third);
    }

    /// Pitfall (a), the disk ceiling: a request that would push the
    /// running total over the ceiling is refused, and the running
    /// total stays under it. The boot deadline past the factory's is
    /// refused too.
    #[test]
    fn disk_ceiling_refuses_the_over_request() {
        let (manager, _home) = manager(
            FakeProvider::supported(),
            budgets(4, 20 * 1024 * 1024 * 1024),
        );
        let first = manager
            .provision(
                &spec_of_disk("owner/repo#1", 12 * 1024 * 1024 * 1024),
                Some(1),
            )
            .expect("the first desktop provisions");
        // A second at 10 GiB would total 22 over the 20 GiB ceiling.
        let second = manager.provision(
            &spec_of_disk("owner/repo#2", 10 * 1024 * 1024 * 1024),
            Some(2),
        );
        assert!(matches!(second, Err(DesktopRefusal::Budget(_))));
        assert_eq!(manager.used_disk(), 12 * 1024 * 1024 * 1024);
        // A boot deadline past the factory's is refused too.
        let late = DesktopSpec {
            boot_deadline: Duration::from_secs(300),
            ..spec_of_disk("owner/repo#3", 1024)
        };
        let third = manager.provision(&late, Some(3));
        assert!(matches!(third, Err(DesktopRefusal::Budget(_))));
        manager.teardown(&first).expect("teardown");
    }

    /// Pitfall (b): an artificial host with no backend answers the
    /// detection with the structured `UnsupportedReason`, and the
    /// manager surfaces it verbatim - no panic, and the reason is the
    /// one the daemon log and the JSON API carry.
    #[test]
    fn unsupported_host_reports_the_structured_reason() {
        let (manager, _home) = manager(
            FakeProvider::unsupported(UnsupportedReason::NoKvm),
            budgets(2, 20 * 1024 * 1024 * 1024),
        );
        let support = manager.detect();
        match &support {
            HostSupport::Unsupported { reason } => {
                assert_eq!(reason.tag(), "no_kvm");
                assert_eq!(reason.to_string(), "no KVM device on this host");
            }
            HostSupport::Supported(_) => panic!("the host is unsupported"),
        }
        // The provision refuses with the same structured reason.
        let refusal = manager.provision(&spec_of_disk("owner/repo#1", 1024), Some(1));
        match refusal {
            Err(DesktopRefusal::Unsupported(reason)) => assert_eq!(reason.tag(), "no_kvm"),
            Ok(handle) => panic!("the unsupported host starts nothing: {handle:?}"),
            Err(other) => panic!("expected the unsupported refusal, got {other:?}"),
        }
        // And the state the daemon's JSON API reads: unsupported, with
        // the reason, never a panic.
        let state = manager.state().expect("the persisted state");
        assert!(matches!(state.support, HostSupport::Unsupported { .. }));
        assert!(state.handles.is_empty());
    }

    /// The other structured causes surface the same way (issue #1561's
    /// vocabulary): permissions, image, disk, and the catch-all.
    #[test]
    fn every_unsupported_cause_carries_its_tag() {
        let cases = [
            (UnsupportedReason::NoKvm, "no_kvm"),
            (
                UnsupportedReason::InsufficientPermissions,
                "insufficient_permissions",
            ),
            (UnsupportedReason::MissingImage, "missing_image"),
            (UnsupportedReason::InsufficientDisk, "insufficient_disk"),
            (
                UnsupportedReason::Other {
                    message: "odd".to_string(),
                },
                "other",
            ),
        ];
        for (reason, tag) in cases {
            assert_eq!(reason.tag(), tag);
            let (manager, _home) = manager(
                FakeProvider::unsupported(reason),
                budgets(2, 20 * 1024 * 1024 * 1024),
            );
            let support = manager.detect();
            match support {
                HostSupport::Unsupported { reason: got } => assert_eq!(got.tag(), tag),
                HostSupport::Supported(_) => panic!("the host is unsupported"),
            }
        }
    }

    /// Pitfall (d): a run killed mid-provision leaves its handle in
    /// `desktop.json`; the next daemon start reads it back and reaps
    /// the VM - the handle is gone from the state, the disk total is
    /// back to zero, and a second reap finds nothing.
    #[test]
    fn restart_reaps_a_mid_provision_handle() {
        let home = TempHome::new("reap");
        let store = spiral_store::trace::TraceStore::open(home.path()).expect("a fresh store");
        let budgets = budgets(2, 20 * 1024 * 1024 * 1024);
        // The first "daemon": provisions two desktops, then dies
        // without tearing them down - the handles are persisted.
        {
            let provider = FakeProvider::supported();
            let manager = DesktopManager::with_provider(
                Box::new(provider),
                budgets,
                home.path().to_path_buf(),
                store.clone(),
                "test",
            );
            let first = manager
                .provision(
                    &spec_of_disk("owner/repo#1", 8 * 1024 * 1024 * 1024),
                    Some(1),
                )
                .expect("the first desktop provisions");
            let second = manager
                .provision(
                    &spec_of_disk("owner/repo#2", 8 * 1024 * 1024 * 1024),
                    Some(2),
                )
                .expect("the second desktop provisions");
            assert_eq!(manager.handles().len(), 2);
            // The process dies here: no teardown, only the persisted
            // handles.
            assert_eq!(first.workspace_id, "owner/repo#1");
            assert_eq!(second.workspace_id, "owner/repo#2");
        }
        // The persisted state is on disk, with both handles.
        let state = read_state(home.path()).expect("the persisted state");
        assert_eq!(state.handles.len(), 2);
        // The second "daemon": a fresh manager over the same home and
        // store reaps the orphans on first use.
        let provider = FakeProvider::supported();
        let manager = DesktopManager::with_provider(
            Box::new(provider),
            budgets,
            home.path().to_path_buf(),
            store.clone(),
            "test",
        );
        assert_eq!(manager.reap_orphans(), 2);
        assert_eq!(manager.running(), 0);
        assert_eq!(manager.used_disk(), 0);
        assert!(manager.handles().is_empty());
        // The reaped state is persisted too - a second reap finds
        // nothing.
        let state = read_state(home.path()).expect("the persisted state");
        assert!(state.handles.is_empty());
        assert_eq!(manager.reap_orphans(), 0);
    }

    /// A provider whose boot fails answers the structured error, and
    /// the manager records it - the failure is a span, never a panic.
    #[test]
    fn a_boot_failure_is_a_structured_error() {
        let (manager, _home) = manager(
            FakeProvider::supported()
                .with_boot_error(DesktopError::Unsupported(UnsupportedReason::MissingImage)),
            budgets(2, 20 * 1024 * 1024 * 1024),
        );
        let refusal = manager.provision(&spec_of_disk("owner/repo#1", 1024), Some(1));
        match refusal {
            Err(DesktopRefusal::Provider(DesktopError::Unsupported(reason))) => {
                assert_eq!(reason.tag(), "missing_image");
            }
            Ok(handle) => panic!("the failed boot leaves no handle: {handle:?}"),
            Err(other) => panic!("expected the provider refusal, got {other:?}"),
        }
        // The failed boot left nothing running.
        assert_eq!(manager.running(), 0);
        assert_eq!(manager.used_disk(), 0);
    }

    /// The manager's budgets come from the factory's budgets (issue
    /// #1561): the three keys, the same values, through `budgets_from`,
    /// and the defaults are the factory's own default values.
    #[test]
    fn budgets_come_from_the_factory() {
        let factory = spiral_core::factory::Factory::parse(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"off\"\nrelease = \"off\"\nrollback = \"off\"\nimprove = \"off\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\nmax_desktops = 3\ndesktop_disk_bytes = 32212254720\ndesktop_boot_seconds = 90\n[models]\nchain = [\"m\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 2\nmin_count = 1\nwindow_items = 30\nevery_hours = 24\n[frozen]\npaths = [\"scripts/ci.sh\"]\n[[target]]\nrepo = \"o/r\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n",
        )
        .expect("the factory parses");
        let got = DesktopManager::budgets_from(&factory);
        assert_eq!(got.max_desktops, 3);
        assert_eq!(got.disk_ceiling_bytes, 32212254720);
        assert_eq!(got.boot_deadline_seconds, 90);
        // The defaults: the factory's own default values.
        let defaults = DesktopManager::default_budgets();
        assert_eq!(defaults.max_desktops, 2);
        assert_eq!(defaults.disk_ceiling_bytes, 20 * 1024 * 1024 * 1024);
        assert_eq!(defaults.boot_deadline_seconds, 120);
    }

    /// The default build's backend (issue #1561's default-off rule):
    /// with the feature off, the compiled-in backend answers
    /// `Unsupported(NoKvm)` through the trait - a structured refusal,
    /// never a panic - and its name is `"none"`.
    #[test]
    #[cfg(not(feature = "desktop-kvm"))]
    fn the_default_backend_is_none_and_unsupported() {
        let provider = backend().expect("a backend is always compiled in");
        assert_eq!(provider.name(), "none");
        match provider.host_support() {
            HostSupport::Unsupported { reason } => assert_eq!(reason.tag(), "no_kvm"),
            HostSupport::Supported(_) => panic!("the default host is unsupported"),
        }
        let refusal = provider.start(&spec_of_disk("owner/repo#1", 1024));
        assert!(matches!(refusal, Err(DesktopError::Unsupported(_))));
    }

    /// The feature-on build's backend (issue #1561): the KVM backend
    /// answers with its own name and a structured host report - the
    /// trait seam is the same, the backend differs.
    #[test]
    #[cfg(feature = "desktop-kvm")]
    fn the_kvm_backend_reports_through_the_trait() {
        let provider = backend().expect("a backend is always compiled in");
        assert_eq!(provider.name(), "kvm");
        // Whatever the host is, the report is structured - no panic.
        match provider.host_support() {
            HostSupport::Supported(capabilities) => {
                assert!(capabilities.kvm_available);
            }
            HostSupport::Unsupported { reason } => {
                assert!(!reason.tag().is_empty());
            }
        }
        // The boot is deliberately unimplemented (ADR-0001 D13): a
        // structured error either way.
        let refusal = provider.start(&spec_of_disk("owner/repo#1", 1024));
        assert!(refusal.is_err());
    }

    /// The persistence round-trip: a written state reads back with the
    /// same handles, and a malformed file is ignored, not fatal.
    #[test]
    fn the_persisted_state_round_trips() {
        let (manager, home) = manager(
            FakeProvider::supported(),
            budgets(2, 20 * 1024 * 1024 * 1024),
        );
        manager
            .provision(&spec_of_disk("owner/repo#1", 4096), Some(7))
            .expect("the desktop provisions");
        let state = read_state(home.path()).expect("the state persisted");
        assert_eq!(state.handles.len(), 1);
        assert_eq!(state.handles[0].id, "fake-1");
        assert_eq!(state.handles[0].workspace_id, "owner/repo#1");
        assert_eq!(state.handles[0].run, Some(7));
        assert_eq!(state.handles[0].disk_bytes, 4096);
        // A malformed file: ignored, never fatal.
        std::fs::write(home.path().join(DESKTOP_STATE_FILE), "{ not json")
            .expect("the malformed file writes");
        assert!(read_state(home.path()).is_none());
    }

    /// The reaper stops every persisted handle, once: a handle the
    /// provider tore down already is not stopped twice, and it leaves
    /// the state either way.
    #[test]
    fn the_reaper_stops_a_persisted_handle() {
        let home = TempHome::new("term");
        let store = spiral_store::trace::TraceStore::open(home.path()).expect("a fresh store");
        // The persisted state with one handle.
        let state = DesktopStateFile {
            v: STATE_SCHEMA,
            support: HostSupport::Supported(HostCapabilities {
                kvm_available: true,
                nested: false,
                image_store: Some("/images".to_string()),
                free_disk_bytes: 100 * 1024 * 1024 * 1024,
            }),
            handles: vec![PersistedHandle {
                id: "fake-1".to_string(),
                workspace_id: "owner/repo#1".to_string(),
                run: Some(1),
                disk_bytes: 4096,
                item: None,
            }],
        };
        write_state(home.path(), &state).expect("the state writes");
        let provider = FakeProvider::supported();
        let manager = DesktopManager::with_provider(
            Box::new(provider),
            budgets(2, 20 * 1024 * 1024 * 1024),
            home.path().to_path_buf(),
            store,
            "test",
        );
        // The reaper: the handle is stopped (the fake records the
        // stop) and leaves the state.
        assert_eq!(manager.reap_orphans(), 1);
        assert_eq!(manager.running(), 0);
        let state = read_state(home.path()).expect("the state persisted");
        assert!(state.handles.is_empty());
    }

    /// A `desktop.json` a crashed daemon left, with one handle per id.
    fn leave_behind(home: &Path, ids: &[&str]) -> std::io::Result<()> {
        let handles = ids
            .iter()
            .map(|id| PersistedHandle {
                id: (*id).to_string(),
                workspace_id: format!("owner/repo#{id}"),
                run: Some(1),
                disk_bytes: 4096,
                item: None,
            })
            .collect();
        write_state(
            home,
            &DesktopStateFile {
                v: STATE_SCHEMA,
                support: HostSupport::Unsupported {
                    reason: UnsupportedReason::NoKvm,
                },
                handles,
            },
        )
    }

    /// The ids `desktop.json` lists under `home`.
    fn recorded(home: &Path) -> Vec<String> {
        read_state(home)
            .map(|state| state.handles.into_iter().map(|handle| handle.id).collect())
            .unwrap_or_default()
    }

    /// Each stopped id, with the ids on record at that moment.
    type Stops = Vec<(String, Vec<String>)>;

    /// A provider that stops every desktop but the ids it refuses, and
    /// notes what the record listed at each stop.
    struct StubbornProvider {
        home: PathBuf,
        refuses: std::sync::Arc<Mutex<Vec<String>>>,
        stops: std::sync::Arc<Mutex<Stops>>,
    }

    impl DesktopProvider for StubbornProvider {
        fn name(&self) -> &'static str {
            "stubborn"
        }

        fn host_support(&self) -> HostSupport {
            HostSupport::Supported(HostCapabilities::none())
        }

        fn start(&self, spec: &DesktopSpec) -> Result<DesktopHandle, DesktopError> {
            Ok(DesktopHandle {
                id: "new".to_string(),
                workspace_id: spec.workspace_id.clone(),
                run: None,
                disk_bytes: spec.disk_bytes,
                created_epoch: 0.0,
            })
        }

        fn stop(&self, handle: &DesktopHandle) -> Result<(), DesktopError> {
            self.stops
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((handle.id.clone(), recorded(&self.home)));
            let refuses = self.refuses.lock().unwrap_or_else(PoisonError::into_inner);
            if refuses.contains(&handle.id) {
                return Err(DesktopError::Unavailable("busy".to_string()));
            }
            Ok(())
        }

        fn status(&self, _handle: &DesktopHandle) -> Result<DesktopStatus, DesktopError> {
            Err(DesktopError::Unknown)
        }
    }

    /// The daemon's own start order, detection and then the reaping: the
    /// detection keeps the record, every desktop in it is stopped while
    /// it is still on record, and one that will not stop stays there,
    /// holds its budget and is tried again.
    #[test]
    fn detection_keeps_the_desktops_a_crash_left() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("order");
        let store = TraceStore::open(home.path())?;
        leave_behind(home.path(), &["one", "two"])?;
        let refuses = std::sync::Arc::new(Mutex::new(vec!["one".to_string()]));
        let stops = std::sync::Arc::new(Mutex::new(Stops::new()));
        let manager = DesktopManager::with_provider(
            Box::new(StubbornProvider {
                home: home.path().to_path_buf(),
                refuses: refuses.clone(),
                stops: stops.clone(),
            }),
            budgets(1, 0),
            home.path().to_path_buf(),
            store,
            "test",
        );
        manager.detect();
        assert_eq!(recorded(home.path()), ["one", "two"]);

        assert_eq!(manager.reap_orphans(), 1);
        let both = vec!["one".to_string(), "two".to_string()];
        assert_eq!(
            *stops.lock().unwrap_or_else(PoisonError::into_inner),
            [("one".to_string(), both.clone()), ("two".to_string(), both)]
        );
        assert_eq!(recorded(home.path()), ["one"]);
        assert_eq!((manager.unreaped(), manager.running()), (1, 1));
        assert_eq!(manager.used_disk(), 4096);

        // It still runs, so it still holds the only slot.
        let refused = manager.provision(&spec_of_disk("owner/repo#3", 1024), Some(3));
        assert!(matches!(refused, Err(DesktopRefusal::Budget(_))));
        assert_eq!(recorded(home.path()), ["one"]);

        // Once it stops, the slot is free; the new desktop is not an orphan.
        refuses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let started = manager.provision(&spec_of_disk("owner/repo#3", 1024), Some(3));
        assert!(started.is_ok());
        assert_eq!(recorded(home.path()), ["new"]);
        assert_eq!(manager.reap_orphans(), 0);
        assert_eq!((manager.unreaped(), manager.running()), (0, 1));
        assert_eq!(manager.used_disk(), 1024);
        Ok(())
    }

    /// The server's real start: the default build has no backend that
    /// could stop the desktop, so its record must outlive the start.
    #[test]
    #[cfg(not(feature = "desktop-kvm"))]
    fn a_server_start_keeps_a_desktop_it_cannot_stop() -> std::io::Result<()> {
        let home = TempHome::new("serve");
        leave_behind(home.path(), &["one"])?;
        let folder = home.path().to_string_lossy().into_owned();
        let options = crate::serve::Options {
            home: folder.clone(),
            factory_root: folder,
            ..crate::serve::Options::empty()
        };
        let manager = crate::serve::desktop_manager_for(&options);
        assert_eq!(manager.unreaped(), 1);
        assert_eq!(recorded(home.path()), ["one"]);
        Ok(())
    }
}
