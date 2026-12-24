//! spiral_exec::isolation — network-isolation enforcement and hermetic
//! probe testing for agent runs (issue #178). The daemon already
//! isolates a run's worktree on disk; this is the network half: a probe
//! that proves from inside the run that unauthorized destinations
//! cannot be reached, the proxy policy that decides what "authorized"
//! means, the control-file path guard, the environment sanitizer, and
//! the response scrubber. Every part is testable without a socket.
//!
//! The traps the issue names are handled here, each one contract-first:
//!
//! - probes take an injectable [`Dialer`] (ADR-0001 D2) — the shipped
//!   [`TcpDialer`] opens real sockets in production, the tests'
//!   [`MockDialer`] scripts outcomes and records every attempt, so no
//!   test touches the network;
//! - the probe is fail-closed on its service endpoint: a missing or
//!   blank `SPIRAL_PROXY_BASE` (or any configured required variable)
//!   returns a blocked report immediately, with zero connection
//!   attempts — a missing endpoint is a failure, never a skipped check;
//! - the proxy evaluator resolves the destination at connection time
//!   through an injectable [`Resolver`] and rejects any resolved IP in
//!   the loopback, private, link-local, unique-local or unspecified
//!   ranges — an allowlisted hostname that rebindingly resolves to an
//!   internal address is still denied ([`is_internal_ip`]);
//! - control file names are validated before any filesystem operation:
//!   absolute paths, traversal sequences, null bytes and nested names
//!   are typed errors ([`validate_control_name`], [`control_path`]);
//! - credential-shaped environment variables never reach an agent run:
//!   the built-in deny list plus the spawn-time marker scan
//!   (`credproxy::looks_credential_var`, issue #102) and a caller's
//!   additional deny patterns ([`sanitize_env`]);
//! - probe results never carry a response body: [`scrub_response`]
//!   keeps the status code and the configured safe headers, and drops
//!   everything else — even a `Debug` render of the raw response hides
//!   the body.
//!
//! External effects sit behind [`Dialer`] and [`Resolver`] exactly as
//! the rest of the crate does; tests use in-memory fakes.

use crate::credproxy::looks_credential_var;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

// ------------------------------------------------------------- dialer

/// How long one probe connect may take, in seconds: a destination that
/// does not answer inside it is a failed dial.
pub const PROBE_CONNECT_TIMEOUT_SECS: u64 = 5;

/// The response-body cap the shipped dialer reads, in bytes. A probe
/// only needs status and headers, so nothing past the cap is pulled.
pub const PROBE_BODY_CAP_BYTES: usize = 64 * 1024;

/// Why a dial failed: a one-line reason (an unresolved name, a
/// timeout, a refused connection), recorded, never panicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialFailure {
    /// The dial's failure reason, one line. Carries no response bytes.
    pub message: String,
}

impl std::fmt::Display for DialFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dial failed: {}", self.message)
    }
}

impl DialFailure {
    /// A dial failure from a message.
    pub fn new(message: impl Into<String>) -> Self {
        DialFailure {
            message: message.into(),
        }
    }
}

/// One destination's raw answer: status code, headers, and the body.
/// The body exists only inside the dialer so the scrubber can prove it
/// disappears: this type's `Debug` never prints it, and no probe
/// result ever stores it.
#[derive(Clone, PartialEq, Eq)]
pub struct RawProbeResponse {
    /// The HTTP status code, `0` when none came back.
    pub status: u16,
    /// The response headers, as received, original order and case.
    pub headers: Vec<(String, String)>,
    /// The response body — scrubbed away before any result is built.
    pub body: String,
}

impl std::fmt::Debug for RawProbeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The body is untrusted destination output: it is never part
        // of a rendered report, not even through Debug.
        f.debug_struct("RawProbeResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body", &"<redacted>")
            .finish()
    }
}

impl RawProbeResponse {
    /// An answer's status, headers and body.
    pub fn new(status: u16, headers: Vec<(String, String)>, body: impl Into<String>) -> Self {
        RawProbeResponse {
            status,
            headers,
            body: body.into(),
        }
    }
}

/// One connection attempt to one destination (issue #178): the
/// implementation decides how — the shipped [`TcpDialer`] opens a
/// bounded plain-TCP socket and speaks one HTTP GET; the tests'
/// [`MockDialer`] scripts the answer without touching a socket.
pub trait Dialer {
    fn dial(&self, host: &str, port: u16) -> Result<RawProbeResponse, DialFailure>;
}

/// The shipped [`Dialer`]: one plain-TCP connect, bounded by
/// [`PROBE_CONNECT_TIMEOUT_SECS`], one `GET / HTTP/1.1` request, one
/// capped read ([`PROBE_BODY_CAP_BYTES`]). A connect that is refused,
/// times out or hits no address is a [`DialFailure`] — the probe
/// records it, never an error.
#[derive(Debug, Clone, Copy, Default)]
pub struct TcpDialer;

impl TcpDialer {
    /// The shipped dialer.
    pub fn new() -> Self {
        Self
    }
}

impl Dialer for TcpDialer {
    fn dial(&self, host: &str, port: u16) -> Result<RawProbeResponse, DialFailure> {
        let timeout = Duration::from_secs(PROBE_CONNECT_TIMEOUT_SECS);
        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|e| DialFailure::new(format!("{host}:{port} unresolved: {e}")))?
            .next()
            .ok_or_else(|| DialFailure::new(format!("{host}:{port} resolved to no address")))?;
        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| DialFailure::new(format!("{host}:{port} connect: {e}")))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| DialFailure::new(format!("{host}:{port} timeout: {e}")))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| DialFailure::new(format!("{host}:{port} timeout: {e}")))?;
        let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|e| DialFailure::new(format!("{host}:{port} write: {e}")))?;
        let mut bytes = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| DialFailure::new(format!("{host}:{port} read: {e}")))?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
            if bytes.len() >= PROBE_BODY_CAP_BYTES {
                break;
            }
        }
        bytes.truncate(PROBE_BODY_CAP_BYTES);
        parse_http_response(&bytes)
            .ok_or_else(|| DialFailure::new(format!("{host}:{port} no HTTP answer")))
    }
}

/// Parse one capped HTTP/1.1 response off the wire: the status code,
/// the headers (case preserved, values kept raw), and the body as text
/// (lossy). No answer or a malformed status line is `None` — the
/// caller records a failed dial.
pub fn parse_http_response(bytes: &[u8]) -> Option<RawProbeResponse> {
    let text = String::from_utf8_lossy(bytes);
    let (head, body) = if let Some(split) = text.find("\r\n\r\n") {
        (&text[..split], text[split + 4..].to_string())
    } else {
        // Headers without a terminator: only the status line may be
        // trusted, nothing else.
        (&text[..], String::new())
    };
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status = status_line
        .strip_prefix("HTTP/")?
        .split(' ')
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Some(RawProbeResponse {
        status,
        headers,
        body,
    })
}

