//! spiral-exec::custody — scoped Unix domain socket credential broker,
//! agent environment allowlisting, per-task tool permission enforcement
//! and no-follow worktree filesystem access (issue #697).
//!
//! The pieces fit together as follows:
//!
//! - [`CredentialVault`] (in `spiral-store`) holds member secrets sealed at
//!   rest. [`CustodyBroker`] claims a member's credentials for a task at
//!   dispatch and opens one `0600` Unix domain socket per task at a path
//!   unique to that task (derived from `sha256(task_id)`). The socket path
//!   is returned to the daemon on [`DispatchedCustody`] and is NEVER placed
//!   in the agent's environment.
//! - Every credential request over that socket re-checks, in order: the
//!   task record is still non-terminal and bound to this socket and member;
//!   the fleet member still exists with the same credential id (ownership
//!   not replaced); the member's subscription is still connected (health);
//!   the pilot config cache is readable (cached, never re-parsed on each
//!   claim); and the vault entry still holds non-cleared ciphertext for
//!   this task's claim. Only then is the token sent over the socket.
//! - Terminal transitions (`merged`, `closed`, `failed`, `parked`,
//!   `rolled back`), explicit cancellation, owner replacement and daemon
//!   restart recovery all tear down the socket file (joining the broker
//!   thread first), clear ciphertext from the vault and zero out the task
//!   record's authorization fields.
//! - Child process environments are filtered through an explicit allowlist
//!   ([`spiral_core::custody::agent_env`]) so secret-shaped variables and
//!   socket paths never leak to agents or their shell steps.
//! - [`open_worktree_file`], [`read_worktree_file`] and
//!   [`write_worktree_file`] enforce no-follow opens (`O_NOFOLLOW`),
//!   canonical parent containment inside the worktree and regular-file
//!   verification before and after opening.

use serde_json::{json, Value};
use spiral_core::assignment::AgentMember;
use spiral_core::custody::{
    agent_env, is_terminal_state, CustodyTaskRecord, TaskAuthorization, ToolPermissionManifest,
};
use spiral_core::state::ItemState;
use spiral_store::assignment_store::AssignmentStore;
use spiral_store::credentials::sha256;
use spiral_store::custody::{
    CredentialVault, CustodyError as StoreCustodyError, CustodyTaskStore, PilotConfigCache,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// Maximum bytes read for one broker request line.
const MAX_REQUEST_BYTES: u64 = 8 * 1024;
/// Broker client socket read/write timeout.
const STREAM_TIMEOUT: Duration = Duration::from_secs(2);
/// Idle poll interval when the non-blocking listener has no connection.
const IDLE_POLL: Duration = Duration::from_millis(2);

/// Why a broker, dispatch, environment or task lifecycle operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustodyError {
    /// Backing vault or task store refused the operation.
    Store(StoreCustodyError),
    /// A filesystem or socket I/O error.
    Io(String),
    /// Ownership, health, permission or task state check denied the action.
    Denied(String),
    /// The named task has no custody record.
    TaskNotFound(String),
}

impl std::fmt::Display for CustodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CustodyError::Store(e) => write!(f, "custody store: {e}"),
            CustodyError::Io(msg) => write!(f, "custody I/O: {msg}"),
            CustodyError::Denied(why) => write!(f, "denied: {why}"),
            CustodyError::TaskNotFound(id) => write!(f, "no custody record for task '{id}'"),
        }
    }
}

impl std::error::Error for CustodyError {}

impl From<StoreCustodyError> for CustodyError {
    fn from(e: StoreCustodyError) -> Self {
        CustodyError::Store(e)
    }
}

impl From<io::Error> for CustodyError {
    fn from(e: io::Error) -> Self {
        CustodyError::Io(e.to_string())
    }
}

/// Resolves a fleet member's current live state by member id. Returning
/// `None` means the member is no longer in the fleet (removed/replaced).
pub type MemberLookup = Arc<dyn Fn(&str) -> Option<AgentMember> + Send + Sync>;

