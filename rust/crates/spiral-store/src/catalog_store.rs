//! spiral-store::catalog_store — the capability catalog's file-backed
//! cache (issue #105), under the store home:
//!
//! ```text
//! catalog/
//!   models.json        the cached listing (schema-stamped)
//!   refresh_lock/lease one lease file per replica set: its content
//!                       is the holder, one atomic `create_new` takes
//!                       it, its mtime is the lease (issue #101)
//! ```
//!
//! The catalog itself is pure data (`spiral_core::capabilities`); this
//! module is the I/O half: load, save (atomic, owner-only), the down
//! migration and the cross-process refresh lock. The refresh cycle —
//! walking a provider's pages under a scan budget — is
//! [`spiral_core::capabilities::refresh_catalog`] against a caller's
//! [`spiral_core::capabilities::CatalogFetcher`]; only coordination
//! and persistence live here. There is no live provider-catalog client
//! in the workspace to hand the fetcher yet — the trait is the
//! boundary the first client plugs into, and the tests bring their own
//! fakes.
//!
//! The down migration (issue #105's catalog answer to the daemon's DB
//! migrations over this JSONL store): `down()` removes the cached
//! models.json, so a build that predates the catalog finds no files to
//! misread. The cache is disposable by design — a refresh rebuilds it
//! — so the down migration is a delete-and-forget; the `catalog/`
//! directory itself stays for the locks of running replicas.

use crate::trace::spiral_home;
use spiral_core::capabilities::{ModelCatalog, ModelEntry, RefreshLock, RefreshTicket};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The catalog cache's directory under the store home.
const DIR: &str = "catalog";
/// The cached listing file.
const MODELS_FILE: &str = "models.json";
/// The refresh locks' parent directory.
const LOCK_DIR: &str = "refresh_lock";
/// The schema stamp written with the cache. A file with a different
/// stamp is never read: the next refresh rebuilds the cache instead of
/// trusting a shape this build does not know.
const SCHEMA: u64 = 1;
/// The refresh lock's default lease: five minutes — longer than a full
/// scan cycle (eight pages, retries included) with margin, still short
/// enough that a crashed replica's hold never blocks a fleet for long.
const DEFAULT_LEASE: Duration = Duration::from_secs(5 * 60);

/// The models.json shape: the schema stamp plus the entries.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CatalogFile {
    schema: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entries: Vec<ModelEntry>,
}

/// The capability catalog's file-backed cache (issue #105), rooted at
/// a store home.
#[derive(Debug, Clone)]
pub struct CatalogStore {
    home: PathBuf,
}

