//! spiral_exec::sandbox — the fleet sandbox layer's shared shapes
//! (issue #122): the sandbox specification a run asks for, the status
//! the provider answers with, the provider trait itself and the error
//! vocabulary — with the sanitization rule the layer's whole output
//! path obeys.
//!
//! The [`Provider`] trait is the edge (ADR-0001 D2): creation, status
//! polling, TTL extension, destruction and a label-filtered listing.
//! The shipped implementation is [`crate::sandbox_provider::
//! RemoteProvider`]; the tests use the in-memory [`FakeProvider`].
//! Every error this module produces is already sanitized: a provider
//! error body that echoes a header or body fragment carrying a
//! credential is redacted before anything logs or spans it (issue
//! #122's token-leak pitfall).

use serde_json::{json, Map, Value};
use spiral_core::error_classification::classify;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

// ---------------------------------------------------------------- spec

/// What one agent run asks a provider for (issue #122's handoff): the
/// resources, the lifetime and the labels that route it — plus the
/// idempotency key that keeps a retried create from provisioning a
/// second sandbox.
///
/// `memory` is in MiB, `disk` in GiB; the labels are the server-side
/// filter vocabulary (`label.<key>=<value>` in the query of a listing).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxSpec {
    /// vCPU cores.
    pub cpu: u32,
    /// Memory, in MiB.
    pub memory: u64,
    /// Disk, in GiB.
    pub disk: u64,
    /// The lifetime the sandbox lives unattended, in seconds.
    pub ttl_seconds: u64,
    /// The labels the sandbox carries; listings filter server-side on
    /// these.
    pub labels: BTreeMap<String, String>,
    /// The idempotency key: unique per provision request (tied to the
    /// run), identical across the retries of one request.
    pub idempotency_key: String,
}

impl SandboxSpec {
    /// The size half of the spec alone — the part the fleet
    /// configuration defaults.
    pub fn resources(cpu: u32, memory: u64, disk: u64) -> Self {
        SandboxSpec {
            cpu,
            memory,
            disk,
            ..SandboxSpec::default()
        }
    }

    /// The spec with `ttl`, `labels` and `idempotency_key` filled in —
    /// the one place a provision request's identity is assembled.
    pub fn for_run(
        mut self,
        ttl_seconds: u64,
        labels: BTreeMap<String, String>,
        idempotency_key: String,
    ) -> Self {
        self.ttl_seconds = ttl_seconds;
        self.labels = labels;
        self.idempotency_key = idempotency_key;
        self
    }
}

/// The resource half of the fleet configuration (`fleet.cpu`, `memory`,
/// `disk` — issue #122's configuration step): the defaults every
/// provisioned sandbox's size reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResourceDefaults {
    /// vCPU cores.
    pub cpu: u32,
    /// Memory in MiB.
    pub memory: u64,
    /// Disk in GiB.
    pub disk: u64,
}

/// One sandbox as the provider sees it: its identifier, its state
/// (`provisioning`, `running`, `terminated`, `expired` — lowercase, the
/// gh vocabulary's spirit) and how long it still lives, in seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxStatus {
    /// The provider's sandbox identifier.
    pub id: String,
    /// The lowercase state string.
    pub state: String,
    /// Seconds of life left at the time of this reading.
    pub ttl_remaining_seconds: u64,
}

impl SandboxStatus {
    /// A sandbox still worth running on: the pool can provision it
    /// (`provisioning`) or run on it (`running`). Anything else is a
    /// state the lifecycle manager treats as gone.
    pub fn alive(&self) -> bool {
        matches!(self.state.as_str(), "provisioning" | "running")
    }
}

// ------------------------------------------------------------- errors