/// What `dispatch_task` hands back to the daemon (never to the child via env).
#[derive(Debug, Clone)]
pub struct DispatchedCustody {
    pub task_id: String,
    pub member_id: String,
    pub socket_path: PathBuf,
    pub manifest: ToolPermissionManifest,
}

struct SocketWorker {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Drop for SocketWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the non-blocking accept loop immediately, then join it so
        // the socket file is unlinked only after the listener is closed.
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone)]
struct Binding {
    task_id: String,
    member_id: String,
    credential_id: String,
    socket_path: String,
}

fn lock_map<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn set_dir_0700(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// The scoped credential broker and per-task custody lifecycle manager.
pub struct CustodyBroker {
    vault: Arc<CredentialVault>,
    tasks: Arc<CustodyTaskStore>,
    socket_root: PathBuf,
    lookup: MemberLookup,
    config_cache: Arc<Mutex<Option<Arc<PilotConfigCache>>>>,
    sockets: Arc<Mutex<BTreeMap<String, SocketWorker>>>,
}

impl CustodyBroker {
    /// Build a broker whose ownership and connection-health checks read
    /// live from the assignment rotation store (`RotationState`).
    pub fn new(
        vault: Arc<CredentialVault>,
        store_dir: &Path,
        socket_root: &Path,
        assignment: Arc<AssignmentStore>,
    ) -> Result<Self, CustodyError> {
        let lookup: MemberLookup = Arc::new(move |member_id: &str| {
            let state = assignment.state().ok()?;
            state
                .members
                .iter()
                .find(|m| m.agent_id == member_id)
                .cloned()
        });
        Self::with_lookup(vault, store_dir, socket_root, lookup)
    }

    /// Build a broker with a custom live member lookup (for embedded
    /// callers and tests that drive member state directly).
    pub fn with_lookup(
        vault: Arc<CredentialVault>,
        store_dir: &Path,
        socket_root: &Path,
        lookup: MemberLookup,
    ) -> Result<Self, CustodyError> {
        set_dir_0700(socket_root)?;
        let tasks = Arc::new(CustodyTaskStore::open(store_dir)?);
        Ok(Self {
            vault,
            tasks,
            socket_root: socket_root.to_path_buf(),
            lookup,
            config_cache: Arc::new(Mutex::new(None)),
            sockets: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    /// Attach the cached pilot config used on every credential release.
    pub fn set_config_cache(&self, cache: Arc<PilotConfigCache>) {
        *lock_map(&self.config_cache) = Some(cache);
    }

    pub fn vault(&self) -> &Arc<CredentialVault> {
        &self.vault
    }

    pub fn tasks(&self) -> &Arc<CustodyTaskStore> {
        &self.tasks
    }

    /// Deterministic unique socket path for a task (short name so macOS's
    /// 104-byte `sun_path` limit is respected under typical temp dirs).
    pub fn socket_path_for(&self, task_id: &str) -> PathBuf {
        let digest = sha256(task_id.as_bytes());
        self.socket_root
            .join(format!("t-{}.sock", &to_hex(&digest[..8])))
    }

    /// Seal and store a fleet member's subscription secret in the vault.
    pub fn store_member_credential(
        &self,
        member_id: &str,
        credential_id: &str,
        secret: &str,
    ) -> Result<(), CustodyError> {
        self.vault
            .store_credential(member_id, credential_id, secret)?;
        Ok(())
    }

    /// Dispatch a task onto a fleet member: verifies the member is present
    /// and connected, claims its credentials under skip-locked row locking,
    /// creates the task's unique Unix domain socket and records the task's
    /// authorization fields and tool permission manifest.
    pub fn dispatch_task(
        &self,
        task_id: &str,
        member_id: &str,
        manifest: ToolPermissionManifest,
    ) -> Result<DispatchedCustody, CustodyError> {
        if task_id.trim().is_empty() || member_id.trim().is_empty() {
            return Err(CustodyError::Denied(
                "task_id and member_id must be non-empty".into(),
            ));
        }
        let member = (self.lookup)(member_id).ok_or_else(|| {
            CustodyError::Denied(format!("fleet member '{member_id}' is not active"))
        })?;
        if !member.subscription_connected {
            return Err(CustodyError::Denied(format!(
                "fleet member '{member_id}' subscription is not connected"
            )));
        }

        // Row-locked exclusive claim (skip-locked on contention): two tasks
        // can never both hold the sole claim on this member's credentials.
        let secret = self.vault.claim(member_id, task_id)?;
        drop(secret);

        // Replace any stale in-process worker for the same task id first.
        self.teardown_socket(task_id, None);
        let socket_path = self.socket_path_for(task_id);
        if socket_path.as_os_str().len() > 100 {
            self.vault.release_task(task_id)?;
            return Err(CustodyError::Io(format!(
                "socket path exceeds Unix sun_path budget: {}",
                socket_path.display()
            )));
        }
        let _ = fs::remove_file(&socket_path);
        let listener = match UnixListener::bind(&socket_path) {
            Ok(l) => l,
            Err(e) => {
                self.vault.release_task(task_id)?;
                return Err(CustodyError::Io(format!(
                    "bind {}: {e}",
                    socket_path.display()
                )));
            }
        };
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let socket_path_str = socket_path.to_string_lossy().into_owned();
        let auth = TaskAuthorization {
            credential_id: member.credential.clone(),
            vault_key: member_id.to_string(),
            socket_path: socket_path_str.clone(),
            lease_id: None,
        };
        let record = CustodyTaskRecord::new(
            task_id,
            member_id,
            ItemState::Building,
            auth,
            manifest.clone(),
        );
        if let Err(e) = self.tasks.put_task(&record) {
            let _ = fs::remove_file(&socket_path);
            let _ = self.vault.release_task(task_id);
            return Err(e.into());
        }

        let binding = Binding {
            task_id: task_id.to_string(),
            member_id: member_id.to_string(),
            credential_id: member.credential,
            socket_path: socket_path_str,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let vault = Arc::clone(&self.vault);
        let tasks = Arc::clone(&self.tasks);
        let lookup = Arc::clone(&self.lookup);
        let config_cache = Arc::clone(&self.config_cache);
        let handle = match std::thread::Builder::new()
            .name(format!("custody-broker-{task_id}"))
            .spawn(move || {
                run_socket_loop(
                    listener,
                    worker_stop,
                    vault,
                    tasks,
                    lookup,
                    config_cache,
                    binding,
                );
            }) {
            Ok(h) => h,
            Err(e) => {
                let _ = fs::remove_file(&socket_path);
                let _ = self.vault.release_task(task_id);
                let _ = self
                    .tasks
                    .mark_failed(task_id, Some("broker thread spawn failed".into()));
                return Err(CustodyError::Io(format!("spawn broker thread: {e}")));
            }
        };

        let mut workers = lock_map(&self.sockets);
        workers.insert(
            task_id.to_string(),
            SocketWorker {
                path: socket_path.clone(),
                stop,
                join: Some(handle),
            },
        );
        Ok(DispatchedCustody {
            task_id: task_id.to_string(),
            member_id: member_id.to_string(),
            socket_path,
            manifest,
        })
    }

    /// Transition a task to `next`. On any terminal state (`merged`,
    /// `closed`, `failed`, `parked`, `rolled back`) the socket is torn
    /// down first, ciphertext is cleared from the task's vault entry and
    /// the task record's authorization fields are zeroed out.
    pub fn transition_task(
        &self,
        task_id: &str,
        next: ItemState,
    ) -> Result<CustodyTaskRecord, CustodyError> {
        if is_terminal_state(next) {
            let existing = self
                .tasks
                .get_task(task_id)?
                .ok_or_else(|| CustodyError::TaskNotFound(task_id.to_string()))?;
            let fallback = existing
                .authorization
                .as_ref()
                .map(|a| a.socket_path.clone());
            self.teardown_socket(task_id, fallback);
            self.vault.release_task(task_id)?;
            if let Some(auth) = &existing.authorization {
                match self.vault.release(&auth.vault_key, task_id) {
                    Ok(())
                    | Err(StoreCustodyError::NotFound(_))
                    | Err(StoreCustodyError::ClaimMismatch) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            return self.tasks.transition(task_id, next).map_err(Into::into);
        }
        self.tasks.transition(task_id, next).map_err(Into::into)
    }

    /// Cancel a task mid-run (or during crash recovery): tears down its
    /// socket unconditionally (even when no worker is registered), clears
    /// vault ciphertext, transitions to `failed` and clears authorization
    /// fields. Idempotent on missing or already-terminal records.
    pub fn cancel_task(&self, task_id: &str, reason: &str) -> Result<(), CustodyError> {
        let existing = self.tasks.get_task(task_id)?;
        let fallback = existing
            .as_ref()
            .and_then(|r| r.authorization.as_ref())
            .map(|a| a.socket_path.clone());
        self.teardown_socket(task_id, fallback);
        self.vault.release_task(task_id)?;
        if let Some(auth) = existing.and_then(|r| r.authorization) {
            match self.vault.release(&auth.vault_key, task_id) {
                Ok(())
                | Err(StoreCustodyError::NotFound(_))
                | Err(StoreCustodyError::ClaimMismatch) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.tasks.mark_failed(task_id, Some(reason.to_string()))?;
        Ok(())
    }

    /// Handle a fleet member replacement or deprovisioning: every in-flight
    /// task bound to `member_id` is transitioned to `failed`, its
    /// authorization fields and member binding cleared, its socket torn
    /// down, and the member's ciphertext cleared from the vault (and marked
    /// invalidated). Returns the invalidated task ids.
    pub fn invalidate_member(
        &self,
        member_id: &str,
        reason: &str,
    ) -> Result<Vec<String>, CustodyError> {
        let bound = self.tasks.in_flight_for_member(member_id)?;
        for rec in &bound {
            let fallback = rec.authorization.as_ref().map(|a| a.socket_path.clone());
            self.teardown_socket(&rec.task_id, fallback);
            self.vault.release_task(&rec.task_id)?;
            self.tasks
                .mark_failed(&rec.task_id, Some(reason.to_string()))?;
        }
        match self.vault.invalidate(member_id) {
            Ok(()) | Err(StoreCustodyError::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(bound.into_iter().map(|r| r.task_id).collect())
    }

    /// Alias for owner replacement (`member_id` was replaced/deprovisioned).
    pub fn on_owner_replaced(&self, member_id: &str) -> Result<Vec<String>, CustodyError> {
        self.invalidate_member(
            member_id,
            &format!("fleet member '{member_id}' replaced or deprovisioned"),
        )
    }

    /// Crash-recovery cleanup run at daemon startup: removes any socket
    /// files left behind by previous daemon runs, cancels non-terminal
    /// task records that have no live broker thread in this process, and
    /// clears their vault ciphertext and authorization fields.
    pub fn recover_after_restart(&self) -> Result<Vec<PathBuf>, CustodyError> {
        let live_tasks: BTreeSet<String> = lock_map(&self.sockets).keys().cloned().collect();
        let mut removed = Vec::new();

        for rec in self.tasks.all_tasks()? {
            if !rec.is_terminal() && !live_tasks.contains(&rec.task_id) {
                let path = rec
                    .authorization
                    .as_ref()
                    .map(|a| PathBuf::from(&a.socket_path));
                let fallback = rec.authorization.as_ref().map(|a| a.socket_path.clone());
                self.teardown_socket(&rec.task_id, fallback);
                if let Some(p) = path {
                    if !p.exists() {
                        removed.push(p);
                    }
                }
                self.vault.release_task(&rec.task_id)?;
                if let Some(auth) = &rec.authorization {
                    match self.vault.release(&auth.vault_key, &rec.task_id) {
                        Ok(())
                        | Err(StoreCustodyError::NotFound(_))
                        | Err(StoreCustodyError::ClaimMismatch) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                self.tasks.mark_failed(
                    &rec.task_id,
                    Some("daemon restart recovery: orphaned in-flight task cancelled".into()),
                )?;
            }
        }

        // Sweep any remaining `.sock` files under socket_root that do not
        // belong to a live broker thread owned by this manager.
        let live_paths: BTreeSet<PathBuf> = lock_map(&self.sockets)
            .values()
            .map(|w| w.path.clone())
            .collect();
        match fs::read_dir(&self.socket_root) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let is_sock = path.extension().and_then(|s| s.to_str()) == Some("sock");
                    if is_sock && !live_paths.contains(&path) && fs::remove_file(&path).is_ok() {
                        removed.push(path);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(CustodyError::Io(format!("scan socket dir: {e}"))),
        }
        Ok(removed)
    }

    fn teardown_socket(&self, task_id: &str, fallback: Option<String>) {
        let worker = lock_map(&self.sockets).remove(task_id);
        drop(worker); // Drop joins the thread and removes its socket file.
        let default_path = self.socket_path_for(task_id);
        let _ = fs::remove_file(&default_path);
        if let Some(p) = fallback {
            let _ = fs::remove_file(p);
        }
    }
}

impl Drop for CustodyBroker {
    fn drop(&mut self) {
        let drained: BTreeMap<String, SocketWorker> = std::mem::take(&mut *lock_map(&self.sockets));
        let workers: Vec<SocketWorker> = drained.into_values().collect();
        for worker in workers {
            drop(worker);
        }
    }
}

fn run_socket_loop(
    listener: UnixListener,
    stop: Arc<AtomicBool>,
    vault: Arc<CredentialVault>,
    tasks: Arc<CustodyTaskStore>,
    lookup: MemberLookup,
    config_cache: Arc<Mutex<Option<Arc<PilotConfigCache>>>>,
    binding: Binding,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(STREAM_TIMEOUT));
                let _ = stream.set_write_timeout(Some(STREAM_TIMEOUT));
                let response = match read_request(&stream) {
                    Ok(req) => {
                        handle_request(&req, &vault, &tasks, &lookup, &config_cache, &binding)
                    }
                    Err(err) => json!({"ok": false, "error": format!("bad request: {err}")}),
                };
                let mut line = response.to_string();
                line.push('\n');
                let _ = stream.write_all(line.as_bytes());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(IDLE_POLL);
            }
            Err(_) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(IDLE_POLL);
            }
        }
    }
}

fn read_request(stream: &UnixStream) -> Result<Value, String> {
    let mut reader = BufReader::new(stream).take(MAX_REQUEST_BYTES);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read failed: {e}"))?;
    if line.trim().is_empty() {
        return Err("empty request".into());
    }
    serde_json::from_str::<Value>(line.trim()).map_err(|e| format!("invalid json: {e}"))
}

fn handle_request(
    req: &Value,
    vault: &CredentialVault,
    tasks: &CustodyTaskStore,
    lookup: &MemberLookup,
    config_cache: &Mutex<Option<Arc<PilotConfigCache>>>,
    binding: &Binding,
) -> Value {
    let op = req
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("credential");
    if op != "credential" && op != "claim" {
        return json!({"ok": false, "error": "unsupported operation"});
    }
    if let Some(requested_task) = req.get("task_id").and_then(Value::as_str) {
        if requested_task != binding.task_id {
            return json!({"ok": false, "error": "task_id does not match socket binding"});
        }
    }
    match release_for_binding(vault, tasks, lookup, config_cache, binding) {
        Ok(secret) => json!({
            "ok": true,
            "credential": secret,
            "member_id": binding.member_id,
        }),
        Err(reason) => json!({"ok": false, "error": reason}),
    }
}

/// Re-verify task authorization, config cache, ownership, connection
/// health and vault claim at one credential release point.
fn release_for_binding(
    vault: &CredentialVault,
    tasks: &CustodyTaskStore,
    lookup: &MemberLookup,
    config_cache: &Mutex<Option<Arc<PilotConfigCache>>>,
    binding: &Binding,
) -> Result<String, String> {
    // 1. Task is still in-flight, still bound to this member, and its
    //    authorization record still points at this exact socket.
    let record = tasks
        .get_task(&binding.task_id)
        .map_err(|_| "custody task record unreadable".to_string())?
        .ok_or_else(|| "custody task no longer exists".to_string())?;
    if is_terminal_state(record.state) {
        return Err("task is in a terminal state".into());
    }
    if record.assigned_member_id.as_deref() != Some(binding.member_id.as_str()) {
        return Err("task is no longer bound to this fleet member".into());
    }
    match &record.authorization {
        Some(auth)
            if auth.socket_path == binding.socket_path
                && auth.credential_id == binding.credential_id => {}
        _ => return Err("task authorization fields no longer match socket".into()),
    }

    // 2. Cached pilot config (parsed at most once per mtime change).
    if let Some(cache) = lock_map(config_cache).clone() {
        cache
            .env_for_claim()
            .map_err(|_| "pilot configuration unavailable".to_string())?;
    }

    // 3. Ownership re-check: member still present and credential unchanged.
    let member = lookup(&binding.member_id)
        .ok_or_else(|| "fleet member no longer exists (replaced or removed)".to_string())?;
    if member.credential != binding.credential_id {
        return Err("fleet member credential ownership changed".into());
    }

    // 4. Connection health re-check.
    if !member.subscription_connected {
        return Err("fleet member subscription is disconnected".into());
    }

    // 5. Vault release: ciphertext must still be present and claimed by
    //    this task (idempotent for the owning task, never for a rival).
    vault
        .claim(&binding.member_id, &binding.task_id)
        .map_err(|e| format!("vault claim refused: {e}"))
}

/// Request a credential from a task's broker socket, returning the full
/// parsed JSON response (so callers/tests can inspect `ok` and `error`).
pub fn request_credential_raw(
    socket_path: &Path,
    task_id: Option<&str>,
) -> Result<Value, CustodyError> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| CustodyError::Io(format!("connect {}: {e}", socket_path.display())))?;
    stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
    stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
    let req = match task_id {
        Some(id) => json!({"op": "credential", "task_id": id}),
        None => json!({"op": "credential"}),
    };
    let mut line = req.to_string();
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    let mut reader = BufReader::new(&stream).take(MAX_REQUEST_BYTES);
    let mut response = String::new();
    reader.read_line(&mut response)?;
    serde_json::from_str(response.trim())
        .map_err(|e| CustodyError::Io(format!("parse broker response: {e}")))
}

/// Request a credential from a task's broker socket. Returns `Ok(secret)`
/// when the broker authorizes the release and `Err(CustodyError::Denied)`
/// when the broker refuses (e.g. member deprovisioned, disconnected,
/// replaced, or task terminal).
pub fn request_credential(
    socket_path: &Path,
    task_id: Option<&str>,
) -> Result<String, CustodyError> {
    let response = request_credential_raw(socket_path, task_id)?;
    if response.get("ok").and_then(Value::as_bool) == Some(true) {
        if let Some(secret) = response.get("credential").and_then(Value::as_str) {
            return Ok(secret.to_string());
        }
        return Err(CustodyError::Io(
            "broker response omitted credential".into(),
        ));
    }
    let reason = response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("credential release refused")
        .to_string();
    Err(CustodyError::Denied(reason))
}

// ---------------------------------------------------- environment

/// Apply the explicit environment allowlist to a child `Command` before
/// dispatch (issue #697): inherited daemon variables are reduced to
/// non-secret basics, explicitly set `cmd.env(...)` values (such as
/// `SPIRAL_RUN_ID`, git author identity) pass only when allowlisted, and
/// explicit `env_remove` calls are respected. No credential socket path or
/// secret ever reaches the child or the shell steps it spawns.
pub fn scrub_command_env(cmd: &mut Command) {
    let mut explicit = Vec::new();
    let mut removed = Vec::new();
    for (key, value) in cmd.get_envs() {
        let name = key.to_string_lossy().into_owned();
        match value {
            Some(v) => explicit.push((name, v.to_string_lossy().into_owned())),
            None => removed.push(name),
        }
    }
    let mut env = agent_env(std::env::vars(), explicit);
    env.retain(|(name, _)| !removed.iter().any(|r| r == name));
    cmd.env_clear().envs(env);
}

/// Build a pre-dispatch agent command scoped by `manifest` and the
/// environment allowlist. Refuses to build a command for a tool the
/// manifest does not permit.
pub fn prepare_scoped_command(
    program: &str,
    args: &[&str],
    worktree: &Path,
    manifest: &ToolPermissionManifest,
) -> Result<Command, CustodyError> {
    if !manifest.is_tool_allowed(program) {
        return Err(CustodyError::Denied(format!(
            "tool '{program}' is not permitted by the task manifest"
        )));
    }
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(worktree);
    let env = manifest.filter_env(agent_env(std::env::vars(), Vec::new()));
    cmd.env_clear().envs(env);
    Ok(cmd)
}

// ------------------------------------------- filesystem isolation

/// Platform `O_NOFOLLOW` without introducing a new dependency crate
/// (ADR-0001 D13 keeps `spiral-exec` third-party free beyond serde/toml).
fn o_nofollow_flag() -> i32 {
    #[cfg(target_os = "macos")]
    {
        0x0100
    }
    #[cfg(target_os = "linux")]
    {
        0o400000
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

/// Resolve `rel_path` against `worktree`, refusing absolute paths, `..`
/// traversal, symlink targets and any intermediate symlink directory that
/// resolves outside the worktree boundary. Returns the verified absolute
/// target path (whose final component may not exist yet).
pub fn resolve_worktree_path(worktree: &Path, rel_path: &Path) -> io::Result<PathBuf> {
    if rel_path.as_os_str().is_empty() || rel_path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree-relative path must be non-empty and relative",
        ));
    }
    for comp in rel_path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path escapes the worktree boundary",
                ));
            }
            _ => {}
        }
    }

    let root = fs::canonicalize(worktree)?;
    if !fs::metadata(&root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree is not a directory",
        ));
    }

    let joined = root.join(rel_path);
    let file_name = joined
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let parent = joined.parent().unwrap_or(&root);
    let parent_canon = fs::canonicalize(parent).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "worktree parent {} cannot be resolved: {e}",
                parent.display()
            ),
        )
    })?;
    if !parent_canon.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path resolves outside the worktree boundary",
        ));
    }
    Ok(parent_canon.join(file_name))
}

