//! spiral-exec::rotation — scoped credential rotation for agent runner
//! tokens (issue #114). The runner's tool credentials were issued once
//! and lived for the whole run: a compromised or finished-but-still-
//! valid token could be replayed at any time. This module gives every
//! run a short-lived, scope-bound token instead — issued at run start,
//! renewed at 60% of its TTL before it can expire, delivered through an
//! atomic file write the runner process can never read half-finished,
//! and accepted only while the run's execution state still matches.
//!
//! The contracts, each one a regression test in `tests/rotation_tests.rs`:
//!
//! - a token lives five minutes ([`TOKEN_TTL_SECONDS`]) and is bound to
//!   the runner and the task assignment ([`ScopedToken`]) — past the
//!   TTL it is rejected, whatever carried it;
//! - delivery is atomic — create-temp plus rename in the same
//!   directory ([`write_token_atomic`]); an interruption leaves a
//!   leftover temp file at worst, never a partial token at the target;
//! - renewal fires at 60% of the TTL ([`RENEWAL_FRACTION`]) — three
//!   minutes for a five-minute token — so the old token is still valid
//!   when the new one lands (no expiry race), through the run loop's
//!   checkpoints ([`RotationTicket::renew_if_due`]) and the background
//!   scheduler thread ([`RotationTicket::start_renewal`]);
//! - a 401 from the tool endpoint retries once with the most recently
//!   renewed token ([`RotationTicket::with_401_retry`]) before failing;
//! - every token HTTP client refuses redirects — a `30x` response is a
//!   typed rejection, never followed
//!   ([`parse_authority_response`]), so the credential cannot travel
//!   to a destination the request never asked for;
//! - the task reservation is spent only on a confirmed delivery
//!   ([`RotationTicket::acquire`]): the run goes active after the
//!   receipt, and an unconfirmed one releases the reservation (the
//!   runner requeues the job instead of orphaning a reserved task);
//! - acceptance checks the execution state first
//!   ([`ScopedToken::accept`]) — tokens bound to cancelled or finished
//!   tasks are stale, rejected;
//! - the credential bind-mounts must be read-only ([`verify_mounts`]):
//!   the startup check refuses a run whose mount list carries anything
//!   writable, before any token exists;
//! - initial issuance retries with exponential backoff up to a bounded
//!   attempt count and halts immediately on a 403 — a permanent
//!   rejection never retries ([`issue_with_backoff`]).
//!
//! External effects sit behind [`TokenAuthority`] (ADR-0001 D2): the
//! shipped [`HttpAuthority`] speaks plain HTTP/1.1 to a local token
//! endpoint; the tests' fakes script responses — no test touches the
//! network. The clock and every wait are parameters, so the whole
//! lifecycle is deterministic under tests.

use serde_json::Value;
use spiral_store::credentials::sha256;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The token's time to live, in seconds (issue #114): five minutes.
pub const TOKEN_TTL_SECONDS: f64 = 300.0;

/// Renewal fires at this fraction of the TTL (issue #114): `0.6` —
/// three minutes for a five-minute token — so the old token is still
/// 40% alive when the new one is requested, delivered and accepted.
pub const RENEWAL_FRACTION: f64 = 0.6;

/// The receipt wait's default (issue #114): thirty seconds. A runner
/// environment that has not confirmed the token by then never will
/// before the reservation is released.
pub const DEFAULT_RECEIPT_TIMEOUT_SECONDS: f64 = 30.0;

/// The receipt wait's poll spacing, in seconds. Real time only reaches
/// this when the receipt genuinely waits — the in-process runner
/// confirms inline and never sleeps.
pub const RECEIPT_POLL_SECONDS: f64 = 0.05;

/// The initial issuance's default attempt bound (issue #114): four —
/// one try and three bounded retries. More than that and the authority
/// is down, not deciding.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 4;

/// The backoff base, in seconds: retries wait `base * 2^n` (2, 4, 8).
pub const DEFAULT_BACKOFF_BASE_SECONDS: f64 = 2.0;

/// The refresh window's own budget, in seconds (issue #114, the
/// additional pitfalls, pitfall 3): thirty. Every issuance and renewal
/// starts with this whole window — retries stop when *their own*
/// refresh window is spent, never because the task has run long.
pub const DEFAULT_REFRESH_BUDGET_SECONDS: f64 = 30.0;

/// The background scheduler's tick, in seconds: how often the renewal
/// thread re-checks its due point (and its stop flag) between renewals.
pub const RENEWAL_TICK_SECONDS: f64 = 0.25;

// ---------------------------------------------------------------- scope

/// A run's execution state, as the token acceptance reads it (issue
/// #114, pitfall 6): tokens bound to a cancelled or finished task are
/// stale and rejected — only a pending or active run may hold one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionState {
    /// Queued but not yet active: the receipt handshake is in flight.
    Pending,
    /// The run is live and working.
    Active,
    /// The run was cancelled — every token bound to it is stale.
    Cancelled,
    /// The run is over — every token bound to it is stale.
    Finished,
}

impl ExecutionState {
    /// The state's name, as the refusal texts show it.
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecutionState::Pending => "pending",
            ExecutionState::Active => "active",
            ExecutionState::Cancelled => "cancelled",
            ExecutionState::Finished => "finished",
        }
    }
}

/// The token's scope (issue #114): the specific runner and the task
/// assignment the token was issued for. A token accepted by anything
/// else is a scope break.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskScope {
    /// The runner identifier the token was issued to.
    pub runner: String,
    /// The task assignment identifier the token was issued for (the
    /// queued job's delivery id — the run's audit trail to its event).
    pub task: String,
}

impl TaskScope {
    /// The scope for one runner and task assignment.
    pub fn new(runner: &str, task: &str) -> TaskScope {
        TaskScope {
            runner: runner.to_string(),
            task: task.to_string(),
        }
    }
}

// ---------------------------------------------------------------- token

/// An issued token (issue #114): the secret plus everything the scope
/// and expiry checks read. Time is stamped by the caller's clock — the
/// same injected epoch the run's spans carry. The debug shape is
/// hand-written below — the secret never prints.
pub struct ScopedToken {
    token: String,
    scope: TaskScope,
    /// The authorization names the grant declared (issue #114, the
    /// additional pitfalls, pitfall 6): the ceiling any renewal of this
    /// token must stay within.
    grant_scopes: Vec<String>,
    issued: f64,
    expires: f64,
}

