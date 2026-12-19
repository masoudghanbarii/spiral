//! spiral-exec::credproxy — the credential proxy service (issue #102).
//! The layer between an agent run and the provider API: the run leases
//! a short-lived credential from the [`spiral_store::credentials`]
//! store before it starts, the proxy injects that leased credential
//! into every proxied request, and the raw token never reaches the
//! agent's process — not its environment, not its output, not the
//! proxy's own errors.
//!
//! The traps the issue names are handled here, each one contract-first:
//!
//! - request bodies are streamed against a hard cap
//!   ([`read_capped`]) — an oversized body is rejected, never
//!   buffered whole;
//! - redirects are never followed — a provider `30x` is a typed
//!   rejection, so the injected credential cannot travel to a
//!   destination the request never asked for;
//! - provider tokens are redacted from response bodies, response
//!   headers, transport errors and any terminal output the proxy
//!   returns ([`redact`], [`redact_json`]);
//! - lease checks go through the store's published-snapshot
//!   [`LeaseGate`] — no per-message shared lock, concurrent checkers
//!   stay available;
//! - version bumps never invalidate reserved leases (the lease pins
//!   its version at reservation; [`CredentialStore::lease_token`]
//!   opens the pinned version);
//! - revocation drains in-flight leases, owner rotation routes them
//!   through revalidation;
//! - the runner receipt handshake ([`LeaseTicket`]) keeps the
//!   server-side truth ahead of the run: the lease only turns active
//!   on the receipt, and a run that fails before it is released with
//!   nothing orphaned;
//! - a usage row is recorded for every proxied request that reaches a
//!   terminal state — delivered or rejected — so the cost and usage
//!   tracking can never sit empty.
//!
//! External effects sit behind [`ProviderTransport`] (ADR-0001 D2):
//! the shipped [`HttpTransport`] speaks plain HTTP/1.1 over a
//! loopback/local relay authority; the tests' fakes script responses —
//! no process is spawned, no URL is reached.

use spiral_store::credentials::{CredError, CredentialStore, KeySource, LeaseCheck, LeaseGate};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

/// The default request-body cap: 4 MiB. A proxied request larger than
/// this is rejected while streaming — the excess bytes are never
/// pulled, never buffered.
pub const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

// ------------------------------------------------------------- cap

/// Why a streamed body was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyError {
    /// The body crossed the cap. `read` counts the bytes that were
    /// actually pulled before the rejection (at most `cap` + one
    /// chunk) — the proof the reader did not buffer the payload.
    TooLarge { cap: usize, read: usize },
    /// The stream itself broke.
    Io(String),
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::TooLarge { cap, read } => {
                write!(
                    f,
                    "request body exceeds the {cap}-byte cap ({read} bytes read)"
                )
            }
            BodyError::Io(msg) => write!(f, "request body read failed: {msg}"),
        }
    }
}

const CHUNK: usize = 64 * 1024;

/// Stream a body under a hard cap: read `CHUNK` at a time into the
/// returned buffer, and the moment the cap is crossed, stop — reject
/// without pulling or buffering the remainder. The reader is left at
/// the rejection point (the caller may drain or close it; the proxy
/// closes).
pub fn read_capped(reader: &mut dyn Read, cap: usize) -> Result<Vec<u8>, BodyError> {
    let mut buf = Vec::with_capacity(cap.min(CHUNK));
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| BodyError::Io(e.to_string()))?;
        if n == 0 {
            return Ok(buf);
        }
        if buf.len() + n > cap {
            buf.truncate(cap);
            return Err(BodyError::TooLarge {
                cap,
                read: buf.len() + n,
            });
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

// --------------------------------------------------------- redaction

/// Replace every occurrence of every secret in `text` with the
/// redaction marker. Idempotent and channel-free: the marker is a
/// fixed literal that is itself not a secret.
pub const REDACTED: &str = "[redacted]";

pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        out = out.replace(secret, REDACTED);
    }
    out
}