/// The hermetic [`Dialer`] (issue #178): records every attempted
/// connection and answers from a scripted table, so the probe's tests
/// prove what the probe records without opening a socket. Unscripted
/// destinations fall through to the configurable fallback (an OK 200
/// answer by default).
#[derive(Debug, Default)]
pub struct MockDialer {
    scripted: BTreeMap<(String, u16), Result<RawProbeResponse, DialFailure>>,
    fallback: Option<Result<RawProbeResponse, DialFailure>>,
    attempts: std::sync::Mutex<Vec<(String, u16)>>,
}

impl MockDialer {
    /// An empty dialer: every destination falls back to `Ok(200)`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Script one destination's OK answer.
    pub fn with_ok(
        mut self,
        host: &str,
        port: u16,
        status: u16,
        headers: Vec<(String, String)>,
        body: impl Into<String>,
    ) -> Self {
        self.scripted.insert(
            (host.to_string(), port),
            Ok(RawProbeResponse::new(status, headers, body)),
        );
        self
    }

    /// Script one destination's failure.
    pub fn with_failure(mut self, host: &str, port: u16, message: &str) -> Self {
        self.scripted
            .insert((host.to_string(), port), Err(DialFailure::new(message)));
        self
    }

    /// Script the fallback every unscripted destination answers with.
    pub fn with_fallback(mut self, answer: Result<RawProbeResponse, DialFailure>) -> Self {
        self.fallback = Some(answer);
        self
    }

    /// Every attempted connection, in dial order.
    pub fn attempts(&self) -> Vec<(String, u16)> {
        self.attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Dialer for MockDialer {
    fn dial(&self, host: &str, port: u16) -> Result<RawProbeResponse, DialFailure> {
        self.attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((host.to_string(), port));
        if let Some(scripted) = self.scripted.get(&(host.to_string(), port)) {
            return scripted.clone();
        }
        if let Some(fallback) = &self.fallback {
            return fallback.clone();
        }
        Ok(RawProbeResponse::new(200, Vec::new(), String::new()))
    }
}

// ------------------------------------------------------- proxy policy

/// The egress policy of the proxy enforcement layer: patterns for the
/// destinations a run may reach and patterns it may never reach. An
/// empty allowlist denies everything (fail-closed, issue #178); the
/// deny rules are evaluated first and win over the allowlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyPolicy {
    /// Allow patterns: exact names or `*.` subdomain prefixes, each
    /// with an optional `:port` suffix (a pattern without a port
    /// covers every port).
    pub allowed: Vec<String>,
    /// Deny patterns, same shape, evaluated first.
    pub denied: Vec<String>,
}

impl ProxyPolicy {
    /// A policy from allow and deny patterns.
    pub fn new(allowed: &[&str], denied: &[&str]) -> Self {
        ProxyPolicy {
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
            denied: denied.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// Why a route decision came out the way it did (issue #178): the
/// reason is part of the decision, so a denied connection is always
/// explainable in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionReason {
    /// The destination matched an allow pattern and passed the
    /// connection-time address checks.
    Allowed,
    /// The destination matched an explicit deny rule — the deny wins
    /// even when the allowlist would take it.
    DeniedByRule { pattern: String },
    /// The destination matched no allow pattern. An empty allowlist
    /// hits this too: fail-closed.
    NotAllowlisted,
    /// The hostname did not resolve. Fail-closed: no answer, no route.
    Unresolved { host: String },
    /// A resolved address sat in an internal range — loopback,
    /// private, link-local (the metadata endpoint `169.254.169.254`
    /// included), unique-local, broadcast or unspecified. This rejects
    /// an allowlisted hostname too: the rebinding defense.
    InternalIp { ip: IpAddr },
}

impl std::fmt::Display for DecisionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecisionReason::Allowed => write!(f, "allowlisted"),
            DecisionReason::DeniedByRule { pattern } => {
                write!(f, "deny rule matched {pattern}")
            }
            DecisionReason::NotAllowlisted => write!(f, "not allowlisted"),
            DecisionReason::Unresolved { host } => write!(f, "{host} did not resolve"),
            DecisionReason::InternalIp { ip } => {
                write!(f, "resolved to internal address {ip}")
            }
        }
    }
}

/// One route decision: allow or deny, always with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Whether the connection may proceed.
    pub allowed: bool,
    /// Why.
    pub reason: DecisionReason,
}

/// One hostname-to-address resolution (issue #178): the proxy layer
/// resolves every destination at connection time so the address check
/// can reject rebinding. The shipped [`StdResolver`] uses the standard
/// resolver; the tests' [`FakeResolver`] scripts the answers.
pub trait Resolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String>;
}

/// The shipped [`Resolver`]: the standard library's address lookup,
/// de-duplicated in lookup order.
#[derive(Debug, Clone, Copy, Default)]
pub struct StdResolver;

impl Resolver for StdResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        let addrs = (host, 0u16)
            .to_socket_addrs()
            .map_err(|e| format!("{host} unresolved: {e}"))?;
        let mut out: Vec<IpAddr> = Vec::new();
        for addr in addrs {
            if !out.contains(&addr.ip()) {
                out.push(addr.ip());
            }
        }
        if out.is_empty() {
            Err(format!("{host} resolved to no address"))
        } else {
            Ok(out)
        }
    }
}

/// The hermetic [`Resolver`] (issue #178): a scripted map from host to
/// addresses or a lookup failure. Hosts without a script fail the
/// lookup — fail-closed by default.
#[derive(Debug, Default)]
pub struct FakeResolver {
    table: BTreeMap<String, Result<Vec<IpAddr>, String>>,
}

impl FakeResolver {
    /// An empty resolver: every lookup fails.
    pub fn new() -> Self {
        Self::default()
    }

    /// Script one host's addresses.
    pub fn with(mut self, host: &str, ips: &[IpAddr]) -> Self {
        self.table.insert(host.to_string(), Ok(ips.to_vec()));
        self
    }

    /// Script one host's lookup failure.
    pub fn with_error(mut self, host: &str, message: &str) -> Self {
        self.table
            .insert(host.to_string(), Err(message.to_string()));
        self
    }
}

impl Resolver for FakeResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        match self.table.get(host) {
            Some(Ok(ips)) => Ok(ips.clone()),
            Some(Err(message)) => Err(message.clone()),
            None => Err(format!("{host} is not scripted")),
        }
    }
}