impl ScopedToken {
    /// Stamp an issued secret into a scoped token: valid from `issued`
    /// until `expires` (epoch seconds), bound to `runner`/`task`, no
    /// declared authorization names.
    pub fn new(token: &str, runner: &str, task: &str, issued: f64, expires: f64) -> ScopedToken {
        ScopedToken::granted(token, runner, task, issued, expires, Vec::new())
    }

    /// Stamp an issued secret carrying the grant's authorization names.
    /// The names become the token's ceiling: a renewal granting a name
    /// beyond them is refused before anything is delivered.
    pub fn granted(
        token: &str,
        runner: &str,
        task: &str,
        issued: f64,
        expires: f64,
        grant_scopes: Vec<String>,
    ) -> ScopedToken {
        ScopedToken {
            token: token.to_string(),
            scope: TaskScope::new(runner, task),
            grant_scopes,
            issued,
            expires,
        }
    }

    /// The released token: no secret, no lifetime. What a ticket resets
    /// to once the run is over — nothing long-lived left in memory.
    pub fn released() -> ScopedToken {
        ScopedToken {
            token: String::new(),
            scope: TaskScope::new("", ""),
            grant_scopes: Vec::new(),
            issued: 0.0,
            expires: 0.0,
        }
    }

    /// The secret text. Never logged, never echoed — the delivery
    /// writes it straight to the temp file and the receipt carries the
    /// digest instead.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The scope the token is bound to.
    pub fn scope(&self) -> &TaskScope {
        &self.scope
    }

    /// The authorization names the grant declared (issue #114, the
    /// additional pitfalls): the ceiling every renewal stays within.
    pub fn grant_scopes(&self) -> &[String] {
        &self.grant_scopes
    }

    /// The issue epoch.
    pub fn issued(&self) -> f64 {
        self.issued
    }

    /// The expiry epoch — the issue epoch plus the lifetime the
    /// authority granted.
    pub fn expires(&self) -> f64 {
        self.expires
    }

    /// The seconds left before the token expires, at `now`.
    pub fn ttl_left(&self, now: f64) -> f64 {
        (self.expires - now).max(0.0)
    }

    /// Whether the token is still alive at `now`: strictly before its
    /// expiry — an expired token is rejected, whatever carried it.
    pub fn valid_at(&self, now: f64) -> bool {
        now < self.expires
    }

    /// Whether the token is bound to this runner and task assignment.
    pub fn matches(&self, runner: &str, task: &str) -> bool {
        self.scope.runner == runner && self.scope.task == task
    }

    /// Accept the token for a tool call (issue #114, pitfall 6): the
    /// execution state is checked first — a token reaching a cancelled
    /// or finished task is stale whatever its clock or scope says —
    /// then the expiry, then the scope.
    pub fn accept(
        &self,
        runner: &str,
        task: &str,
        state: ExecutionState,
        now: f64,
    ) -> Result<(), RotationFail> {
        if matches!(state, ExecutionState::Cancelled | ExecutionState::Finished) {
            return Err(RotationFail::Execution(state));
        }
        if !self.valid_at(now) {
            return Err(RotationFail::Expired);
        }
        if !self.matches(runner, task) {
            return Err(RotationFail::Scope {
                bound: format!("{}/{}", self.scope.runner, self.scope.task),
                want: format!("{runner}/{task}"),
            });
        }
        Ok(())
    }

    /// The token's digest, hex — what the receipt carries instead of
    /// the secret itself.
    pub fn digest(&self) -> String {
        digest_of(&self.token)
    }
}

/// The digest of a secret's raw text, hex.
pub fn digest_of(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The debug shape of a token: the secret never prints — a `{:?}` of a
/// token in a panic or a verbose log line is the leak the additional
/// pitfall 5 closes. The digest is shown instead, enough to correlate
/// a token across logs without revealing it.
impl std::fmt::Debug for ScopedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = if self.token.is_empty() {
            "<empty>".to_string()
        } else {
            format!(
                "sha256:{}…",
                digest_of(&self.token).chars().take(16).collect::<String>()
            )
        };
        f.debug_struct("ScopedToken")
            .field("token", &shown)
            .field("scope", &self.scope)
            .field("grant_scopes", &self.grant_scopes)
            .field("issued", &self.issued)
            .field("expires", &self.expires)
            .finish()
    }
}

// ------------------------------------------------------------ authority

/// An issuance result: the secret plus, when the authority grants one,
/// a lifetime different from the runner's configured TTL.
#[derive(Clone, PartialEq)]
pub struct Issued {
    /// The secret text.
    pub token: String,
    /// The granted lifetime, in seconds — `None` reads the configured
    /// TTL. A shorter grant wins: the runner never holds a token past
    /// what the authority allowed.
    pub expires_in_seconds: Option<f64>,
    /// The authorization names the grant declares (issue #114, the
    /// additional pitfalls): what the token may do, e.g. `tools:read`.
    /// A renewal may never declare more than the token it replaces —
    /// the runner refuses an escalated grant before it lands.
    pub scopes: Vec<String>,
}

/// The debug shape of an issuance: the secret never prints — a `{:?}`
/// of a grant in a panic or a verbose log is the leak the additional
/// pitfall 5 closes.
impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("token", &"<redacted>")
            .field("expires_in_seconds", &self.expires_in_seconds)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Why the token authority refused an issuance (issue #114). A 401
/// retries with a renewed token; the 403 never retries. The endpoint's
/// own refusal words — a suspended installation, an IP allow-list
/// block, an uninstalled app, a permission or quota refusal — ride the
/// bounded `detail` field (issue #256): diagnostics, never swallowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityError {
    /// `401` — the presented credential was refused. Retriable.
    Unauthorized {
        /// The refusal body's bounded opening, control-free.
        detail: Option<String>,
    },
    /// `403` — permanently refused. The issuance halts immediately,
    /// without retries (issue #114, pitfall 9).
    Forbidden {
        /// The refusal body's bounded opening, control-free.
        detail: Option<String>,
    },
    /// A redirect status answered a token request. Refused, never
    /// followed — the credential must not travel to an unasked
    /// destination (issue #114, pitfall 4).
    Redirected(u16),
    /// Anything else the endpoint said: the status the response gave
    /// (`0` = no response came back at all) and, when it carried one,
    /// the answer's bounded opening (issue #256).
    Down { status: u16, detail: Option<String> },
    /// The response could not be read as one token grant.
    Malformed(String),
}