/// Why a provider call failed. Text fields are classified at
/// construction and carry no response body — `SandboxError` is safe to
/// log, store or span as is (issues #122 and #123: an error body may
/// echo credentials, and an edge proxy's HTML page may bury the root
/// cause; the classifier replaces the body with its summary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// The request never produced an HTTP answer (a connect failure or
    /// a timeout, the transport's own words).
    Transport(String),
    /// The provider answered with a status outside 2xx. `class` is the
    /// structured classification's variant name (issue #123), `detail`
    /// the classified message — never the response body.
    Status {
        /// The HTTP status code.
        code: u16,
        /// The [`spiral_core::error_classification::ErrorClass`] name
        /// (`infrastructure_block`, `gateway_error`, …); `""` when the
        /// error was built by hand in the tests.
        class: &'static str,
        /// The classified summary message.
        detail: String,
    },
    /// The provider answered a redirect (3xx). Refused without
    /// following and without a second request — a redirect during an
    /// authenticated request could leak credentials to another host.
    Redirect { code: u16 },
    /// The provider's JSON was not the expected shape.
    Json(String),
    /// The listing's cursor looped back to a page already seen — the
    /// walk aborted rather than spinning.
    PaginationLoop { cursor: String },
    /// The listing passed the hard page cap; `pages` is the cap that
    /// stopped it.
    PageLimit { pages: usize },
    /// The sandbox was gone before the run was (terminated or expired
    /// while still needed) — handled gracefully, never re-raised as a
    /// panic.
    Expired { id: String },
    /// The sandbox reached its maximum lifetime; extensions stopped.
    MaxLifetime { id: String },
}

impl SandboxError {
    /// The error for one provider response: 2xx never yields one —
    /// callers check status bands first. The response is classified at
    /// the only place a provider body could become an error (issues
    /// #122, #123): the classified summary replaces the body, so no
    /// credential echo, WAF page or gateway HTML survives.
    pub fn from_response(status: u16, content_type: &str, body: &str) -> SandboxError {
        if (300..400).contains(&status) {
            return SandboxError::Redirect { code: status };
        }
        let classified = classify(
            status,
            opt_content_type(content_type),
            body.as_bytes(),
            None,
        );
        SandboxError::Status {
            code: status,
            class: classified.class.name(),
            detail: classified.message,
        }
    }

    /// The structured classification's variant name, when the error
    /// carries one (`Status` errors classified in [`SandboxError::
    /// from_response`]); `None` for the variants with no HTTP answer
    /// and the test-built `Status` errors.
    pub fn class_name(&self) -> Option<&'static str> {
        match self {
            SandboxError::Status { class, .. } => {
                if class.is_empty() {
                    None
                } else {
                    Some(class)
                }
            }
            _ => None,
        }
    }

    /// The HTTP status the error came from, when it has one.
    pub fn http_code(&self) -> Option<u16> {
        match self {
            SandboxError::Status { code, .. } | SandboxError::Redirect { code } => Some(*code),
            _ => None,
        }
    }
}

/// `""` (or any non-media-type text) never names a content type: the
/// classifier then trusts only the body's bounded prefix.
fn opt_content_type(content_type: &str) -> Option<&str> {
    let trimmed = content_type.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxError::Transport(detail) => write!(f, "transport failed: {detail}"),
            SandboxError::Status { code, detail, .. } => {
                write!(f, "provider answered HTTP {code}: {detail}")
            }
            SandboxError::Redirect { code } => write!(
                f,
                "refused redirect HTTP {code} — credentials never forwarded"
            ),
            SandboxError::Json(detail) => write!(f, "provider JSON unreadable: {detail}"),
            SandboxError::PaginationLoop { cursor } => {
                write!(f, "pagination cursor {cursor:?} repeats — walk aborted")
            }
            SandboxError::PageLimit { pages } => {
                write!(f, "pagination hit the {pages}-page cap — walk aborted")
            }
            SandboxError::Expired { id } => write!(f, "sandbox {id} expired or terminated"),
            SandboxError::MaxLifetime { id } => {
                write!(f, "sandbox {id} reached its maximum lifetime")
            }
        }
    }
}

impl std::error::Error for SandboxError {}

const REDACTED: &str = "[REDACTED]";

/// The credential-shaped keys the generic redaction pass blanks, case-
/// insensitively: `key=value`, `key: value`, `"key": "value"` in any
/// body shape, plus a bare `Bearer <token>`.
pub const SENSITIVE_KEYS: [&str; 11] = [
    "token",
    "secret",
    "password",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "credential",
    "access_key",
    "private_key",
    "registration_token",
];

/// Redact the secret values of one error body before anything logs or
/// spans it (issue #122). Two passes:
///
///   1. any bare `Bearer <token>` run, whatever precedes it;
///   2. every credential-shaped key's value, in `key=value`, `key:
///      value` and `"key":"value"` forms.
pub fn redact_secrets(body: &str) -> String {
    // A bare bearer token first: `Bearer <run>`, case-insensitive.
    let mut out = redact_bearer(body);
    for key in SENSITIVE_KEYS {
        out = redact_key_value(&out, key);
    }
    out
}