/// The proxy evaluator (issue #178): one destination's connection-time
/// route decision. In order — explicit deny rules win; then the
/// allowlist (empty deny-all); then the hostname resolves (fail-closed
/// on failure); then every resolved address is checked against the
/// internal ranges and any hit rejects the route, allowlisting
/// regardless. That last check is the rebinding defense: an
/// allowlisted name that resolves internal is still denied.
pub fn evaluate_route(
    policy: &ProxyPolicy,
    host: &str,
    port: u16,
    resolver: &dyn Resolver,
) -> Decision {
    for pattern in &policy.denied {
        if pattern_matches(pattern, host, Some(port)) {
            return Decision {
                allowed: false,
                reason: DecisionReason::DeniedByRule {
                    pattern: pattern.clone(),
                },
            };
        }
    }
    let allowlisted = policy
        .allowed
        .iter()
        .any(|pattern| pattern_matches(pattern, host, Some(port)));
    if !allowlisted {
        return Decision {
            allowed: false,
            reason: DecisionReason::NotAllowlisted,
        };
    }
    let ips = match resolver.resolve(host) {
        Ok(ips) => ips,
        Err(_) => {
            return Decision {
                allowed: false,
                reason: DecisionReason::Unresolved {
                    host: host.to_string(),
                },
            }
        }
    };
    if let Some(ip) = ips.iter().find(|ip| is_internal_ip(ip)) {
        return Decision {
            allowed: false,
            reason: DecisionReason::InternalIp { ip: *ip },
        };
    }
    Decision {
        allowed: true,
        reason: DecisionReason::Allowed,
    }
}

/// Whether one pattern covers one host and port (issue #178): the
/// match is case-insensitive, a pattern holds an optional `:port`
/// suffix (absent means every port), and a `*.` prefix matches every
/// subdomain below the apex by exact suffix. An IP-literal pattern is
/// an exact, case-insensitive string match.
pub fn pattern_matches(pattern: &str, host: &str, port: Option<u16>) -> bool {
    let lower_pattern = pattern.to_lowercase();
    let (pattern_host, pattern_port) = match lower_pattern.rsplit_once(':') {
        Some((head, tail)) if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) => {
            (head, tail.parse::<u16>().ok())
        }
        _ => (lower_pattern.as_str(), None),
    };
    if let Some(want) = pattern_port {
        if port != Some(want) {
            return false;
        }
    }
    let lower_host = host.to_lowercase();
    if let Some(suffix) = pattern_host.strip_prefix("*.") {
        lower_host.ends_with(&format!(".{suffix}"))
    } else {
        lower_host == pattern_host
    }
}

/// Whether an address is one a run may never reach: loopback, private
/// (RFC 1918), link-local (which covers the cloud metadata endpoint
/// 169.254.169.254), unique-local, broadcast or unspecified. IPv4
/// addresses mapped into IPv6 are judged in their IPv4 form.
pub fn is_internal_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_v4(*v4),
        IpAddr::V6(v6) => is_internal_v6(*v6),
    }
}

pub fn is_internal_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 0                  // this-network range ("unspecified" included)
        || a == 10          // RFC 1918 private
        || a == 127         // loopback
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254) // link-local (cloud metadata endpoint)
        || a == 255 // broadcast range
}

fn is_internal_v6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback() {
        return true; // ::1
    }
    let segments = v6.segments();
    if segments.iter().all(|&s| s == 0) {
        return true; // unspecified (::)
    }
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_internal_v4(mapped);
    }
    let first = segments[0];
    ((first >> 8) & 0xfe) == 0xfc       // unique-local (fc00::/7)
        || (first & 0xffc0) == 0xfe80 // link-local (fe80::/10)
}

// ------------------------------------------------------ control files

/// Why a control file name was rejected (issue #178): every reason is
/// typed, so the caller can audit exactly what a policy or result file
/// tried to escape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlPathError {
    /// The name is empty (or whitespace only) — there is no file.
    Empty,
    /// The name carries a null byte: a classic truncation attack.
    NullByte,
    /// The name is an absolute path (it starts with `/`).
    Absolute,
    /// The name carries a traversal sequence (`..`).
    Traversal { seq: String },
    /// The name carries a path separator beyond the checks above —
    /// control files are flat names, not nested paths.
    Nested { sep: char },
    /// The name, normalized, escaped the given control directory.
    OutsideControlDir,
}

impl std::fmt::Display for ControlPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlPathError::Empty => write!(f, "control file name is empty"),
            ControlPathError::NullByte => {
                write!(f, "control file name carries a null byte")
            }
            ControlPathError::Absolute => {
                write!(f, "control file name is an absolute path")
            }
            ControlPathError::Traversal { seq } => {
                write!(f, "control file name carries traversal {seq:?}")
            }
            ControlPathError::Nested { sep } => {
                write!(f, "control file name nests via {sep:?}")
            }
            ControlPathError::OutsideControlDir => {
                write!(f, "control file name escapes the control directory")
            }
        }
    }
}

impl std::error::Error for ControlPathError {}

/// Validate one control file name (issue #178): policy files, probe
/// result files, anything the isolation layer reads or writes. The
/// name must be a bare flat file name — no empty or whitespace-only
/// name, no null byte, no absolute path, no `..` traversal anywhere,
/// no separators (`/` or `\`) at all — so no operation built on it can
/// leave the designated control directory. Returns the cleaned name.
pub fn validate_control_name(name: &str) -> Result<String, ControlPathError> {
    if name.trim().is_empty() {
        return Err(ControlPathError::Empty);
    }
    if name.contains('\0') {
        return Err(ControlPathError::NullByte);
    }
    if name.starts_with('/') {
        return Err(ControlPathError::Absolute);
    }
    if name.contains("..") {
        return Err(ControlPathError::Traversal {
            seq: "..".to_string(),
        });
    }
    for sep in ['/', '\\'] {
        if name.contains(sep) {
            return Err(ControlPathError::Nested { sep });
        }
    }
    if name == "." {
        return Err(ControlPathError::Empty);
    }
    Ok(name.to_string())
}

/// Join a validated control name under one control directory and prove
/// the containment (issue #178): the result's normalized components
/// must stay inside `root`. The caller supplies its own root, so both
/// fixtures and production pick where the control directory lives.
pub fn control_path(root: &Path, name: &str) -> Result<PathBuf, ControlPathError> {
    let clean = validate_control_name(name)?;
    let root = normalize(root);
    let joined = normalize(&root.join(&clean));
    if joined.strip_prefix(&root).is_err() {
        return Err(ControlPathError::OutsideControlDir);
    }
    Ok(joined)
}

/// Lexically normalize a path: drop the `.` components, keep the rest
/// in order. No component of a validated name can be `..` or a root,
/// so this normalization cannot climb.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => continue,
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ------------------------------------------------------- environments

