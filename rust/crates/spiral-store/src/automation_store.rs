//! spiral_store::automation — the durable half of the automation
//! lifecycle (issue #101): the live-state document, an mkdir-based row
//! lock, the apply fold with its optimistic revision check, batched
//! credential validation, rotation that never invalidates in-flight
//! plans, and monitor provisioning that runs only after the lock drops.
//!
//! File layout under the store home (`$SPIRAL_HOME` / `~/.spiral`):
//!
//! ```text
//! automation/state.json     the LiveState document (serde_json, 0600)
//! automation/monitors.json  the provisioned monitors (0600)
//! automation/lock/          the row lock (its directory mtime is the
//!                           freshness signal: a lease-expired lock is
//!                           reclaimed, a fresh one is Busy)
//!
//! The lock is one atomic `mkdir`. Its age — the directory's mtime,
//! set at creation and untouched until release — decides staleness;
//! there is NO separate marker file, because a marker written after
//! the mkdir leaves a window in which a concurrent waiter sees no
//! marker and steals a lock that is already held (a lost update). A
//! waiter's reclaim attempt fails soft: one attempt per acquire, and
//! anything it cannot remove means a live holder, so the answer
//! becomes [`StoreError::Busy`], never an error.
//! ```
//!
//! Permissions follow ADR-0001 D12: directories `0700`, files `0600` —
//! the state names credentials and ownership and stays owner-only.

use spiral_core::automation::{
    compute_plan, merge_refresh, reverse_ownership_migration, simulate_apply, sync_views,
    ApplyError, AutomationDoc, BindingSpec, CredentialEntry, LiveState, Plan, SyncError,
};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Directory name under the store home.
const AUTOMATION: &str = "automation";
/// The durable live-state document.
const STATE_FILE: &str = "state.json";
/// The record of provisioned monitors.
const MONITORS_FILE: &str = "monitors.json";
/// The mkdir-based row lock.
const LOCK_DIR: &str = "lock";
/// A lock older than this is left behind by a crashed writer and is
/// reclaimed. Applies are fast; the lease only exists so an abandoned
/// lock (a crashed writer) cannot hold the store hostage forever.
const STALE_LOCK_AFTER: Duration = Duration::from_secs(60);

/// The I/O errors of the automation half.
#[derive(Debug, Clone, PartialEq)]
pub enum StoreError {
    /// The row lock is held by an in-flight (fresh) writer.
    Busy(String),
    /// The pure apply layer refused the token, the document or the plan.
    Apply(ApplyError),
    /// The view sync failed (an api-only graph change, an unknown name).
    Sync(SyncError),
    /// Credential refs the index does not hold (a batched answer).
    UnknownCredentials(Vec<String>),
    /// One named credential the index does not hold.
    UnknownCredential(String),
    /// A file or parse failure.
    Io(String),
}

impl StoreError {
    fn io(e: impl std::fmt::Display, what: &str) -> StoreError {
        StoreError::Io(format!("{what}: {e}"))
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Busy(reason) => write!(f, "busy: {reason}"),
            StoreError::Apply(e) => write!(f, "{e}"),
            StoreError::Sync(e) => write!(f, "{e}"),
            StoreError::UnknownCredentials(missing) => {
                write!(f, "credentials not in the index: {missing:?}")
            }
            StoreError::UnknownCredential(id) => write!(f, "credential `{id}` is not in the index"),
            StoreError::Io(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<ApplyError> for StoreError {
    fn from(e: ApplyError) -> StoreError {
        StoreError::Apply(e)
    }
}

impl From<SyncError> for StoreError {
    fn from(e: SyncError) -> StoreError {
        StoreError::Sync(e)
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> StoreError {
        StoreError::Io(e.to_string())
    }
}

/// The durable automation store rooted at a home directory.
#[derive(Debug, Clone)]
pub struct AutomationStore {
    home: PathBuf,
    /// How old a row lock may grow before a waiter reclaims it.
    stale_after: Duration,
}

impl AutomationStore {
    /// Open (or create) the store under `home`: creates
    /// `<home>/automation/` with mode `0700` as needed, and tightens an
    /// existing lax directory back to `0700` (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<AutomationStore> {
        Self::open_with_lease(home, STALE_LOCK_AFTER)
    }

    /// [`AutomationStore::open`] with an explicit lock lease — the test
    /// seam for reclaim behavior without waiting a full minute.
    pub fn open_with_lease(
        home: impl Into<PathBuf>,
        stale_after: Duration,
    ) -> io::Result<AutomationStore> {
        let home = home.into();
        let dir = home.join(AUTOMATION);
        if let Err(e) = fs::create_dir_all(&dir) {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", dir.display()),
            ));
        }
        enforce_dir_mode(&dir, 0o700)?;
        Ok(AutomationStore { home, stale_after })
    }

    /// The store home, under which `automation/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn dir(&self) -> PathBuf {
        self.home.join(AUTOMATION)
    }