/// The belt-and-braces half (issue #122's registration-token pitfall):
/// the provider's own credential, the exact string, replaced wherever
/// it echoes back — headers echoed as fragments do not parse as `key=
/// value`, so the literal has to go by text. Applied before the generic
/// pass.
pub fn sanitize_error_body(body: &str, secret: &str) -> String {
    let without = match secret {
        "" => body.to_string(),
        secret => body.replace(secret, REDACTED),
    };
    redact_secrets(&without)
}

/// `Bearer <token>` → `Bearer [REDACTED]`, case-insensitively, every
/// occurrence.
fn redact_bearer(body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let hay = lower.as_bytes();
    const NEEDLE: &[u8] = b"bearer ";
    let mut edits: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while let Some(rel) = find(hay, NEEDLE, at) {
        let value_at = rel + NEEDLE.len();
        let end = value_at
            + hay[value_at..]
                .iter()
                .take_while(|b| **b != b' ' && **b != b'\n' && **b != b'\r' && **b != b'\t')
                .count();
        if end > value_at {
            edits.push((value_at, end));
        }
        at = end.max(rel + 1);
    }
    apply_edits(body, edits)
}

/// The values of one `key` — `key=value`, `key: value`, `"key":"value"`,
/// case-insensitive — blanked to `[REDACTED]`. Runs on the lowercased
/// text to find the ranges, edits the original by index, so the rest of
/// the body keeps its case.
fn redact_key_value(body: &str, key: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let hay = lower.as_bytes();
    let needle = key.as_bytes();
    let mut edits: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while let Some(rel) = find(hay, needle, at) {
        let mut after = rel + needle.len();
        // The separator: optional spaces, then `=` or `:` — the same
        // word inside another word (an error "subtoken") reads on.
        while after < hay.len() && hay[after] == b' ' {
            after += 1;
        }
        // The JSON shape puts the key in quotes: `"key": "value"`.
        let after = if after < hay.len() && !matches!(hay[after], b'=' | b':') && hay[after] == b'"'
        {
            let after = after + 1;
            let mut probe = after;
            while probe < hay.len() && hay[probe] == b' ' {
                probe += 1;
            }
            if probe < hay.len() && matches!(hay[probe], b'=' | b':') {
                probe
            } else {
                after
            }
        } else {
            after
        };
        if after < hay.len() && (hay[after] == b'=' || hay[after] == b':') {
            let mut value_at = after + 1;
            while value_at < hay.len() && hay[value_at] == b' ' {
                value_at += 1;
            }
            let quoted = value_at < hay.len() && hay[value_at] == b'"';
            if quoted {
                value_at += 1;
            }
            let end = if quoted {
                // Until the closing quote — unescaped-quotes bodies are
                // not a shape this pass promises to parse.
                value_at + hay[value_at..].iter().position(|b| *b == b'"').unwrap_or(0)
            } else {
                value_at
                    + hay[value_at..]
                        .iter()
                        .take_while(|b| {
                            !matches!(**b, b'"' | b',' | b'&' | b'}' | b']' | b' ' | b'\n' | b'\r')
                        })
                        .count()
            };
            if end > value_at {
                edits.push((value_at, end));
            }
            at = end.max(rel + 1);
        } else {
            at = rel + 1;
        }
    }
    apply_edits(body, edits)
}

/// First index of `needle` in `hay` at or after `at`.
fn find(hay: &[u8], needle: &[u8], at: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (at..=hay.len() - needle.len()).find(|i| &hay[*i..*i + needle.len()] == needle)
}

/// Replace every `(start, end)` range with `[REDACTED]`, the ranges in
/// order and non-overlapping.
fn apply_edits(body: &str, mut edits: Vec<(usize, usize)>) -> String {
    if edits.is_empty() {
        return body.to_string();
    }
    edits.sort();
    let mut out = String::with_capacity(body.len());
    let mut copied = 0usize;
    let bytes = body.as_bytes();
    for (start, end) in edits {
        if start < copied || end > bytes.len() || start >= end {
            continue;
        }
        out.push_str(&body[copied..start]);
        out.push_str(REDACTED);
        copied = end;
    }
    out.push_str(&body[copied..]);
    out
}

// ------------------------------------------------------------ provider