impl CatalogStore {
    /// Open (or create) a catalog cache under `home`: creates
    /// `<home>/catalog` with mode `0700` as needed (ADR-0001 D12); an
    /// existing lax directory is tightened back.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<CatalogStore> {
        let home = home.into();
        let dir = home.join(DIR);
        if let Err(e) = fs::create_dir_all(&dir) {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", dir.display()),
            ));
        }
        enforce_dir_mode(&dir, 0o700)?;
        Ok(CatalogStore { home })
    }

    /// The store home, under which `catalog/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn dir(&self) -> PathBuf {
        self.home.join(DIR)
    }

    fn models_path(&self) -> PathBuf {
        self.dir().join(MODELS_FILE)
    }

    /// The cached catalog; a cache never written (the file absent) is
    /// the empty catalog, so readers never fail on absence — the first
    /// refresh fills it.
    pub fn load(&self) -> io::Result<ModelCatalog> {
        let text = match fs::read_to_string(self.models_path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ModelCatalog::new()),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not read {}: {e}", self.models_path().display()),
                ))
            }
        };
        let file: CatalogFile = serde_json::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not parse {}: {e}", self.models_path().display()),
            )
        })?;
        if file.schema != SCHEMA {
            // Unknown stamp: the cache is disposable — never trust it.
            return Ok(ModelCatalog::new());
        }
        let mut catalog = ModelCatalog::new();
        for entry in file.entries {
            catalog.merge_insert(entry);
        }
        Ok(catalog)
    }

    /// Replace the cache with `catalog` atomically: a fresh `0600`
    /// file, then `rename` — a reader sees the old cache or the new
    /// one, never a half-written listing.
    pub fn save(&self, catalog: &ModelCatalog) -> io::Result<()> {
        let file = CatalogFile {
            schema: SCHEMA,
            entries: catalog.entries().cloned().collect(),
        };
        let body = serde_json::to_string_pretty(&file).expect("the catalog file is json");
        write_private_atomic(&self.models_path(), &body)
    }

    /// The down migration (issue #105): remove the cached listing, so
    /// a build that predates the catalog leaves no files to misread.
    /// Removing an absent cache is a fine `down` (a no-op). The
    /// `catalog/` directory stays — the refresh locks of running
    /// replicas live there, and an old build ignores the folder.
    pub fn down(&self) -> io::Result<()> {
        match fs::remove_file(self.models_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("could not remove {}: {e}", self.models_path().display()),
            )),
        }
    }

    /// The file-backed [`RefreshLock`] (issue #105): only one replica
    /// of the worker fleet refreshes the catalog at a time. The lease
    /// is five minutes — reclaim only a holder a crash left behind,
    /// never a live one.
    pub fn refresh_lock(&self) -> io::Result<FileRefreshLock> {
        self.refresh_lock_leased(DEFAULT_LEASE)
    }

    /// [`CatalogStore::refresh_lock`] with an explicit lease — the
    /// test seam.
    pub fn refresh_lock_leased(&self, stale_after: Duration) -> io::Result<FileRefreshLock> {
        let parent = self.dir().join(LOCK_DIR);
        if let Err(e) = fs::create_dir(&parent) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not create {}: {e}", parent.display()),
                ));
            }
        }
        enforce_dir_mode(&parent, 0o700)?;
        Ok(FileRefreshLock {
            parent,
            stale_after,
        })
    }

    /// The store home the CLI and the app share — `$SPIRAL_HOME` when
    /// set (and non-empty), else the platform's app folder.
    pub fn default_store() -> io::Result<CatalogStore> {
        CatalogStore::open(spiral_home())
    }
}

/// One active refresh is one lease file, its name constant and its
/// content the holder: `create_new` is the whole take — one winner,
/// every loser sees the file already there; the holder's leaf is
/// written into the file the creator alone can write. No marker
/// second-step for the lease itself (the automation store's row-lock
/// lesson, issue #101): the file's mtime, set at `create_new` and
/// never touched again, is the staleness signal. A held FRESH lease
/// answers `None` to a second `try_acquire`; a lease older than the
/// staleness bound is reclaimed, once per acquire, and a reclaim that
/// cannot remove the file (a live holder re-created it a moment ago)
/// reads as held. An I/O failure closes the lock, not the run of the
/// fleet: `None` — that replica's cycle is skipped and the next one
/// tries again.
pub struct FileRefreshLock {
    parent: PathBuf,
    stale_after: Duration,
}

/// The lease file's name: the lock parent's only occupant.
const LEASE_FILE: &str = "lease";

/// The holder's leaf, written into the lease file: every character but
/// the letters, digits, `.`, `_` and `-` becomes `_`, truncated to 64
/// bytes. Two holder ids sanitizing to the same leaf are one holder to
/// the disk — coarse but correct: one of them holds, the other waits
/// its cycle out. The ticket carries the sanitized name — the disk's,
/// and the only one the lock can verify on release.
fn holder_leaf(holder: &str) -> String {
    let safe: String = holder
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed: String = safe.chars().take(64).collect();
    if trimmed.is_empty() {
        "replica".to_string()
    } else {
        trimmed
    }
}

impl FileRefreshLock {
    /// The lease file.
    fn lease_path(&self) -> PathBuf {
        self.parent.join(LEASE_FILE)
    }