    fn state_path(&self) -> PathBuf {
        self.dir().join(STATE_FILE)
    }

    fn monitors_path(&self) -> PathBuf {
        self.dir().join(MONITORS_FILE)
    }

    fn lock_path(&self) -> PathBuf {
        self.dir().join(LOCK_DIR)
    }

    /// Whether the row lock is held right now (a test-visible seam: the
    /// monitor provisioner runs after the lock drops and can prove it).
    pub fn lock_held(&self) -> bool {
        self.lock_path().exists()
    }

    /// The live state at `home`, read without creating anything — the
    /// read-only peek a read-only consumer (the switch preview, issue
    /// #199) uses, where `open`'s first-run directory creation would
    /// itself be a write. A store never written is the empty state.
    pub fn peek_state(home: impl Into<PathBuf>) -> Result<LiveState, StoreError> {
        let path = home.into().join(AUTOMATION).join(STATE_FILE);
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LiveState::empty())
            }
            Err(e) => {
                return Err(StoreError::Io(format!("{}: {e}", path.display())))
            }
        };
        serde_json::from_str(&content)
            .map_err(|e| StoreError::Io(format!("{}: {e}", path.display())))
    }

    /// The live state; a store never written is the empty state, so
    /// readers never fail on absence.
    pub fn state(&self) -> Result<LiveState, StoreError> {
        Ok(self.read_state()?.unwrap_or_else(LiveState::empty))
    }

    /// The state document, or `None` when never written.
    fn read_state(&self) -> Result<Option<LiveState>, StoreError> {
        let content = match fs::read_to_string(self.state_path()) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(StoreError::io(e, "could not read the automation state")),
        };
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| StoreError::Io(format!("state.json: {e}")))
    }

    /// Write a state the caller prepared (credential index work, the
    /// api side's own mutations) under the compare-and-swap `expected`:
    /// the write lands only when the on-disk revision still is
    /// `expected` (an unwritten store is revision 0); anything else is a
    /// `Conflict` — never a lost update (issue #101).
    pub fn save(&self, state: &LiveState, expected_revision: u64) -> Result<(), StoreError> {
        let _lock = self.acquire_lock()?;
        let current = self.read_state()?;
        let on_disk = current.as_ref().map(|state| state.revision).unwrap_or(0);
        if on_disk != expected_revision {
            return Err(StoreError::Apply(ApplyError::Conflict {
                at_revision: on_disk,
            }));
        }
        self.write_state(state)?;
        drop(_lock);
        Ok(())
    }

    /// Compute the plan that takes the live state to `doc`. Read-only: it
    /// takes no lock and writes nothing.
    pub fn plan(&self, doc: &AutomationDoc) -> Result<Plan, StoreError> {
        let state = self.state()?;
        compute_plan(doc, &state).map_err(|reason| StoreError::Apply(ApplyError::Invalid(reason)))
    }

    /// Validate credential refs against the index. The index is read
    /// ONCE no matter how many refs arrive — credential validation is a
    /// batched read, never an N+1 (issue #101). `queries` counts index
    /// reads; every call adds exactly one.
    pub fn validate_credentials(
        &self,
        refs: &[String],
        queries: &mut u64,
    ) -> Result<Vec<String>, StoreError> {
        *queries += 1;
        let state = self.state()?;
        let unknown: Vec<String> = refs
            .iter()
            .filter(|id| !state.credentials.iter().any(|c| &c.id == *id))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return Err(StoreError::UnknownCredentials(unknown));
        }
        Ok(refs.to_vec())
    }

    /// Rotate credential `id` to `new_fingerprint`. Bumps the
    /// `credential_epoch` and NEVER the automation `revision`, so a plan
    /// token cut before the rotation stays valid (issue #101).
    /// `rotated_at` is passed by the caller — the CLI owns the clock.
    pub fn rotate_credentials(
        &self,
        id: &str,
        new_fingerprint: &str,
        rotated_at: f64,
    ) -> Result<CredentialEntry, StoreError> {
        let _lock = self.acquire_lock()?;
        let mut state = self.state()?;
        let Some(entry) = state.credentials.iter_mut().find(|c| c.id == id) else {
            return Err(StoreError::UnknownCredential(id.to_string()));
        };
        entry.fingerprint = new_fingerprint.to_string();
        entry.rotated_at = rotated_at;
        let entry = entry.clone();
        state.credential_epoch += 1;
        self.write_state(&state)?;
        drop(_lock);
        Ok(entry)
    }

    /// Apply a presented plan token: the row lock, a reload, the pure
    /// fold (which re-derives the token — any drift between plan and
    /// apply rejects), then an atomic replace of the state document.
    /// A no-op plan writes nothing and bumps no revision.
    pub fn apply(&self, token: &str, doc: &AutomationDoc) -> Result<ApplyOutcome, StoreError> {
        self.apply_with_provisioner(token, doc, |monitors| provision_monitors(self, monitors))
    }

    /// [`AutomationStore::apply`] with a caller-owned provisioner, run
    /// AFTER the row lock is dropped (an in-store default writes the
    /// monitor record). A provisioner must not need the lock.
    pub fn apply_with_provisioner<P>(
        &self,
        token: &str,
        doc: &AutomationDoc,
        provisioner: P,
    ) -> Result<ApplyOutcome, StoreError>
    where
        P: FnOnce(&MonitorPlan) -> io::Result<()>,
    {
        let lock = self.acquire_lock()?;
        let before = self.state()?;
        let (new_state, plan) = simulate_apply(token, doc, &before)?;
        if !plan.is_noop() {
            // CAS before the replace: re-read the document just ahead
            // of the rename. Holding the lock this is always identity;
            // it only fires if the lock's lease was stolen from a
            // stalled holder, and then the second write is refused as
            // a revision conflict instead of silently overwriting.
            let on_disk = self.read_state()?;
            let on_disk_revision = on_disk.as_ref().map(|state| state.revision).unwrap_or(0);
            if on_disk_revision != before.revision {
                drop(lock);
                return Err(StoreError::Apply(ApplyError::Conflict {
                    at_revision: on_disk_revision,
                }));
            }
            self.write_state(&new_state)?;
        }
        // The monitor diff is what provisioning must realize: the binds
        // the applied state implies, against the ones the old state did.
        // Monitors are provisioned with the lock DROPPED: a provider
        // never holds the workspace lock (issue #101).
        drop(lock);
        let monitors = monitor_plan(&desired_monitors(&before), &desired_monitors(&new_state));
        provisioner(&monitors)?;
        Ok(ApplyOutcome {
            plan,
            revision: before.revision,
            monitors,
        })
    }

    /// A repo refresh: merge freshly-discovered bindings into the state
    /// under the lock. A pinned binding survives untouched (the pure
    /// `merge_refresh` enforces it).
    pub fn refresh(&self, discovered: &[(String, BindingSpec)]) -> Result<LiveState, StoreError> {
        let _lock = self.acquire_lock()?;
        let state = self.state()?;
        let new_state = merge_refresh(&state, discovered);
        self.write_state(&new_state)?;
        drop(_lock);
        Ok(new_state)
    }

    /// Fold one api-side view sync under the lock. A change the YAML
    /// schema cannot express is a conflict, never a silent drop.
    pub fn sync_views(&self, views: &[(&str, &[&str])]) -> Result<LiveState, StoreError> {
        let _lock = self.acquire_lock()?;
        let state = self.state()?;
        let new_state = sync_views(&state, views)?;
        self.write_state(&new_state)?;
        drop(_lock);
        Ok(new_state)
    }

    /// Reverse the last unreversed ownership migration of `name`,
    /// restoring the previous owner by data (issue #101).
    pub fn reverse_ownership(&self, name: &str) -> Result<LiveState, StoreError> {
        let _lock = self.acquire_lock()?;
        let mut state = self.state()?;
        reverse_ownership_migration(&mut state, name).map_err(StoreError::Io)?;
        self.write_state(&state)?;
        drop(_lock);
        Ok(state)
    }

    /// Replace the state document atomically (write a fresh file, then
    /// rename): a concurrent reader never sees a torn state document.
    fn write_state(&self, state: &LiveState) -> Result<(), StoreError> {
        let body =
            serde_json::to_string(state).map_err(|e| StoreError::Io(format!("state.json: {e}")))?;
        write_atomic(&self.state_path(), &body)?;
        Ok(())
    }

    /// Take the row lock: one atomic `mkdir`. An already-held FRESH
    /// lock is [`StoreError::Busy`] — never a blocking wait; a lock
    /// whose age is past the lease is left behind by a crashed writer
    /// and is reclaimed, once per acquire. A reclaim that cannot
    /// remove the directory means a live holder re-created it, so the
    /// answer is [`StoreError::Busy`] as well — a reclaim NEVER
    /// surfaces as an error and never steals a fresh lock.
    fn acquire_lock(&self) -> Result<RowLock, StoreError> {
        let mut reclaim_tried = false;
        loop {
            match fs::create_dir(self.lock_path()) {
                // No marker file: the directory's own mtime is the
                // freshness signal, so a held lock is held from the
                // mkdir to the release — there is no setup window for
                // a waiter to misread as staleness.
                Ok(()) => {
                    return Ok(RowLock {
                        path: self.lock_path(),
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !reclaim_tried && self.lock_lease_expired()? {
                        reclaim_tried = true;
                        // Whatever this returns (gone, or re-created
                        // by a live writer a moment ago), the retry
                        // below lands: success → this caller takes
                        // nothing (the loser re-checks freshness),
                        // failure → Busy. The loop runs at most
                        // twice.
                        let _ = fs::remove_dir_all(self.lock_path());
                        continue;
                    }
                    return Err(StoreError::Busy(reason_lock_held()));
                }
                Err(e) => return Err(StoreError::io(e, "could not take the row lock")),
            }
        }
    }

    /// Whether the lock directory is older than the lease: a writer
    /// that crashed mid-apply left a directory whose age grows past
    /// the lease and is reclaimed by the next acquirer. An unreadable
    /// lock is NOT claimed stale — a Busy answer is recoverable; a
    /// phantom reclaim loses an update.
    fn lock_lease_expired(&self) -> Result<bool, StoreError> {
        let metadata = match fs::metadata(self.lock_path()) {
            Ok(metadata) => metadata,
            // Gone already: someone released it; the retry takes it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(StoreError::io(e, "could not read the row lock")),
        };
        let modified = metadata
            .modified()
            .map_err(|e| StoreError::io(e, "could not read the row lock time"))?;
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO);
        Ok(age > self.stale_after)
    }
}