/// Redact a JSON document in place of its string values — the shape of
/// provider error bodies and response headers.
pub fn redact_json(value: &serde_json::Value, secrets: &[String]) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(redact(s, secrets)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|v| redact_json(v, secrets)).collect())
        }
        serde_json::Value::Object(map) => {
            let out = map
                .iter()
                .map(|(k, v)| (k.clone(), redact_json(v, secrets)))
                .collect();
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Redact everything sensitive from an upstream response pair (body,
/// headers) before the proxy lets either reach a caller or a log — the
/// issue's "provider error responses containing tokens are passed
/// through without redaction" trap.
pub fn redact_response(
    body: &[u8],
    headers: &[(String, String)],
    secrets: &[String],
) -> (Vec<u8>, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(body).into_owned();
    let body_out = redact(&text, secrets).into_bytes();
    let headers_out = headers
        .iter()
        .map(|(k, v)| (redact(k, secrets), redact(v, secrets)))
        .collect();
    (body_out, headers_out)
}

// -------------------------------------------------------- transports

/// The forwarded request to the provider (`target` is the path?query
/// behind the proxy's base URL; headers are provider-bound).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// The provider's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A transport failure. The message is the proxy's own words — a safe
/// class; the proxy redacts it again before use (never the token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamError(pub String);

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The provider API, behind a trait (ADR-0001 D2): the shipped
/// [`HttpTransport`] opens the connection; the tests script fakes.
pub trait ProviderTransport {
    fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError>;
}

/// The shipped transport: plain HTTP/1.1 over TCP to a local relay
/// authority (`host:port`) — the loopback/local-provider shape the
/// loop's dependency list allows (ADR-0001 D13). TLS termination is
/// the relay's job, upstream of this proxy.
pub struct HttpTransport {
    /// The `host:port` authority every request is sent to.
    pub authority: String,
}

impl ProviderTransport for HttpTransport {
    fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> {
        use std::net::TcpStream;
        let mut stream = TcpStream::connect(&self.authority)
            .map_err(|e| UpstreamError(format!("the provider relay is unreachable: {e}")))?;
        let head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            request.method,
            request.target,
            self.authority,
            request.body.len()
        );
        let mut wire = String::new();
        wire.push_str(&head);
        for (k, v) in &request.headers {
            wire.push_str(&format!("{k}: {v}\r\n"));
        }
        wire.push_str("\r\n");
        stream
            .write_all(wire.as_bytes())
            .and_then(|_| stream.write_all(&request.body))
            .map_err(|e| UpstreamError(format!("the provider relay broke: {e}")))?;
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| UpstreamError(format!("the provider relay broke: {e}")))?;
        parse_http_response(&raw).ok_or_else(|| {
            UpstreamError("the provider relay's answer was not a readable HTTP response".into())
        })
    }
}

/// Parse one HTTP/1.1 response from raw bytes (status, headers, body
/// by Content-Length or to EOF).
pub fn parse_http_response(raw: &[u8]) -> Option<UpstreamResponse> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let body = &raw[split + 4..];
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok());
    let body = match length {
        Some(len) => body[..len.min(body.len())].to_vec(),
        None => body.to_vec(),
    };
    Some(UpstreamResponse {
        status,
        headers,
        body,
    })
}

// ------------------------------------------------------------ service

/// Why the proxy refused one proxied request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The lease check denied the lease (unknown, reclaimed,
    /// revalidating).
    Lease(String),
    /// The body crossed the cap while streaming.
    BodyTooLarge { cap: usize, read: usize },
    /// The leased credential could not be opened (revoked, wrong
    /// key, stale pin).
    LeaseToken(String),
    /// The provider answered with a redirect; the proxy never follows
    /// one.
    Redirect(u16),
    /// The transport/relay failed; the detail is redacted.
    Upstream(String),
}

impl Rejection {
    /// One word for the usage row's status.
    pub fn kind(&self) -> String {
        match self {
            Rejection::Lease(_) => "lease-rejected".to_string(),
            Rejection::BodyTooLarge { .. } => "body-too-large".to_string(),
            Rejection::LeaseToken(_) => "lease-token-open-failed".to_string(),
            Rejection::Redirect(_) => "redirect-refused".to_string(),
            Rejection::Upstream(_) => "upstream-error".to_string(),
        }
    }

    /// The HTTP status the proxy answers with.
    pub fn status(&self) -> u16 {
        match self {
            Rejection::Lease(_) => 403,
            Rejection::BodyTooLarge { .. } => 413,
            Rejection::LeaseToken(_) => 403,
            Rejection::Redirect(_) => 502,
            Rejection::Upstream(_) => 502,
        }
    }
}