impl AuthorityError {
    /// The refusal's one-line reason.
    pub fn reason(&self) -> String {
        let base = match self {
            AuthorityError::Unauthorized { .. } => "the token authority answered 401".to_string(),
            AuthorityError::Forbidden { .. } => {
                "the token authority answered 403 — permanently refused".to_string()
            }
            AuthorityError::Redirected(code) => format!(
                "the token authority answered a redirect ({code}) — rejected, never followed"
            ),
            AuthorityError::Down { status: 0, .. } => {
                "the token endpoint did not answer".to_string()
            }
            AuthorityError::Down { status, .. } => {
                format!("the token authority is down (HTTP {status})")
            }
            AuthorityError::Malformed(what) => {
                format!("the token authority's response is malformed: {what}")
            }
        };
        // The endpoint's own words (issue #256): the bounded refusal
        // detail rides the reason — the operator reads what the mint
        // actually said, not only the transport's summary.
        let detail = match self {
            AuthorityError::Unauthorized { detail }
            | AuthorityError::Forbidden { detail }
            | AuthorityError::Down { detail, .. } => detail,
            _ => &None,
        };
        match detail {
            Some(detail) => format!("{base} — it said: {detail}"),
            None => base,
        }
    }
}

/// The tool endpoint's refusal, as the 401 retry handler sees it
/// (issue #114, pitfall 3): the tool the runner calls answers `401` to
/// a presented token, or fails some other way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// `401` — the presented token was refused.
    Unauthorized,
    /// Anything else, trimmed text.
    Other(String),
}

impl ToolError {
    /// The refusal's reason text.
    pub fn reason(&self) -> String {
        match self {
            ToolError::Unauthorized => "the tool endpoint answered 401".to_string(),
            ToolError::Other(what) => format!("the tool endpoint refused: {what}"),
        }
    }
}

/// The token endpoint, behind a trait (ADR-0001 D2): one scope in, one
/// issued token out. A renewal is `issue` asked again for the same
/// scope.
pub trait TokenAuthority: Send + Sync {
    /// Request a token for `runner`/`task`.
    fn issue(&self, runner: &str, task: &str) -> Result<Issued, AuthorityError>;
}

// -------------------------------------------------- the shipped client

/// The shipped authority client (issue #114): plain HTTP/1.1 POST to an
/// `addr` (`host:port`) token endpoint answering
/// `{"token": "...", "expires_in": seconds}`. Redirect-following is
/// disabled by construction: the client sends exactly one request and
/// hands the raw response to [`parse_authority_response`], which
/// rejects a redirect status instead of acting on it.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpAuthority {
    /// The endpoint's `host:port`.
    pub addr: String,
    /// The TCP connect, write and read timeout, in seconds.
    pub timeout_secs: f64,
}

impl HttpAuthority {
    /// A client with the default five-second timeout.
    pub fn new(addr: impl Into<String>) -> HttpAuthority {
        HttpAuthority {
            addr: addr.into(),
            timeout_secs: 5.0,
        }
    }

    /// One POST, one response, nothing followed: the request body is
    /// the scope's JSON, the whole response bytes go to the parser.
    fn post(&self, body: &str) -> io::Result<Vec<u8>> {
        let timeout = Duration::from_secs_f64(self.timeout_secs.max(0.1));
        let addr = self
            .addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::other("no address resolved"))?;
        let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let request = format!(
            "POST /token HTTP/1.1\r\nHost: {addr_text}\r\nContent-Type: application/json\r\n\
             Content-Length: {len}\r\nConnection: close\r\n\r\n{body}",
            addr_text = self.addr,
            len = body.len(),
        );
        stream.write_all(request.as_bytes())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        Ok(raw)
    }
}

impl TokenAuthority for HttpAuthority {
    fn issue(&self, runner: &str, task: &str) -> Result<Issued, AuthorityError> {
        let body = serde_json::json!({ "runner": runner, "task": task }).to_string();
        let raw = self.post(&body).map_err(|_| AuthorityError::Down {
            status: 0,
            detail: None,
        })?;
        parse_authority_response(&raw)
    }
}

/// Parse one token-endpoint HTTP response (issue #114, pitfall 4):
/// `200` reads the body's `{"token": ..., "expires_in": ...}`; the
/// redirect statuses are rejected as [`AuthorityError::Redirected`] —
/// refused, never followed; `401`/`403` map to their typed refusals;
/// anything else is [`AuthorityError::Down`]. Every refusal keeps the
/// answer body's bounded opening in the typed detail (issue #256) —
/// suspended installations, allow-list blocks, permission and quota
/// refusals stay diagnosable — but a `200` never carries one: a grant
/// body may name the secret, and secrets never print.
pub fn parse_authority_response(raw: &[u8]) -> Result<Issued, AuthorityError> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some(parts) => parts,
        None => return Err(AuthorityError::Malformed("no header/body split".into())),
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| AuthorityError::Malformed("no status line".into()))?;
    // The refusal detail (issue #256): the answer body's bounded
    // opening, control characters dropped, HTML pages recognised and
    // discarded. Only refusals keep it.
    let detail = || spiral_core::error_classification::provider_detail(None, body.as_bytes());
    match status {
        301 | 302 | 303 | 307 | 308 => Err(AuthorityError::Redirected(status)),
        401 => Err(AuthorityError::Unauthorized { detail: detail() }),
        403 => Err(AuthorityError::Forbidden { detail: detail() }),
        200 => {
            let value: Value = serde_json::from_str(body.trim())
                .map_err(|_| AuthorityError::Malformed("the body is not a token grant".into()))?;
            let token = value
                .get("token")
                .and_then(Value::as_str)
                .ok_or_else(|| AuthorityError::Malformed("no token in the grant".into()))?
                .to_string();
            let expires_in = value
                .get("expires_in")
                .and_then(Value::as_f64)
                .filter(|secs| *secs > 0.0);
            // The grant's declared authorization names (issue #114, the
            // additional pitfalls): `{"scopes": ["tools:read", ...]}` —
            // absent or empty when the authority names none. A rename
            // here is a contract break, so a non-array or non-string
            // entry leaves the field empty rather than guessing.
            let scopes = value
                .get("scopes")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(Issued {
                token,
                expires_in_seconds: expires_in,
                scopes,
            })
        }
        other => Err(AuthorityError::Down {
            status: other,
            detail: detail(),
        }),
    }
}

