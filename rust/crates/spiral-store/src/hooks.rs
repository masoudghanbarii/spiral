//! spiral_store::hooks - the file-backed ledger of the webhook hook
//! lifecycle manager (issue #108). One JSON document,
//! `$SPIRAL_HOME/hooks/hooks.json`, holds every managed repository's
//! hook record: the hook id, the signing secret's at-rest ciphertext,
//! the claim, the workspace references and the last delivery.
//!
//! The adapter gives the two guarantees the issue's cleanup work needs:
//!
//!   - **Short claim transactions.** [`HookStore::with_ledger`] is the
//!     whole write window: load, one pure mutation, an atomic
//!     rename-into-place - inside a process-local gate. Every
//!     repository API call (the create, the delete) runs *between* two
//!     `with_ledger` calls, so no ledger lock is ever held across I/O
//!     that can be slow. The decision state itself is serialised by the
//!     manager's claims (ADR-0001 D2's pure half, `spiral_core::hooks`).
//!   - **Atomic documents.** A save writes a temp file and renames it,
//!     so a reader never meets a half-written ledger, and an
//!     interrupted writer leaves the old document entirely intact.
//!
//! Dirs are `0700` and files `0600` (ADR-0001 D12): the ledger holds
//! encrypted secrets and repository facts, so it stays owner-only. A
//! missing or empty file is an empty ledger. A write never goes over a
//! document it could not read (issue #5078): a corrupt one is first moved
//! aside, and one that is unreadable, too large or of a newer schema
//! refuses the write.

use crate::credentials::sha256;
use crate::trace::spiral_home;
use spiral_core::hooks::{HookLedger, HOOKS_SCHEMA};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// The ledger directory under the spiral home (ADR-0001 D4 style).
const HOOKS_DIR: &str = "hooks";
/// The ledger document under the hooks directory.
pub const HOOK_LEDGER: &str = "hooks/hooks.json";
/// Held by a writer from its read to its save.
const LEDGER_LOCK: &str = "hooks/ledger.lock";
/// A larger ledger is not read and not replaced.
const LEDGER_LIMIT: u64 = 16 << 20;
/// Start of the name of a corrupt ledger moved aside.
const ASIDE: &str = "hooks.json.corrupt-";
/// How many of those are kept.
const ASIDE_KEPT: usize = 5;

/// The ledger document's path under `home`.
pub fn hook_ledger_path(home: &Path) -> PathBuf {
    home.join(HOOK_LEDGER)
}

/// Read the ledger for a look. Anything that does not read is an empty
/// ledger here; [`load_for_write`] is the one a save builds on.
pub fn load_hook_ledger(home: &Path) -> HookLedger {
    match read_ledger(home) {
        Ok(Read::Ledger(ledger)) => ledger,
        Ok(Read::Corrupt(_)) | Err(_) => HookLedger::new(),
    }
}

enum Read {
    Ledger(HookLedger),
    /// The bytes are there and are not a ledger.
    Corrupt(Vec<u8>),
}

fn read_ledger(home: &Path) -> io::Result<Read> {
    let path = hook_ledger_path(home);
    let refuse = |why: String| io::Error::other(format!("{}: {why}", path.display()));
    match fs::metadata(&path) {
        Ok(found) if found.len() > LEDGER_LIMIT => return Err(refuse("too large".into())),
        Ok(_) => {}
        // A missing file is a fresh fleet.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Read::Ledger(HookLedger::new()))
        }
        Err(e) => return Err(e),
    }
    let bytes = fs::read(&path)?;
    if bytes.is_empty() {
        return Ok(Read::Ledger(HookLedger::new()));
    }
    // The schema is looked at alone first: a newer one may not parse whole.
    let value = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
    let schema = value.as_ref().and_then(|value| value["schema"].as_u64());
    if let Some(newer) = schema.filter(|schema| *schema > HOOKS_SCHEMA) {
        return Err(refuse(format!("schema {newer} is newer than this build")));
    }
    let ledger = value.and_then(|value| serde_json::from_value::<HookLedger>(value).ok());
    Ok(match ledger.filter(|ledger| ledger.schema > 0) {
        Some(ledger) => Read::Ledger(ledger),
        None => Read::Corrupt(bytes),
    })
}

/// One writer at a time, also between programs and between stores: without
/// it a second writer could move aside the ledger a first one just saved.
/// Held until the returned file is dropped.
fn lock_ledger(home: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(home.join(HOOKS_DIR))?;
    let lock = fs::File::create(home.join(LEDGER_LOCK))?;
    lock.lock()?;
    Ok(lock)
}

/// A name no file has yet: two corrupt documents of one second, even with the
/// same bytes, are both kept. Only the holder of the lock asks.
fn free_aside(dir: &Path, stem: &str) -> io::Result<PathBuf> {
    for count in 0u32.. {
        let path = dir.join(format!("{stem}-{count:04}"));
        if !path.try_exists()? {
            return Ok(path);
        }
    }
    Err(io::Error::other("no free name for the corrupt ledger"))
}

