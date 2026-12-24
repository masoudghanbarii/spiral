//! spiral_store::observability — the observability catalog's file-backed
//! artifacts under the store home (issue #209):
//!
//! ```text
//! observability/
//!   catalog.json       the parsed, schema-stamped catalog (a
//!                       credentials-free copy: a destination holds the
//!                       credential's environment-variable NAME, never a
//!                       value — the value is read by the fan-out edge
//!                       at push time)
//!   health.json        the fan-out's delivery health, atomically
//!                       rewritten after every pass
//! ```
//!
//! The catalog itself is pure data (`spiral_core::observability`); this
//! module is the I/O half: load, save (atomic, owner-only, D12) and the
//! down migration, the automation-store's shape. The JSON API and the
//! dashboards read these files' contents; a serve that dies mid-write
//! leaves an old complete file, never a half-written one.

use crate::trace::spiral_home;
use spiral_core::observability::{Catalog, CATALOG_SCHEMA};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The observability artifacts' directory under the store home.
const DIR: &str = "observability";
/// The parsed catalog file.
const CATALOG_FILE: &str = "catalog.json";
/// The delivery-health file.
const HEALTH_FILE: &str = "health.json";
/// The health file's schema stamp. A file with a different stamp is
/// never read: the next pass rewrites it instead of trusting a shape
/// this build does not know.
const HEALTH_SCHEMA: u64 = 1;

/// The schema stamp the catalog snapshot carries. A snapshot with a
/// different stamp is never read — the serve boot rewrites it from the
/// TOML, so the snapshot is disposable like every cache.
const SNAPSHOT_SCHEMA: u64 = CATALOG_SCHEMA;

/// One delivery-health snapshot file: the schema stamp, the catalog
/// generation these counters were accumulated under, the pass's
/// timestamp and the per-destination rows.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HealthFile {
    /// [`HEALTH_SCHEMA`].
    pub schema: u64,
    /// The catalog version the counters were accumulated under
    /// (a catalog change re-labels the counters' relevance).
    pub generation: String,
    /// The last pass's timestamp (RFC 3339 UTC).
    pub updated_ts: String,
    /// One row per destination, file order.
    pub destinations: Vec<spiral_core::observability::DestinationHealth>,
    /// The work-item transitions by event name, accumulated over the
    /// snapshots' lifetime (the `/metrics` exposition's
    /// `spiral_work_item_transitions_total` family). Default empty:
    /// files written before the counters existed read the same.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transitions: std::collections::BTreeMap<String, u64>,
}

/// The observability artifacts' handle (issue #209). Open once per
/// service; the paths derive from the store home.
#[derive(Debug, Clone)]
pub struct ObservabilityStore {
    home: PathBuf,
}

/// The environment override in the catalog file's resolution chain
/// (the CLI's `--observability` value wins over it).
pub const CATALOG_ENV: &str = "SPIRAL_OBSERVABILITY_CATALOG";
/// The cwd catalog file the resolution chain ends on.
pub const CATALOG_FILE_NAME: &str = "observability.toml";

/// How catalog resolution went: `Absent` (nothing configured — the
/// fan-out is off, no error; the dashboard still shows the empty
/// integrations panel), `Loaded` (the parsed catalog) or `Failed`
/// (a file exists but is invalid — the fan-out is off and *stays*
/// off, and the error is surfaced in the API and the log, never
/// swallowed: a half-configured catalog must never half-run).
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogLoad {
    /// No catalog configured anywhere on the resolution chain.
    Absent,
    /// A valid parsed catalog.
    Loaded(Catalog),
    /// The file existed but is invalid. The string is the parse
    /// error's words (never credential material).
    Failed(String),
}