// ------------------------------------------------------------ delivery

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A temp reservation (issue #114, pitfall 2): the file exists, holds
/// the payload whole, and either promotes (the atomic rename) or
/// removes itself. The target path is not touched until promote — an
/// interruption anywhere before it leaves the target exactly as it
/// was, a leftover temp at worst.
pub struct TempReservation {
    target: PathBuf,
    temp: PathBuf,
}

impl TempReservation {
    /// The temp path — the target's directory, so the promote is a
    /// rename on the target filesystem (atomic by POSIX).
    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// The atomic promote: rename the temp over the target. The runner
    /// process reads the old token or the new one — never a partial
    /// file.
    pub fn promote(self) -> io::Result<()> {
        std::fs::rename(&self.temp, &self.target)?;
        // Consumed by the rename: the drop's cleanup must not run and
        // must not fail on the now-gone temp path.
        std::mem::forget(self);
        Ok(())
    }
}

impl Drop for TempReservation {
    fn drop(&mut self) {
        // Not promoted: the temp never reached the target. Remove it so
        // a crash loop does not litter the credentials directory.
        let _ = std::fs::remove_file(&self.temp);
    }
}

/// Write the token's bytes to a temp file next to `target` — same
/// directory, created new, `0600`, fsynced — and return the
/// reservation that promotes them.
pub fn write_temp(target: &Path, bytes: &[u8]) -> io::Result<TempReservation> {
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "token".to_string());
    let temp = dir.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let mut file = io::BufWriter::new(
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?,
    );
    file.write_all(bytes)?;
    file.flush()?;
    let file = file.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    Ok(TempReservation {
        target: target.to_path_buf(),
        temp,
    })
}

/// The atomic token delivery (issue #114, pitfall 2): create the temp
/// file in the target's directory, write and sync it whole, then rename
/// it over the target. On any failure the temp is removed and the
/// target keeps its previous bytes — the runner never reads a partial
/// token.
pub fn write_token_atomic(target: &Path, bytes: &[u8]) -> io::Result<()> {
    write_temp(target, bytes)?.promote()
}

/// Write the token file into the config's target. The token's secret
/// rides the file alone; nothing logs it.
fn deliver_token(config: &RotationConfig, token: &ScopedToken) -> io::Result<()> {
    write_token_atomic(&config.token_path, token.token().as_bytes())
}

/// Write the receipt (issue #114, pitfall 6): the runner's
/// acknowledgment, carrying the token's digest — the secret never
/// leaves its file. Atomic like the token's own delivery, so the
/// waiter sees the receipt whole or not at all.
pub fn write_receipt(path: &Path, token: &ScopedToken) -> io::Result<()> {
    write_token_atomic(path, token.digest().as_bytes())
}

/// Check the receipt against the delivered token: present, whole, and
/// the digest of exactly this token.
pub fn receipt_ready(path: &Path, token: &ScopedToken) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.trim() == token.digest()
}

// --------------------------------------------------------------- mounts

/// A container bind-mount for a credential file (issue #114, pitfall
/// 7): the credential files ride read-only mounts — container-side
/// tampering writes nowhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindMount {
    /// The host-side path.
    pub host: String,
    /// The container-side path.
    pub container: String,
    /// Whether the mount is read-only. Credential mounts must be.
    pub read_only: bool,
}

impl BindMount {
    /// A credential bind-mount: read-only, always.
    pub fn readonly(host: impl Into<String>, container: impl Into<String>) -> BindMount {
        BindMount {
            host: host.into(),
            container: container.into(),
            read_only: true,
        }
    }

    /// The mount's bind flag, Docker's `host:container:mode` shape.
    pub fn flag(&self) -> String {
        format!(
            "{}:{}:{}",
            self.host,
            self.container,
            if self.read_only { "ro" } else { "rw" }
        )
    }
}

/// The render of a mount list into bind flags — what a container
/// specification carries.
pub fn bind_flags(mounts: &[BindMount]) -> Vec<String> {
    mounts.iter().map(BindMount::flag).collect()
}

/// The startup mount check (issue #114, pitfall 7): every credential
/// bind-mount must be read-only, rendered as a `host:container:ro`
/// flag. A writable one refuses the run before any token exists — the
/// tamper window opens at configuration, so the check closes there.
pub fn verify_mounts(mounts: &[BindMount]) -> Result<(), RotationFail> {
    for mount in mounts {
        let flag = mount.flag();
        if !mount.read_only || !flag.ends_with(":ro") {
            return Err(RotationFail::Mount(flag));
        }
    }
    Ok(())
}

// --------------------------------------------------------------- config

/// Who writes the receipt for the delivered token (issue #114, pitfall
/// 6): the run goes active only on a confirmed receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptMode {
    /// The runner is in-process: it acknowledges by writing the receipt
    /// itself at delivery time — the acquirer's first check passes.
    Inline,
    /// An out-of-process runner environment confirms by writing the
    /// receipt file; the acquirer waits for the digest to appear, up
    /// to the receipt timeout.
    External,
    /// Nothing ever confirms — the scripted no-receipt case. The wait
    /// runs to its timeout and the delivery stays unconfirmed.
    None,
}

/// Why the rotation refused or lost a token (issue #114). Every
/// variant names one guarded pitfall.
#[derive(Debug, Clone, PartialEq)]
pub enum RotationFail {
    /// The authority refused the issue or the renewal.
    Authority(AuthorityError),
    /// The token's lifetime ran out before acceptance.
    Expired,
    /// The token's scope does not name this runner's task assignment.
    Scope {
        /// The `(runner, task)` the token is bound to.
        bound: String,
        /// The `(runner, task)` the acceptance wanted.
        want: String,
    },
    /// The token reached a cancelled or finished task — stale.
    Execution(ExecutionState),
    /// The receipt never confirmed within its timeout.
    Receipt(String),
    /// The token file's write or promote failed (the target keeps its
    /// previous bytes; nothing partial is ever served).
    Delivery(String),
    /// The startup mount check refused a writable credential bind-mount.
    Mount(String),
    /// The tool endpoint refused the token twice — the retry's end.
    Tool(ToolError),
    /// The renewal's grant declared an authorization the token it
    /// replaces never had (issue #114, the additional pitfalls,
    /// pitfall 6): the credential cannot escalate its scope through
    /// renewal. The escalated grant is refused before anything is
    /// delivered.
    ScopeEscalation {
        /// The authorization names the original grant declared.
        original: String,
        /// The names the renewal's grant declared.
        granted: String,
    },
}