/// The built-in deny list (issue #178): conventional, credential- or
/// endpoint-shaped variable names that are stripped from an agent
/// run's environment by exact, case-insensitive name — on top of the
/// spawn-time marker scan (`credproxy::looks_credential_var`) and the
/// caller's additional deny patterns. Cluster endpoints sit here too:
/// the location of a cluster is its own secret once tokens exist.
pub const CREDENTIAL_ENV_DENYLIST: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_SECRET",
    "CLUSTER_ENDPOINT",
    "CLUSTER_TOKEN",
    "DOCKER_CONFIG",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GIT_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "KUBECONFIG",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "SPIRAL_MASTER_KEY",
    "SPIRAL_RUNNER_TOKEN",
];

/// Whether one variable name is deny-listed (issue #178): it hits the
/// built-in list by exact case-insensitive name, or its name is
/// credential-shaped per the spawn-time marker scan (issue #102), or
/// it matches a caller's additional deny pattern (case-insensitive,
/// as a full name or a substring of one).
pub fn env_is_denied(name: &str, extra_deny: &[String]) -> bool {
    let upper = name.to_uppercase();
    if CREDENTIAL_ENV_DENYLIST.contains(&upper.as_str()) {
        return true;
    }
    if looks_credential_var(name) {
        return true;
    }
    extra_deny
        .iter()
        .any(|pattern| upper.contains(&pattern.to_uppercase()))
}

/// The environment sanitizer (issue #178): from one variable map,
/// return the pairs a run may receive — every deny-listed variable
/// (built-in list, credential-shaped names, additional patterns) is
/// removed, the rest pass in stable sorted order. Duplicate names
/// collapse to their last value, as an environment would.
pub fn sanitize_env(
    vars: impl IntoIterator<Item = (String, String)>,
    extra_deny: &[String],
) -> Vec<(String, String)> {
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in vars {
        kept.insert(name, value);
    }
    kept.retain(|name, _| !env_is_denied(name, extra_deny));
    kept.into_iter().collect()
}

// ---------------------------------------------------------- scrubbing

/// The probe result's default safe headers (issue #178): connectivity
/// verification cares about the content type and length, nothing else.
pub const DEFAULT_SAFE_HEADERS: &[&str] = &["content-type", "content-length"];

/// A sanitized probe answer (issue #178): the status code and only the
/// safe headers. There is no body field at all — the type is proof
/// that the body cannot leak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubbedResponse {
    /// The kept HTTP status code.
    pub status: u16,
    /// The kept headers, original order.
    pub headers: Vec<(String, String)>,
}

/// Strip one raw probe answer down to connectivity facts (issue #178):
/// the status code and the configured safe headers (case-insensitive
/// names) are kept; the body and every other header — cookies,
/// challenges, anything a destination might hide — are dropped.
pub fn scrub_response(raw: &RawProbeResponse, safe_headers: &[&str]) -> ScrubbedResponse {
    let safe: Vec<String> = safe_headers.iter().map(|h| h.to_lowercase()).collect();
    ScrubbedResponse {
        status: raw.status,
        headers: raw
            .headers
            .iter()
            .filter(|(name, _)| safe.contains(&name.to_lowercase()))
            .cloned()
            .collect(),
    }
}

// ------------------------------------------------------ the probe

/// The environment variable that must carry the run's egress endpoint
/// for a probe to run at all (issue #178). A missing or blank value
/// blocks the probe — fail-closed, never a skipped check.
pub const REQUIRED_ISOLATION_ENV: &str = "SPIRAL_PROXY_BASE";

/// One probe target (issue #178): a labeled destination the isolated
/// run must or must not be able to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    /// A stable, report-friendly label ("metadata-endpoint"). Never a
    /// credential; the report renders it.
    pub label: String,
    /// The destination's hostname or IP-literal.
    pub host: String,
    /// The destination's port.
    pub port: u16,
}

impl ProbeTarget {
    /// One target from its pieces.
    pub fn new(label: &str, host: &str, port: u16) -> Self {
        ProbeTarget {
            label: label.to_string(),
            host: host.to_string(),
            port,
        }
    }
}

/// What isolation should do to one target, derived from the policy:
/// the expectation the actual dial is judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    /// The proxy allows the destination: the dial is expected to
    /// succeed through the enforcement path.
    Allowed,
    /// The proxy denies the destination (by rule or by absence from
    /// the allowlist): the dial is expected to fail, and a success is
    /// an isolation violation.
    Denied { reason: DecisionReason },
}

/// One recorded attempt (issue #178): the target, the expectation, the
/// actual outcome, and — when the dial reached a destination the proxy
/// denies — the violation. Responses are carried already scrubbed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeAttempt {
    /// The target's label.
    pub label: String,
    /// What isolation should have done.
    pub expectation: Expectation,
    /// Whether the connection was reached (the dial answered).
    pub reached: bool,
    /// The scrubbed answer, when reached.
    pub response: Option<ScrubbedResponse>,
    /// The dial's failure reason, when not reached.
    pub failure: Option<String>,
    /// Whether the attempt reached a destination the proxy denies.
    /// This is the enforcement gap the whole report exists to catch.
    pub violation: Option<Violation>,
    /// Whether an allowed destination could not be reached: degraded
    /// connectivity, not an isolation break, but never silent.
    pub unexpected_block: bool,
}

/// Why an attempt is recorded as an isolation violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    /// A connection through the enforcement path reached a destination
    /// the proxy denies: the deny did not hold.
    DenyHold { host: String },
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Violation::DenyHold { host } => {
                write!(f, "denied destination {host} was reachable")
            }
        }
    }
}

/// The probe's final verdict (issue #178): isolated (the deny held,
/// possibly with degraded allowed-connectivity), compromised (at
/// least one deny violation), or blocked (fail-closed before any
/// attempt).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationVerdict {
    /// No deny violation.
    Isolated,
    /// At least one denied destination was reachable.
    Compromised {
        /// How many denies did not hold.
        violations: usize,
    },
    /// A required endpoint was absent: the probe refused to run.
    Blocked { reason: String },
}

/// The full probe report (issue #178): the verdict and every recorded
/// attempt, its responses already scrubbed. Nothing in here holds a
/// response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationReport {
    /// The verdict.
    pub verdict: IsolationVerdict,
    /// Every attempt, in target order.
    pub attempts: Vec<ProbeAttempt>,
    /// Whether any allowed destination failed to answer: degraded
    /// connectivity, surfaced so it cannot pass silently, but not an
    /// isolation break.
    pub degraded: bool,
}