/// The fleet provider edge (issue #122's handoff): creation, status
/// polling, TTL extension, destruction and a label-filtered listing.
/// Implementations communicate with a remote API; the lifecycle manager
/// (`crate::sandbox_manager`) sits on top and the tests use the
/// in-memory [`FakeProvider`], so no test touches the network
/// (ADR-0001 D2).
pub trait Provider: Send {
    /// Provision one sandbox per `spec`. The `spec`'s idempotency key is
    /// the provider's dedupe contract: a timed-out create retried with
    /// the same key must not provision twice.
    fn create(&self, spec: &SandboxSpec) -> Result<SandboxStatus, SandboxError>;

    /// Poll one sandbox's status.
    fn status(&self, id: &str) -> Result<SandboxStatus, SandboxError>;

    /// Give the sandbox `add_seconds` more life.
    fn extend_ttl(&self, id: &str, add_seconds: u64) -> Result<SandboxStatus, SandboxError>;

    /// Destroy the sandbox. A sandbox already gone is a completed
    /// destroy, not an error (graceful reclaim, issue #122).
    fn destroy(&self, id: &str) -> Result<(), SandboxError>;

    /// List the sandboxes matching `labels` — filtered server-side, so
    /// implementations put the labels in the request's query (issue
    /// #122: never fetch-then-filter).
    fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<SandboxStatus>, SandboxError>;
}

/// Any `Arc<P>` of a provider is a provider too — the tests keep a
/// handle on the fake while the manager owns the box.
impl<P: Provider + ?Sized> Provider for Arc<P>
where
    P: Send + Sync,
{
    fn create(&self, spec: &SandboxSpec) -> Result<SandboxStatus, SandboxError> {
        (**self).create(spec)
    }
    fn status(&self, id: &str) -> Result<SandboxStatus, SandboxError> {
        (**self).status(id)
    }
    fn extend_ttl(&self, id: &str, add_seconds: u64) -> Result<SandboxStatus, SandboxError> {
        (**self).extend_ttl(id, add_seconds)
    }
    fn destroy(&self, id: &str) -> Result<(), SandboxError> {
        (**self).destroy(id)
    }
    fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<SandboxStatus>, SandboxError> {
        (**self).list(labels)
    }
}

// --------------------------------------------------------- fake (tests)

/// The in-memory [`Provider`] (ADR-0001 D2): scripts the answers per
/// call, records every call, never touches a network. Poisoned locks
/// are tolerated — a test's fake is evidence, not a contract.
#[derive(Debug, Default)]
pub struct FakeProvider {
    /// The answers `create` gives, oldest first; then the fallback.
    create_answers: Mutex<VecDeque<Result<SandboxStatus, SandboxError>>>,
    /// The answers `status` gives per sandbox id, then the fallback.
    status_answers: Mutex<BTreeMap<String, VecDeque<Result<SandboxStatus, SandboxError>>>>,
    /// The answers `extend_ttl` gives per sandbox id, then the fallback.
    extend_answers: Mutex<BTreeMap<String, VecDeque<Result<SandboxStatus, SandboxError>>>>,
    /// The answers `destroy` gives, oldest first; then `Ok(())`.
    destroy_answers: Mutex<VecDeque<Result<(), SandboxError>>>,
    /// The answer `list` gives, then the fallback.
    list_answers: Mutex<VecDeque<Result<Vec<SandboxStatus>, SandboxError>>>,
    /// Every call, `kind:id` in call order — the tests' evidence.
    calls: Mutex<Vec<String>>,
    /// Every create's spec, in call order — the tests read the
    /// idempotency keys and sizes off these.
    create_specs: Mutex<Vec<SandboxSpec>>,
    /// The create fallback: a fresh running sandbox minted per call.
    create_fallback: Mutex<Option<String>>,
    /// This fake's own create counter: the fallback ids mint `prefix-<n>`
    /// off it — deterministic per instance, however the tests interleave.
    creates: std::sync::atomic::AtomicU64,
}

impl FakeProvider {
    /// An empty fake: create mints no sandbox (the test scripts it or
    /// installs the fallback), everything else errors until scripted.
    pub fn new() -> Self {
        Self::default()
    }

    /// Script the answer of `create`, oldest first.
    pub fn with_create(self, answers: Vec<Result<SandboxStatus, SandboxError>>) -> Self {
        Self::lock_or_die(&self.create_answers).extend(answers);
        self
    }