impl RotationFail {
    /// The failure's one-line reason, what the run's refusal outcome
    /// carries.
    pub fn reason(&self) -> String {
        match self {
            RotationFail::Authority(e) => e.reason(),
            RotationFail::Expired => "the token expired before it was accepted".to_string(),
            RotationFail::Scope { bound, want } => {
                format!("the token is bound to `{bound}`, but the task assignment is `{want}`")
            }
            RotationFail::Execution(state) => format!(
                "the task is {} — the token is stale and rejected",
                state.as_str()
            ),
            RotationFail::Receipt(e) => format!("the token receipt was never confirmed: {e}"),
            RotationFail::Delivery(e) => format!("the token file could not be delivered: {e}"),
            RotationFail::Mount(flag) => {
                format!("the credential bind-mount `{flag}` is not read-only")
            }
            RotationFail::Tool(e) => e.reason(),
            RotationFail::ScopeEscalation { original, granted } => format!(
                "the renewal would grant `{granted}`, beyond the original grant `{original}` — \
                 a credential cannot escalate its scope through renewal"
            ),
        }
    }
}

/// The token authority, config-carried (issue #114): the shipped HTTP
/// client or an injected fake — the tests build configs around their
/// own authority. Clones share the client; equality is identity.
#[derive(Clone)]
pub struct Authority(Arc<dyn TokenAuthority>);

impl Authority {
    /// The shipped HTTP/1.1 client for a local endpoint.
    pub fn http(addr: impl Into<String>) -> Authority {
        Authority(Arc::new(HttpAuthority::new(addr)))
    }

    /// A shared injected client — the tests' fakes.
    pub fn shared(authority: Arc<dyn TokenAuthority>) -> Authority {
        Authority(authority)
    }

    /// Request a token for `runner`/`task`, through the carried client.
    pub fn issue(&self, runner: &str, task: &str) -> Result<Issued, AuthorityError> {
        self.0.issue(runner, task)
    }
}

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authority(..)")
    }
}

impl PartialEq for Authority {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Authority {}

/// The rotation's configuration (issue #114): what a run needs to hold
/// a scoped, rotated token. Pure data — the waits happen through the
/// caller's clock and sleeper, never here.
#[derive(Debug, Clone, PartialEq)]
pub struct RotationConfig {
    /// The token authority.
    pub authority: Authority,
    /// The runner identifier the tokens are issued to.
    pub runner: String,
    /// The TTL, in seconds — five minutes ([`TOKEN_TTL_SECONDS`]).
    pub ttl_seconds: f64,
    /// The renewal point, as a fraction of the TTL — 60%
    /// ([`RENEWAL_FRACTION`]).
    pub renewal_fraction: f64,
    /// The receipt wait, in seconds — thirty by default.
    pub receipt_timeout_seconds: f64,
    /// The initial issuance's attempt bound — four by default.
    pub max_attempts: u32,
    /// The backoff base for the retries, in seconds.
    pub backoff_base_seconds: f64,
    /// The refresh window's own budget, in seconds (issue #114, the
    /// additional pitfalls, pitfall 3): every issuance and every
    /// renewal begins with the whole window — the budget is per
    /// refresh, never derived from the task's elapsed time.
    pub refresh_budget_seconds: f64,
    /// Where the current token file lives (read by the runner
    /// environment; bind-mounted read-only into containers).
    pub token_path: PathBuf,
    /// Where the runner's receipt lands.
    pub receipt_path: PathBuf,
    /// Who writes the receipt.
    pub receipt: ReceiptMode,
    /// The credential bind-mounts, checked read-only at startup.
    pub mounts: Vec<BindMount>,
}

impl RotationConfig {
    /// A config for a local authority: the shipped HTTP client, the
    /// default TTL/rhythm/bounds, the token under `dir` (the receipt
    /// beside it), the in-process receipt, and the read-only bind-mount
    /// of that directory.
    pub fn http(dir: &Path, runner: &str, addr: &str) -> RotationConfig {
        RotationConfig {
            authority: Authority::http(addr),
            runner: runner.to_string(),
            ttl_seconds: TOKEN_TTL_SECONDS,
            renewal_fraction: RENEWAL_FRACTION,
            receipt_timeout_seconds: DEFAULT_RECEIPT_TIMEOUT_SECONDS,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            backoff_base_seconds: DEFAULT_BACKOFF_BASE_SECONDS,
            refresh_budget_seconds: DEFAULT_REFRESH_BUDGET_SECONDS,
            token_path: dir.join("token"),
            receipt_path: dir.join("receipt"),
            receipt: ReceiptMode::Inline,
            mounts: vec![BindMount::readonly(
                dir.display().to_string(),
                "/run/spiral/credentials",
            )],
        }
    }
}

// ------------------------------------------------------------ issuance

/// The bounded issuance loop (issue #114, pitfall 9): ask the
/// authority, retry the refusals with exponential backoff (`base * 2^n`,
/// through the caller's sleeper) up to `max_attempts`, and on a `403`
/// halt immediately — a permanent rejection never retries. Redirected
/// responses refuse the issuance too — never followed — and retry
/// against the same endpoint.
///
/// The retries also run inside the refresh's own budget
/// (`refresh_budget_seconds`, issue #114 — the additional pitfalls,
/// pitfall 3): each wait is paid out of the window the refresh starts
/// with, and a retry is not even attempted once that window is spent.
/// The budget is the refresh's own — it is re-supplied whole by every
/// acquisition and every renewal — so a task that has run long never
/// shortens the refresh's ability to try.
///
/// The stamp the token later carries is the caller's: this loop never
/// reads a clock.
pub fn issue_with_backoff(
    authority: &dyn TokenAuthority,
    max_attempts: u32,
    backoff_base_seconds: f64,
    refresh_budget_seconds: f64,
    runner: &str,
    task: &str,
    sleep: &mut dyn FnMut(f64),
) -> Result<Issued, RotationFail> {
    let max = max_attempts.max(1);
    let mut attempt = 0u32;
    let mut budget_left = refresh_budget_seconds.max(0.0);
    loop {
        attempt += 1;
        match authority.issue(runner, task) {
            Ok(issued) => return Ok(issued),
            // The permanent rejection: halt now, never retry. The
            // endpoint's own refusal detail rides along (issue #256).
            Err(error @ AuthorityError::Forbidden { .. }) => {
                return Err(RotationFail::Authority(error))
            }
            Err(other) => {
                if attempt >= max || budget_left <= 0.0 {
                    return Err(RotationFail::Authority(other));
                }
                // The wait is paid out of the refresh's own window; a
                // wait longer than what is left is cut to it, and the
                // next refusal finds the window spent.
                let wait = backoff_base_seconds * (2.0_f64).powi((attempt - 1) as i32);
                let paid = wait.min(budget_left);
                sleep(paid);
                budget_left -= paid;
            }
        }
    }
}

// --------------------------------------------------------------- ticket

/// The ticket's shared half: the current token, the wall-clock stamp
/// for the background scheduler, the fault a failed renewal leaves,
/// and the run state the acceptance reads. The mutexes are short and
/// never nested — the file I/O and the authority calls happen outside
/// them, so no lock is ever held across a wait (issue #114, pitfall
/// 11: no deadlock, no leaks).
struct TicketShared {
    config: RotationConfig,
    task: String,
    state: Mutex<TicketState>,
    run_state: Mutex<ExecutionState>,
    renewing: AtomicBool,
    finished: AtomicBool,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Debug, Clone)]