    /// Whether the lease file is older than the staleness bound. An
    /// unreadable file is NOT claimed stale — a `None` answer is
    /// recoverable; a phantom reclaim loses a live holder's cycle.
    fn lease_expired(&self, path: &Path) -> bool {
        let Ok(metadata) = fs::metadata(path) else {
            // Already gone: someone released it; the take may proceed.
            return true;
        };
        let Ok(modified) = metadata.modified() else {
            return false;
        };
        let age = std::time::SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO);
        age > self.stale_after
    }

    /// The held lease's holder, read back: the lease file's content —
    /// `None` when nothing is held. A lease whose content has not
    /// landed yet (the creator's write is still in flight) reads as
    /// held with an empty name.
    fn held_holder(&self) -> Option<String> {
        fs::read_to_string(self.lease_path()).ok()
    }
}

impl RefreshLock for FileRefreshLock {
    fn try_acquire(&mut self, holder: &str) -> Option<RefreshTicket> {
        let leaf = holder_leaf(holder);
        let path = self.lease_path();
        let mut reclaim_tried = false;
        loop {
            match (|| -> io::Result<bool> {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                use std::io::Write;
                file.write_all(leaf.as_bytes())?;
                file.sync_all().ok();
                Ok(true)
            })() {
                Ok(true) => {
                    return Some(RefreshTicket::new(leaf));
                }
                Ok(false) => unreachable!("the take only answers true"),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !reclaim_tried && self.lease_expired(&path) {
                        reclaim_tried = true;
                        // Whatever this returns — gone, or re-created
                        // by a live holder a moment ago — the retry's
                        // outcome settles it; the loop runs at most
                        // twice.
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    return None;
                }
                Err(_) => return None,
            }
        }
    }

    fn holder(&self) -> Option<String> {
        self.held_holder()
    }

    fn release(&mut self, ticket: RefreshTicket) {
        if self.held_holder().as_deref() != Some(ticket.holder()) {
            // Not the holder's own release — a foreign ticket: ignore.
            return;
        }
        let _ = fs::remove_file(self.lease_path());
    }
}

