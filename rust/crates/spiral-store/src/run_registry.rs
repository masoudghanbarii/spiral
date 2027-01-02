//! spiral_store::run_registry — durable per-work-item run slot registry
//! (issue #3370).
//!
//! Maps a work-item key to its live run entry and persists that map to
//! `<home>/run_registry.json` with atomic write-and-rename, so an entry
//! written before a crash or daemon restart survives to block a duplicate
//! dispatch. File I/O only (ADR-0001 D2): process liveness is injected as
//! a closure by `spiral-exec` / `spiral-cli`; time is passed in as a
//! parameter.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Lifecycle state of a run entry in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunState {
    Running,
    AwaitingApproval,
    StopPending,
    Stale,
    Stopped,
    Failed,
}

impl RunState {
    /// String spelling of the state as serialized in JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::AwaitingApproval => "awaiting-approval",
            RunState::StopPending => "stop-pending",
            RunState::Stale => "stale",
            RunState::Stopped => "stopped",
            RunState::Failed => "failed",
        }
    }
}

/// One run slot's registry record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEntry {
    /// Work-item key (`owner/repo#issue`).
    pub work_item: String,
    /// Unique run identifier.
    pub run_id: String,
    /// Agent/run process id, when known.
    #[serde(default)]
    pub pid: Option<u32>,
    pub state: RunState,
    /// An operator asked this run to stop.
    #[serde(default)]
    pub stop_requested: bool,
    /// Stop was requested and termination has not been acknowledged.
    #[serde(default)]
    pub stop_pending: bool,
    /// Left over from an earlier session (or its process is gone); blocks
    /// new starts until `confirm_stop`.
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub started_epoch: f64,
    pub updated_epoch: f64,
}

impl RunEntry {
    /// JSON view that exposes both structured fields and the `status`
    /// alias / stop-pending indicator dashboard clients read.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("status".into(), serde_json::json!(self.state.as_str()));
            obj.insert("indicator".into(), serde_json::json!(self.state.as_str()));
            obj.insert("stop_pending".into(), serde_json::json!(self.stop_pending));
            obj.insert("stale".into(), serde_json::json!(self.stale));
        }
        v
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    entries: BTreeMap<String, RunEntry>,
}

struct DirLock {
    path: PathBuf,
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

/// Registry of run slots rooted at a Spiral home directory.
pub struct RunRegistry {
    path: PathBuf,
    lock_path: PathBuf,
    inner: Mutex<BTreeMap<String, RunEntry>>,
}

static SHARED: OnceLock<Mutex<BTreeMap<PathBuf, Arc<RunRegistry>>>> = OnceLock::new();

impl std::fmt::Debug for RunRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunRegistry")
            .field("path", &self.path)
            .finish()
    }
}