    /// The create fallback: every unanswered create mints a sandbox
    /// under `prefix-<n>`, state `running`.
    pub fn with_create_fallback(self, prefix: &str) -> Self {
        *Self::lock_or_die(&self.create_fallback) = Some(prefix.to_string());
        self.creates.store(1, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Script `status` for one sandbox id, oldest first.
    pub fn with_status(self, id: &str, answers: Vec<Result<SandboxStatus, SandboxError>>) -> Self {
        Self::lock_or_die(&self.status_answers)
            .entry(id.to_string())
            .or_default()
            .extend(answers);
        self
    }

    /// Script `extend_ttl` for one sandbox id, oldest first.
    pub fn with_extend(self, id: &str, answers: Vec<Result<SandboxStatus, SandboxError>>) -> Self {
        Self::lock_or_die(&self.extend_answers)
            .entry(id.to_string())
            .or_default()
            .extend(answers);
        self
    }

    /// Script `destroy`, oldest first (then `Ok(())`).
    pub fn with_destroy(self, answers: Vec<Result<(), SandboxError>>) -> Self {
        Self::lock_or_die(&self.destroy_answers).extend(answers);
        self
    }

    /// Script `list`, oldest first.
    pub fn with_list(self, answers: Vec<Result<Vec<SandboxStatus>, SandboxError>>) -> Self {
        Self::lock_or_die(&self.list_answers).extend(answers);
        self
    }

    /// Every call so far, `kind:id` in call order — `extend_ttl` rides
    /// as `extend_ttl:id`.
    pub fn calls(&self) -> Vec<String> {
        Self::lock_or_die(&self.calls).clone()
    }

    /// Every create's spec, in call order.
    pub fn specs(&self) -> Vec<SandboxSpec> {
        Self::lock_or_die(&self.create_specs).clone()
    }

    /// Lock helper: poisoned mutexes read through.
    fn lock_or_die<'a, T>(guard: &'a Mutex<T>) -> MutexGuard<'a, T> {
        guard.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The provider trait for [`FakeProvider`]. Every call is recorded as
/// `kind:id` (or `kind:` when there is no id) before the scripted
/// answer is consulted.
impl Provider for FakeProvider {
    fn create(&self, spec: &SandboxSpec) -> Result<SandboxStatus, SandboxError> {
        Self::lock_or_die(&self.create_specs).push(spec.clone());
        let answer = Self::lock_or_die(&self.create_answers)
            .pop_front()
            .unwrap_or_else(|| {
                let n = self
                    .creates
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match Self::lock_or_die(&self.create_fallback).clone() {
                    Some(prefix) => Ok(SandboxStatus {
                        id: format!("{prefix}-{n}"),
                        state: "running".into(),
                        ttl_remaining_seconds: spec.ttl_seconds,
                    }),
                    None => Err(SandboxError::Json("no scripted create answer".into())),
                }
            });
        Self::lock_or_die(&self.calls).push(format!("create:{spec:?}"));
        answer
    }

    fn status(&self, id: &str) -> Result<SandboxStatus, SandboxError> {
        Self::lock_or_die(&self.calls).push(format!("status:{id}"));
        Self::lock_or_die(&self.status_answers)
            .get_mut(id)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Err(SandboxError::Json(format!(
                "no scripted status for {id}"
            ))))
    }

    fn extend_ttl(&self, id: &str, add_seconds: u64) -> Result<SandboxStatus, SandboxError> {
        Self::lock_or_die(&self.calls).push(format!("extend_ttl:{id}+{add_seconds}"));
        Self::lock_or_die(&self.extend_answers)
            .get_mut(id)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Err(SandboxError::Json(format!(
                "no scripted extend for {id}"
            ))))
    }

    fn destroy(&self, id: &str) -> Result<(), SandboxError> {
        Self::lock_or_die(&self.calls).push(format!("destroy:{id}"));
        Self::lock_or_die(&self.destroy_answers)
            .pop_front()
            .unwrap_or(Ok(()))
    }

    fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<SandboxStatus>, SandboxError> {
        Self::lock_or_die(&self.calls).push(format!("list:{labels:?}"));
        Self::lock_or_die(&self.list_answers)
            .pop_front()
            .unwrap_or(Ok(Vec::new()))
    }
}

// --------------------------------------------------------------- spans

/// The sandbox lifecycle's span source (ADR-0001 D3's open set): kinds
/// `sandbox_created`, `sandbox_extended`, `sandbox_capped`,
/// `sandbox_destroyed` and `sandbox_error`, stage Build, routed to item
/// and run like the runner's own trail.
pub const SANDBOX_SOURCE: &str = "sandbox";