/// One terminal state of a proxied request. Every variant carries
/// `usage_recorded` — the contract that the production path recorded
/// the row before returning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyOutcome {
    /// The provider's (credential-safe) answer.
    Delivered {
        status: u16,
        body: Vec<u8>,
        usage_recorded: bool,
    },
    /// The proxy refused; the detail is redacted, the status is the
    /// proxy's, and a usage row still records the attempt.
    Rejected {
        rejection: Rejection,
        status: u16,
        body: Vec<u8>,
        usage_recorded: bool,
    },
}

impl ProxyOutcome {
    /// Whether a usage row was recorded for this outcome (the
    /// wiring's assertion).
    pub fn usage_recorded(&self) -> bool {
        match self {
            ProxyOutcome::Delivered { usage_recorded, .. }
            | ProxyOutcome::Rejected { usage_recorded, .. } => *usage_recorded,
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            ProxyOutcome::Delivered { status, .. } => *status,
            ProxyOutcome::Rejected { status, .. } => *status,
        }
    }

    /// The outcome's body, redaction already applied.
    pub fn body(&self) -> &[u8] {
        match self {
            ProxyOutcome::Delivered { body, .. } => body,
            ProxyOutcome::Rejected { body, .. } => body,
        }
    }
}

/// The credential proxy over one shared store. Handle one proxied
/// request at a time — the request body is the caller's stream.
pub struct ProxyService {
    /// The credential store (shared with the runner under one mutex).
    pub store: Arc<Mutex<CredentialStore>>,
    /// The lease gate: published snapshots, no per-message locks.
    pub gate: LeaseGate,
    /// The provider transport.
    pub transport: Box<dyn ProviderTransport>,
    /// The master key source for opening the leased token.
    pub key: KeySource,
    /// The request-body cap.
    pub max_body_bytes: usize,
}