fn reason_lock_held() -> String {
    "the automation row lock is held by another writer".to_string()
}

/// The result of one apply.
#[derive(Debug, Clone)]
pub struct ApplyOutcome {
    /// The plan that was folded.
    pub plan: Plan,
    /// The base revision the fold was cut against.
    pub revision: u64,
    /// The monitor diff provisioning must realize.
    pub monitors: MonitorPlan,
}

/// The monitor diff of one apply: what provisioning must install and
/// retire, computed from the applied state. Never silently dropped —
/// the caller sees every move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorPlan {
    pub install: Vec<String>,
    pub retire: Vec<String>,
}

impl MonitorPlan {
    pub fn is_empty(&self) -> bool {
        self.install.is_empty() && self.retire.is_empty()
    }
}

/// Every monitor the live state implies, as `<automation>:<binding>`.
fn desired_monitors(state: &LiveState) -> Vec<String> {
    let mut monitors = Vec::new();
    for automation in &state.automations {
        for binding in &automation.bindings {
            monitors.push(format!("{}:{}", automation.name, binding.target));
        }
    }
    monitors
}

/// The provisioning diff between two desired sets: what must be
/// installed and what retired. Every move is explicit — none is
/// silently dropped (issue #101).
fn monitor_plan(before: &[String], after: &[String]) -> MonitorPlan {
    MonitorPlan {
        install: after
            .iter()
            .filter(|m| !before.contains(m))
            .cloned()
            .collect(),
        retire: before
            .iter()
            .filter(|m| !after.contains(m))
            .cloned()
            .collect(),
    }
}

