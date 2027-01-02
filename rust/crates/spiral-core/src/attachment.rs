//! spiral_core::attachment - per-run attachment registry keys, manifests,
//! policies, prompt scope audits and span builders (issue #1720).
//!
//! Pure: takes data and returns data. No file is read here, no clock is
//! read, no path is canonicalized against a live filesystem - the file
//! side (canonical-path checks, symlink refusal, atomic writes) lives in
//! `spiral_store::attachment_store`. Every reference is an explicit
//! per-message id resolved strictly inside `(factory_version, item, run)`;
//! there is deliberately no newest-first lookup.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::factory::Mode;
use crate::span::{span_id, ItemRef, Span, Stage};

/// The per-run manifest schema version.
pub const ATTACHMENT_SCHEMA: u64 = 1;
/// The span kind carrying a run's materialized attachment manifest.
pub const ATTACHMENT_MANIFEST_KIND: &str = "attachment_manifest";
/// The span kind recording a cross-run / out-of-scope access attempt.
pub const ATTACHMENT_ISOLATION_KIND: &str = "attachment_isolation";
/// Stable failure reason code for cross-run attachment access.
pub const CROSS_RUN_ATTACHMENT_REASON: &str = "cross_run_attachment_access";

/// `attachment_policy = { mode = "off"|"shadow"|"on", allow_shared = false }`
/// on `factory.toml` (or a `[[target]]` table). Mirrors the capability
/// modes: `off` leaves legacy inline prompt material untouched (never
/// recency-shared - the run-scoped registry is the only store), `shadow`
/// materializes and spans what would be shared/blocked without failing
/// the run, and `on` fails the job before edits or PRs on any out-of-scope
/// reference. `allow_shared` permits ONLY explicit [`CrossRunGrant`]s
/// (default `false`, grants default to none).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentPolicy {
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub allow_shared: bool,
}

impl AttachmentPolicy {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Whether runs materialize, span and audit run-scoped attachments.
    pub fn enforces(&self) -> bool {
        !matches!(self.mode, Mode::Off)
    }
}

/// Errors from attachment ingest, manifest validation and resolution.
/// Out-of-scope resolution always returns an error, never a guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentError {
    InvalidSegment { field: &'static str, value: String },
    Traversal { path: String },
    SymlinkEscape { path: String },
    OutOfScope { reference: String, detail: String },
    AmbiguousReference { reference: String },
    RecencyLookupDisabled,
    NotFound { message_id: String },
    HashMismatch { message_id: String },
    ManifestReuse { detail: String },
    ManifestInvalid { detail: String },
    Io(String),
}

impl fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSegment { field, value } => {
                write!(f, "invalid {field} segment {value:?}")
            }
            Self::Traversal { path } => write!(f, "attachment path escapes run scope: {path:?}"),
            Self::SymlinkEscape { path } => {
                write!(f, "attachment symlink escapes run root: {path:?}")
            }
            Self::OutOfScope { reference, detail } => {
                write!(
                    f,
                    "attachment {reference:?} is outside this run's scope: {detail}"
                )
            }
            Self::AmbiguousReference { reference } => write!(
                f,
                "attachment reference {reference:?} is ambiguous; name an explicit message id"
            ),
            Self::RecencyLookupDisabled => {
                write!(f, "recency-based attachment lookup is disabled")
            }
            Self::NotFound { message_id } => {
                write!(f, "no attachment for message id {message_id:?} in this run")
            }
            Self::HashMismatch { message_id } => {
                write!(f, "attachment content hash mismatch for {message_id:?}")
            }
            Self::ManifestReuse { detail } => write!(f, "attachment manifest reuse: {detail}"),
            Self::ManifestInvalid { detail } => write!(f, "invalid attachment manifest: {detail}"),
            Self::Io(detail) => write!(f, "attachment io error: {detail}"),
        }
    }
}

impl std::error::Error for AttachmentError {}

impl From<std::io::Error> for AttachmentError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Lowercase hex SHA-256 of `bytes` (no extra crate dependency).
pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn is_hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate a single path segment (`message_id`): non-empty, <=128 chars,
/// only ASCII letters, digits, `-` and `_`, never `.`/`..`. Any `/`, `\`,
/// `..` or traversal shape is refused before a path is ever joined.
pub fn validate_segment(field: &'static str, value: &str) -> Result<(), AttachmentError> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(AttachmentError::InvalidSegment {
            field,
            value: value.to_string(),
        })
    }
}