struct TicketState {
    current: ScopedToken,
    /// The same instant, on the wall clock — the background scheduler's
    /// due point, so a test-driven injected clock never schedules it.
    issued_real: f64,
    renewals: u32,
    fault: Option<RotationFail>,
    /// The authorization names the first grant declared — the ceiling
    /// every renewal must stay within (issue #114, the additional
    /// pitfalls, pitfall 6).
    original_scopes: Vec<String>,
}

/// The renewal's dual stamp: the caller's clock for the token's policy
/// fields, the wall clock for the scheduler's due point.
struct Stamp {
    injected: f64,
    real: f64,
}

/// The token's debug shape: opaque — nothing a panic print could
/// leak, the ticket holds a secret. (Clones are PartialEq so the tests
/// can compare states; the secret is still the field they compare.)
impl Clone for ScopedToken {
    fn clone(&self) -> Self {
        ScopedToken {
            token: self.token.clone(),
            scope: self.scope.clone(),
            grant_scopes: self.grant_scopes.clone(),
            issued: self.issued,
            expires: self.expires,
        }
    }
}

impl PartialEq for ScopedToken {
    fn eq(&self, other: &Self) -> bool {
        self.token == other.token
            && self.scope == other.scope
            && self.grant_scopes == other.grant_scopes
            && self.issued == other.issued
            && self.expires == other.expires
    }
}