/// The in-store provisioner: records the realized monitor set.
fn provision_monitors(store: &AutomationStore, monitors: &MonitorPlan) -> io::Result<()> {
    if monitors.is_empty() {
        return Ok(());
    }
    let desired = desired_monitors(&store.state().map_err(StoreError::into_io)?);
    write_private(
        &store.monitors_path(),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::json!({ "monitors": desired }))
                .expect("json")
        ),
    )
}

impl StoreError {
    fn into_io(self) -> io::Error {
        match self {
            StoreError::Io(reason) => io::Error::other(reason),
            other => io::Error::other(other.to_string()),
        }
    }
}

/// The row lock guard: releasing removes the lock directory, however the
/// scope leaves — on a return, an error or a panic.
struct RowLock {
    path: PathBuf,
}

impl Drop for RowLock {
    fn drop(&mut self) {
        // Best effort: an unremovable lock goes stale after a minute and
        // is reclaimed by the next writer.
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Write a file owner-only (0600 on creation, ADR-0001 D12), never
/// through a world-readable instant.
fn write_private(path: &Path, body: &str) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            io::Error::new(e.kind(), format!("could not write {}: {e}", path.display()))
        })?;
    file.write_all(body.as_bytes())?;
    Ok(())
}

/// Atomic replace: a fresh `0600` next to the target, then `rename`,
/// which readers see whole or not at all.
fn write_atomic(path: &Path, body: &str) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    write_private(&temp, body)?;
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(io::Error::new(
            e.kind(),
            format!("could not replace {}: {e}", path.display()),
        ));
    }
    Ok(())
}

/// Keep a directory owner-only (ADR-0001 D12): created `0700`; an
/// existing lax directory is tightened back.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