impl ProxyService {
    /// A service over `store` with `transport` and the default cap.
    pub fn new(
        store: Arc<Mutex<CredentialStore>>,
        gate: LeaseGate,
        transport: Box<dyn ProviderTransport>,
        key: KeySource,
    ) -> ProxyService {
        ProxyService {
            store,
            gate,
            transport,
            key,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Handle one proxied request for `lease_id` (issue #102's proxy
    /// endpoint): check the lease, stream the body under the cap,
    /// inject the leased credential, forward, keep the token out of
    /// everything that comes back, record the usage row. Never panics
    /// on a bad request — every failure is a `Rejected` outcome.
    pub fn handle(
        &mut self,
        lease_id: &str,
        method: &str,
        target: &str,
        headers: Vec<(String, String)>,
        body: &mut dyn Read,
        now: f64,
    ) -> ProxyOutcome {
        // 1. The lease gate — the cached snapshot, no per-message lock.
        let check = self.gate.check(lease_id, now);
        if let LeaseCheck::Denied(why) = check {
            let recorded = self
                .record(lease_id, 0, &format!("rejected:{why}"), now)
                .is_ok();
            return Rejection::Lease(why.to_string()).into_outcome(recorded);
        }

        // 2. Stream the body under the hard cap.
        let payload = match read_capped(body, self.max_body_bytes) {
            Ok(payload) => payload,
            Err(BodyError::TooLarge { cap, read }) => {
                let recorded = self
                    .record(lease_id, read, "rejected:body-too-large", now)
                    .is_ok();
                return Rejection::BodyTooLarge { cap, read }.into_outcome(recorded);
            }
            Err(BodyError::Io(msg)) => {
                let recorded = self
                    .record(lease_id, 0, "rejected:body-read-failed", now)
                    .is_ok();
                return Rejection::Upstream(msg).into_outcome(recorded);
            }
        };

        // 3. Open the leased credential (the pinned version).
        let token = {
            let store = self.store.lock().unwrap_or_else(|p| p.into_inner());
            store.lease_token(lease_id, &self.key)
        };
        let token = match token {
            Ok(token) => token,
            Err(e) => {
                let detail = match &e {
                    CredError::Revoked => "the credential is revoked".to_string(),
                    CredError::Revalidating => {
                        "the lease awaits revalidation after an owner rotation".to_string()
                    }
                    other => format!("the leased token failed to open ({other})"),
                };
                let recorded = self
                    .record(lease_id, payload.len(), "rejected:lease-token", now)
                    .is_ok();
                return Rejection::LeaseToken(detail).into_outcome(recorded);
            }
        };
        let secrets = vec![token.clone()];

        // 4. Build the provider request: the inbound caller's
        // credentials are stripped (the proxy speaks for the lease),
        // the leased credential injected.
        let mut out_headers: Vec<(String, String)> = headers
            .into_iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("authorization")
                    && !k.eq_ignore_ascii_case("cookie")
                    && !k.eq_ignore_ascii_case("x-api-key")
            })
            .collect();
        out_headers.push(("Authorization".to_string(), format!("Bearer {token}")));

        // 5. Forward.
        let answer = self.transport.send(UpstreamRequest {
            method: method.to_string(),
            target: target.to_string(),
            headers: out_headers,
            body: payload,
        });

        match answer {
            Ok(response) => {
                // 6. Redirects are refused, never followed: the lease
                // must not travel to a destination the request never
                // named.
                if (300..400).contains(&response.status) {
                    let recorded = self.record(lease_id, 0, "rejected:redirect", now).is_ok();
                    return Rejection::Redirect(response.status).into_outcome(recorded);
                }
                // 7. Everything that goes back is redacted first. The
                // proxy's answer carries the JSON body only — upstream
                // headers (Location, Set-Cookie, the provider's own
                // Authorization echoes) are dropped wholesale, redacted
                // by omission; [`redact_response`] covers the channel
                // itself for callers that forward headers.
                let (body_out, _header_out) =
                    redact_response(&response.body, &response.headers, &secrets);
                let recorded =
                    self.record_delivered(lease_id, &response.body, response.status, now);
                ProxyOutcome::Delivered {
                    status: response.status,
                    body: body_out,
                    usage_recorded: recorded,
                }
            }
            Err(e) => {
                // 8. The transport error is redacted twice over: it is
                // built token-free, and scrubbed anyway.
                let detail = redact(&e.0, &secrets);
                let detail = redact(&detail, &[token]);
                let recorded = self
                    .record(lease_id, 0, "rejected:upstream-error", now)
                    .is_ok();
                Rejection::Upstream(detail).into_outcome(recorded)
            }
        }
    }

    fn record(
        &mut self,
        lease_id: &str,
        request_bytes: usize,
        status: &str,
        now: f64,
    ) -> Result<(), CredError> {
        let mut store = self.store.lock().unwrap_or_else(|p| p.into_inner());
        store.record_usage(lease_id, request_bytes, status, now)
    }

    /// The delivered request's usage record (issue #283): one store
    /// lock resolves the lease's provider, parses the provider's raw
    /// usage report off the response body and normalizes it at the
    /// adapter boundary into the four disjoint buckets — the point
    /// where provider semantics diverge is this boundary, so the store
    /// receives buckets that never double count. A body that parses to
    /// no usage object records the row without a `tokens` field; a
    /// provider the normalization cannot spell records the visible
    /// zero buckets, never a guess.
    fn record_delivered(&mut self, lease_id: &str, body: &[u8], status: u16, now: f64) -> bool {
        let mut store = self.store.lock().unwrap_or_else(|p| p.into_inner());
        let provider = store.lease_provider(lease_id).unwrap_or_default();
        let usage = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|doc| doc.get("usage").cloned());
        let tokens = usage
            .as_ref()
            .map(|raw| spiral_core::usage::normalize_usage(&provider, raw));
        store
            .record_usage_tokens(
                lease_id,
                0,
                &format!("status:{status}"),
                now,
                (!provider.is_empty()).then_some(provider),
                tokens,
            )
            .is_ok()
    }

    /// The gate's refresh count (the availability evidence).
    pub fn refreshes(&self) -> u64 {
        self.gate.refresh_count()
    }
}

impl Rejection {
    fn into_outcome(self, usage_recorded: bool) -> ProxyOutcome {
        let status = self.status();
        let body = serde_json::to_vec(&serde_json::json!({
            "rejected": self.kind(),
            "detail": match &self {
                Rejection::Lease(d) => serde_json::json!(d),
                Rejection::BodyTooLarge { cap, read } =>
                    serde_json::json!(format!("request body exceeds the {cap}-byte cap ({read} bytes read)")),
                Rejection::LeaseToken(d) => serde_json::json!(d),
                Rejection::Redirect(s) =>
                    serde_json::json!(format!("the provider answered {s}; the proxy never follows redirects")),
                Rejection::Upstream(d) => serde_json::json!(d),
            },
        }))
        .unwrap_or_else(|_| b"{\"rejected\":\"serialisation\"}".to_vec());
        ProxyOutcome::Rejected {
            rejection: self,
            status,
            body,
            usage_recorded,
        }
    }
}