/// The ledger a save may replace. A corrupt document is moved aside first;
/// an error means nothing may be written.
fn load_for_write(home: &Path) -> io::Result<HookLedger> {
    let bytes = match read_ledger(home)? {
        Read::Ledger(ledger) => return Ok(ledger),
        Read::Corrupt(bytes) => bytes,
    };
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let hash: String = sha256(&bytes)
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let dir = home.join(HOOKS_DIR);
    let aside = free_aside(&dir, &format!("{ASIDE}{at:012}-{hash}"))?;
    fs::rename(hook_ledger_path(home), &aside)?;
    eprintln!(
        "spiral: the hook ledger was corrupt and starts empty; the old file is {}",
        aside.display()
    );
    drop_old_asides(&dir);
    Ok(HookLedger::new())
}

/// Keep the newest few; their names sort by time.
fn drop_old_asides(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<_> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .filter(|name| name.to_string_lossy().starts_with(ASIDE))
        .collect();
    names.sort_unstable();
    let old = names.len().saturating_sub(ASIDE_KEPT);
    for name in names.into_iter().take(old) {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// Write the ledger in one atomic move: a temp file (the same document)
/// renamed over the target, so a reader never meets a partial ledger.
/// Dirs are created `0700`; the document is `0600`.
pub fn save_hook_ledger(home: &Path, ledger: &HookLedger) -> io::Result<PathBuf> {
    let dir = home.join(HOOKS_DIR);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let doc = serde_json::to_string(ledger)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let target = hook_ledger_path(home);
    let tmp = dir.join("hooks.json.tmp");
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        io::Write::write_all(&mut file, doc.as_bytes())?;
        io::Write::write_all(&mut file, b"\n")?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &target)?;
    Ok(target)
}

/// Record one delivery a hook produced (the intake's best-effort call,
/// issue #108): load, record, save. `false` when the repository is
/// unknown or the save failed - the intake never fails its stream over
/// a delivery record.
pub fn record_delivery_for(home: &Path, repo: &str, epoch_s: f64) -> bool {
    let Ok(_lock) = lock_ledger(home) else {
        return false;
    };
    let Ok(mut ledger) = load_for_write(home) else {
        return false;
    };
    if !ledger.record_delivery(repo, epoch_s) {
        return false;
    }
    save_hook_ledger(home, &ledger).is_ok()
}

/// The spiral home's hook ledger, from the process's edge (`spiral
/// ingest`/`serve` read `<SPIRAL_HOME>`; an explicit home wins - the
/// same precedence the trace store has).
pub fn hooks_store_of(options_home: Option<&str>) -> Option<HookStore> {
    let home = match options_home {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => spiral_home(),
    };
    HookStore::open(home).ok()
}

/// The transactional face of the ledger (issue #108): every
/// read-modify-write is a *short claim transaction* - the gate is held
/// across one load, one mutation and one atomic rename, and never
/// across the repository API calls (`spiral-exec`'s create/delete),
/// which the edges run between two [`HookStore::with_ledger`] calls.
/// Cloned handles share the gate, so one process's threads queue on
/// the ledger, not on the network.
#[derive(Debug, Clone)]
pub struct HookStore {
    /// The spiral home the ledger lives under.
    home: PathBuf,
    /// The process-local write gate.
    gate: Arc<Mutex<()>>,
}

impl HookStore {
    /// A store over one spiral home.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<Self> {
        let home = home.into();
        fs::create_dir_all(home.join(HOOKS_DIR))?;
        Ok(HookStore {
            home,
            gate: Arc::new(Mutex::new(())),
        })
    }

    /// The home the store reads.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// One short claim transaction: load the ledger, let `f` decide and
    /// mutate (pure functions from `spiral_core::hooks`), and save
    /// atomically - the gate never spans anything slower than this
    /// cycle. `f` gets the freshly loaded ledger.
    pub fn with_ledger<T>(&self, f: impl FnOnce(&mut HookLedger) -> T) -> io::Result<T> {
        let _gate = self
            .gate
            .lock()
            .map_err(|_| io::Error::other("the ledger gate is poisoned"))?;
        let _lock = lock_ledger(&self.home)?;
        let mut ledger = load_for_write(&self.home)?;
        let outcome = f(&mut ledger);
        save_hook_ledger(&self.home, &ledger)?;
        Ok(outcome)
    }

    /// A read-only look, outside the gate: `serve`'s readiness endpoint
    /// takes only this.
    pub fn read(&self) -> HookLedger {
        load_hook_ledger(&self.home)
    }

    /// Record one delivery a hook produced (the intake's call). The
    /// outcome is `false` when the repository is unknown - no ledger
    /// churn for unmanaged repos.
    pub fn record_delivery(&self, repo: &str, epoch_s: f64) -> bool {
        self.with_ledger(|ledger| ledger.record_delivery(repo, epoch_s))
            .unwrap_or(false)
    }
}