/// A cache write: owner-only on creation (0600, ADR-0001 D12) and
/// atomic (`rename`), the automation store's shape.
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

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::capabilities::{EffortLevel, Presence};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A temporary store home, unique per construction (process id +
    /// counter), removed on drop — even when the test body panics.
    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new(label: &str) -> TempHome {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "spiral-catalog-test-{}-{}-{label}",
                std::process::id(),
                id
            ));
            TempHome { path }
        }

        fn store(&self) -> CatalogStore {
            CatalogStore::open(&self.path).expect("fresh store opens")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            if self.path.exists() {
                fs::remove_dir_all(&self.path).ok();
            }
        }
    }

    fn entry(provider: &str, model: &str, efforts: Presence<Vec<EffortLevel>>) -> ModelEntry {
        ModelEntry {
            efforts,
            ..ModelEntry::new(provider, model)
        }
    }

    #[test]
    fn an_unwritten_cache_reads_back_empty_and_a_save_round_trips() {
        let home = TempHome::new("roundtrip");
        let store = home.store();
        // Empty before the first write, never a failure.
        assert!(store.load().unwrap().is_empty());

        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(entry(
            "ollama-cloud",
            "glm-5.3-flash:cloud",
            Presence::Value(vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
            ]),
        ));
        catalog.merge_insert(ModelEntry {
            extended_thinking: Presence::Value(false),
            capabilities: Presence::Value(vec![]),
            ..ModelEntry::new("llamacpp", "qwen4")
        });
        store.save(&catalog).unwrap();
        assert_eq!(store.load().unwrap(), catalog, "the cache round-trips");
        // The file is owner-only (0600, ADR-0001 D12).
        let mode = fs::metadata(store.models_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the cached listing is private");
    }

    #[test]
    fn an_unknown_schema_stamp_is_never_trusted() {
        let home = TempHome::new("schema");
        let store = home.store();
        fs::write(store.models_path(), r#"{"schema": 99, "entries": []}"#).unwrap();
        assert!(
            store.load().unwrap().is_empty(),
            "an unknown stamp reads empty"
        );
        assert!(
            store.models_path().exists(),
            "the file stands for the next refresh"
        );
    }

    #[test]
    fn a_malformed_cache_file_fails_loud() {
        let home = TempHome::new("malformed");
        let store = home.store();
        fs::write(store.models_path(), "not json at all {").unwrap();
        assert!(
            store.load().is_err(),
            "a machine-written file's corruption is an error, not silence"
        );
    }

    #[test]
    fn the_down_migration_removes_the_cache_and_is_a_noop_when_absent() {
        let home = TempHome::new("down");
        let store = home.store();
        store.down().unwrap();
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(entry("p", "m", Presence::Value(vec![EffortLevel::Minimal])));
        store.save(&catalog).unwrap();
        assert!(store.models_path().exists());
        store.down().unwrap();
        assert!(!store.models_path().exists());
        assert!(store.load().unwrap().is_empty());
        store.down().unwrap();
        // The directory stays: the refresh locks of running replicas
        // (and an old build) depend on the folder's existence.
        assert!(home.path.join(DIR).is_dir());
    }

    #[test]
    fn only_one_replica_holds_the_file_refresh_lock() {
        let home = TempHome::new("lock");
        let store = home.store();
        let mut one = store.refresh_lock_leased(Duration::from_secs(60)).unwrap();
        let mut two = store.refresh_lock_leased(Duration::from_secs(60)).unwrap();

        let ticket = one.try_acquire("replica-1").unwrap();
        assert_eq!(one.holder(), Some("replica-1".to_string()));
        // The second replica finds it held: no provider call from there.
        assert!(two.try_acquire("replica-2").is_none());
        // A foreign ticket releases nothing; the holder's does.
        two.release(RefreshTicket::new("replica-9".to_string()));
        assert_eq!(one.holder(), Some("replica-1".to_string()));
        one.release(ticket);
        assert_eq!(one.holder(), None);
        // …and the next replica takes the freed lock.
        assert!(two.try_acquire("replica-2").is_some());
    }

    #[test]
    fn a_stale_refresh_lock_is_reclaimed_never_a_fresh_steal() {
        let home = TempHome::new("stale-lock");
        let store = home.store();
        // A half-second lease: the stale case is reached in one sleep,
        // while the fresh case proves an abandoned hold would not be
        // read as reclaimable without the sleep.
        let mut crashed = store
            .refresh_lock_leased(Duration::from_millis(500))
            .unwrap();
        let mut waiter_fresh_lease = store
            .refresh_lock_leased(Duration::from_millis(500))
            .unwrap();
        let mut waiter_after_sleep = store
            .refresh_lock_leased(Duration::from_millis(500))
            .unwrap();

        // The holder crashes without releasing: its leaf stays.
        crashed.try_acquire("crashed-replica").unwrap();

        // A waiter with the same fresh lease must NOT steal it.
        assert!(
            waiter_fresh_lease.try_acquire("waiter").is_none(),
            "a fresh lock is held"
        );
        assert_eq!(
            waiter_fresh_lease.holder(),
            Some("crashed-replica".to_string())
        );
        drop(waiter_fresh_lease);

        // After the lease expires the stale leaf is reclaimed — once.
        std::thread::sleep(Duration::from_millis(700));
        assert!(
            waiter_after_sleep.try_acquire("waiter").is_some(),
            "the stale holder is reclaimed"
        );
        assert_eq!(waiter_after_sleep.holder(), Some("waiter".to_string()));

        // The reclaim is not permanent: a fresh lease waits for it.
        let mut fresh = store.refresh_lock_leased(Duration::from_secs(500)).unwrap();
        drop(waiter_after_sleep);
        // The waiter's own leaf (just released) may reclaim itself;
        // a third name must not steal it while fresh.
        assert!(fresh.try_acquire("replica-9").is_none());
        drop(fresh);
        drop(crashed);
    }

    #[test]
    fn holder_names_are_sanitized_for_the_filesystem() {
        let home = TempHome::new("sanitize");
        let store = home.store();
        let mut lock = store.refresh_lock().unwrap();
        let ticket = lock
            .try_acquire("replica/with:spaces and √ symbols")
            .unwrap();
        assert!(
            ticket
                .holder()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'),
            "the lock leaf is a filesystem-safe name: {}",
            ticket.holder()
        );
        lock.release(ticket);
        assert_eq!(lock.holder(), None);
    }
}