/// The store handle the runner and the proxy share.
pub type CredHandle = Arc<Mutex<CredentialStore>>;

// ----------------------------------------------------------- tickets

/// The runner's proxy configuration (issue #102): where the store
/// lives, which credential the runs lease, and how long a lease lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    /// The credential store's JSON file.
    pub store_path: PathBuf,
    /// The credential every run leases.
    pub credential_id: String,
    /// The master key source (environment variable or key file).
    pub key: KeySource,
    /// The lease TTL in seconds.
    pub ttl_seconds: u64,
}

/// Why a run could not get or keep its lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseFail {
    /// The store refused (revoked credential, expired, bad state) —
    /// nothing was created or the lease was already reclaimed.
    Store(CredError),
    /// The runner could not confirm start; the receipt was never
    /// sent.
    Receipt(CredError),
}

impl LeaseFail {
    /// The reason text the run's failure outcome carries.
    pub fn reason(&self) -> String {
        match self {
            LeaseFail::Store(e) => e.to_string(),
            LeaseFail::Receipt(e) => format!("the receipt was refused: {e}"),
        }
    }
}

/// The runner's lease ticket (issue #102's receipt handshake): the
/// runner acquires before it starts, sends the receipt when it has
/// started (only then is the lease active — the state the server
/// calls "the run is live"), and releases when the run finishes or is
/// cancelled. Dropping the ticket without releasing releases it
/// best-effort — an orphaned lease is a bug, never a state.
pub struct LeaseTicket {
    store: CredHandle,
    lease_id: Option<String>,
    credential_id: String,
    key: KeySource,
    /// The plaintext token, opened at receipt time — the redaction
    /// secret for anything the run records while leased.
    secrets: Vec<String>,
    released: bool,
}

impl LeaseTicket {
    /// Acquire a lease for `run_id` (issue #102: each agent run
    /// requests a lease before starting) — the config's default
    /// credential.
    pub fn acquire(config: &ProxyConfig, run_id: u64, now: f64) -> Result<LeaseTicket, LeaseFail> {
        Self::acquire_credential(config, &config.credential_id, run_id, now)
    }

    /// Acquire a lease for `run_id` on an explicit credential (issue
    /// #107's rotation pin: the dequeued run leases the assigned
    /// member's credential, pinning the run's credential ownership to
    /// that agent). [`LeaseTicket::acquire`] is this with the config's
    /// default credential.
    pub fn acquire_credential(
        config: &ProxyConfig,
        credential_id: &str,
        run_id: u64,
        now: f64,
    ) -> Result<LeaseTicket, LeaseFail> {
        let store: CredHandle = Arc::new(Mutex::new(
            CredentialStore::open(&config.store_path).map_err(LeaseFail::Store)?,
        ));
        Self::acquire_over(
            store,
            credential_id,
            &config.key,
            config.ttl_seconds,
            run_id,
            now,
        )
    }

    /// Acquire over an already-open store (the tests' and the
    /// daemon's mode — one store, many runs).
    pub fn acquire_over(
        store: CredHandle,
        credential_id: &str,
        key: &KeySource,
        ttl_seconds: u64,
        run_id: u64,
        now: f64,
    ) -> Result<LeaseTicket, LeaseFail> {
        let lease_id = {
            let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
            inner
                .reserve_lease(credential_id, run_id, ttl_seconds, now)
                .map_err(LeaseFail::Store)?
        };
        Ok(LeaseTicket {
            store,
            lease_id: Some(lease_id),
            credential_id: credential_id.to_string(),
            key: key.clone(),
            secrets: Vec::new(),
            released: false,
        })
    }

    /// The lease id.
    pub fn lease_id(&self) -> Option<&str> {
        self.lease_id.as_deref()
    }