impl RunRegistry {
    pub fn file_name() -> &'static str {
        "run_registry.json"
    }

    /// Open (or create) the registry file under `home`.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<RunRegistry> {
        let home = home.into();
        fs::create_dir_all(&home)?;
        let path = home.join(Self::file_name());
        let lock_path = home.join(".run_registry.lock.d");
        let entries = read_entries_from(&path);
        Ok(RunRegistry {
            path,
            lock_path,
            inner: Mutex::new(entries),
        })
    }

    /// Process-wide shared handle per canonical home, so the dispatcher,
    /// runner loop and JSON API server see one in-memory registry and share
    /// its persistence file.
    pub fn shared(home: impl Into<PathBuf>) -> io::Result<Arc<RunRegistry>> {
        let home = home.into();
        let key = fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        let cache = SHARED.get_or_init(|| Mutex::new(BTreeMap::new()));
        if let Some(existing) = cache.lock().ok().and_then(|m| m.get(&key).cloned()) {
            return Ok(existing);
        }
        let reg = Arc::new(Self::open(key.clone())?);
        let mut map = cache
            .lock()
            .map_err(|_| io::Error::other("run registry cache lock poisoned"))?;
        Ok(map.entry(key).or_insert_with(|| reg.clone()).clone())
    }

    fn acquire_dir_lock(&self) -> Option<DirLock> {
        for _ in 0..40 {
            match fs::create_dir(&self.lock_path) {
                Ok(()) => {
                    return Some(DirLock {
                        path: self.lock_path.clone(),
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
        None
    }

    fn persist(&self, entries: &BTreeMap<String, RunEntry>) -> io::Result<()> {
        let body = serde_json::to_vec_pretty(&RegistryFile {
            entries: entries.clone(),
        })
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let tmp = self
            .path
            .with_extension(format!("json.tmp-{}", std::process::id()));
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&body)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)
    }

    fn refresh_from_disk(&self, guard: &mut BTreeMap<String, RunEntry>) {
        if self.path.exists() {
            *guard = read_entries_from(&self.path);
        }
    }

    /// Synchronous compare-and-swap on the work-item key: atomically insert
    /// a new `running` entry before any async work starts, or return the
    /// existing run entry unchanged (`Ok(Err(existing))`) so the caller can
    /// report its status and reject the duplicate start.
    pub fn claim(
        &self,
        work_item: &str,
        run_id: &str,
        pid: Option<u32>,
        now_epoch: f64,
    ) -> io::Result<Result<RunEntry, RunEntry>> {
        let _lock = self.acquire_dir_lock();
        let mut map = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("run registry lock poisoned"))?;
        self.refresh_from_disk(&mut map);
        if let Some(existing) = map.get(work_item) {
            // Every existing non-stopped entry blocks — including stale and
            // unacknowledged stop-pending entries — until cleared or stopped.
            if existing.state != RunState::Stopped || existing.stale || existing.stop_pending {
                return Ok(Err(existing.clone()));
            }
        }
        let entry = RunEntry {
            work_item: work_item.to_string(),
            run_id: run_id.to_string(),
            pid,
            state: RunState::Running,
            stop_requested: false,
            stop_pending: false,
            stale: false,
            detail: None,
            started_epoch: now_epoch,
            updated_epoch: now_epoch,
        };
        map.insert(work_item.to_string(), entry.clone());
        if let Err(e) = self.persist(&map) {
            map.remove(work_item);
            return Err(e);
        }
        Ok(Ok(entry))
    }

    /// Startup recovery: entries from a prior session whose process is no
    /// longer alive are marked stale (and every non-stopped leftover entry
    /// keeps blocking its work item — a live leftover process still owns
    /// the slot). Returns the entries now marked stale.
    pub fn recover_stale<F>(&self, is_alive: F, now_epoch: f64) -> Vec<RunEntry>
    where
        F: Fn(u32) -> bool,
    {
        let _lock = self.acquire_dir_lock();
        let mut map = match self.inner.lock() {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        self.refresh_from_disk(&mut map);
        let mut stale = Vec::new();
        let mut changed = false;
        for entry in map.values_mut() {
            if entry.state == RunState::Stopped {
                continue;
            }
            let alive = entry.pid.is_some_and(&is_alive);
            if !alive {
                entry.stale = true;
                entry.state = RunState::Stale;
                entry.updated_epoch = now_epoch;
                stale.push(entry.clone());
                changed = true;
            }
        }
        if changed {
            let _ = self.persist(&map);
        }
        stale
    }

    /// Set the run's state (e.g. `awaiting-approval` on pause, `running`
    /// on resume). Never clears an unacknowledged `stop_pending` flag or
    /// a `stale` flag except an explicit transition to `running` that is
    /// not stale.
    pub fn set_state(
        &self,
        work_item: &str,
        state: RunState,
        detail: Option<String>,
        now_epoch: f64,
    ) -> io::Result<Option<RunEntry>> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("run registry lock poisoned"))?;
        let Some(entry) = map.get_mut(work_item) else {
            return Ok(None);
        };
        entry.state = state;
        if state == RunState::StopPending {
            entry.stop_pending = true;
            entry.stop_requested = true;
        }
        if let Some(d) = detail {
            entry.detail = Some(d);
        }
        entry.updated_epoch = now_epoch;
        let out = entry.clone();
        self.persist(&map)?;
        Ok(Some(out))
    }

    /// Request a stop: sets `stop_pending` and keeps the run visible in
    /// `list` until termination is acknowledged (`acknowledge_stop`) or an
    /// operator explicitly confirms it stopped (`confirm_stop`).
    pub fn request_stop(&self, work_item: &str, now_epoch: f64) -> io::Result<Option<RunEntry>> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("run registry lock poisoned"))?;
        let mut updated = None;
        if let Some(entry) = map.get_mut(work_item) {
            entry.stop_requested = true;
            entry.stop_pending = true;
            if !entry.stale {
                entry.state = RunState::StopPending;
            }
            entry.updated_epoch = now_epoch;
            updated = Some(entry.clone());
        }
        if updated.is_some() {
            self.persist(&map)?;
        }
        Ok(updated)
    }

    /// Process acknowledged termination: only now does a stop-pending run
    /// leave the pending state (transitions to `stopped`).
    pub fn acknowledge_stop(
        &self,
        work_item: &str,
        now_epoch: f64,
    ) -> io::Result<Option<RunEntry>> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("run registry lock poisoned"))?;
        let mut updated = None;
        if let Some(entry) = map.get_mut(work_item) {
            entry.state = RunState::Stopped;
            entry.stop_pending = false;
            entry.stale = false;
            entry.updated_epoch = now_epoch;
            updated = Some(entry.clone());
        }
        if updated.is_some() {
            self.persist(&map)?;
        }
        Ok(updated)
    }

    /// Operator confirms a stale or stop-pending run is stopped: clears the
    /// entry and unblocks the work item immediately.
    pub fn confirm_stop(&self, work_item: &str) -> io::Result<bool> {
        let _lock = self.acquire_dir_lock();
        let mut map = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("run registry lock poisoned"))?;
        self.refresh_from_disk(&mut map);
        let removed = map.remove(work_item).is_some();
        if removed {
            self.persist(&map)?;
        }
        Ok(removed)
    }

    /// Normal run completion releases the work-item slot so a retry can
    /// claim it. Never releases a stale or stop-pending entry implicitly.
    pub fn release(&self, work_item: &str) -> io::Result<bool> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("run registry lock poisoned"))?;
        let keep = map
            .get(work_item)
            .is_some_and(|e| e.stale || e.stop_pending || e.state == RunState::Stale);
        if !keep {
            map.remove(work_item);
            self.persist(&map)?;
        }
        Ok(!keep)
    }

    pub fn get(&self, work_item: &str) -> Option<RunEntry> {
        self.inner
            .lock()
            .ok()
            .and_then(|m| m.get(work_item).cloned())
    }

    /// Every entry, including `stale` and `stop-pending` ones — operators
    /// must keep seeing unacknowledged runs.
    pub fn list(&self) -> Vec<RunEntry> {
        self.inner
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Reload from disk so cross-process writes are reflected, returning
    /// all entries.
    pub fn list_fresh(&self) -> Vec<RunEntry> {
        let mut map = match self.inner.lock() {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        self.refresh_from_disk(&mut map);
        map.values().cloned().collect()
    }

    /// Non-stopped entries.
    pub fn active(&self) -> Vec<RunEntry> {
        self.list()
            .into_iter()
            .filter(|e| e.state != RunState::Stopped)
            .collect()
    }

    pub fn home_path(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }
}

fn read_entries_from(path: &Path) -> BTreeMap<String, RunEntry> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RegistryFile>(&bytes).ok())
        .map(|f| f.entries)
        .unwrap_or_default()
}