/// Open a worktree file with open-with-no-follow semantics and regular-file
/// verification before and after opening (issue #697). Symlink targets,
/// non-regular files and out-of-worktree escapes are always refused.
pub fn open_worktree_file(
    worktree: &Path,
    rel_path: &Path,
    write: bool,
    create: bool,
) -> io::Result<File> {
    let target = resolve_worktree_path(worktree, rel_path)?;
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to open a symlink inside the worktree",
                ));
            }
            if !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "worktree path is not a regular file",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !write || !create {
                return Err(e);
            }
        }
        Err(e) => return Err(e),
    }

    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .create(write && create)
        .truncate(false)
        .custom_flags(o_nofollow_flag())
        .open(&target)?;

    // Verify on the opened descriptor itself: regular file, and no swap.
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "opened descriptor is not a regular file",
        ));
    }
    Ok(file)
}

/// Read a regular file inside `worktree` without following symlinks.
pub fn read_worktree_file(worktree: &Path, rel_path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_worktree_file(worktree, rel_path, false, false)?;
    let mut out = Vec::new();
    file.read_to_end(&mut out)?;
    Ok(out)
}

/// Write (create or replace contents of) a regular file inside `worktree`
/// without following symlinks. A symlink pointing outside the worktree is
/// rejected and its target is never touched.
pub fn write_worktree_file(worktree: &Path, rel_path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = open_worktree_file(worktree, rel_path, true, true)?;
    file.set_len(0)?;
    file.write_all(contents)?;
    file.flush()?;
    Ok(())
}