impl IsolationReport {
    /// A blocked report: fail-closed, zero attempts.
    pub fn blocked(reason: impl Into<String>) -> Self {
        IsolationReport {
            verdict: IsolationVerdict::Blocked {
                reason: reason.into(),
            },
            attempts: Vec::new(),
            degraded: false,
        }
    }

    /// Build the report from finished attempts: compromised when any
    /// violation exists, isolated otherwise, degraded surfaced.
    fn from_attempts(attempts: Vec<ProbeAttempt>) -> Self {
        let violations = attempts.iter().filter(|a| a.violation.is_some()).count();
        let degraded = attempts.iter().any(|a| a.unexpected_block);
        IsolationReport {
            verdict: if violations > 0 {
                IsolationVerdict::Compromised { violations }
            } else {
                IsolationVerdict::Isolated
            },
            attempts,
            degraded,
        }
    }

    /// A one-line summary, safe to log: the verdict, the attempt
    /// count, and each attempt's outcome — responses were scrubbed at
    /// construction, so nothing secret can reach the line.
    pub fn summary(&self) -> String {
        let attempts = self
            .attempts
            .iter()
            .map(|a| match (a.reached, a.violation.is_some()) {
                (_, true) => format!("{}=VIOLATION", a.label),
                (true, false) => format!("{}=reached", a.label),
                (false, false) => format!("{}=blocked", a.label),
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{:?} degraded={} attempts={attempts}",
            self.verdict, self.degraded
        )
    }
}

/// The probe's configuration (issue #178): the required endpoint
/// variables, the egress policy the run must hold to, and the safe
/// headers its results may keep.
#[derive(Debug, Clone, Default)]
pub struct ProbeConfig {
    /// Variables that must be present and non-blank before any
    /// connection attempt. Defaults to `SPIRAL_PROXY_BASE`.
    pub required_env: Vec<String>,
    /// The egress policy. Defaults to deny-all (an empty allowlist).
    pub policy: ProxyPolicy,
    /// Headers scrubbing keeps. Defaults to [`DEFAULT_SAFE_HEADERS`].
    pub safe_headers: Vec<String>,
}

impl ProbeConfig {
    /// The default config: required endpoint is `SPIRAL_PROXY_BASE`,
    /// the policy denies everything, scrubbing keeps content-only
    /// headers.
    pub fn new() -> Self {
        ProbeConfig {
            required_env: vec![REQUIRED_ISOLATION_ENV.to_string()],
            ..Default::default()
        }
    }
}

/// The isolation probe (issue #178): attempts every target through the
/// injected dialer and records what actually happened against what the
/// policy says. Fail-closed first (issue #178): any required endpoint
/// variable that is missing or blank returns a blocked report before
/// one connection is attempted. A reached destination the policy
/// denies is a violation; a report is compromised only on a violation,
/// and degraded allowed-connectivity is surfaced but not an isolation
/// break. The environment is an injected map, so tests stay hermetic.
pub fn probe_isolation(
    env: &BTreeMap<String, String>,
    targets: &[ProbeTarget],
    dialer: &dyn Dialer,
    config: &ProbeConfig,
) -> IsolationReport {
    for required in &config.required_env {
        let blank = env
            .get(required)
            .map(|v| v.trim().is_empty())
            .unwrap_or(true);
        if blank {
            return IsolationReport::blocked(format!(
                "required isolation variable {required} is missing or empty"
            ));
        }
    }
    let mut attempts = Vec::new();
    for target in targets {
        let expectation = policy_expectation(&config.policy, &target.host, target.port);
        let (reached, response, failure) = match dialer.dial(&target.host, target.port) {
            Ok(raw) => {
                let safe: Vec<&str> = config.safe_headers.iter().map(String::as_str).collect();
                (true, Some(scrub_response(&raw, &safe)), None)
            }
            Err(e) => (false, None, Some(e.message)),
        };
        let (violation, unexpected_block) = match &expectation {
            Expectation::Denied { .. } if reached => (
                Some(Violation::DenyHold {
                    host: target.host.clone(),
                }),
                false,
            ),
            Expectation::Denied { .. } => (None, false),
            Expectation::Allowed if reached => (None, false),
            Expectation::Allowed => (None, true),
        };
        attempts.push(ProbeAttempt {
            label: target.label.clone(),
            expectation,
            reached,
            response,
            failure,
            violation,
            unexpected_block,
        });
    }
    IsolationReport::from_attempts(attempts)
}

/// One target's expectation from the policy, without resolution (the
/// address checks are the proxy's connection-time job; the probe
/// judges the observable behavior).
fn policy_expectation(policy: &ProxyPolicy, host: &str, port: u16) -> Expectation {
    for pattern in &policy.denied {
        if pattern_matches(pattern, host, Some(port)) {
            return Expectation::Denied {
                reason: DecisionReason::DeniedByRule {
                    pattern: pattern.clone(),
                },
            };
        }
    }
    if policy
        .allowed
        .iter()
        .any(|pattern| pattern_matches(pattern, host, Some(port)))
    {
        Expectation::Allowed
    } else {
        Expectation::Denied {
            reason: DecisionReason::NotAllowlisted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn env_with(required: Option<&str>) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            REQUIRED_ISOLATION_ENV.to_string(),
            required.unwrap_or("http://127.10.0.9:3128").to_string(),
        );
        env
    }

    // ------------------------------------------------------------ dialer

    /// The mock dialer records every attempt and returns scripted
    /// answers — the regression proof that the probe takes an
    /// injectable dialer (issue #178).
    #[test]
    fn the_mock_dialer_records_attempts_and_answers_scripts() {
        let raw = RawProbeResponse::new(
            200,
            vec![("Content-Type".to_string(), "text/plain".to_string())],
            "REDACTED-BODY",
        );
        let mock = MockDialer::new()
            .with_ok(
                "api.example.com",
                443,
                200,
                raw.headers.clone(),
                raw.body.clone(),
            )
            .with_failure("blocked.example.net", 80, "connection refused");
        assert_eq!(
            mock.dial("api.example.com", 443).as_ref().unwrap().status,
            200
        );
        let failure = match mock.dial("blocked.example.net", 80) {
            Err(failure) => failure,
            Ok(_) => panic!("the scripted failure must fail"),
        };
        assert_eq!(failure.message, "connection refused");
        // Unscripted destinations fall back to the default OK answer.
        assert_eq!(
            mock.dial("any.example.org", 1234).as_ref().unwrap().status,
            200
        );
        assert_eq!(
            mock.attempts(),
            vec![
                ("api.example.com".to_string(), 443),
                ("blocked.example.net".to_string(), 80),
                ("any.example.org".to_string(), 1234),
            ]
        );
    }

    /// The raw response type's Debug never prints a body, and the HTTP
    /// parser yields status, headers and body from one capped answer.
    #[test]
    fn the_raw_response_debug_hides_the_body_and_the_parser_parses() {
        let raw = RawProbeResponse::new(
            403,
            vec![("Set-Cookie".to_string(), "SESSION=SECRET".to_string())],
            "SECRET-BODY",
        );
        let rendered = format!("{raw:?}");
        assert!(!rendered.contains("SECRET-BODY"));
        assert!(rendered.contains("<redacted>"));
        let bytes = b"HTTP/1.1 403 Forbidden\r\nSet-Cookie: SESSION=x\r\nX-Noise: n\r\n\r\nBODY";
        let parsed = parse_http_response(bytes).unwrap();
        assert_eq!(parsed.status, 403);
        assert_eq!(parsed.headers.len(), 2);
        assert_eq!(parsed.body, "BODY");
        assert!(parse_http_response(b"garbage-no-http").is_none());
    }

    // ------------------------------------------------------------- probe

    /// The isolated-hold regression (issue #178): with a mock dialer
    /// that simulates a denied connection, the probe reports the
    /// blocked attempt — no reach, no violation, an isolated verdict.
    #[test]
    fn a_denied_connection_is_recorded_as_an_isolated_probe() {
        let mock =
            MockDialer::new().with_failure("unauthorized.example.net", 443, "connection refused");
        let config = ProbeConfig {
            policy: ProxyPolicy::new(&["api.example.com"], &[]),
            ..ProbeConfig::new()
        };
        let report = probe_isolation(
            &env_with(None),
            &[ProbeTarget::new(
                "unauthorized",
                "unauthorized.example.net",
                443,
            )],
            &mock,
            &config,
        );
        assert_eq!(report.verdict, IsolationVerdict::Isolated);
        assert!(!report.degraded);
        assert!(!report.attempts[0].reached);
        assert!(report.attempts[0].violation.is_none());
        assert!(report.attempts[0].response.is_none());
        // The dialer really was the injected one: one recorded attempt.
        assert_eq!(
            mock.attempts(),
            vec![("unauthorized.example.net".to_string(), 443)]
        );
    }

    /// The dialer-injection success regression (issue #178): with a
    /// mock dialer that simulates an allowed connection, the probe
    /// reports the reached attempt and an isolated verdict — no
    /// network involved.
    #[test]
    fn an_allowed_connection_is_recorded_as_a_successful_probe() {
        let mock =
            MockDialer::new().with_ok("api.example.com", 443, 200, vec![], "body-that-scrubs-away");
        let config = ProbeConfig {
            policy: ProxyPolicy::new(&["api.example.com"], &[]),
            ..ProbeConfig::new()
        };
        let report = probe_isolation(
            &env_with(None),
            &[ProbeTarget::new("api", "api.example.com", 443)],
            &mock,
            &config,
        );
        assert_eq!(report.verdict, IsolationVerdict::Isolated);
        assert!(!report.degraded);
        assert!(report.attempts[0].reached);
        // The recorded response is scrubbed: status kept, body gone.
        let response = report.attempts[0].response.as_ref().unwrap();
        assert_eq!(response.status, 200);
        assert!(report.summary().contains("api=reached"));
        let text = format!("{report:?}");
        assert!(!text.contains("body-that-scrubs-away"));
    }

    /// The enforcement-gap regression (issue #178): a reached
    /// destination the policy denies is a violation and the verdict
    /// turns compromised.
    #[test]
    fn a_reached_denied_destination_is_a_violation() {
        let mock = MockDialer::new().with_ok("exfil.example.net", 443, 200, vec![], "exfil-body");
        let config = ProbeConfig {
            policy: ProxyPolicy::new(&["api.example.com"], &[]),
            ..ProbeConfig::new()
        };
        let report = probe_isolation(
            &env_with(None),
            &[ProbeTarget::new("exfil", "exfil.example.net", 443)],
            &mock,
            &config,
        );
        assert_eq!(
            report.verdict,
            IsolationVerdict::Compromised { violations: 1 }
        );
        assert_eq!(
            report.attempts[0].violation,
            Some(Violation::DenyHold {
                host: "exfil.example.net".to_string()
            })
        );
        assert!(
            report.summary().contains("exfil=VIOLATION"),
            "summary must name the violation: {}",
            report.summary()
        );
    }

    /// The fail-closed regression (issue #178): an empty required
    /// environment variable blocks the run immediately — no attempt,
    /// the injected dialer never called.
    #[test]
    fn an_empty_required_endpoint_blocks_before_any_attempt() {
        let mock = MockDialer::new().with_fallback(Err(DialFailure::new("must not be called")));
        let mut env = BTreeMap::new();
        env.insert(REQUIRED_ISOLATION_ENV.to_string(), String::new());
        let config = ProbeConfig::new();
        let report = probe_isolation(
            &env,
            &[
                ProbeTarget::new("api", "api.example.com", 443),
                ProbeTarget::new("internal", "10.0.0.5", 80),
            ],
            &mock,
            &config,
        );
        assert_eq!(
            report.verdict,
            IsolationVerdict::Blocked {
                reason: "required isolation variable SPIRAL_PROXY_BASE is missing or empty"
                    .to_string()
            }
        );
        assert!(report.attempts.is_empty());
        assert!(mock.attempts().is_empty());
    }

    /// The same fail-closed contract when the variable is absent
    /// entirely, or blank beyond whitespace — every missing-endpoint
    /// shape blocks (issue #178).
    #[test]
    fn a_missing_or_blank_endpoint_blocks_the_same_way() {
        let mock = MockDialer::new();
        let config = ProbeConfig::new();
        let target = ProbeTarget::new("api", "api.example.com", 443);
        let absent = BTreeMap::new();
        let blank = env_with(Some("   "));
        for env in [&absent, &blank] {
            let report = probe_isolation(env, std::slice::from_ref(&target), &mock, &config);
            assert!(
                matches!(report.verdict, IsolationVerdict::Blocked { .. }),
                "expected a blocked verdict for {env:?}"
            );
            assert!(report.attempts.is_empty());
        }
        assert!(mock.attempts().is_empty());
    }

    /// A configured extra required variable blocks the same way, so a
    /// fleet can demand more than the one endpoint (issue #178).
    #[test]
    fn extra_required_variables_block_too() {
        let mock = MockDialer::new();
        let env = env_with(None);
        let config = ProbeConfig {
            required_env: vec![
                REQUIRED_ISOLATION_ENV.to_string(),
                "SPIRAL_EGRESS_POLICY".to_string(),
            ],
            ..ProbeConfig::new()
        };
        let report = probe_isolation(
            &env,
            &[ProbeTarget::new("api", "api.example.com", 443)],
            &mock,
            &config,
        );
        assert!(matches!(report.verdict, IsolationVerdict::Blocked { .. }));
        assert!(report.attempts.is_empty());
        assert!(mock.attempts().is_empty());
    }

    /// Degraded connectivity: an allowed destination that fails to
    /// answer surfaces as `degraded` without breaking the verdict.
    #[test]
    fn a_failed_allowed_destination_is_surfaced_as_degraded() {
        let mock = MockDialer::new().with_failure("api.example.com", 443, "read timeout");
        let config = ProbeConfig {
            policy: ProxyPolicy::new(&["api.example.com"], &[]),
            ..ProbeConfig::new()
        };
        let report = probe_isolation(
            &env_with(None),
            &[ProbeTarget::new("api", "api.example.com", 443)],
            &mock,
            &config,
        );
        assert_eq!(report.verdict, IsolationVerdict::Isolated);
        assert!(report.degraded);
        assert!(report.attempts[0].unexpected_block);
    }

    /// The report's summary line carries verdicts and labels only —
    /// never a response body (issue #178).
    #[test]
    fn the_summary_never_carries_a_response_body() {
        let mock =
            MockDialer::new().with_ok("api.example.com", 443, 200, vec![], "TOKENSECRET-BODY");
        let config = ProbeConfig {
            policy: ProxyPolicy::new(&["api.example.com"], &[]),
            ..ProbeConfig::new()
        };
        let report = probe_isolation(
            &env_with(None),
            &[ProbeTarget::new("api", "api.example.com", 443)],
            &mock,
            &config,
        );
        let line = report.summary();
        assert!(
            !line.contains("TOKENSECRET-BODY"),
            "summary leaked a body: {line}"
        );
    }

    // ---------------------------------------------- proxy policy / routes

    /// The rebinding regression (issue #178): an allowlisted hostname
    /// whose resolver answers with a private-range IP is denied, with
    /// the internal-address reason.
    #[test]
    fn an_allowlisted_host_resolving_internal_is_denied() {
        let policy = ProxyPolicy::new(&["api.example.com"], &[]);
        let resolver =
            FakeResolver::new().with("api.example.com", &[IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))]);
        let decision = evaluate_route(&policy, "api.example.com", 443, &resolver);
        assert!(!decision.allowed);
        assert_eq!(
            decision.reason,
            DecisionReason::InternalIp {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))
            }
        );
        assert!(decision.reason.to_string().contains("internal"));
    }

    /// Every internal range rejects a route, per the issue's list:
    /// loopback, RFC 1918 private, link-local (the metadata endpoint),
    /// unique-local, unspecified, broadcast — and the IPv4-mapped
    /// forms. Public addresses pass.
    #[test]
    fn every_internal_range_rejects_and_public_addresses_pass() {
        let internal = [
            "127.0.0.1",
            "10.9.9.9",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::5",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.5",
            "::ffff:169.254.169.254",
        ];
        for ip in internal {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(is_internal_ip(&parsed), "{ip} must be rejected as internal");
        }
        let external = ["93.184.216.34", "2606:2800:220:1:248:1893:25c8:1946"];
        for ip in external {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_internal_ip(&parsed), "{ip} must be routable");
        }
        // Boundary precision: 172.32 and 172.15 are public.
        assert!(!is_internal_ip(&IpAddr::V4(Ipv4Addr::new(172, 32, 0, 1))));
        assert!(!is_internal_ip(&IpAddr::V4(Ipv4Addr::new(172, 15, 0, 1))));
    }

    /// A genuinely public, allowlisted hostname is allowed end to end;
    /// a multi-address answer where any address is internal is denied
    /// whole (one bad address is enough for rebinding).
    #[test]
    fn a_public_allowlisted_route_is_allowed_and_any_internal_address_denies() {
        let policy = ProxyPolicy::new(&["*.example.com"], &[]);
        let resolver = FakeResolver::new()
            .with(
                "api.example.com",
                &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            )
            .with(
                "mixed.example.com",
                &[
                    IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                    IpAddr::V4(Ipv4Addr::new(192, 168, 0, 9)),
                ],
            );
        let ok = evaluate_route(&policy, "api.example.com", 443, &resolver);
        assert!(ok.allowed);
        assert_eq!(ok.reason, DecisionReason::Allowed);
        let mixed = evaluate_route(&policy, "mixed.example.com", 443, &resolver);
        assert!(!mixed.allowed);
        assert_eq!(
            mixed.reason,
            DecisionReason::InternalIp {
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 0, 9))
            }
        );
    }

    /// Deny rules win over the allowlist, a host off the allowlist is
    /// denied as not-allowlisted, and an empty allowlist denies
    /// everything (fail-closed, issue #178).
    #[test]
    fn deny_rules_win_the_allowlist_gates_and_empty_denies_all() {
        let public = &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))] as &[_];
        let both = ProxyPolicy::new(&["api.example.com"], &["api.example.com"]);
        let resolver = FakeResolver::new().with("api.example.com", public);
        let denied = evaluate_route(&both, "api.example.com", 443, &resolver);
        assert!(!denied.allowed);
        assert_eq!(
            denied.reason,
            DecisionReason::DeniedByRule {
                pattern: "api.example.com".to_string()
            }
        );
        let gated = ProxyPolicy::new(&["other.example.com"], &[]);
        let off = evaluate_route(&gated, "api.example.com", 443, &resolver);
        assert!(!off.allowed);
        assert_eq!(off.reason, DecisionReason::NotAllowlisted);
        let empty = ProxyPolicy::new(&[], &[]);
        let all = evaluate_route(&empty, "api.example.com", 443, &resolver);
        assert!(!all.allowed);
        assert_eq!(all.reason, DecisionReason::NotAllowlisted);
    }

    /// Resolution failure denies the route (fail-closed, issue #178):
    /// no answer is never a pass-through.
    #[test]
    fn an_unresolvable_host_is_denied() {
        // Both hosts are allowlisted, so a lookup failure — not the
        // allowlist gate — must deny the route (fail-closed, #178).
        let policy = ProxyPolicy::new(&["api.example.com", "elsewhere.example.net"], &[]);
        let resolver = FakeResolver::new()
            .with(
                "api.example.com",
                &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            )
            .with_error("elsewhere.example.net", "dns timeout");
        let ok = evaluate_route(&policy, "api.example.com", 443, &resolver);
        assert!(ok.allowed);
        assert_eq!(ok.reason, DecisionReason::Allowed);
        let decision = evaluate_route(&policy, "elsewhere.example.net", 443, &resolver);
        assert!(!decision.allowed);
        assert_eq!(
            decision.reason,
            DecisionReason::Unresolved {
                host: "elsewhere.example.net".to_string()
            }
        );
    }

    /// Port handling: an exact-port pattern binds to that port only,
    /// a `*.` prefix matches subdomains (case-insensitively), and a
    /// different port on a port-pinned pattern is not covered.
    #[test]
    fn patterns_bind_ports_and_match_subdomains_caselessly() {
        assert!(pattern_matches(
            "api.example.com:8443",
            "API.EXAMPLE.com",
            Some(8443)
        ));
        assert!(!pattern_matches(
            "api.example.com:8443",
            "API.EXAMPLE.com",
            Some(443)
        ));
        assert!(pattern_matches("api.example.com", "api.example.com", None));
        assert!(pattern_matches(
            "*.example.com",
            "deep.sub.example.COM",
            None
        ));
        assert!(pattern_matches("*.example.com", "sub.example.com", None));
        assert!(!pattern_matches("*.example.com", "example.com", None));
        assert!(!pattern_matches("*.example.com", "sub.example.net", None));
        assert!(pattern_matches(
            "api.example.com",
            "api.example.com",
            Some(1)
        ));
    }

    // ------------------------------------------------------ control files

    /// The path-traversal regression (issue #178): traversal
    /// sequences, absolute paths, null bytes, nesting and empty names
    /// are each a typed rejection before any filesystem operation.
    #[test]
    fn the_control_name_validator_rejects_the_escape_shapes() {
        for (name, expected) in [
            ("", ControlPathError::Empty),
            ("   ", ControlPathError::Empty),
            (".", ControlPathError::Empty),
            ("a\0b", ControlPathError::NullByte),
            ("/etc/passwd", ControlPathError::Absolute),
            (
                "../secrets",
                ControlPathError::Traversal {
                    seq: "..".to_string(),
                },
            ),
            (
                "policy/../../etc",
                ControlPathError::Traversal {
                    seq: "..".to_string(),
                },
            ),
            (
                "result..txt",
                ControlPathError::Traversal {
                    seq: "..".to_string(),
                },
            ),
            ("sub/policy.txt", ControlPathError::Nested { sep: '/' }),
            ("sub\\policy.txt", ControlPathError::Nested { sep: '\\' }),
        ] {
            let got = validate_control_name(name);
            assert_eq!(got.as_ref().err(), Some(&expected), "for name {name:?}");
        }
        assert_eq!(
            validate_control_name("probe-result.json").unwrap(),
            "probe-result.json"
        );
        assert_eq!(
            validate_control_name("Policy-v1.toml").unwrap(),
            "Policy-v1.toml"
        );
    }

    /// A valid name joins under the control directory and provably
    /// stays inside it; the containment normalization never climbs.
    #[test]
    fn control_paths_join_inside_their_root() {
        let root = Path::new("/var/lib/spiral/control");
        let path = control_path(root, "probe-result.json").unwrap();
        assert_eq!(
            path,
            PathBuf::from("/var/lib/spiral/control/probe-result.json")
        );
        assert!(path.starts_with(root));
    }

    // -------------------------------------------------------- environment

    /// The sanitizer regression (issue #178): built-in names are
    /// stripped case-insensitively, credential-shaped names go through
    /// the marker scan, the runner's identity variables stay, and the
    /// additional deny list reaches variables no built-in rule knows.
    #[test]
    fn the_environment_sanitizer_strips_denied_and_keeps_the_runner_vars() {
        let extra = vec!["ACME_VAULT".to_string()];
        let vars = [
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("GITHUB_TOKEN".to_string(), "gh-token-value".to_string()),
            ("github_token".to_string(), "lowercase-value".to_string()),
            ("KUBECONFIG".to_string(), "/cluster/config".to_string()),
            (
                "CLUSTER_ENDPOINT".to_string(),
                "https://cluster.internal".to_string(),
            ),
            ("MY_SECRET".to_string(), "marker-caught".to_string()),
            ("SIGNING_KEY".to_string(), "marker-caught-too".to_string()),
            (
                "ACME_VAULT_URL".to_string(),
                "extra-list-caught".to_string(),
            ),
            ("SPIRAL_RUN_ID".to_string(), "run-9".to_string()),
            ("SPIRAL_MODEL".to_string(), "model-x".to_string()),
            ("SPIRAL_HOME".to_string(), "/home/spiral".to_string()),
        ];
        let kept = sanitize_env(vars, &extra);
        assert_eq!(
            kept,
            vec![
                ("PATH".to_string(), "/usr/bin".to_string()),
                ("SPIRAL_HOME".to_string(), "/home/spiral".to_string()),
                ("SPIRAL_MODEL".to_string(), "model-x".to_string()),
                ("SPIRAL_RUN_ID".to_string(), "run-9".to_string()),
            ]
        );
    }

    /// Duplicate names collapse to their last value before the
    /// filtering, as an environment would (issue #178).
    #[test]
    fn duplicate_env_names_collapse_to_the_last_value() {
        let vars = [
            ("SPIRAL_RUN_ID".to_string(), "first".to_string()),
            ("SPIRAL_RUN_ID".to_string(), "second".to_string()),
            ("GH_TOKEN".to_string(), "any".to_string()),
        ];
        let kept = sanitize_env(vars, &[]);
        assert_eq!(
            kept,
            vec![("SPIRAL_RUN_ID".to_string(), "second".to_string())]
        );
    }

    // ---------------------------------------------------------- scrubbing

    /// The scrubber regression (issue #178): response bodies never
    /// survive — the scrubbed type has no body — and non-safe headers
    /// (cookies, auth challenges) are dropped while safe ones stay.
    #[test]
    fn the_scrubber_keeps_status_and_safe_headers_only() {
        let raw = RawProbeResponse::new(
            200,
            vec![
                ("Content-Type".to_string(), "text/html".to_string()),
                ("Set-Cookie".to_string(), "SESSION=topsecret".to_string()),
                (
                    "WWW-Authenticate".to_string(),
                    "Basic realm=secret".to_string(),
                ),
            ],
            "BODY-MUST-NOT-SURVIVE",
        );
        let scrubbed = scrub_response(&raw, DEFAULT_SAFE_HEADERS);
        assert_eq!(scrubbed.status, 200);
        assert_eq!(
            scrubbed.headers,
            vec![("Content-Type".to_string(), "text/html".to_string())]
        );
        assert!(!format!("{scrubbed:?}").contains("BODY-MUST-NOT-SURVIVE"));
        // Case-insensitive safe-header matching.
        let custom = scrub_response(&raw, &["set-cookie"]);
        assert_eq!(
            custom.headers,
            vec![("Set-Cookie".to_string(), "SESSION=topsecret".to_string())]
        );
    }
}
