//! The isolated desktop provider (issue #1561): the pure domain layer
//! of the opt-in Linux desktop provider for agent workspaces.
//!
//! A *desktop* is a disposable virtual machine an agent run works in:
//! the run provisions one, builds inside it, and the daemon tears it
//! down when the run ends. The provider edge is the [`DesktopProvider`]
//! trait below — the daemon never names a concrete backend (the KVM
//! implementation lives behind the `desktop-kvm` feature of
//! `spiral-cli`), so the default build carries the trait and reports
//! the host as unsupported instead.
//!
//! Purity: ADR-0001 D2 applies to this module — it takes data and
//! returns data; clock, process, filesystem and network access all
//! live in the daemon side (`spiral-cli::desktop`).

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The desktops one provider may run at once, and the limits a run
/// spends against (issue #1561): the factory's budget declaration —
/// `max_desktops` caps concurrent desktops, `desktop_disk_bytes` the
/// total disk they may hold, `desktop_boot_deadline_seconds` how long
/// a boot may take. Zero or absent means "does not apply" (the
/// ceiling vocabulary), and the scheduler enforces the ceilings — not
/// the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopBudgets {
    /// The most desktops running at once across all runs.
    pub max_desktops: u64,
    /// The total disk every running desktop may hold, in bytes.
    pub disk_ceiling_bytes: u64,
    /// How long one boot may take, in seconds.
    pub boot_deadline_seconds: u64,
}

/// What the host offers the provider (issue #1561), detected once at
/// daemon startup and carried verbatim: the daemon never guesses a
/// capability at request time, it reads what startup measured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    /// Whether `/dev/kvm` exists and the daemon may open it.
    pub kvm_available: bool,
    /// Whether KVM runs inside a guest (nested virtualization).
    pub nested: bool,
    /// The image store the provider boots from.
    pub image_store: Option<String>,
    /// Free disk space at the image store's mount, in bytes.
    pub free_disk_bytes: u64,
}

impl HostCapabilities {
    /// The capabilities of a host with nothing: no KVM device, no
    /// image, no disk. The shape every unsupported host answers with.
    pub fn none() -> Self {
        Self {
            kvm_available: false,
            nested: false,
            image_store: None,
            free_disk_bytes: 0,
        }
    }
}

/// Why a host cannot run a desktop (issue #1561), in the structured
/// vocabulary the daemon log and the JSON API surface verbatim. The
/// variants are the known causes; the reason always carries a human
/// message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum UnsupportedReason {
    /// The host has no KVM device.
    NoKvm,
    /// `/dev/kvm` exists but the daemon may not open it.
    InsufficientPermissions,
    /// The provider image is missing from the store.
    MissingImage,
    /// The image store's mount lacks the disk the desktops need.
    InsufficientDisk,
    /// A cause the vocabulary does not name yet.
    Other {
        /// The message, verbatim.
        message: String,
    },
}

impl UnsupportedReason {
    /// The stable snake_case tag: the `reason` value of the JSON API
    /// and the first word of the daemon log line.
    pub fn tag(&self) -> &'static str {
        match self {
            Self::NoKvm => "no_kvm",
            Self::InsufficientPermissions => "insufficient_permissions",
            Self::MissingImage => "missing_image",
            Self::InsufficientDisk => "insufficient_disk",
            Self::Other { .. } => "other",
        }
    }
}

impl fmt::Display for UnsupportedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoKvm => f.write_str("no KVM device on this host"),
            Self::InsufficientPermissions => {
                f.write_str("insufficient permissions to open /dev/kvm")
            }
            Self::MissingImage => f.write_str("the provider image is missing"),
            Self::InsufficientDisk => {
                f.write_str("the image store lacks the disk the desktops need")
            }
            Self::Other { message } => f.write_str(message),
        }
    }
}

/// The outcome of a startup capability detection (issue #1561): what
/// the host offers when something does, the structured cause when it
/// does not. The daemon logs and serves it verbatim — no inference at
/// request time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HostSupport {
    /// The host can run desktops.
    Supported(HostCapabilities),
    /// The host cannot, with the structured cause.
    Unsupported { reason: UnsupportedReason },
}

/// One agent workspace's desktop request (issue #1561): what the run
/// wants, sized and identified by the caller, enforced by the
/// scheduler against the factory's budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopSpec {
    /// The work item the desktop serves.
    pub workspace_id: String,
    /// vCPU cores.
    pub cpu: u32,
    /// Memory, in MiB.
    pub memory_mib: u64,
    /// Disk, in bytes.
    pub disk_bytes: u64,
    /// The image the desktop boots from; `None` boots the store's
    /// default.
    pub image: Option<String>,
    /// The idempotency key: unique per provision request (tied to the
    /// run), identical across the retries of one request.
    pub idempotency_key: String,
    /// How long the boot may take.
    pub boot_deadline: Duration,
}