/// One lifecycle span, the runner spans' shape (issue #122: the
/// lifecycle is recorded in trace spans). The attrs arrive as pairs;
/// the id hashes the kind, the item and a discriminator, so two spans
/// of one run never collide.
pub fn sandbox_span(
    kind: &str,
    discriminator: &str,
    ts: &str,
    item: Option<&ItemRef>,
    run: Option<u64>,
    attrs_pairs: &[(&str, Value)],
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    for (key, value) in attrs_pairs {
        attrs.insert((*key).to_string(), value.clone());
    }
    let key = match (item, run) {
        (Some(item), Some(run)) => format!("{kind}:{item}:{run}:{discriminator}"),
        _ => format!("{kind}:{discriminator}"),
    };
    Span::new(
        span_id(SANDBOX_SOURCE, &key),
        ts.to_string(),
        item.cloned(),
        run,
        Stage::Build,
        kind,
        SANDBOX_SOURCE,
        factory_version,
        attrs,
    )
}

/// The `sandbox` attribute one span carries — the id, never a
/// credential or an endpoint.
pub fn sandbox_attr(id: &str) -> Value {
    json!(id)
}

/// Sanity unit tests: the sanitizer and the span helper.
#[cfg(test)]
mod tests {
    use super::*;

    /// `key=value` and `key: value` forms both blank.
    #[test]
    fn redaction_blanks_key_value_forms() {
        let body = r#"error boom: token=sk-abc123 retry=1&Authorization: Bearer eyJx. "secret":"p@ss w0rd","retry":true"#;
        let red = redact_secrets(body);
        assert!(!red.contains("sk-abc123"), "{red}");
        assert!(!red.contains("eyJx"), "{red}");
        assert!(!red.contains("p@ss w0rd"), "{red}");
        assert!(red.contains(REDACTED));
        // The innocent neighbours survive.
        assert!(red.contains("error boom:"), "{red}");
        assert!(red.contains("retry=1&"), "{red}");
        assert!(red.contains(r#""retry":true"#), "{red}");
    }

    /// The provider's own credential goes by literal match, whatever
    /// shape it echoes back in.
    #[test]
    fn sanitize_removes_the_literal_secret_first() {
        let body = r#"{"error":"quota","note":"registration token sk-live-77 echoed in headers"}"#;
        let out = sanitize_error_body(body, "sk-live-77");
        assert!(!out.contains("sk-live-77"), "{out}");
        assert!(out.contains(REDACTED), "{out}");
        assert!(out.contains("quota"), "{out}");
    }

    /// An error with nothing sensitive passes through readable.
    #[test]
    fn a_clean_body_survives_untouched() {
        let body = r#"{"error":"gone","message":"no such sandbox sb-9"}"#;
        assert_eq!(sanitize_error_body(body, "unused-token"), body);
    }

    /// A bare bearer run without a key name still goes.
    #[test]
    fn a_bare_bearer_value_blanks() {
        let out = redact_secrets("denied for bearer AbCdEf123 at gate");
        assert!(!out.contains("AbCdEf123"), "{out}");
        assert!(out.contains("denied for bearer"), "{out}");
    }

    /// Case-insensitivity: `Registration_Token` blanks too.
    #[test]
    fn key_names_match_case_insensitively() {
        let out = redact_secrets(r#"{"Registration_Token":"zzz-9-aaa"}"#);
        assert!(!out.contains("zzz-9-aaa"), "{out}");
    }

    /// The span helper routes item and run, hashes on the
    /// discriminator, and two same-kind spans never share an id.
    #[test]
    fn sandbox_spans_route_item_run_and_id() {
        let item: ItemRef = "octo/spiral#122".parse().unwrap();
        let a = sandbox_span(
            "sandbox_created",
            "0",
            "2026-12-13T07:38:38Z",
            Some(&item),
            Some(12),
            &[("sandbox", sandbox_attr("sb-1"))],
            "test-factory",
        );
        let b = sandbox_span(
            "sandbox_created",
            "1",
            "2026-12-13T07:38:39Z",
            Some(&item),
            Some(12),
            &[("sandbox", sandbox_attr("sb-1"))],
            "test-factory",
        );
        assert_eq!(a.kind, "sandbox_created");
        assert_eq!(a.source, "sandbox");
        assert_eq!(a.run, Some(12));
        assert_ne!(a.id, b.id, "distinct discriminators hash apart");
    }
}