fn safe_part(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if mapped.is_empty() || mapped == "." || mapped == ".." {
        "item".to_string()
    } else {
        mapped
    }
}

/// Filesystem-safe work-item directory component (`owner__repo__issue`),
/// never containing a separator.
pub fn work_item_dir(item: &ItemRef) -> String {
    format!(
        "{}__{}__{}",
        safe_part(&item.owner),
        safe_part(&item.repo),
        item.issue
    )
}

/// The run-scoped relative directory `attachments/<work-item>/<run>`.
pub fn run_rel_dir(item: &ItemRef, run: u64) -> PathBuf {
    Path::new("attachments")
        .join(work_item_dir(item))
        .join(run.to_string())
}

/// The per-message relative directory `attachments/<wi>/<run>/<message>`.
pub fn message_rel_dir(
    item: &ItemRef,
    run: u64,
    message_id: &str,
) -> Result<PathBuf, AttachmentError> {
    validate_segment("message_id", message_id)?;
    Ok(run_rel_dir(item, run).join(message_id))
}

/// The exact relative content path `attachments/<wi>/<run>/<message>/content`.
pub fn content_rel_path(
    item: &ItemRef,
    run: u64,
    message_id: &str,
) -> Result<PathBuf, AttachmentError> {
    Ok(message_rel_dir(item, run, message_id)?.join("content"))
}

/// Validate that `rel_path` is a clean relative path with no `..` segment
/// and equals `expected` for this run and message.
pub fn check_entry_rel_path(
    item: &ItemRef,
    run: u64,
    message_id: &str,
    rel_path: &str,
) -> Result<(), AttachmentError> {
    let path = Path::new(rel_path);
    if path.is_absolute()
        || rel_path.contains('\\')
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err(AttachmentError::Traversal {
            path: rel_path.to_string(),
        });
    }
    let expected = content_rel_path(item, run, message_id)?;
    if path != expected {
        return Err(AttachmentError::OutOfScope {
            reference: rel_path.to_string(),
            detail: "manifest path does not match the run-scoped layout".to_string(),
        });
    }
    Ok(())
}

/// One attachment entry in a run's manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentManifestEntry {
    pub message_id: String,
    pub source: String,
    pub sha256: String,
    pub bytes: u64,
    pub rel_path: String,
}

/// A run's attachment manifest (`<run_root>/manifest.json`), keyed and
/// hash-chained over `(factory_version, item, run, attempt)` and every
/// entry in sorted `message_id` order. Any tampering with an entry, a
/// different attempt's leftover manifest or a foreign run's manifest
/// fails `verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentManifest {
    pub schema: u64,
    pub factory_version: String,
    pub item: ItemRef,
    pub run: u64,
    pub attempt: String,
    pub entries: Vec<AttachmentManifestEntry>,
    pub chain_hash: String,
}

impl AttachmentManifest {
    pub fn new(
        factory_version: impl Into<String>,
        item: ItemRef,
        run: u64,
        attempt: impl Into<String>,
    ) -> Self {
        let mut manifest = Self {
            schema: ATTACHMENT_SCHEMA,
            factory_version: factory_version.into(),
            item,
            run,
            attempt: attempt.into(),
            entries: Vec::new(),
            chain_hash: String::new(),
        };
        manifest.chain_hash = manifest.compute_chain();
        manifest
    }

    /// Insert or replace one entry (sorted by `message_id`) and re-chain.
    pub fn upsert(&mut self, entry: AttachmentManifestEntry) -> Result<(), AttachmentError> {
        check_entry_rel_path(&self.item, self.run, &entry.message_id, &entry.rel_path)?;
        validate_entry(&entry)?;
        match self
            .entries
            .iter_mut()
            .find(|e| e.message_id == entry.message_id)
        {
            Some(slot) => *slot = entry,
            None => {
                self.entries.push(entry);
                self.entries.sort_by(|a, b| a.message_id.cmp(&b.message_id));
            }
        }
        self.chain_hash = self.compute_chain();
        Ok(())
    }

    pub fn entry(&self, message_id: &str) -> Option<&AttachmentManifestEntry> {
        self.entries.iter().find(|e| e.message_id == message_id)
    }

    /// The deterministic hash chain binding schema, factory version,
    /// item, run id, attempt token and every entry's exact bytes digest.
    pub fn compute_chain(&self) -> String {
        let mut state = sha256_hex(
            format!(
                "spiral-attachment-chain-v1\0{}\0{}\0{}\0{}\0{}",
                self.schema, self.factory_version, self.item, self.run, self.attempt
            )
            .as_bytes(),
        );
        for entry in &self.entries {
            state = sha256_hex(
                format!(
                    "{state}\0{}\0{}\0{}\0{}\0{}",
                    entry.message_id, entry.sha256, entry.bytes, entry.rel_path, entry.source
                )
                .as_bytes(),
            );
        }
        state
    }