/// The catalog file's path, by the resolution chain: the explicit
/// `--observability <file>` value, then the [`CATALOG_ENV`] override,
/// then the process' cwd [`CATALOG_FILE_NAME`].
pub fn resolve_catalog_path(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(explicit) = explicit.map(str::trim).filter(|e| !e.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    if let Ok(from_env) = std::env::var(CATALOG_ENV) {
        let from_env = from_env.trim().to_string();
        if !from_env.is_empty() {
            return Some(PathBuf::from(from_env));
        }
    }
    Some(PathBuf::from(CATALOG_FILE_NAME))
}

/// Read and parse the catalog file at the resolution chain's path;
/// [`CatalogLoad::Absent`] when no file exists (missing is a posture,
/// not an error: no catalog, no fan-out).
pub fn resolve_catalog(explicit: Option<&str>) -> CatalogLoad {
    let Some(path) = resolve_catalog_path(explicit) else {
        return CatalogLoad::Absent;
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CatalogLoad::Absent,
        Err(e) => return CatalogLoad::Failed(format!("could not read {}: {e}", path.display())),
    };
    match Catalog::parse(&text) {
        Ok(catalog) => CatalogLoad::Loaded(catalog),
        Err(e) => CatalogLoad::Failed(format!("{}: {e}", path.display())),
    }
}

impl ObservabilityStore {
    /// Open (creating `<home>/observability/` with mode `0700` as
    /// needed, ADR-0001 D12; an existing lax directory is tightened
    /// back) — the automation store's shape.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<ObservabilityStore> {
        let home = home.into();
        let dir = home.join(DIR);
        if let Err(e) = fs::create_dir_all(&dir) {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", dir.display()),
            ));
        }
        enforce_dir_mode(&dir, 0o700)?;
        Ok(ObservabilityStore { home })
    }

    /// The process' default store home (`SPIRAL_HOME` or
    /// `$HOME/.spiral`), the trace store's rule.
    pub fn default_store() -> io::Result<ObservabilityStore> {
        Self::open(spiral_home())
    }

    /// The store home, under which `observability/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn dir(&self) -> PathBuf {
        self.home.join(DIR)
    }

    fn catalog_path(&self) -> PathBuf {
        self.dir().join(CATALOG_FILE)
    }

    fn health_path(&self) -> PathBuf {
        self.dir().join(HEALTH_FILE)
    }

    /// Save the parsed catalog snapshot: atomically, owner-only. The
    /// snapshot is a credentials-free copy by construction — the parse
    /// guarantees a destination holds only the credential's variable
    /// name, and this file serializes the same struct.
    pub fn save_catalog(&self, catalog: &Catalog) -> io::Result<()> {
        let body = serde_json::to_string_pretty(catalog).expect("the catalog is json");
        write_private_atomic(&self.catalog_path(), &body)
    }

    /// The saved catalog snapshot; a snapshot never written (the file
    /// absent) or carrying an unknown stamp is the empty catalog —
    /// readers never fail on absence, the first serve boot fills the
    /// file. The stamp is read before the full shape: a file a newer
    /// (or older) build wrote is disposable, never a parse error.
    pub fn load_catalog(&self) -> io::Result<Catalog> {
        let text = match fs::read_to_string(self.catalog_path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Catalog::empty()),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not read {}: {e}", self.catalog_path().display()),
                ))
            }
        };
        if unknown_stamp(&text, SNAPSHOT_SCHEMA) {
            // Foreign stamp or none at all: the snapshot is
            // disposable — never trust it, never fail on it.
            return Ok(Catalog::empty());
        }
        let catalog: Catalog = serde_json::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not parse {}: {e}", self.catalog_path().display()),
            )
        })?;
        Ok(catalog)
    }

    /// Replace the delivery-health file atomically: a fresh `0600`
    /// file, then `rename` — a reader sees the old file or the new
    /// one, never a half-written snapshot.
    pub fn save_health(&self, health: &HealthFile) -> io::Result<()> {
        let body = serde_json::to_string_pretty(health).expect("the health file is json");
        write_private_atomic(&self.health_path(), &body)
    }

    /// The saved delivery health; a file never written or carrying an
    /// unknown stamp reads back `None` — the fan-out edge writes the
    /// first snapshot after its first pass. The stamp is read before
    /// the full shape: a foreign-schema file is disposable, never a
    /// parse error.
    pub fn load_health(&self) -> io::Result<Option<HealthFile>> {
        let text = match fs::read_to_string(self.health_path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not read {}: {e}", self.health_path().display()),
                ))
            }
        };
        if unknown_stamp(&text, HEALTH_SCHEMA) {
            return Ok(None);
        }
        let health: HealthFile = serde_json::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not parse {}: {e}", self.health_path().display()),
            )
        })?;
        Ok(Some(health))
    }

    /// The integrations view (issue #209), assembled from the
    /// resolved catalog and the persisted delivery health — the one
    /// assembly the JSON API's payload and the dashboard's screen
    /// share. Fail-soft: the health file that reads back `None` leaves
    /// the counters zeroed; the live catalog's rows merge over the
    /// file's, a destination the first pass has not touched yet shows
    /// its zeroed row, and a health row no live catalog carries shows
    /// its stale leftovers (counters retained, config lost, marked
    /// `stale`).
    pub fn integrations_view(
        &self,
        resolved: &CatalogLoad,
    ) -> spiral_core::observability::IntegrationsView {
        use spiral_core::observability::{
            IntegrationsRow, IntegrationsView, DEFAULT_RATE_PER_MIN, DEFAULT_TIMEOUT_SECS,
        };
        let health = self.load_health().ok().flatten();
        let mut view = IntegrationsView::default();
        let attach_stale = |view: &mut IntegrationsView, health: Option<&HealthFile>| {
            if let Some(health) = health {
                view.generation = Some(health.generation.clone());
                view.updated_ts = Some(health.updated_ts.clone());
                view.destinations = health
                    .destinations
                    .iter()
                    .map(|row| IntegrationsRow {
                        name: row.name.clone(),
                        kind: String::new(),
                        enabled: row.enabled,
                        sent: row.sent,
                        failed: row.failed,
                        dropped: row.dropped,
                        rate_limited: row.rate_limited,
                        consecutive_failures: row.consecutive_failures,
                        last_attempt_ts: row.last_attempt_ts.clone(),
                        last_success_ts: row.last_success_ts.clone(),
                        last_error: row.last_error.clone(),
                        stale: true,
                        ..IntegrationsRow::default()
                    })
                    .collect();
                view.transitions = health.transitions.clone();
            }
        };
        match resolved {
            CatalogLoad::Absent => {
                // No catalog. Whatever a previous fan-out persisted
                // stays visible as the stale view it is.
                view.configured = false;
                attach_stale(&mut view, health.as_ref());
            }
            CatalogLoad::Failed(error) => {
                // Half-configured surfaces, never half-runs.
                view.configured = true;
                view.error = Some(error.clone());
                attach_stale(&mut view, health.as_ref());
            }
            CatalogLoad::Loaded(catalog) => {
                view.configured = true;
                view.catalog = Some(catalog.clone());
                view.generation = Some(catalog.version());
                for destination in &catalog.destinations {
                    let row = health.as_ref().and_then(|file| {
                        file.destinations
                            .iter()
                            .find(|r| r.name == destination.name)
                    });
                    view.destinations.push(IntegrationsRow {
                        name: destination.name.clone(),
                        kind: destination.kind.as_str().to_string(),
                        enabled: destination.enabled,
                        endpoint: destination.endpoint.clone(),
                        credential_env: destination.credential_env.clone(),
                        events: destination.events.clone(),
                        rate_per_min: Some(
                            destination.rate_per_min.unwrap_or(DEFAULT_RATE_PER_MIN),
                        ),
                        timeout_secs: Some(
                            destination.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
                        ),
                        sent: row.map_or(0, |r| r.sent),
                        failed: row.map_or(0, |r| r.failed),
                        dropped: row.map_or(0, |r| r.dropped),
                        rate_limited: row.map_or(0, |r| r.rate_limited),
                        consecutive_failures: row.map_or(0, |r| r.consecutive_failures),
                        last_attempt_ts: row.and_then(|r| r.last_attempt_ts.clone()),
                        last_success_ts: row.and_then(|r| r.last_success_ts.clone()),
                        last_error: row.and_then(|r| r.last_error.clone()),
                        stale: false,
                    });
                }
                if let Some(health) = health {
                    view.updated_ts = Some(health.updated_ts.clone());
                    view.transitions = health.transitions.clone();
                }
            }
        }
        view
    }

    /// The down migration: remove the observability artifacts, so a
    /// build that predates the feature leaves no files to misread.
    /// Removing an absent file is a fine `down` (a no-op); the
    /// directory itself stays for running services' handles.
    pub fn down(&self) -> io::Result<()> {
        for path in [self.catalog_path(), self.health_path()] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not remove {}: {e}", path.display()),
                    ))
                }
            }
        }
        Ok(())
    }
}

/// A snapshot write: owner-only on creation (0600, ADR-0001 D12) and
/// atomic (`rename`), the catalog store's shape.
fn write_private_atomic(path: &Path, body: &str) -> io::Result<()> {
    use std::io::Write;
    let temp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| {
            io::Error::new(e.kind(), format!("could not write {}: {e}", temp.display()))
        })?;
    file.write_all(body.as_bytes())?;
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(io::Error::new(
            e.kind(),
            format!("could not replace {}: {e}", path.display()),
        ));
    }
    Ok(())
}

/// Keep a directory owner-only: created `0700`; an existing lax one
/// is tightened back.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Whether a stamped file's peeked stamp is missing or not the
/// expected one — checked before the full shape so a foreign-schema
/// file reads as disposable rather than as a parse error.
fn unknown_stamp(text: &str, expected: u64) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    value.get("schema").and_then(|s| s.as_u64()) != Some(expected)
}