    /// The receipt handshake: the runner confirms it has started —
    /// the server's mark of "run active" follows only this. On
    /// success the credential's token is opened for the proxy's
    /// redaction secrets (and never for the agent's environment).
    pub fn receipt(&mut self, now: f64) -> Result<(), LeaseFail> {
        let lease_id = self
            .lease_id
            .clone()
            .ok_or(LeaseFail::Store(CredError::LeaseState(
                "the ticket has no lease",
            )))?;
        let receipt = format!("runner-receipt:{lease_id}");
        let opened = {
            let mut inner = self.store.lock().unwrap_or_else(|p| p.into_inner());
            inner
                .activate_lease(&lease_id, &receipt, now)
                .map_err(LeaseFail::Receipt)?;
            inner.lease_token(&lease_id, &self.key).ok()
        };
        self.secrets = opened.into_iter().collect();
        Ok(())
    }

    /// The redaction secrets of this lease (empty before the
    /// receipt; the runner never passes them to the agent).
    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }

    /// Redact the lease's secrets from captured text (the issue's
    /// terminal-output channel).
    pub fn redact_output(&self, text: &str) -> String {
        redact(text, &self.secrets)
    }

    /// The credential the lease rides.
    pub fn credential_id(&self) -> &str {
        &self.credential_id
    }

    /// Release the lease (run finished or cancelled): the reclaim.
    /// Idempotent; never fails the caller.
    pub fn release(&mut self, now: f64) {
        if self.released {
            return;
        }
        self.released = true;
        if let Some(lease_id) = self.lease_id.clone() {
            let mut inner = self.store.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inner.release_lease(&lease_id, now);
        }
    }

    /// Release for good (the run's final bookkeeping): consumes the
    /// ticket.
    pub fn finish(mut self, now: f64) {
        self.release(now);
    }
}

impl Drop for LeaseTicket {
    /// The orphan rule (issue #102): an unconsumed ticket releases
    /// best-effort, quietly — a dropped ticket never strands a lease.
    fn drop(&mut self) {
        self.release(0.0);
    }
}

// ------------------------------------------------------ environment

/// The env-name markers that mark a credential variable. A variable
/// whose name carries one of these (case-insensitive) is a credential
/// and never reaches a child process.
pub const CREDENTIAL_ENV_MARKERS: [&str; 9] = [
    "TOKEN",
    "KEY",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "AUTH",
    "KEYRING",
    "OAUTH",
    "APIKEY",
];

/// The safe vars every child keeps (the machine's basics).
const SAFE_ENV_ALLOW: [&str; 8] = [
    "PATH", "HOME", "SHELL", "TERM", "USER", "TZ", "LANG", "TMPDIR",
];

/// Whether an env var name is credential-shaped (issue #102: OAuth
/// tokens never appear in the agent's environment, and parent-process
/// variables contaminate the CLI's authentication context). SPIRAL_*
/// are the runner's identity vars — kept; the master-key variable is
/// NOT (its name carries KEY).
pub fn looks_credential_var(name: &str) -> bool {
    let upper = name.to_uppercase();
    if SAFE_ENV_ALLOW.contains(&upper.as_str()) {
        return false;
    }
    CREDENTIAL_ENV_MARKERS
        .iter()
        .any(|marker| upper.contains(marker))
}

/// The sanitized child environment (issue #102): the parent's
/// credential-shaped variables are stripped, the safe basics pass,
/// and the lease handles (`passthrough`) are added. Returns the exact
/// pairs, so tests can inspect every channel.
pub fn sanitized_env(
    parent: impl IntoIterator<Item = (String, String)>,
    passthrough: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = parent
        .into_iter()
        .filter(|(name, _)| !looks_credential_var(name))
        .collect();
    for (name, value) in passthrough {
        out.retain(|(existing, _)| existing != &name);
        out.push((name, value));
    }
    out
}

/// Strip every credential-shaped variable the parent process carries
/// from a child command (the spawn-time enforcement, issue #102: the
/// runner sanitizes the environment before spawning the agent).
pub fn strip_credential_env(cmd: &mut Command) {
    let names: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| looks_credential_var(name))
        .collect();
    for name in names {
        cmd.env_remove(&name);
    }
}

/// The lease handles a leased run's child carries (the only
/// credential-adjacent variables it ever sees — an id and the loopback
/// endpoint, never a token).
pub fn lease_child_env(lease_id: &str, proxy_port: u16) -> Vec<(String, String)> {
    vec![
        ("SPIRAL_PROXY_LEASE".to_string(), lease_id.to_string()),
        (
            "SPIRAL_PROXY_BASE".to_string(),
            format!("http://127.0.0.1:{proxy_port}"),
        ),
    ]
}