    /// Verify schema, run/factory binding and the full hash chain.
    pub fn verify(
        &self,
        expected_factory: &str,
        expected_item: &ItemRef,
        expected_run: u64,
    ) -> Result<(), AttachmentError> {
        if self.schema != ATTACHMENT_SCHEMA {
            return Err(AttachmentError::ManifestInvalid {
                detail: format!("unsupported schema {}", self.schema),
            });
        }
        if self.run != expected_run || &self.item != expected_item {
            return Err(AttachmentError::ManifestReuse {
                detail: format!(
                    "manifest belongs to run {} of {}, expected run {expected_run} of {expected_item}",
                    self.run, self.item
                ),
            });
        }
        if !expected_factory.is_empty() && self.factory_version != expected_factory {
            return Err(AttachmentError::ManifestInvalid {
                detail: "factory version mismatch".to_string(),
            });
        }
        if self.attempt.trim().is_empty() {
            return Err(AttachmentError::ManifestInvalid {
                detail: "empty attempt token".to_string(),
            });
        }
        for entry in &self.entries {
            check_entry_rel_path(&self.item, self.run, &entry.message_id, &entry.rel_path)?;
            validate_entry(entry)?;
        }
        if self.compute_chain() != self.chain_hash {
            return Err(AttachmentError::ManifestReuse {
                detail: "manifest hash chain does not match its entries or attempt".to_string(),
            });
        }
        Ok(())
    }
}

fn validate_entry(entry: &AttachmentManifestEntry) -> Result<(), AttachmentError> {
    validate_segment("message_id", &entry.message_id)?;
    if entry.source.trim().is_empty() {
        return Err(AttachmentError::ManifestInvalid {
            detail: format!("entry {} has an empty source", entry.message_id),
        });
    }
    if !is_hex64(&entry.sha256) {
        return Err(AttachmentError::ManifestInvalid {
            detail: format!("entry {} has an invalid sha256", entry.message_id),
        });
    }
    Ok(())
}

/// An explicit cross-run grant naming the exact four-part key plus the
/// expected content hash. Default is no grants at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossRunGrant {
    pub factory_version: String,
    pub item: ItemRef,
    pub run: u64,
    pub message_id: String,
    pub sha256: String,
}

impl CrossRunGrant {
    pub fn covers(&self, manifest: &AttachmentManifest, message_id: &str) -> bool {
        self.factory_version == manifest.factory_version
            && self.item == manifest.item
            && self.run == manifest.run
            && self.message_id == message_id
            && manifest
                .entry(message_id)
                .is_some_and(|entry| entry.sha256 == self.sha256)
    }
}

/// The calling run's identity scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentScope {
    pub factory_version: String,
    pub item: ItemRef,
    pub run: u64,
}

impl AttachmentScope {
    pub fn new(factory_version: impl Into<String>, item: ItemRef, run: u64) -> Self {
        Self {
            factory_version: factory_version.into(),
            item,
            run,
        }
    }
}

/// A resolved attachment reference: which run root holds it and which
/// manifest entry describes it. Only paths verified inside that root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAttachment {
    pub scope: AttachmentScope,
    pub entry: AttachmentManifestEntry,
}

/// Parse an explicit reference into a message id. Accepts
/// `attachment://<message_id>` or a bare message-id segment. Refuses
/// free-form / recency words ("the latest attachment", "latest"),
/// absolute paths, and anything containing separators or `..`.
pub fn parse_reference(reference: &str) -> Result<String, AttachmentError> {
    let raw = reference.trim();
    if raw.contains("..")
        || (raw.contains('/') && !raw.starts_with("attachment://"))
        || raw.contains('\\')
    {
        return Err(AttachmentError::InvalidSegment {
            field: "reference",
            value: raw.to_string(),
        });
    }
    let id = raw.strip_prefix("attachment://").unwrap_or(raw).trim();
    if matches!(
        id.to_ascii_lowercase().as_str(),
        "latest" | "newest" | "latest-attachment" | "most-recent" | "most_recent" | "recent"
    ) {
        return Err(AttachmentError::AmbiguousReference {
            reference: raw.to_string(),
        });
    }
    validate_segment("message_id", id).map_err(|_| AttachmentError::AmbiguousReference {
        reference: raw.to_string(),
    })?;
    Ok(id.to_string())
}