/// The handle a running desktop is tracked by (issue #1561): the
/// provider's identifier plus what the run spent to get it. Handles
/// are persisted (the daemon reaps mid-provision VMs across restarts)
/// and carried on spans, so every desktop a run used is on the record.
/// (The epoch is `f64` like every other span epoch, so this type is
/// `PartialEq` but not `Eq`.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopHandle {
    /// The provider's desktop identifier.
    pub id: String,
    /// The work item the desktop serves.
    pub workspace_id: String,
    /// The run that holds the desktop; `None` for a desktop the
    /// daemon owns but a run has not claimed.
    pub run: Option<u64>,
    /// Disk the desktop was created with, in bytes.
    pub disk_bytes: u64,
    /// When the desktop was provisioned, seconds since the epoch.
    pub created_epoch: f64,
}

/// The state a provider reports for a desktop (issue #1561): the
/// lowercase gh-vocabulary spirit — `provisioning`, `ready`,
/// `terminated` — plus the boot progress a run watches while waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopState {
    /// The boot is in flight.
    Provisioning,
    /// The desktop is up and reachable.
    Ready,
    /// The desktop is gone: torn down, expired or failed.
    Terminated,
}

/// One desktop as the provider sees it (issue #1561).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopStatus {
    /// The handle the desktop was provisioned under.
    pub handle: DesktopHandle,
    /// The state.
    pub state: DesktopState,
}

/// The provider edge (issue #1561): start, status and stop a
/// desktop. The daemon programs against this trait only — no call
/// site names a concrete backend, so the feature-off build compiles
/// with the trait and nothing else.
pub trait DesktopProvider {
    /// The backend's stable name: the `backend` value the daemon
    /// log, the JSON API and the spans carry (the feature-off build
    /// reports `"none"`).
    fn name(&self) -> &'static str;

    /// The host's support for this provider (issue #1561), detected
    /// once at daemon startup and never re-probed: the structured
    /// [`UnsupportedReason`] when the host cannot, the measured
    /// [`HostCapabilities`] when it can. The default build's backend
    /// answers `Unsupported(NoKvm)`; the KVM backend measures the real
    /// host.
    fn host_support(&self) -> HostSupport;

    /// Start a desktop for `spec`'s workspace. The boot deadline is
    /// the spec's; a boot that exceeds it fails with
    /// [`DesktopError::BootDeadline`]. Returns the handle the daemon
    /// persists and the run carries.
    fn start(&self, spec: &DesktopSpec) -> Result<DesktopHandle, DesktopError>;

    /// The state of `handle`, or [`DesktopError::Unknown`] when the
    /// provider no longer knows it.
    fn status(&self, handle: &DesktopHandle) -> Result<DesktopStatus, DesktopError>;

    /// Tear `handle` down. Idempotent: tearing down a desktop that is
    /// already gone succeeds.
    fn stop(&self, handle: &DesktopHandle) -> Result<(), DesktopError>;
}

/// Why a provider call failed (issue #1561) — the structured causes
/// the manager and the spans record, never a bare string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum DesktopError {
    /// The host does not support desktops; carries the cause.
    Unsupported(UnsupportedReason),
    /// The boot exceeded its deadline.
    BootDeadline,
    /// The scheduler refused the request: the ceiling that stopped it.
    BudgetExceeded {
        /// Which ceiling: `max_desktops`, `disk` or `boot_deadline`.
        ceiling: &'static str,
        /// The limit the request passed, in the ceiling's unit.
        limit: u64,
        /// The value the request carried, in the same unit.
        requested: u64,
    },
    /// The provider could not reach the desktop.
    Unavailable(String),
    /// The provider no longer knows the handle: it was torn down,
    /// expired, or the daemon's persistence lost it.
    Unknown,
}

impl fmt::Display for DesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(reason) => write!(f, "host unsupported: {reason}"),
            Self::BootDeadline => f.write_str("the boot exceeded its deadline"),
            Self::BudgetExceeded {
                ceiling,
                limit,
                requested,
            } => write!(
                f,
                "budget exceeded: {ceiling} limit {limit} < requested {requested}"
            ),
            Self::Unavailable(message) => write!(f, "desktop unavailable: {message}"),
            Self::Unknown => f.write_str("the provider no longer knows this desktop"),
        }
    }
}

impl std::error::Error for DesktopError {}

/// The span vocabulary of a desktop's life (issue #1561), mirroring
/// the sandbox vocabulary: `desktop_provisioned` (the boot started),
/// `desktop_ready` (the boot finished, `duration_s` and `disk_bytes`
/// recorded), `desktop_torn_down` (the teardown, `duration_s`
/// recorded) and `desktop_error` (a failure, with `error` and
/// `where_`). Every span is stamped with the factory version that
/// authorized it.
pub mod spans {
    /// The `desktop_provisioned` span kind.
    pub const DESKTOP_PROVISIONED: &str = "desktop_provisioned";
    /// The `desktop_ready` span kind.
    pub const DESKTOP_READY: &str = "desktop_ready";
    /// The `desktop_torn_down` span kind.
    pub const DESKTOP_TORN_DOWN: &str = "desktop_torn_down";
    /// The `desktop_error` span kind.
    pub const DESKTOP_ERROR: &str = "desktop_error";
}