/// The wall clock, epoch seconds — the scheduler thread's only clock;
/// the checkpoints stay on the run's injected clock.
fn system_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The receipt handshake (issue #114, pitfall 6): the delivered token
/// waits for the runner's confirmation before the caller may go
/// active. `Inline` writes the receipt in-process; the wait modes poll
/// through the caller's clock and sleeper — an unconfirmed delivery
/// fails the acquisition when the timeout is spent, and the run
/// releases its task reservation instead of going active on a token
/// nobody confirmed.
fn confirm_receipt(
    config: &RotationConfig,
    token: &ScopedToken,
    delivered_at: f64,
    now: &mut dyn FnMut() -> f64,
    sleep: &mut dyn FnMut(f64),
) -> Result<(), RotationFail> {
    match config.receipt {
        ReceiptMode::Inline => {
            write_receipt(&config.receipt_path, token)
                .map_err(|e| RotationFail::Delivery(e.to_string()))?;
            if receipt_ready(&config.receipt_path, token) {
                Ok(())
            } else {
                Err(RotationFail::Receipt(
                    "the inline receipt did not round-trip".to_string(),
                ))
            }
        }
        ReceiptMode::External | ReceiptMode::None => loop {
            if receipt_ready(&config.receipt_path, token) {
                return Ok(());
            }
            let elapsed = now() - delivered_at;
            if elapsed < config.receipt_timeout_seconds {
                sleep(RECEIPT_POLL_SECONDS);
                continue;
            }
            return Err(RotationFail::Receipt(format!(
                "no receipt within {}s",
                config.receipt_timeout_seconds
            )));
        },
    }
}

/// The run's scoped token ticket (issue #114): acquired before the run
/// goes active, renewed at 60% of the TTL while it works, halted if a
/// renewal fails, finished — files removed, token cleared — when the
/// run is over. The background scheduler thread (when started) shares
/// the ticket's [`Arc`] half; the run loop's checkpoints carry the
/// rest. Finishing is also the drop path, so an early return never
/// leaks the thread or the files.
pub struct RotationTicket {
    shared: Arc<TicketShared>,
}

impl RotationTicket {
    /// Acquire the run's first token (issue #114): the startup mount
    /// check, the bounded issuance (403 halts, no retry), the atomic
    /// delivery, the receipt handshake, and the acceptance against
    /// `state`. The clock is read once, after the authority granted —
    /// the token's issue stamp (a waiting receipt mode may read it a
    /// second time per poll). A receipt failure ends the acquisition:
    /// the caller releases the reservation instead of going active on
    /// an unconfirmed delivery.
    pub fn acquire(
        config: &RotationConfig,
        task: &str,
        state: ExecutionState,
        now: &mut dyn FnMut() -> f64,
        sleep: &mut dyn FnMut(f64),
    ) -> Result<RotationTicket, RotationFail> {
        // The startup check (pitfall 7): no token exists until every
        // credential bind-mount is proven read-only.
        verify_mounts(&config.mounts)?;
        let issued = issue_with_backoff(
            &*config.authority.0,
            config.max_attempts,
            config.backoff_base_seconds,
            config.refresh_budget_seconds,
            &config.runner,
            task,
            sleep,
        )?;
        let issued_at = now();
        let expires_at = issued_at
            + issued
                .expires_in_seconds
                .unwrap_or(config.ttl_seconds)
                .max(0.0);
        let token = ScopedToken::granted(
            &issued.token,
            &config.runner,
            task,
            issued_at,
            expires_at,
            issued.scopes.clone(),
        );
        deliver_token(config, &token).map_err(|e| RotationFail::Delivery(e.to_string()))?;
        // The delivery is retracable from here: a receipt failure or a
        // refused acceptance removes the token file — an unconfirmed or
        // stale delivery never leaves a live secret behind.
        let retraced = || {
            let _ = std::fs::remove_file(&config.token_path);
        };
        if let Err(fail) = confirm_receipt(config, &token, issued_at, now, sleep) {
            retraced();
            return Err(fail);
        }
        // Acceptance against the current execution state (pitfall 6):
        // only a pending or active run holds the first token.
        if let Err(fail) = token.accept(&config.runner, task, state, issued_at) {
            retraced();
            return Err(fail);
        }
        Ok(RotationTicket {
            shared: Arc::new(TicketShared {
                config: config.clone(),
                task: task.to_string(),
                state: Mutex::new(TicketState {
                    current: token,
                    issued_real: system_epoch(),
                    renewals: 0,
                    fault: None,
                    // The first grant sets the ceiling: no renewal may
                    // grant a name the original never had (issue #114,
                    // the additional pitfalls, pitfall 6).
                    original_scopes: issued.scopes,
                }),
                run_state: Mutex::new(state),
                renewing: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                handle: Mutex::new(None),
            }),
        })
    }

    /// The current token's snapshot.
    pub fn current(&self) -> ScopedToken {
        self.lock_state().current.clone()
    }

    /// The sync-policy renewal point (issue #114): the current token's
    /// issue epoch plus the renewal fraction of the TTL — 180s after a
    /// 300s token.
    pub fn due_at(&self) -> f64 {
        self.lock_state().current.issued
            + self.shared.config.renewal_fraction * self.shared.config.ttl_seconds
    }

    /// The run state, as the acceptance reads it.
    pub fn run_state(&self) -> ExecutionState {
        *self
            .shared
            .run_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Set the run state — the run loop's transitions. A terminal state
    /// also stops the background scheduler on its next tick.
    pub fn set_run_state(&self, state: ExecutionState) {
        *self
            .shared
            .run_state
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = state;
    }

    /// The fault a failed renewal left, if any — the run loop reads it
    /// at every checkpoint and halts when it is set.
    pub fn fault(&self) -> Option<RotationFail> {
        self.lock_state().fault.clone()
    }

    /// The renewal count since acquisition.
    pub fn renewals(&self) -> u32 {
        self.lock_state().renewals
    }

    /// The renewal checkpoint's sync half (issue #114): when the run's
    /// clock has reached the renewal point, fire the renewal. Whether
    /// it renewed is the answer; a failure carries the fault.
    /// Deterministic — the caller's clock decides, the caller's sleeper
    /// pays for the backoff.
    pub fn renew_if_due(
        &self,
        now: &mut dyn FnMut() -> f64,
        sleep: &mut dyn FnMut(f64),
    ) -> Result<bool, RotationFail> {
        let t = now();
        if t < self.due_at() {
            return Ok(false);
        }
        self.renew_stamped(
            Stamp {
                injected: t,
                real: system_epoch(),
            },
            sleep,
        )?;
        Ok(true)
    }

    /// Force a renewal now (issue #114, pitfall 3): the 401 handler's
    /// refresher — the most recently renewed token is in place before
    /// the retry call.
    pub fn renew(&self, issued_at: f64, sleep: &mut dyn FnMut(f64)) -> Result<(), RotationFail> {
        self.renew_stamped(
            Stamp {
                injected: issued_at,
                real: system_epoch(),
            },
            sleep,
        )
    }

    /// The renewal core, with the one-flight-at-a-time gate: another
    /// caller (the scheduler thread) mid-renewal leaves the current
    /// token the freshest and answers `Ok` — the checkpoints re-check.
    /// No lock is held across the authority call or the file write.
    fn renew_stamped(&self, stamp: Stamp, sleep: &mut dyn FnMut(f64)) -> Result<(), RotationFail> {
        if self
            .shared
            .renewing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok(());
        }
        let result = Self::renew_locked(&self.shared, stamp, sleep);
        self.shared.renewing.store(false, Ordering::SeqCst);
        result
    }

    fn renew_locked(
        shared: &TicketShared,
        stamp: Stamp,
        sleep: &mut dyn FnMut(f64),
    ) -> Result<(), RotationFail> {
        let config = &shared.config;
        let run_state = *shared.run_state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            run_state,
            ExecutionState::Cancelled | ExecutionState::Finished
        ) {
            // The run is over: a renewal would bind a fresh token to a
            // stale task — refuse, and let the scheduler exit.
            return Err(RotationFail::Execution(run_state));
        }
        // The refresh window is the renewal's own (issue #114 — the
        // additional pitfalls, pitfall 3): whole at every renewal,
        // never whatever is left of the task's time.
        let issued = match issue_with_backoff(
            &*config.authority.0,
            config.max_attempts,
            config.backoff_base_seconds,
            config.refresh_budget_seconds,
            &config.runner,
            &shared.task,
            sleep,
        ) {
            Ok(issued) => issued,
            Err(fail) => {
                shared.state.lock().unwrap_or_else(|e| e.into_inner()).fault = Some(fail.clone());
                return Err(fail);
            }
        };
        // The scope ceiling (issue #114 — the additional pitfalls,
        // pitfall 6): the renewal's grant may never declare an
        // authorization the original token did not carry. A read-only
        // credential cannot come back from a renewal with write. The
        // refusal happens before anything is delivered — the escalated
        // grant never lands in the runner's environment.
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let original = state.original_scopes.clone();
        let escalated = issued.scopes.iter().any(|name| !original.contains(name));
        if escalated {
            let fail = RotationFail::ScopeEscalation {
                original: original.join(", "),
                granted: issued.scopes.join(", "),
            };
            state.fault = Some(fail.clone());
            return Err(fail);
        }
        drop(state);
        let expires_at = stamp.injected
            + issued
                .expires_in_seconds
                .unwrap_or(config.ttl_seconds)
                .max(0.0);
        let token = ScopedToken::granted(
            &issued.token,
            &config.runner,
            &shared.task,
            stamp.injected,
            expires_at,
            issued.scopes,
        );
        // Scope and state, before the commit: the acceptance contract
        // runs on renewals exactly as on the first token.
        if let Err(fail) = token.accept(&config.runner, &shared.task, run_state, stamp.injected) {
            shared.state.lock().unwrap_or_else(|e| e.into_inner()).fault = Some(fail.clone());
            return Err(fail);
        }
        if let Err(e) = deliver_token(config, &token) {
            let fail = RotationFail::Delivery(e.to_string());
            shared.state.lock().unwrap_or_else(|e| e.into_inner()).fault = Some(fail.clone());
            return Err(fail);
        }
        if config.receipt == ReceiptMode::Inline {
            // The in-process runner acknowledges the renewed file too.
            if let Err(e) = write_receipt(&config.receipt_path, &token) {
                // A publication failure after the renewed token landed
                // (issue #114 — the additional pitfalls, pitfall 8): the
                // error names the failed step, and the previously
                // confirmed credential is restored to the file — the
                // completed change is not silently discarded; the runner
                // environment never holds a token whose receipt nobody
                // confirmed.
                let previous = {
                    let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.current.clone()
                };
                // The restore is best-effort: the fault is recorded
                // either way, and the run's checkpoint halts on it.
                let _ = deliver_token(config, &previous);
                let fail = RotationFail::Delivery(format!(
                    "the receipt step failed after the renewed token was delivered: {e}"
                ));
                shared.state.lock().unwrap_or_else(|e| e.into_inner()).fault = Some(fail.clone());
                return Err(fail);
            }
        }
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.current = token;
        state.issued_real = stamp.real;
        state.renewals += 1;
        Ok(())
    }

    /// The run loop's checkpoint (issue #114): a faulted renewal halts
    /// the chain first — then a due renewal fires. The run's clock and
    /// sleeper are the checkpoint's.
    pub fn checkpoint(
        &self,
        now: &mut dyn FnMut() -> f64,
        sleep: &mut dyn FnMut(f64),
    ) -> Result<(), RotationFail> {
        if let Some(fail) = self.fault() {
            return Err(fail);
        }
        self.renew_if_due(now, sleep)?;
        Ok(())
    }

    /// Whether another caller is mid-renewal — the run loop's
    /// cooperative check.
    pub fn renewing(&self) -> bool {
        self.shared.renewing.load(Ordering::SeqCst)
    }

    /// The 401 retry handler (issue #114, pitfall 3): present the
    /// current token to the tool endpoint; on a 401, renew once — the
    /// most recently renewed token replaces the file — and retry the
    /// call once. The second 401 (or any other refusal) is the failure;
    /// a failed renewal comes back as [`RotationFail::Authority`].
    pub fn with_401_retry<T>(
        &self,
        now: &mut dyn FnMut() -> f64,
        sleep: &mut dyn FnMut(f64),
        call: &mut dyn FnMut(&str) -> Result<T, ToolError>,
    ) -> Result<T, RotationFail> {
        let current = self.current();
        match call(current.token()) {
            Ok(value) => return Ok(value),
            Err(ToolError::Unauthorized) => {}
            Err(err) => return Err(RotationFail::Tool(err)),
        }
        // Retry once with the most recently renewed token: renew first,
        // so the retry presents a token fresh from the authority.
        self.renew(now(), sleep)?;
        let renewed = self.current();
        call(renewed.token()).map_err(RotationFail::Tool)
    }

    /// Start the background renewal scheduler (issue #114): a real-clock
    /// thread that fires the renewal once the wall-clock due point is
    /// reached, in bounded ticks that honor [`RotationTicket::finish`].
    /// A failed spawn only loses the scheduled renewals — the run loop's
    /// checkpoints still carry the policy.
    pub fn start_renewal(&self) {
        let mut slot = self.shared.handle.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() || self.shared.finished.load(Ordering::SeqCst) {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let spawned = std::thread::Builder::new()
            .name("spiral-rotation".to_string())
            .spawn(move || Self::serve(&shared));
        *slot = spawned.ok();
    }

    /// The scheduler loop (issue #114): tick, exit on finish or a
    /// terminal run state, otherwise fire the renewal when the wall
    /// clock reaches the due point — the same 60%-of-TTL point the
    /// checkpoints watch, on the clock the thread owns. A failed
    /// renewal leaves its fault for the next checkpoint and ends the
    /// scheduler: no further attempts race a halt the run already
    /// recorded.
    fn serve(shared: &Arc<TicketShared>) {
        loop {
            if shared.finished.load(Ordering::SeqCst) {
                return;
            }
            if matches!(
                *shared.run_state.lock().unwrap_or_else(|e| e.into_inner()),
                ExecutionState::Cancelled | ExecutionState::Finished
            ) {
                return;
            }
            let due = {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.issued_real + shared.config.renewal_fraction * shared.config.ttl_seconds
            };
            let now_real = system_epoch();
            if now_real < due {
                tick(shared);
                continue;
            }
            // One flight at a time, as everywhere: a checkpoint renewing
            // right now keeps the current token the freshest — the next
            // tick re-checks.
            if shared
                .renewing
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                tick(shared);
                continue;
            }
            let stamp = Stamp {
                injected: now_real,
                real: now_real,
            };
            let mut sleep = |secs: f64| bounded_real_sleep(shared, secs);
            let result = Self::renew_locked(shared, stamp, &mut sleep);
            shared.renewing.store(false, Ordering::SeqCst);
            if result.is_err() {
                return;
            }
        }
    }

    /// Finish the run's token (issue #114): stop and join the
    /// scheduler, mark the run finished (no renewal binds after this),
    /// clear the in-memory token, and remove the token and receipt
    /// files — nothing long-lived outlives the run. Idempotent.
    pub fn finish(&self) {
        if self.shared.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.set_run_state(ExecutionState::Finished);
        self.shared.renewing.store(false, Ordering::SeqCst);
        let handle = self
            .shared
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        let config = &self.shared.config;
        let _ = std::fs::remove_file(&config.token_path);
        let _ = std::fs::remove_file(&config.receipt_path);
        let mut state = self.lock_state();
        state.current = ScopedToken::released();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, TicketState> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for RotationTicket {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The ticket's debug shape: opaque — nothing a panic print could
/// leak, the ticket holds a secret.
impl std::fmt::Debug for RotationTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotationTicket")
            .field("task", &self.shared.task)
            .field("run_state", &self.run_state())
            .finish_non_exhaustive()
    }
}

/// The scheduler's tick (issue #114): a bounded, interruptible wait —
/// short steps that re-check the stop flag, so a finish never waits
/// longer than one tick for the thread.
fn tick(shared: &TicketShared) {
    bounded_real_sleep(shared, RENEWAL_TICK_SECONDS);
}

fn bounded_real_sleep(shared: &TicketShared, seconds: f64) {
    let mut left = seconds.clamp(0.0, 300.0);
    while left > 0.0 {
        if shared.finished.load(Ordering::Relaxed) {
            return;
        }
        let step = left.min(RENEWAL_TICK_SECONDS);
        std::thread::sleep(Duration::from_secs_f64(step));
        left -= step;
    }
}