/// Recency lookup never resolves: shared newest-first lookup is removed.
pub fn resolve_latest(_scope: &AttachmentScope) -> Result<ResolvedAttachment, AttachmentError> {
    Err(AttachmentError::RecencyLookupDisabled)
}

/// Pure run-scoped resolution over an already-loaded, chain-verified run
/// manifest plus optional explicit cross-run grant manifest. Never scans
/// other runs and never picks by timestamp or mtime.
pub fn resolve_in_manifests(
    scope: &AttachmentScope,
    reference: &str,
    policy: &AttachmentPolicy,
    current: &AttachmentManifest,
    granted: Option<&AttachmentManifest>,
    grant: Option<&CrossRunGrant>,
) -> Result<ResolvedAttachment, AttachmentError> {
    let message_id = parse_reference(reference)?;
    current.verify(&scope.factory_version, &scope.item, scope.run)?;
    if let Some(entry) = current.entry(&message_id) {
        return Ok(ResolvedAttachment {
            scope: scope.clone(),
            entry: entry.clone(),
        });
    }
    // Cross-run grants: default none, honored only when explicitly listed
    // and `allow_shared` is true. Never a fallback to a newer file.
    if !policy.allow_shared {
        if current.run != scope.run || current.item != scope.item {
            return Err(AttachmentError::OutOfScope {
                reference: reference.to_string(),
                detail: "manifest belongs to another run".to_string(),
            });
        }
        return Err(AttachmentError::OutOfScope {
            reference: reference.to_string(),
            detail: format!("message {message_id} is not attached to run {}", scope.run),
        });
    }
    if let (Some(grant), Some(gm)) = (grant, granted) {
        gm.verify(&grant.factory_version, &grant.item, grant.run)?;
        if grant.covers(gm, &message_id) {
            if let Some(entry) = gm.entry(&message_id) {
                return Ok(ResolvedAttachment {
                    scope: AttachmentScope::new(
                        gm.factory_version.clone(),
                        gm.item.clone(),
                        gm.run,
                    ),
                    entry: entry.clone(),
                });
            }
        }
    }
    Err(AttachmentError::OutOfScope {
        reference: reference.to_string(),
        detail: format!("no explicit grant for message {message_id} from another run"),
    })
}

/// One prompt attachment-scope violation found by [`audit_prompt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptViolation {
    pub reason: String,
    pub reference: String,
    pub detail: String,
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '~')
}

/// Audit a constructed prompt for attachment references that escape the
/// run's scope: every `attachment://<id>` reference must resolve inside
/// `current` (or via an explicit grant when `allow_shared`), and every
/// `attachments/...` path in the prompt must point inside this run's
/// directory. Pure; never touches the filesystem.
pub fn audit_prompt(
    prompt: &str,
    scope: &AttachmentScope,
    current: &AttachmentManifest,
    policy: &AttachmentPolicy,
    grants: &[(CrossRunGrant, AttachmentManifest)],
) -> Vec<PromptViolation> {
    let mut out: Vec<PromptViolation> = Vec::new();
    let mut push = |reason: &str, reference: &str, detail: &str| {
        if !out
            .iter()
            .any(|v: &PromptViolation| v.reference == reference && v.reason == reason)
        {
            out.push(PromptViolation {
                reason: reason.to_string(),
                reference: reference.to_string(),
                detail: detail.to_string(),
            });
        }
    };

    // Explicit `attachment://...` references.
    let mut rest = prompt;
    while let Some(pos) = rest.find("attachment://") {
        let tail = &rest[pos..];
        let end = tail
            .char_indices()
            .take_while(|(_, c)| is_token_char(*c))
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        let token = &tail[..end];
        rest = &tail[end.max(1)..];
        match parse_reference(token) {
            Ok(message_id) => {
                if current.entry(&message_id).is_some() {
                    continue;
                }
                let granted = policy.allow_shared
                    && grants.iter().any(|(g, gm)| {
                        g.covers(gm, &message_id)
                            && gm.verify(&g.factory_version, &g.item, g.run).is_ok()
                    });
                if !granted {
                    push(
                        "out_of_scope_reference",
                        token,
                        "attachment message id is not in this run's manifest or grants",
                    );
                }
            }
            Err(err) => {
                push("invalid_reference", token, &err.to_string());
            }
        }
    }

    // Attachment filesystem paths mentioned in the prompt (absolute or
    // relative): must sit under `attachments/<this-wi>/<this-run>/`.
    let mut search = prompt;
    while let Some(pos) = search.find("attachments/") {
        let tail = &search[pos..];
        let end = tail
            .char_indices()
            .take_while(|(_, c)| is_token_char(*c))
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        let raw_token = &tail[..end];
        let token = raw_token.trim_end_matches(['.', ',', ':']);
        search = &tail[end.max(1)..];
        if raw_token.starts_with("attachments/") {
            let parts: Vec<&str> = token.split('/').collect();
            if parts.iter().any(|p| *p == "..") || token.contains('\\') {
                push(
                    "path_traversal",
                    token,
                    "attachment path traverses parent directories",
                );
                continue;
            }
            // Expected: attachments/<wi>/<run>/... (at least 3 segments).
            if parts.len() >= 3 {
                let wi = parts[1];
                let run_seg = parts[2];
                let expected_wi = work_item_dir(&scope.item);
                if wi != expected_wi || run_seg != scope.run.to_string() {
                    // A path is cross-run unless an explicit grant covers
                    // its exact run and message directory.
                    let granted_path = policy.allow_shared
                        && parts.len() >= 4
                        && grants.iter().any(|(g, _)| {
                            work_item_dir(&g.item) == wi
                                && g.run.to_string() == run_seg
                                && g.message_id == parts[3]
                        });
                    if !granted_path {
                        push(
                            "cross_run_path",
                            token,
                            "prompt references an attachment path outside its run scope",
                        );
                    }
                }
            }
        }
    }

    out
}

/// Render the explicit attachment section injected into the builder
/// prompt for `On`/`Shadow` runs. Every line pairs one
/// `attachment://<message_id>` with the exact materialized file path.
pub fn prompt_section(
    manifest: &AttachmentManifest,
    path_for: impl Fn(&AttachmentManifestEntry) -> String,
) -> String {
    let mut out = format!(
        "\n\n## Run attachments (run {} only)\n\
         Read attachments only through the explicit per-message references below.\n\
         Each reference resolves to one exact file for this run. Never resolve \"the \
         latest attachment\", never guess by recency, and never read another run's \
         attachment directory.\n",
        manifest.run
    );
    if manifest.entries.is_empty() {
        out.push_str("\n(No attachments were materialized for this run.)\n");
    } else {
        for entry in &manifest.entries {
            out.push_str(&format!(
                "\n- `attachment://{id}` -> `{path}` (sha256 `{sha}`, {bytes} bytes; source: {src})",
                id = entry.message_id,
                path = path_for(entry),
                sha = entry.sha256,
                bytes = entry.bytes,
                src = entry.source,
            ));
        }
    }
    out
}

/// Span carrying a run's materialized attachment manifest on its
/// timeline and in the state fold. `factory` and `attrs.factory_version`
/// both stamp the factory version (ADR-0001 D9).
pub fn attachment_manifest_span(
    manifest: &AttachmentManifest,
    worktree: &str,
    policy_mode: Mode,
    ts: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        "factory_version".into(),
        serde_json::json!(manifest.factory_version),
    );
    attrs.insert(
        "policy_mode".into(),
        serde_json::json!(policy_mode.to_string()),
    );
    attrs.insert("attempt".into(), serde_json::json!(manifest.attempt));
    attrs.insert("worktree".into(), serde_json::json!(worktree));
    attrs.insert(
        "run_root".into(),
        serde_json::json!(run_rel_dir(&manifest.item, manifest.run).to_string_lossy()),
    );
    attrs.insert("chain_hash".into(), serde_json::json!(manifest.chain_hash));
    attrs.insert(
        "entry_count".into(),
        serde_json::json!(manifest.entries.len()),
    );
    if let Ok(entries) = serde_json::to_value(&manifest.entries) {
        attrs.insert("entries".into(), entries);
    }
    let id = span_id(
        "runtime",
        &format!(
            "attachment_manifest:{}:{}:{}:{}",
            manifest.item, manifest.run, manifest.attempt, manifest.chain_hash
        ),
    );
    Span::new(
        id,
        ts.to_string(),
        Some(manifest.item.clone()),
        Some(manifest.run),
        Stage::Build,
        ATTACHMENT_MANIFEST_KIND,
        "runtime",
        manifest.factory_version.clone(),
        attrs,
    )
}

/// Span recording a cross-run / out-of-scope attachment access attempt.
/// `disposition` is `"failed"`, `"parked"` or `"shadow"` (shadow logs what
/// would have been shared or blocked without failing the run).
#[allow(clippy::too_many_arguments)]
pub fn attachment_isolation_span(
    item: &ItemRef,
    run: u64,
    factory_version: &str,
    policy_mode: Mode,
    reason: &str,
    reference: &str,
    detail: &str,
    disposition: &str,
    ts: &str,
    nonce: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("factory_version".into(), serde_json::json!(factory_version));
    attrs.insert(
        "policy_mode".into(),
        serde_json::json!(policy_mode.to_string()),
    );
    attrs.insert("reason".into(), serde_json::json!(reason));
    attrs.insert("reference".into(), serde_json::json!(reference));
    attrs.insert("detail".into(), serde_json::json!(detail));
    attrs.insert("disposition".into(), serde_json::json!(disposition));
    attrs.insert(
        "signal".into(),
        serde_json::json!(CROSS_RUN_ATTACHMENT_REASON),
    );
    let id = span_id(
        "runtime",
        &format!("attachment_isolation:{item}:{run}:{reason}:{reference}:{ts}:{nonce}"),
    );
    Span::new(
        id,
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        ATTACHMENT_ISOLATION_KIND,
        "runtime",
        factory_version,
        attrs,
    )
}

/// A run's attachment manifest as folded into the item view and shown on
/// the live run view and JSON API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAttachmentView {
    pub run: u64,
    pub factory_version: String,
    pub policy_mode: Mode,
    pub worktree: String,
    pub chain_hash: String,
    pub entries: Vec<AttachmentManifestEntry>,
}

/// Fold `attachment_manifest` spans into one view per run (the newest
/// manifest of each run wins; runs ordered by first appearance).
pub fn fold_run_attachments(spans: &[Span]) -> Vec<RunAttachmentView> {
    let mut order: Vec<u64> = Vec::new();
    let mut by_run: BTreeMap<
        u64,
        (
            Option<(u64, u64, u64, u64, u64, u64, u64)>,
            String,
            RunAttachmentView,
        ),
    > = BTreeMap::new();
    for span in spans {
        if span.kind != ATTACHMENT_MANIFEST_KIND {
            continue;
        }
        let Some(run) = span.run else { continue };
        let Ok(entries) = serde_json::from_value::<Vec<AttachmentManifestEntry>>(
            span.attrs
                .get("entries")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        ) else {
            continue;
        };
        let policy_mode = span
            .attrs
            .get("policy_mode")
            .and_then(|v| v.as_str())
            .and_then(|s| match s {
                "off" => Some(Mode::Off),
                "shadow" => Some(Mode::Shadow),
                "on" => Some(Mode::On),
                _ => None,
            })
            .unwrap_or(Mode::On);
        let view = RunAttachmentView {
            run,
            factory_version: span.factory.clone(),
            policy_mode,
            worktree: span
                .attrs
                .get("worktree")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            chain_hash: span
                .attrs
                .get("chain_hash")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            entries,
        };
        if !order.contains(&run) {
            order.push(run);
        }
        let key = (span.ts_key(), span.id.clone());
        let replace = match by_run.get(&run) {
            Some((prev_ts, prev_id, _)) => (*prev_ts, prev_id.as_str()) <= (key.0, key.1.as_str()),
            None => true,
        };
        if replace {
            by_run.insert(run, (key.0, key.1, view));
        }
    }
    order
        .into_iter()
        .filter_map(|run| by_run.remove(&run).map(|(_, _, view)| view))
        .collect()
}

/// Count cross-run attachment access attempts for one run (`None` = all
/// runs of the item). `disposition == "shadow"` attempts are counted
/// separately via [`shadow_attachment_attempts`].
pub fn cross_run_attachment_attempts(spans: &[Span], run: Option<u64>) -> usize {
    spans
        .iter()
        .filter(|span| {
            span.kind == ATTACHMENT_ISOLATION_KIND
                && run.is_none_or(|r| span.run == Some(r))
                && span.attrs.get("disposition").and_then(|v| v.as_str()) != Some("shadow")
        })
        .count()
}

/// Count shadow-mode attachment isolation observations (what would have
/// been shared or failed under `on`).
pub fn shadow_attachment_attempts(spans: &[Span], run: Option<u64>) -> usize {
    spans
        .iter()
        .filter(|span| {
            span.kind == ATTACHMENT_ISOLATION_KIND
                && run.is_none_or(|r| span.run == Some(r))
                && span.attrs.get("disposition").and_then(|v| v.as_str()) == Some("shadow")
        })
        .count()
}
